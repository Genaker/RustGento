//! The whole shop on the demo store in both databases, with a small Magento
//! of the test in place of the real one. Skipped without the databases:
//!
//!     COMPARE_MYSQL_URL=mysql://user:pass@host:3306/magento
//!     COMPARE_POSTGRES_URL=postgres://user:pass@host:5432/magento
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use database::Db;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use storefront::{Settings, Shop};
use tower::ServiceExt;

const SHOP: &str = "http://shop.test";

/// What the fake Magento keeps: one cart.
#[derive(Default)]
struct Cart {
    items: Vec<(String, f64)>,
    address: Option<Value>,
    shipping: Option<&'static str>,
    ordered: bool,
}

impl Cart {
    fn answer(&self) -> Value {
        let method = |code: &str, price: f64| json!({"carrier_code": code, "method_code": code, "carrier_title": "Post", "method_title": code, "available": true, "amount": {"value": price}});
        let items: Vec<Value> = self.items.iter().map(|(sku, quantity)| json!({
            "uid": sku, "quantity": quantity, "errors": null, "prices": {"price": {"value": 10.0}, "row_total": {"value": 10.0 * quantity}},
            "product": {"sku": sku, "name": format!("Product {sku}"), "url_key": "joust-duffle-bag", "url_suffix": ".html", "small_image": {"url": ""}},
        })).collect();
        let subtotal: f64 = self.items.iter().map(|(_, quantity)| 10.0 * quantity).sum();
        let delivery = match self.shipping {
            Some("fast") => 20.0,
            Some(_) => 5.0,
            None => 0.0,
        };
        let address = self.address.clone().map(|mut address| {
            address["available_shipping_methods"] =
                json!([method("slow", 5.0), method("fast", 20.0)]);
            address["selected_shipping_method"] = self
                .shipping
                .map_or(Value::Null, |code| method(code, delivery));
            address
        });
        json!({
            "id": "cart-1", "email": "ann@example.com", "is_virtual": false, "total_quantity": self.items.iter().map(|(_, quantity)| quantity).sum::<f64>(),
            "applied_coupons": null, "itemsV2": {"items": items},
            "prices": {"subtotal_excluding_tax": {"value": subtotal}, "grand_total": {"value": subtotal + delivery, "currency": "USD"}, "applied_taxes": [], "discounts": null},
            "billing_address": null, "shipping_addresses": address.into_iter().collect::<Vec<_>>(),
            "available_payment_methods": [{"code": "checkmo", "title": "Check / Money order"}, {"code": "stripe_payments", "title": "Card"}],
        })
    }
}

