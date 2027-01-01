//! The checkout: the address, then delivery and payment, then the order.
use crate::cart_pages::CART;
use crate::forms::{self, Form};
use crate::problem::{Done, Problem};
use crate::view::fixed;
use crate::{Shop, Visit};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Router;
use magento::{json, Fields, Value};
use std::sync::Arc;

const CHECKOUT: &str = "/checkout";
const PAYMENT: &str = "/checkout/payment";
const SUCCESS: &str = "/checkout/success";
const NO_ANSWER: &str = "The shop did not answer in time. The order may have been placed: look in your e-mail before you try again.";

pub fn routes() -> Router<Arc<Shop>> {
    Router::new()
        .route(CHECKOUT, get(address).post(deliver))
        .route("/checkout/", get(address))
        .route("/checkout/regions", get(regions))
        .route(PAYMENT, get(payment))
        .route("/checkout/shipping", post(ship))
        .route("/checkout/order", post(order))
        .route(SUCCESS, get(success))
}

/// The cart, when it can be ordered.
async fn cart_to_order(visit: &mut Visit) -> Done<Option<Value>> {
    let cart = visit.cart().await?;
    if let Some(problem) = cart.as_ref().and_then(|cart| cart["problem"].as_str()) {
        visit.by.say(problem, "error");
        return Ok(None);
    }
    Ok(cart.filter(|cart| {
        cart["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
    }))
}

// the address

async fn address(mut visit: Visit) -> Done {
    let Some(cart) = cart_to_order(&mut visit).await? else {
        return Ok(visit.go(CART));
    };
    let mut form = match &cart["address"] {
        Value::Null => json!({"country": visit.setting("general/country/default", "US").await?}),
        known => known.clone(),
    };
    form["email"] = cart["email"].clone();
    address_page(visit, cart, form, StatusCode::OK).await
}

async fn deliver(mut visit: Visit, axum::Form(form): axum::Form<Form>) -> Done {
    let Some(cart) = cart_to_order(&mut visit).await? else {
        return Ok(visit.go(CART));
    };
    let who = visit.who();
    let delivered = async {
        let address = forms::address(&form)?;
        let email = match form.get("email").filter(|email| !email.trim().is_empty()) {
            Some(_) if who.token.is_none() => Some(forms::email(&form)?),
            _ => None,
        };
        visit
            .carts()?
            .deliver(cart.text("id"), email, address, &who)
            .await
    };
    match delivered.await {
        Ok(cart) => {
            visit.by.keep(Some(&cart));
            Ok(visit.go(PAYMENT))
        }
        Err(Problem::Refused { message, .. }) => {
            visit.by.say(&message, "error");
            address_page(visit, cart, json!(form), StatusCode::UNPROCESSABLE_ENTITY).await
        }
        Err(problem) => Err(problem),
    }
}

async fn address_page(visit: Visit, cart: Value, form: Value, status: StatusCode) -> Done {
    let countries = visit.carts()?.countries(&visit.by.store).await?;
    let values = json!({"regions": regions_of(&countries, form.text("country")), "countries": *countries, "cart": cart, "form": form});
    visit.page_with(status, "checkout.html", values).await
}

/// The states of the country that was chosen, for HTMX.
async fn regions(visit: Visit) -> Done {
    let country = visit.query.get("country").cloned().unwrap_or_default();
    let countries = visit.carts()?.countries(&visit.by.store).await?;
    visit.part(
        "parts/regions.html",
        json!({"regions": regions_of(&countries, &country), "form": {"country": country}}),
    )
}

fn regions_of(countries: &Value, country: &str) -> Value {
    let found = countries
        .as_array()
        .into_iter()
        .flatten()
        .find(|one| one.text("id") == country);
    found.map_or(json!([]), |one| one["regions"].clone())
}

// delivery and payment

async fn payment(mut visit: Visit) -> Done {
    let Some(cart) = cart_to_order(&mut visit).await? else {
        return Ok(visit.go(CART));
    };
    if cart["address"].is_null() {
        return Ok(visit.go(CHECKOUT));
    }
    if cart["is_virtual"] != true
        && cart["shipping_methods"]
            .as_array()
            .is_none_or(Vec::is_empty)
    {
        visit.by.say("We cannot deliver to this address.", "error");
        return Ok(visit.go(CHECKOUT));
    }
    let cart = visit
        .carts()?
        .with_payments(cart, &visit.shop.payments, &visit.by.store)
        .await?;
    visit.page("payment.html", json!({"cart": cart})).await
}

/// Another way of delivery changes the total.
async fn ship(mut visit: Visit, axum::Form(form): axum::Form<Form>) -> Done {
    let Some(id) = visit.by.cart_id.clone() else {
        return Ok(visit.go(CART));
    };
    let cart = visit
        .carts()?
        .ship(
            &id,
            form.get("shipping").map_or("", String::as_str),
            &visit.who(),
        )
        .await?;
    visit.by.keep(Some(&cart));
    if visit.is_htmx {
        return visit.part("parts/totals.html", json!({"cart": cart}));
    }
    Ok(visit.go(PAYMENT))
}

// the order

async fn order(mut visit: Visit, axum::Form(form): axum::Form<Form>) -> Done {
    let Some(id) = visit.by.cart_id.clone() else {
        // the button was pressed twice
        let to = if visit.by.order.is_some() {
            SUCCESS
        } else {
            CART
        };
        return Ok(visit.go(to));
    };
    match place(&visit, &id, &form).await {
        Ok(number) => {
            visit.by.ordered(&number);
            Ok(visit.go(SUCCESS))
        }
        Err(Problem::Refused { message, .. }) => {
            visit.by.say(&message, "error");
            Ok(visit.go(PAYMENT))
        }
        Err(Problem::Down(reason)) => {
            tracing::error!("an order of the cart {id}: {reason}");
            visit.by.say(NO_ANSWER, "error");
            Ok(visit.go(CART))
        }
        Err(problem) => Err(problem),
    }
}

/// Orders the cart for the total that the customer has seen, not for another one. Gives the number of the order.
async fn place(visit: &Visit, id: &str, form: &Form) -> Done<String> {
    let (carts, who) = (visit.carts()?, visit.who());
    let field = |name: &str| form.get(name).map_or("", String::as_str);
    let mut cart = carts.get(id, &who).await?;
    if cart["is_virtual"] != true && cart["shipping"]["code"].as_str() != Some(field("shipping")) {
        cart = carts.ship(id, field("shipping"), &who).await?;
    }
    check_total(&cart, field("total"))?;
    let mut method = visit.shop.payments.get(field("payment"))?.data(form);
    method["code"] = field("payment").into();
    check_total(&carts.pay(id, method, &who).await?, field("total"))?;
    carts.place(id, &who).await
}

fn check_total(cart: &Value, seen: &str) -> Done<()> {
    let total = fixed(cart.real("total"));
    if total == seen {
        return Ok(());
    }
    Err(Problem::refused(format!(
        "The total is now {total} {}. Check it and place the order again.",
        cart.text("currency")
    )))
}

async fn success(visit: Visit) -> Done {
    match visit.by.order.clone() {
        Some(number) => visit.page("success.html", json!({"number": number})).await,
        None => Ok(visit.go(CART)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_order_is_for_the_total_that_was_seen() {
        let cart = json!({"total": 37.4, "currency": "USD"});
        assert!(check_total(&cart, "37.40").is_ok());
        assert_eq!(
            check_total(&cart, "30.00").unwrap_err().to_string(),
            "The total is now 37.40 USD. Check it and place the order again."
        );
        assert!(check_total(&cart, "").is_err());
    }

    #[test]
    fn the_states_of_a_country() {
        let countries = json!([{"id": "AT", "regions": []}, {"id": "US", "regions": [{"id": 57, "name": "Texas"}]}]);
        assert_eq!(
            regions_of(&countries, "US"),
            json!([{"id": 57, "name": "Texas"}])
        );
        assert_eq!(regions_of(&countries, "AT"), json!([]));
        assert_eq!(regions_of(&countries, "XX"), json!([]));
    }
}
