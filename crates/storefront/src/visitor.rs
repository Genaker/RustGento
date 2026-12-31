//! The person at the browser. The cart and the login are in cookies that scripts cannot read.
use crate::problem::{Done, Problem};
use crate::Shop;
use axum::http::header::{COOKIE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use magento::{json, Error, Fields, Store, Value};
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use std::collections::HashMap;

const TWO_WEEKS: i64 = 14 * 24 * 3600;
const TOKEN: &str = "token";
const CART: &str = "cart";
const QUANTITY: &str = "quantity";
const NOTICE: &str = "notice";
const ORDER: &str = "order";

pub struct Visitor {
    /// The store view, with the customer group of the one who is logged in.
    pub store: Store,
    /// Magento's token of the customer.
    pub token: Option<String>,
    pub cart_id: Option<String>,
    /// The number at the cart icon, without a request to Magento.
    pub quantity: i64,
    /// The number of the order that was just placed.
    pub order: Option<String>,
    notice: Option<Value>,
    had_notice: bool,
    is_secure: bool,
    /// The cookies to set with the answer.
    changed: Vec<String>,
}

impl Visitor {
    pub async fn of(shop: &Shop, headers: &HeaderMap) -> Done<Visitor> {
        let cookies = cookies(headers);
        let code = Some(shop.settings.store.as_str()).filter(|code| !code.is_empty());
        let Some(store) = shop.magento.stores().get(code).await? else {
            return Err(Problem::NotAnswered(
                "STOREFRONT_STORE is not a store view of this shop".into(),
            ));
        };
        let text = |name: &str| cookies.get(name).filter(|value| !value.is_empty()).cloned();
        let notice = text(NOTICE)
            .and_then(|notice| serde_json::from_str::<Value>(&notice).ok())
            .filter(Value::is_object);
        let mut visitor = Visitor {
            store,
            token: text(TOKEN),
            cart_id: text(CART),
            quantity: text(QUANTITY)
                .and_then(|quantity| quantity.parse().ok())
                .unwrap_or(0),
            order: text(ORDER),
            had_notice: notice.is_some(),
            notice,
            is_secure: shop.settings.secure_cookie,
            changed: Vec::new(),
        };
        if let Some(token) = visitor.token.clone() {
            match shop
                .magento
                .customers()
                .store_for(&visitor.store, Some(&format!("Bearer {token}")))
                .await
            {
                Ok(store) => visitor.store = store,
                // the token is too old, or was revoked in Magento
                Err(Error::NotAnswered(_)) => visitor.forget(),
                Err(problem) => return Err(problem.into()),
            }
        }
        Ok(visitor)
    }

    /// A message for the next page: `kind` is "error" or "good".
    pub fn say(&mut self, text: &str, kind: &str) {
        self.notice = Some(json!({"text": text, "kind": kind}));
    }

    /// The message, when a page shows it.
    pub fn notice(&mut self) -> Option<Value> {
        self.notice.take()
    }

    /// Remembers which cart is the visitor's.
    pub fn keep(&mut self, cart: Option<&Value>) {
        self.cart_id = cart.map(|cart| cart.text("id").to_string());
        self.quantity = cart.map_or(0, |cart| cart.real("quantity") as i64);
        match cart {
            Some(_) => {
                self.set(CART, &self.cart_id.clone().unwrap_or_default(), TWO_WEEKS);
                self.set(QUANTITY, &self.quantity.to_string(), TWO_WEEKS);
            }
            None => {
                self.set(CART, "", 0);
                self.set(QUANTITY, "", 0);
            }
        }
    }

    pub fn sign_in(&mut self, token: &str, store: Store) {
        // nothing of the guest stays with the customer
        self.forget();
        self.token = Some(token.to_string());
        self.store = store;
        self.set(TOKEN, token, TWO_WEEKS);
    }

    /// Forgets the login, the cart and the last order.
    pub fn forget(&mut self) {
        (self.token, self.cart_id, self.quantity, self.order) = (None, None, 0, None);
        for name in [TOKEN, CART, QUANTITY, ORDER] {
            self.set(name, "", 0);
        }
    }

    pub fn ordered(&mut self, number: &str) {
        self.keep(None);
        self.order = Some(number.to_string());
        self.set(ORDER, number, 24 * 3600);
    }

    fn set(&mut self, name: &str, value: &str, seconds: i64) {
        let secure = if self.is_secure { "; Secure" } else { "" };
        let value = utf8_percent_encode(value, NON_ALPHANUMERIC);
        self.changed
            .retain(|cookie| !cookie.starts_with(&format!("{name}=")));
        self.changed.push(format!(
            "{name}={value}; Path=/; Max-Age={seconds}; HttpOnly; SameSite=Lax{secure}"
        ));
    }

    /// The answer with the cookies that changed.
    pub fn finish(mut self, mut response: Response) -> Response {
        match self.notice.take() {
            Some(notice) => self.set(NOTICE, &notice.to_string(), 600),
            None if self.had_notice => self.set(NOTICE, "", 0),
            None => {}
        }
        for cookie in &self.changed {
            if let Ok(cookie) = HeaderValue::from_str(cookie) {
                response.headers_mut().append(SET_COOKIE, cookie);
            }
        }
        response
    }
}

fn cookies(headers: &HeaderMap) -> HashMap<String, String> {
    let all = headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'));
    all.filter_map(|cookie| cookie.trim().split_once('='))
        .map(|(name, value)| {
            (
                name.to_string(),
                percent_decode_str(value).decode_utf8_lossy().into_owned(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookies_are_read() {
        let mut headers = HeaderMap::new();
        headers.insert(
            COOKIE,
            HeaderValue::from_static("cart=abc123; notice=%7B%22text%22%3A%22Added%22%7D; other"),
        );
        let found = cookies(&headers);
        assert_eq!(found["cart"], "abc123");
        assert_eq!(found["notice"], r#"{"text":"Added"}"#);
        assert_eq!(found.len(), 2);
    }
}