/// Answers what the storefront asks Magento, by the name of the field.
async fn magento(
    axum::extract::State(cart): axum::extract::State<Arc<Mutex<Cart>>>,
    Json(request): Json<Value>,
) -> Json<Value> {
    let (query, input) = (
        request["query"].as_str().unwrap_or(""),
        &request["variables"],
    );
    let mut cart = cart.lock().unwrap();
    let asks = |name: &str| query.contains(&format!("{name}("));
    let refused = |message: &str| {
        Json(json!({"errors": [{"message": message, "extensions": {"category": "graphql-input"}}]}))
    };
    if query.contains("createGuestCart") {
        return Json(json!({"data": {"createGuestCart": {"cart": {"id": "cart-1"}}}}));
    }
    if query.contains("countries") {
        return Json(
            json!({"data": {"countries": [{"id": "US", "full_name_locale": "United States", "available_regions": [{"id": 57, "name": "Texas"}]}, {"id": "AT", "full_name_locale": "Austria", "available_regions": null}]}}),
        );
    }
    if asks("generateCustomerToken") {
        return Json(
            json!({"errors": [{"message": "The account sign-in was incorrect.", "extensions": {"category": "graphql-authentication"}}]}),
        );
    }
    if cart.ordered {
        return refused("The cart isn't active.");
    }
    if asks("addProductsToCart") {
        for item in input["items"].as_array().unwrap() {
            if item["sku"] == "nothing" {
                return Json(
                    json!({"data": {"addProductsToCart": {"cart": cart.answer(), "user_errors": [{"message": "Could not find a product with SKU \"nothing\""}]}}}),
                );
            }
            cart.items.push((
                item["sku"].as_str().unwrap().to_string(),
                item["quantity"].as_f64().unwrap(),
            ));
        }
        return Json(
            json!({"data": {"addProductsToCart": {"cart": cart.answer(), "user_errors": []}}}),
        );
    }
    if asks("placeOrder") {
        cart.ordered = true;
        return Json(
            json!({"data": {"placeOrder": {"orderV2": {"number": "000000042"}, "errors": []}}}),
        );
    }
    if asks("cart") {
        return Json(json!({"data": {"cart": cart.answer()}}));
    }
    let input = &input["input"];
    let name = [
        "updateCartItems",
        "setGuestEmailOnCart",
        "setShippingAddressesOnCart",
        "setBillingAddressOnCart",
        "setShippingMethodsOnCart",
        "setPaymentMethodOnCart",
    ]
    .into_iter()
    .find(|name| asks(name))
    .unwrap_or_else(|| panic!("the test's Magento does not know: {query}"));
    match name {
        "updateCartItems" => {
            let change = &input["cart_items"][0];
            let quantity = change["quantity"].as_f64().unwrap();
            cart.items.retain_mut(|(sku, kept)| {
                if change["cart_item_uid"] == sku.as_str() {
                    *kept = quantity;
                }
                *kept > 0.0
            });
        }
        "setShippingAddressesOnCart" => {
            let given = &input["shipping_addresses"][0]["address"];
            if given["postcode"] == "00000" {
                return refused("We cannot deliver there.");
            }
            cart.address = Some(
                json!({"firstname": given["firstname"], "lastname": given["lastname"], "street": given["street"], "city": given["city"], "postcode": given["postcode"],
                "telephone": given["telephone"], "country": {"code": given["country_code"]}, "region": {"region_id": given["region_id"], "label": "Texas"}}),
            );
        }
        "setShippingMethodsOnCart" => {
            cart.shipping = Some(if input["shipping_methods"][0]["method_code"] == "fast" {
                "fast"
            } else {
                "slow"
            })
        }
        "setPaymentMethodOnCart" => assert_eq!(input["payment_method"]["code"], "checkmo"),
        _ => {}
    }
    Json(json!({"data": {name: {"cart": cart.answer()}}}))
}

/// A visitor with cookies.
struct Browser {
    shop: Router,
    cookies: BTreeMap<String, String>,
}

struct Page {
    status: StatusCode,
    to: String,
    text: String,
}

impl Browser {
    async fn get(&mut self, address: &str) -> Page {
        self.ask(Request::get(address), Body::empty()).await
    }

    async fn post(&mut self, address: &str, form: &str) -> Page {
        let request = Request::post(address)
            .header(header::ORIGIN, SHOP)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        self.ask(request, Body::from(form.to_string())).await
    }

