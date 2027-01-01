//! The cart. The forms work without JavaScript, HTMX only saves loading the whole page.
use crate::forms::{self, Form};
use crate::problem::{Done, Problem};
use crate::{Shop, Visit};
use axum::routing::{get, post};
use axum::Router;
use magento::{json, Value};
use std::sync::Arc;

pub const CART: &str = "/checkout/cart";
const OF_GROUP: &str = "quantity_";
const OPTION: &str = "option_";

pub fn routes() -> Router<Arc<Shop>> {
    Router::new()
        .route(CART, get(show).post(add))
        .route("/checkout/cart/", get(show))
        .route("/checkout/cart/item", post(change_item))
        .route("/checkout/cart/coupon", post(coupon))
}

async fn show(mut visit: Visit) -> Done {
    let cart = visit.cart().await?;
    visit.page("cart.html", json!({"cart": cart})).await
}

async fn add(mut visit: Visit, axum::Form(form): axum::Form<Form>) -> Done {
    visit.carts()?;
    let added = match items_of(&form) {
        Ok(items) => visit.add(items).await.map(|_| ()),
        Err(problem) => Err(problem),
    };
    let (text, kind) = match added {
        Ok(()) => ("Added to your cart.".to_string(), "good"),
        Err(Problem::Refused { message, .. }) => (message, "error"),
        Err(problem) => return Err(problem),
    };
    if visit.is_htmx {
        return visit.part(
            "parts/cart_link.html",
            json!({"message": {"text": text, "kind": kind}}),
        );
    }
    visit.by.say(&text, kind);
    Ok(visit.go(CART))
}

/// One product with its options, or several of a group: `quantity_<sku>`
fn items_of(form: &Form) -> Done<Vec<Value>> {
    if !form.contains_key("is_group") {
        let options: Vec<&String> = form
            .iter()
            .filter(|(name, value)| name.starts_with(OPTION) && !value.is_empty())
            .map(|(_, value)| value)
            .collect();
        if options.len() > 20 {
            return Err(Problem::refused("Check the options."));
        }
        let quantity = forms::quantity(form.get("quantity").map(String::as_str), false)?;
        return Ok(vec![
            json!({"sku": forms::text(form, "sku", 64)?, "quantity": quantity, "selected_options": options}),
        ]);
    }
    let wanted = form
        .iter()
        .filter_map(|(name, value)| Some((name.strip_prefix(OF_GROUP)?, value.trim())))
        .filter(|(_, value)| !matches!(*value, "" | "0"));
    let items = wanted.map(|(sku, value)| Ok(json!({"sku": sku, "quantity": forms::quantity(Some(value), false)?, "selected_options": []}))).collect::<Done<Vec<_>>>()?;
    if items.is_empty() {
        return Err(Problem::refused("Choose how many."));
    }
    Ok(items)
}

enum Change {
    Item { uid: String, quantity: f64 },
    Coupon(String),
    NoCoupon,
}

async fn change_item(visit: Visit, axum::Form(form): axum::Form<Form>) -> Done {
    let quantity = forms::quantity(form.get("quantity").map(String::as_str), true);
    change(
        visit,
        quantity.map(|quantity| Change::Item {
            uid: form.get("uid").cloned().unwrap_or_default(),
            quantity,
        }),
    )
    .await
}

async fn coupon(visit: Visit, axum::Form(form): axum::Form<Form>) -> Done {
    if form.contains_key("remove") {
        return change(visit, Ok(Change::NoCoupon)).await;
    }
    change(
        visit,
        forms::text(&form, "code", 255).map(|code| Change::Coupon(code.to_string())),
    )
    .await
}

async fn change(mut visit: Visit, change: Done<Change>) -> Done {
    let (Some(id), who) = (visit.by.cart_id.clone(), visit.who()) else {
        return Ok(visit.go(CART));
    };
    let carts = visit.carts()?;
    let changed = match change {
        Ok(Change::Item { uid, quantity }) => carts.update(&id, &uid, quantity, &who).await,
        Ok(Change::Coupon(code)) => carts.add_coupon(&id, &code, &who).await,
        Ok(Change::NoCoupon) => carts.remove_coupon(&id, &who).await,
        Err(problem) => Err(problem),
    };
    match changed {
        Ok(cart) => visit.by.keep(Some(&cart)),
        Err(Problem::Refused { message, .. }) => visit.by.say(&message, "error"),
        Err(problem) => return Err(problem),
    }
    Ok(visit.go(CART))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> Form {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn one_product_with_its_options() {
        let items = items_of(&form(&[
            ("sku", "MH01"),
            ("quantity", "2"),
            ("option_color", "Y29sb3I="),
            ("option_size", "c2l6ZQ=="),
            ("other", "x"),
        ]))
        .unwrap();
        assert_eq!(
            items,
            [json!({"sku": "MH01", "quantity": 2.0, "selected_options": ["Y29sb3I=", "c2l6ZQ=="]})]
        );
        assert_eq!(
            items_of(&form(&[("sku", "MH01")])).unwrap()[0]["quantity"],
            1.0
        );
        assert!(items_of(&form(&[("quantity", "1")])).is_err());
        assert!(items_of(&form(&[("sku", "MH01"), ("quantity", "0")])).is_err());
    }

    #[test]
    fn several_of_a_group() {
        let items = items_of(&form(&[
            ("is_group", "1"),
            ("sku", "group"),
            ("quantity_a", "2"),
            ("quantity_b", "0"),
            ("quantity_c", ""),
            ("quantity_d", "1"),
        ]))
        .unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| item["sku"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["a", "d"]
        );
        assert_eq!(
            items_of(&form(&[("is_group", "1"), ("quantity_a", "0")]))
                .unwrap_err()
                .to_string(),
            "Choose how many."
        );
        assert!(items_of(&form(&[("is_group", "1"), ("quantity_a", "-1")])).is_err());
    }
}
