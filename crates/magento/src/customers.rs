//! Customers with a token of Magento (generateCustomerToken): they get the prices of their customer group.
//!
//! Magento signs a token with the key of the shop, `crypt/key` of app/etc/env.php. Whoever has the key can log in as anybody.
use crate::{args, Error, Fields, Magento, Result, Store};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Sha256, Sha384, Sha512};
use std::time::{SystemTime, UNIX_EPOCH};

const CUSTOMER: i64 = 3;
/// Magento makes the key this long, with `&` on both sides.
const KEY_LENGTH: usize = 2048;

pub struct Customers<'a>(pub &'a Magento);

impl Customers<'_> {
    /// The store as this visitor sees it. A token that is wrong, old or revoked is an error, not a guest.
    pub async fn store_for(&self, store: &Store, authorization: Option<&str>) -> Result<Store> {
        let Some(authorization) = authorization.filter(|value| !value.trim().is_empty()) else {
            return Ok(store.clone());
        };
        let (kind, token) = authorization.split_once(' ').unwrap_or((authorization, ""));
        let group = if kind.eq_ignore_ascii_case("bearer") {
            self.group_of_token(token.trim(), store).await?
        } else {
            None
        };
        match group {
            Some(group) => Ok(Store {
                customer_group_id: group,
                ..store.clone()
            }),
            None => Err(Error::not_answered("customer token")),
        }
    }

    /// The customer group of whom the token belongs to; `None` when the token is not good.
    pub async fn group_of_token(&self, token: &str, store: &Store) -> Result<Option<i64>> {
        let parts: Vec<&str> = token.split('.').collect();
        let (Some(key), [head, body, signature]) =
            (self.0.options.crypt_key.as_deref(), parts.as_slice())
        else {
            return Ok(None);
        };
        // the algorithm is the shop's, not the one that the token names
        let algorithm = self
            .0
            .stores()
            .config_or("webapi/jwtauth/jwt_alg", store, "HS256")
            .await?;
        if decoded(head)["alg"].as_str() != Some(algorithm.as_str())
            || !signed(key, &format!("{head}.{body}"), &algorithm, signature)
        {
            return Ok(None);
        }
        let claims = decoded(body);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_secs() as i64);
        if claims["utypid"].as_i64() != Some(CUSTOMER) || claims["exp"].as_i64().unwrap_or(0) <= now
        {
            return Ok(None);
        }
        let sql =
            "SELECT c.entity_id, c.group_id, c.website_id, r.revoke_before FROM customer_entity c
                   LEFT JOIN jwt_auth_revoked r ON r.user_id = c.entity_id AND r.user_type_id = 3
                   WHERE c.entity_id = :id AND c.is_active = 1";
        let Some(customer) = self
            .0
            .db
            .one(sql, args! {id: claims["uid"].as_i64().unwrap_or(0)})
            .await?
        else {
            return Ok(None);
        };
        if customer
            .opt_int("revoke_before")
            .is_some_and(|revoked| claims["iat"].as_i64().unwrap_or(0) <= revoked)
        {
            return Ok(None);
        }
        let is_shared = self
            .0
            .stores()
            .config_or("customer/account_share/scope", store, "1")
            .await?
            == "0";
        Ok(
            (is_shared || customer.int("website_id") == store.website_id)
                .then(|| customer.int("group_id")),
        )
    }
}

fn decoded(part: &str) -> Value {
    URL_SAFE_NO_PAD
        .decode(part.trim_end_matches('='))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .filter(Value::is_object)
        .unwrap_or(Value::Null)
}

/// After a change of the key there are several, the last one signs.
fn padded(key: &str) -> String {
    let key = key.split_whitespace().last().unwrap_or("");
    let left = KEY_LENGTH.saturating_sub(key.len()) / 2;
    let right = KEY_LENGTH.saturating_sub(key.len() + left);
    format!("{}{key}{}", "&".repeat(left), "&".repeat(right))
}

fn signed(key: &str, body: &str, algorithm: &str, signature: &str) -> bool {
    let Ok(signature) = URL_SAFE_NO_PAD.decode(signature.trim_end_matches('=')) else {
        return false;
    };
    let key = padded(key);
    macro_rules! verified {
        ($hash:ty) => {
            Hmac::<$hash>::new_from_slice(key.as_bytes()).is_ok_and(|mut mac| {
                mac.update(body.as_bytes());
                mac.verify_slice(&signature).is_ok()
            })
        };
    }
    match algorithm {
        "HS256" => verified!(Sha256),
        "HS384" => verified!(Sha384),
        "HS512" => verified!(Sha512),
        _ => false,
    }
}

#[cfg(test)]
pub(crate) fn token(key: &str, claims: &Value) -> String {
    let head = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let body = format!("{head}.{}", URL_SAFE_NO_PAD.encode(claims.to_string()));
    let mut mac = Hmac::<Sha256>::new_from_slice(padded(key).as_bytes()).unwrap();
    mac.update(body.as_bytes());
    format!(
        "{body}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_good_only_with_the_key_of_the_shop() {
        let made = token("the-key", &serde_json::json!({"uid": 1}));
        let parts: Vec<&str> = made.split('.').collect();
        let body = format!("{}.{}", parts[0], parts[1]);
        assert!(signed("the-key", &body, "HS256", parts[2]));
        assert!(signed("old-key the-key", &body, "HS256", parts[2]));
        assert!(!signed("other-key", &body, "HS256", parts[2]));
        assert!(!signed("the-key", &body, "HS512", parts[2]));
        assert!(!signed("the-key", &body, "none", parts[2]));
        assert_eq!(decoded(parts[1])["uid"], 1);
    }
}