    async fn ask(&mut self, request: axum::http::request::Builder, body: Body) -> Page {
        let cookies: Vec<String> = self
            .cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        let request = request
            .header(header::HOST, "shop.test")
            .header(header::COOKIE, cookies.join("; "))
            .body(body)
            .unwrap();
        let answer = self.shop.clone().oneshot(request).await.unwrap();
        for cookie in answer.headers().get_all(header::SET_COOKIE) {
            let pair = cookie.to_str().unwrap().split(';').next().unwrap();
            let (name, value) = pair.split_once('=').unwrap();
            if value.is_empty() {
                self.cookies.remove(name);
            } else {
                self.cookies.insert(name.to_string(), value.to_string());
            }
        }
        let to = answer
            .headers()
            .get(header::LOCATION)
            .map_or(String::new(), |to| to.to_str().unwrap().to_string());
        let status = answer.status();
        let text = String::from_utf8(
            answer
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        if let Ok(folder) = std::env::var("SHOP_TEST_PAGES") {
            std::fs::write(format!("{folder}/last.html"), &text).ok();
        }
        Page { status, to, text }
    }
}

async fn browsers() -> Option<Vec<(&'static str, Browser)>> {
    let (Ok(mysql), Ok(postgres)) = (
        std::env::var("COMPARE_MYSQL_URL"),
        std::env::var("COMPARE_POSTGRES_URL"),
    ) else {
        eprintln!("skipped: COMPARE_MYSQL_URL and COMPARE_POSTGRES_URL are not set");
        return None;
    };
    let mut found = Vec::new();
    for url in [mysql, postgres] {
        let db = Db::connect(&url, Duration::from_secs(5))
            .await
            .unwrap_or_else(|e| panic!("cannot connect: {e}"));
        let name = db.driver().name();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let magento_url = format!("http://{}/graphql", listener.local_addr().unwrap());
        let fake = Router::new()
            .route("/graphql", post(magento))
            .with_state(Arc::new(Mutex::new(Cart::default())));
        tokio::spawn(async move { axum::serve(listener, fake).await.unwrap() });
        let settings = Settings {
            magento_url,
            public_url: SHOP.into(),
            store: String::new(),
            theme: String::new(),
            secure_cookie: false,
        };
        let shop = Shop::new(
            Arc::new(magento::Magento::new(db, magento::Options::from_env())),
            settings,
        )
        .unwrap();
        found.push((
            name,
            Browser {
                shop: storefront::router(shop),
                cookies: BTreeMap::new(),
            },
        ));
    }
    Some(found)
}

/// The line without the address of the shop's pictures: two shops of one catalog differ in it.
fn without_host(line: &str) -> String {
    let mut parts = line.split("media");
    let first = parts.next().unwrap_or_default().to_string();
    parts.fold(first, |mut kept, part| {
        let host = kept.rfind("http:").unwrap_or(kept.len());
        kept.truncate(host);
        kept + "media" + part
    })
}

#[tokio::test]
async fn the_catalog_is_shown() {
    let Some(browsers) = browsers().await else {
        return;
    };
    let mut pages = Vec::new();
    for (name, mut browser) in browsers {
        let home = browser.get("/").await;
        assert_eq!(home.status, StatusCode::OK, "{name}");
        assert!(
            home.text.contains(r#"href="/gear.html""#) || home.text.contains("gear.html"),
            "{name}: the menu"
        );

        let bags = browser.get("/gear/bags.html?product_list_limit=36").await;
        assert!(
            bags.text.contains("Joust Duffle Bag") && bags.text.contains("$34.00"),
            "{name}: a category"
        );
        let cheap = browser.get("/gear/bags.html?product_list_limit=36&product_list_order=price&product_list_dir=asc&price=0-40").await;
        assert!(
            cheap.text.contains("Joust Duffle Bag") && !cheap.text.contains("Impulse Duffle"),
            "{name}: a price filter"
        );
        assert_eq!(
            browser.get("/gear/bags.html?p=999").await.status,
            StatusCode::NOT_FOUND,
            "{name}: a page after the last one"
        );

        let hoodie = browser.get("/chaz-kangeroo-hoodie.html").await;
        assert!(
            hoodie.text.contains(r#"name="option_color""#)
                && hoodie.text.contains(r#"name="option_size""#),
            "{name}: the options of a configurable product"
        );
        let straps = browser.get("/set-of-sprite-yoga-straps.html").await;
        assert!(
            straps.text.contains(r#"name="is_group""#) && straps.text.contains("quantity_24-WG085"),
            "{name}: the products of a group"
        );

        let search = browser.get("/catalogsearch/result/?q=duffle").await;
        assert!(search.text.contains("Joust Duffle Bag"), "{name}: search");
        assert!(
            browser.get("/about-us").await.text.contains("About us"),
            "{name}: a CMS page"
        );
        assert_eq!(
            browser.get("/no-such-page").await.status,
            StatusCode::NOT_FOUND,
            "{name}"
        );
        assert!(
            browser
                .get("/sitemap.xml")
                .await
                .text
                .contains("http://shop.test/joust-duffle-bag.html"),
            "{name}"
        );
        assert!(
            browser
                .get("/robots.txt")
                .await
                .text
                .contains("Sitemap: http://shop.test/sitemap.xml"),
            "{name}"
        );
        assert_eq!(
            browser.get("/storefront/static/shop.css").await.status,
            StatusCode::OK,
            "{name}"
        );
        pages.push([bags.text, cheap.text, hoodie.text, straps.text, search.text]);
    }
    for (index, what) in [
        "a category",
        "a filter and a sort",
        "a configurable product",
        "a group",
        "search",
    ]
    .into_iter()
    .enumerate()
    {
        let lines = pages[0][index]
            .lines()
            .map(without_host)
            .zip(pages[1][index].lines().map(without_host));
        let other = lines
            .clone()
            .position(|(mysql, postgres)| mysql != postgres);
        assert!(
            other.is_none(),
            "MySQL and Postgres show {what} differently: {:?}",
            lines.clone().nth(other.unwrap())
        );
        assert_eq!(
            pages[0][index].lines().count(),
            pages[1][index].lines().count(),
            "{what}"
        );
    }
}

#[tokio::test]
async fn an_order_from_the_cart_to_the_thanks() {
    let Some(browsers) = browsers().await else {
        return;
    };
    for (name, mut browser) in browsers {
        // a form from another site is not taken
        let foreign = Request::post("/checkout/cart")
            .header(header::ORIGIN, "http://evil.example")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        assert_eq!(
            browser.ask(foreign, Body::from("sku=24-MB01")).await.status,
            StatusCode::FORBIDDEN,
            "{name}"
        );
        assert_eq!(
            browser.get("/checkout").await.to,
            "/checkout/cart",
            "{name}: nothing to order yet"
        );

        let added = browser
            .post("/checkout/cart", "sku=24-MB01&quantity=2")
            .await;
        assert_eq!(
            (added.status, added.to.as_str()),
            (StatusCode::SEE_OTHER, "/checkout/cart"),
            "{name}"
        );
        let refused = browser.post("/checkout/cart", "sku=nothing").await;
        assert_eq!(refused.status, StatusCode::SEE_OTHER, "{name}");
        let cart = browser.get("/checkout/cart").await;
        assert!(
            cart.text.contains("Could not find a product")
                && cart.text.contains("Product 24-MB01")
                && cart.text.contains("$20.00"),
            "{name}: the cart"
        );
        browser
            .post(
                "/checkout/cart",
                "is_group=1&quantity_24-WG085=1&quantity_24-WG086=0",
            )
            .await;
        browser
            .post("/checkout/cart/item", "uid=24-WG085&quantity=0")
            .await;
        browser
            .post("/checkout/cart/item", "uid=24-MB01&quantity=3")
            .await;
        assert!(
            browser.get("/checkout/cart").await.text.contains("$30.00"),
            "{name}: the quantity"
        );

        let form = browser.get("/checkout").await;
        assert!(
            form.text.contains("United States") && form.text.contains(r#"name="email""#),
            "{name}: the address form"
        );
        assert!(
            browser
                .get("/checkout/regions?country=US")
                .await
                .text
                .contains("Texas"),
            "{name}"
        );
        assert_eq!(
            browser.get("/checkout/payment").await.to,
            "/checkout",
            "{name}: no address yet"
        );
        let address = "email=ann%40example.com&firstname=Ann&lastname=Lee&street=1+Main+St&city=Austin&country=US&region=57&telephone=5125550100";
        let wrong = browser
            .post("/checkout", &format!("{address}&postcode=00000"))
            .await;
        assert!(
            wrong.status == StatusCode::UNPROCESSABLE_ENTITY
                && wrong.text.contains("We cannot deliver there.")
                && wrong.text.contains(r#"value="Ann""#),
            "{name}: what Magento refuses"
        );
        assert_eq!(
            browser
                .post("/checkout", &format!("{address}&postcode=78701"))
                .await
                .to,
            "/checkout/payment",
            "{name}"
        );

        let payment = browser.get("/checkout/payment").await;
        assert!(
            payment.text.contains("Money order") && !payment.text.contains("stripe_payments"),
            "{name}: only the payments that this shop handles"
        );
        assert!(
            payment.text.contains(r#"name="total" value="35.00""#),
            "{name}: the cheapest delivery is chosen"
        );
        let old = browser
            .post(
                "/checkout/order",
                "shipping=fast/fast&payment=checkmo&total=35.00",
            )
            .await;
        assert_eq!(old.to, "/checkout/payment", "{name}");
        assert!(
            browser
                .get("/checkout/payment")
                .await
                .text
                .contains("The total is now 50.00 USD."),
            "{name}: not for another total"
        );
        assert_eq!(
            browser
                .post(
                    "/checkout/order",
                    "shipping=fast/fast&payment=stripe_payments&total=50.00"
                )
                .await
                .to,
            "/checkout/payment",
            "{name}: an unknown payment"
        );
        assert_eq!(
            browser
                .post(
                    "/checkout/order",
                    "shipping=fast/fast&payment=checkmo&total=50.00"
                )
                .await
                .to,
            "/checkout/success",
            "{name}"
        );
        assert!(
            browser
                .get("/checkout/success")
                .await
                .text
                .contains("000000042"),
            "{name}: the number of the order"
        );
        assert_eq!(
            browser
                .post(
                    "/checkout/order",
                    "shipping=fast/fast&payment=checkmo&total=50.00"
                )
                .await
                .to,
            "/checkout/success",
            "{name}: pressed twice"
        );
        assert!(
            browser
                .get("/checkout/cart")
                .await
                .text
                .contains("Your cart is empty."),
            "{name}"
        );
    }
}

/// A guest and a new customer buy in the Rust shop, a real Magento takes the orders.
/// Needs `MAGENTO_GRAPHQL_URL` and `MAGENTO_CRYPT_KEY` of the Magento on `COMPARE_MYSQL_URL`.
#[tokio::test]
async fn magento_takes_the_orders() {
    let (Ok(magento_url), Ok(_), Ok(mysql)) = (
        std::env::var("MAGENTO_GRAPHQL_URL"),
        std::env::var("MAGENTO_CRYPT_KEY"),
        std::env::var("COMPARE_MYSQL_URL"),
    ) else {
        eprintln!(
            "skipped: MAGENTO_GRAPHQL_URL, MAGENTO_CRYPT_KEY and COMPARE_MYSQL_URL are not set"
        );
        return;
    };
    let db = Db::connect(&mysql, Duration::from_secs(5))
        .await
        .unwrap_or_else(|e| panic!("cannot connect: {e}"));
    let settings = Settings {
        magento_url,
        public_url: SHOP.into(),
        store: String::new(),
        theme: String::new(),
        secure_cookie: false,
    };
    let magento = Arc::new(magento::Magento::new(db, magento::Options::from_env()));
    let shop = storefront::router(Shop::new(magento, settings).unwrap());
    let address = "firstname=Ann&lastname=Lee&street=1+Main+St&city=Austin&country=US&region=57&postcode=78701&telephone=5125550100";
    let field = |page: &Page, name: &str| {
        let from = page
            .text
            .find(&format!(r#"name="{name}" value=""#))
            .unwrap_or_else(|| panic!("no {name} in {}", page.text));
        let value = &page.text[from + name.len() + 15..];
        value[..value.find('"').unwrap()].replace("&#x2f;", "/")
    };

    // a guest: a simple and a configurable product
    let mut guest = Browser {
        shop: shop.clone(),
        cookies: BTreeMap::new(),
    };
    guest.post("/checkout/cart", "sku=24-MB01&quantity=2").await;
    guest.post("/checkout/cart", "sku=MH01&quantity=1&option_color=Y29uZmlndXJhYmxlLzkzLzQ5&option_size=Y29uZmlndXJhYmxlLzE0NC8xNjc%3D").await;
    let cart = guest.get("/checkout/cart").await;
    assert!(
        cart.text.contains("Joust Duffle Bag")
            && cart.text.contains("Chaz Kangeroo Hoodie")
            && cart.text.contains("Black"),
        "{}",
        cart.text
    );
    let to = guest
        .post("/checkout", &format!("email=guest%40example.com&{address}"))
        .await
        .to;
    assert_eq!(to, "/checkout/payment");
    let payment = guest.get("/checkout/payment").await;
    let order = format!(
        "shipping={}&payment=checkmo&total={}",
        field(&payment, "shipping"),
        field(&payment, "total")
    );
    assert_eq!(
        guest.post("/checkout/order", &order).await.to,
        "/checkout/success",
        "a guest's order"
    );
    let thanks = guest.get("/checkout/success").await;
    assert!(
        thanks.text.contains("Thank you for your order"),
        "{}",
        thanks.text
    );

    // a new customer: the order is in the account
    let mut customer = Browser {
        shop,
        cookies: BTreeMap::new(),
    };
    let email = format!("rust{}%40example.com", std::process::id());
    let registered = customer
        .post(
            "/customer/account/create",
            &format!("firstname=Rust&lastname=Gento&email={email}&password=Rust-Gento-12345"),
        )
        .await;
    assert_eq!(registered.to, "/customer/account", "{}", registered.text);
    assert!(customer
        .get("/customer/account")
        .await
        .text
        .contains("No orders yet."));
    customer
        .post("/checkout/cart", "sku=24-MB01&quantity=1")
        .await;
    assert_eq!(
        customer.post("/checkout", address).await.to,
        "/checkout/payment",
        "a customer needs no e-mail"
    );
    let payment = customer.get("/checkout/payment").await;
    let order = format!(
        "shipping={}&payment=checkmo&total={}",
        field(&payment, "shipping"),
        field(&payment, "total")
    );
    assert_eq!(
        customer.post("/checkout/order", &order).await.to,
        "/checkout/success",
        "a customer's order"
    );
    let account = customer.get("/customer/account").await;
    assert!(
        !account.text.contains("No orders yet."),
        "the order is in the account: {}",
        account.text
    );
    assert_eq!(customer.post("/customer/account/logout", "").await.to, "/");
    assert_eq!(
        customer.get("/customer/account").await.to,
        "/customer/account/login"
    );
}
