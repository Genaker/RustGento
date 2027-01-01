use crate::magento_api::{MagentoApi, Who};
use crate::problem::{Done, Problem};
use magento::{json, Fields, Magento, Store, Value};
use std::sync::Arc;
use std::time::Duration;

const CART: &str = "
fragment CART on Cart {
  id email is_virtual total_quantity applied_coupons { code }
  itemsV2(pageSize: 500) { items {
    uid quantity errors { message } prices { price { value } row_total { value } }
    product { sku name url_key url_suffix small_image { url } }
    ... on ConfigurableCartItem { configurable_options { option_label value_label } }
  } }
  prices {
    subtotal_excluding_tax { value } grand_total { value currency }
    applied_taxes { label amount { value } } discounts { label amount { value } }
  }
  billing_address { ...ADDRESS }
  shipping_addresses {
    ...ADDRESS
    available_shipping_methods { carrier_code method_code carrier_title method_title available amount { value } }
    selected_shipping_method { carrier_code method_code carrier_title method_title amount { value } }
  }
  available_payment_methods { code title }
}
fragment ADDRESS on CartAddressInterface {
  firstname lastname street city postcode telephone country { code } region { region_id label }
}";
const GET: &str = "query($id: String!) { cart(cart_id: $id) { ...CART } }";
const MERGE: &str = "mutation($id: String!) { mergeCarts(source_cart_id: $id) { ...CART } }";
const ADD: &str = "mutation($id: String!, $items: [CartItemInput!]!) {
  addProductsToCart(cartId: $id, cartItems: $items) { cart { ...CART } user_errors { message } }
}";
const PLACE: &str = "mutation($id: String!) { placeOrder(input: {cart_id: $id}) { orderV2 { number } errors { message } } }";
const COUNTRIES: &str = "{ countries { id full_name_locale available_regions { id name } } }";
const HOUR: Duration = Duration::from_secs(3600);

/// Magento's carts. Every change gives the cart after it, with the totals that Magento worked out.
pub struct Carts {
    api: Arc<MagentoApi>,
    magento: Arc<Magento>,
}

impl Carts {
    pub fn new(api: Arc<MagentoApi>, magento: Arc<Magento>) -> Self {
        Carts { api, magento }
    }

    /// The id of a new cart of a guest, or of the customer's cart.
    pub async fn create(&self, who: &Who) -> Done<String> {
        if who.token.is_some() {
            return Ok(self.of_customer(who).await?.text("id").to_string());
        }
        let made = self
            .api
            .ask(
                "mutation { createGuestCart { cart { id } } }",
                who,
                json!({}),
            )
            .await?;
        made["createGuestCart"]["cart"]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| Problem::Down("a cart without an id".into()))
    }

    pub async fn of_customer(&self, who: &Who) -> Done<Value> {
        let found = self
            .api
            .ask(
                &format!("{{ customerCart {{ ...CART }} }}{CART}"),
                who,
                json!({}),
            )
            .await?;
        Ok(cart(&found["customerCart"]))
    }

    pub async fn get(&self, id: &str, who: &Who) -> Done<Value> {
        let found = self
            .api
            .ask(&format!("{GET}{CART}"), who, json!({"id": id}))
            .await?;
        Ok(cart(&found["cart"]))
    }

    /// The guest's cart into the one of the customer.
    pub async fn merge(&self, id: &str, who: &Who) -> Done<Value> {
        let found = self
            .api
            .ask(&format!("{MERGE}{CART}"), who, json!({"id": id}))
            .await?;
        Ok(cart(&found["mergeCarts"]))
    }

    /// `items`: `[{sku, quantity, selected_options}]`
    pub async fn add(&self, id: &str, items: Vec<Value>, who: &Who) -> Done<Value> {
        let found = self
            .api
            .ask(
                &format!("{ADD}{CART}"),
                who,
                json!({"id": id, "items": items}),
            )
            .await?;
        let result = &found["addProductsToCart"];
        match result["user_errors"][0]["message"].as_str() {
            Some(message) => Err(Problem::refused(message)),
            None => Ok(cart(&result["cart"])),
        }
    }

    /// Quantity 0 removes the item.
    pub async fn update(&self, id: &str, uid: &str, quantity: f64, who: &Who) -> Done<Value> {
        self.change(
            "updateCartItems",
            id,
            who,
            json!({"cart_items": [{"cart_item_uid": uid, "quantity": quantity}]}),
        )
        .await
    }

    pub async fn add_coupon(&self, id: &str, code: &str, who: &Who) -> Done<Value> {
        self.change("applyCouponToCart", id, who, json!({"coupon_code": code}))
            .await
    }

    pub async fn remove_coupon(&self, id: &str, who: &Who) -> Done<Value> {
        self.change("removeCouponFromCart", id, who, json!({}))
            .await
    }

    /// The address, and the cheapest way to send the order there when none is chosen yet.
    /// `address`: Magento's `CartAddressInput`; `email`: of a guest.
    pub async fn deliver(
        &self,
        id: &str,
        email: Option<&str>,
        address: Value,
        who: &Who,
    ) -> Done<Value> {
        if who.token.is_none() {
            let email = email.ok_or_else(|| Problem::refused("Enter your e-mail address."))?;
            self.change("setGuestEmailOnCart", id, who, json!({"email": email}))
                .await?;
        }
        if self.get(id, who).await?["is_virtual"] == true {
            return self
                .change(
                    "setBillingAddressOnCart",
                    id,
                    who,
                    json!({"billing_address": {"address": address}}),
                )
                .await;
        }
        self.change(
            "setShippingAddressesOnCart",
            id,
            who,
            json!({"shipping_addresses": [{"address": address}]}),
        )
        .await?;
        let found = self
            .change(
                "setBillingAddressOnCart",
                id,
                who,
                json!({"billing_address": {"same_as_shipping": true}}),
            )
            .await?;
        let methods = found["shipping_methods"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        match methods
            .iter()
            .min_by(|one, other| one.real("amount").total_cmp(&other.real("amount")))
        {
            Some(cheapest) if found["shipping"].is_null() => {
                self.ship(id, cheapest.text("code"), who).await
            }
            _ => Ok(found),
        }
    }

    /// `code`: carrier/method
    pub async fn ship(&self, id: &str, code: &str, who: &Who) -> Done<Value> {
        let Some((carrier, method)) = code
            .split_once('/')
            .filter(|(carrier, method)| !carrier.is_empty() && !method.is_empty())
        else {
            return Err(Problem::refused("Choose a way of delivery."));
        };
        self.change(
            "setShippingMethodsOnCart",
            id,
            who,
            json!({"shipping_methods": [{"carrier_code": carrier, "method_code": method}]}),
        )
        .await
    }

    /// `method`: the code of the payment with what its module needs.
    pub async fn pay(&self, id: &str, method: Value, who: &Who) -> Done<Value> {
        self.change(
            "setPaymentMethodOnCart",
            id,
            who,
            json!({"payment_method": method}),
        )
        .await
    }

    /// The number of the order.
    pub async fn place(&self, id: &str, who: &Who) -> Done<String> {
        let found = self.api.ask(PLACE, who, json!({"id": id})).await?;
        let result = &found["placeOrder"];
        if let Some(message) = result["errors"][0]["message"].as_str() {
            return Err(Problem::refused(message));
        }
        result["orderV2"]["number"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| Problem::Down("an order without a number".into()))
    }

    /// Where the shop sells to, by name, remembered for an hour: `[{id, name, regions: [{id, name}]}]`
    pub async fn countries(&self, store: &Store) -> Done<Arc<Value>> {
        let who = Who {
            store: store.clone(),
            token: None,
        };
        let key = format!("storefront countries {}", store.store_id);
        // the library remembers what worked; what Magento refused is asked again
        let asked = self.api.ask(COUNTRIES, &who, json!({}));
        let mut problem = None;
        let kept = self.magento.remember(&key, HOUR, async {
            match asked.await {
                Ok(found) => Ok(countries(&found["countries"])),
                Err(refused) => {
                    problem = Some(refused);
                    Err(magento::Error::not_answered("countries"))
                }
            }
        });
        let found = kept.await;
        found.map_err(|not_answered| problem.unwrap_or(not_answered.into()))
    }

    /// A mutation of Magento that takes `{cart_id, ...}` and gives the cart; its input type is named after it.
    async fn change(&self, name: &str, id: &str, who: &Who, mut input: Value) -> Done<Value> {
        let kind = format!("{}{}Input", name[..1].to_uppercase(), &name[1..]);
        let query = format!(
            "mutation($input: {kind}!) {{ {name}(input: $input) {{ cart {{ ...CART }} }} }}{CART}"
        );
        input["cart_id"] = id.into();
        let found = self.api.ask(&query, who, json!({"input": input})).await?;
        Ok(cart(&found[name]["cart"]))
    }

    /// The cart with the ways to pay that this shop handles.
    pub async fn with_payments(
        &self,
        mut found: Value,
        payments: &crate::Payments,
        store: &Store,
    ) -> Done<Value> {
        let rows = found["payment_methods"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        found["payment_methods"] = payments.offered(&rows, store, &self.magento).await?.into();
        Ok(found)
    }
}

/// Magento's cart => what the pages show.
fn cart(found: &Value) -> Value {
    let prices = &found["prices"];
    let shipping = &found["shipping_addresses"][0];
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let amounts = |rows: &Value| {
        list(rows)
            .iter()
            .map(|row| json!({"label": row["label"], "amount": row["amount"]["value"]}))
            .collect::<Vec<_>>()
    };
    let items: Vec<Value> = list(&found["itemsV2"]["items"])
        .iter()
        .filter(|one| !one.is_null())
        .map(item)
        .collect();
    let can_ship =
        |method: &&Value| method["available"] == true && !method.text("method_code").is_empty();
    let chosen = &shipping["selected_shipping_method"];
    json!({
        "id": found["id"], "email": found["email"], "is_virtual": found["is_virtual"], "quantity": found["total_quantity"],
        "problem": items.iter().find_map(|one| one["problem"].as_str()),
        "items": items,
        "coupons": list(&found["applied_coupons"]).iter().map(|one| one["code"].clone()).collect::<Vec<_>>(),
        "subtotal": prices["subtotal_excluding_tax"].real("value"), "discounts": amounts(&prices["discounts"]), "taxes": amounts(&prices["applied_taxes"]),
        "total": prices["grand_total"].real("value"), "currency": prices["grand_total"]["currency"],
        "address": address(if shipping.is_null() { &found["billing_address"] } else { shipping }),
        "shipping_methods": list(&shipping["available_shipping_methods"]).iter().filter(can_ship).map(method).collect::<Vec<_>>(),
        "shipping": if chosen.is_null() { Value::Null } else { method(chosen) },
        "payment_methods": list(&found["available_payment_methods"]),
    })
}

fn item(one: &Value) -> Value {
    let product = &one["product"];
    let options = one["configurable_options"].as_array().into_iter().flatten();
    json!({
        "uid": one["uid"], "sku": product["sku"], "name": product["name"],
        "url": format!("/{}{}", product.text("url_key"), product.opt_text("url_suffix").unwrap_or("")),
        "image": product["small_image"]["url"],
        "options": options.map(|option| format!("{}: {}", option.text("option_label"), option.text("value_label"))).collect::<Vec<_>>(),
        "quantity": one["quantity"], "price": one["prices"]["price"]["value"], "total": one["prices"]["row_total"]["value"],
        "problem": one["errors"][0]["message"],
    })
}

fn method(one: &Value) -> Value {
    let title: Vec<&str> = [one.text("carrier_title"), one.text("method_title")]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect();
    json!({"code": format!("{}/{}", one.text("carrier_code"), one.text("method_code")), "title": title.join(" - "), "amount": one["amount"].real("value")})
}

/// `null` until every field is there: the cart of a customer can have half an address.
fn address(one: &Value) -> Value {
    let street: Vec<&str> = one["street"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|line| !line.is_empty())
        .collect();
    let is_whole = ["firstname", "lastname", "city", "telephone"]
        .iter()
        .all(|name| !one.text(name).is_empty())
        && !street.is_empty()
        && !one["country"].text("code").is_empty();
    if !is_whole {
        return Value::Null;
    }
    json!({
        "firstname": one["firstname"], "lastname": one["lastname"], "street": street.join(", "), "city": one["city"],
        "postcode": one.opt_text("postcode").unwrap_or(""), "telephone": one["telephone"], "country": one["country"]["code"],
        "region_id": one["region"].opt_int("region_id").filter(|id| *id != 0), "region": one["region"].opt_text("label").unwrap_or(""),
    })
}

fn countries(rows: &Value) -> Value {
    let mut found: Vec<Value> = rows.as_array().into_iter().flatten().filter(|row| !row.text("full_name_locale").is_empty()).map(|row| {
        json!({"id": row["id"], "name": row["full_name_locale"], "regions": row["available_regions"].as_array().cloned().unwrap_or_default()})
    }).collect();
    found.sort_by(|one, other| one.text("name").cmp(other.text("name")));
    Value::Array(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of_magento() -> Value {
        json!({
            "id": "abc", "email": null, "is_virtual": false, "total_quantity": 3.0, "applied_coupons": null,
            "itemsV2": {"items": [null, {
                "uid": "MQ==", "quantity": 3.0, "errors": [{"message": "Only 2 left"}], "prices": {"price": {"value": 10.0}, "row_total": {"value": 30.0}},
                "product": {"sku": "MH01", "name": "Hoodie", "url_key": "hoodie", "url_suffix": ".html", "small_image": {"url": "http://m/h.jpg"}},
                "configurable_options": [{"option_label": "Size", "value_label": "M"}]}]},
            "prices": {"subtotal_excluding_tax": {"value": 30.0}, "grand_total": {"value": 37.4, "currency": "USD"},
                       "applied_taxes": [{"label": "Tax", "amount": {"value": 2.4}}], "discounts": null},
            "billing_address": null,
            "shipping_addresses": [{
                "firstname": "Ann", "lastname": "Lee", "street": ["1 Main St", ""], "city": "Austin", "postcode": "78701", "telephone": "555",
                "country": {"code": "US"}, "region": {"region_id": 57, "label": "Texas"},
                "available_shipping_methods": [
                    {"carrier_code": "flatrate", "method_code": "flatrate", "carrier_title": "Flat Rate", "method_title": "Fixed", "available": true, "amount": {"value": 5.0}},
                    {"carrier_code": "ups", "method_code": null, "carrier_title": "UPS", "method_title": null, "available": false, "amount": {"value": 0.0}}],
                "selected_shipping_method": null}],
            "available_payment_methods": [{"code": "checkmo", "title": "Check"}],
        })
    }

    #[test]
    fn the_cart_of_magento_for_the_pages() {
        let found = cart(&of_magento());
        assert_eq!(found["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            found["items"][0],
            json!({"uid": "MQ==", "sku": "MH01", "name": "Hoodie", "url": "/hoodie.html", "image": "http://m/h.jpg",
            "options": ["Size: M"], "quantity": 3.0, "price": 10.0, "total": 30.0, "problem": "Only 2 left"})
        );
        assert_eq!(found["problem"], "Only 2 left");
        assert_eq!(
            (
                found["subtotal"].clone(),
                found["total"].clone(),
                found["currency"].clone()
            ),
            (json!(30.0), json!(37.4), json!("USD"))
        );
        assert_eq!(found["taxes"], json!([{"label": "Tax", "amount": 2.4}]));
        assert_eq!(
            (
                found["discounts"].clone(),
                found["coupons"].clone(),
                found["shipping"].clone()
            ),
            (json!([]), json!([]), Value::Null)
        );
        assert_eq!(
            found["shipping_methods"],
            json!([{"code": "flatrate/flatrate", "title": "Flat Rate - Fixed", "amount": 5.0}])
        );
        assert_eq!(found["address"]["street"], "1 Main St");
        assert_eq!(
            (
                found["address"]["region_id"].clone(),
                found["address"]["country"].clone()
            ),
            (json!(57), json!("US"))
        );
    }

    #[test]
    fn half_an_address_is_none() {
        let mut found = of_magento();
        found["shipping_addresses"][0]["telephone"] = Value::Null;
        assert_eq!(cart(&found)["address"], Value::Null);
        found["shipping_addresses"] = json!([]);
        assert_eq!(cart(&found)["address"], Value::Null);
        assert_eq!(cart(&found)["shipping_methods"], json!([]));
    }

    #[test]
    fn countries_by_name() {
        let found = countries(
            &json!([{"id": "US", "full_name_locale": "United States", "available_regions": [{"id": 57, "name": "Texas"}]},
            {"id": "AT", "full_name_locale": "Austria", "available_regions": null}, {"id": "XX", "full_name_locale": null}]),
        );
        assert_eq!(
            found,
            json!([{"id": "AT", "name": "Austria", "regions": []}, {"id": "US", "name": "United States", "regions": [{"id": 57, "name": "Texas"}]}])
        );
    }
}
