//! What Magento itself has to do, through its own GraphQL: carts, orders and logins. Its rules, taxes and modules stay in force.
use crate::problem::{Done, Problem};
use magento::{json, Store, Value};
use std::time::Duration;

const FOR_VISITORS: [&str; 5] = [
    "graphql-input",
    "graphql-no-such-entity",
    "graphql-authorization",
    "graphql-authentication",
    "graphql-already-exists",
];

/// The one who asks: the store view, and the token of a customer or `None` for a guest.
#[derive(Debug, Clone)]
pub struct Who {
    pub store: Store,
    pub token: Option<String>,
}

pub struct MagentoApi {
    url: String,
    http: reqwest::Client,
}

impl MagentoApi {
    /// `url`: Magento's GraphQL, `https://shop.example/graphql`
    pub fn new(url: &str) -> Self {
        // a request is never sent twice: the second one could be a second order
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_default();
        MagentoApi {
            url: url.to_string(),
            http,
        }
    }

    pub async fn ask(&self, query: &str, who: &Who, variables: Value) -> Done<Value> {
        let mut asked = self
            .http
            .post(&self.url)
            .header("Store", &who.store.code)
            .json(&json!({"query": query, "variables": variables}));
        if let Some(token) = &who.token {
            asked = asked.bearer_auth(token);
        }
        let started = std::time::Instant::now();
        let answered = asked.send().await;
        magento::Meter::add("magento", query, started);
        let answered = answered.map_err(|problem| Problem::Down(problem.to_string()))?;
        let status = answered.status();
        let result: Value = answered
            .json()
            .await
            .map_err(|_| Problem::Down(format!("HTTP {status}")))?;
        answer_of(result, status.as_u16())
    }
}

/// The data, or what Magento said in words for the visitor.
fn answer_of(mut result: Value, status: u16) -> Done<Value> {
    if let Some(error) = result["errors"]
        .as_array()
        .and_then(|errors| errors.first())
    {
        let category = error["extensions"]["category"].as_str().unwrap_or("");
        let message = error["message"].as_str().unwrap_or("");
        if !FOR_VISITORS.contains(&category) {
            tracing::error!("Magento: {message}");
            return Err(Problem::Down("an error inside Magento".into()));
        }
        return Err(Problem::Refused {
            message: message.to_string(),
            category: category.to_string(),
        });
    }
    match result["data"].take() {
        Value::Null => Err(Problem::Down(format!("HTTP {status}"))),
        data => Ok(data),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_magento_says_is_for_the_visitor_or_for_the_log() {
        assert_eq!(
            answer_of(json!({"data": {"cart": {"id": "a"}}}), 200).unwrap()["cart"]["id"],
            "a"
        );
        let refused = answer_of(
            json!({"errors": [{"message": "The coupon code isn't valid.", "extensions": {"category": "graphql-input"}}], "data": null}),
            200,
        );
        assert!(
            matches!(refused, Err(Problem::Refused { ref message, .. }) if message == "The coupon code isn't valid.")
        );
        let gone = answer_of(json!({"errors": [{"message": "No cart", "extensions": {"category": "graphql-no-such-entity"}}]}), 200).unwrap_err();
        assert!(gone.is_gone() && !gone.is_login());
        let login = answer_of(json!({"errors": [{"message": "Not you", "extensions": {"category": "graphql-authorization"}}]}), 200).unwrap_err();
        assert!(login.is_login() && login.is_gone());
        assert!(matches!(
            answer_of(json!({"errors": [{"message": "SQLSTATE secret"}]}), 500),
            Err(Problem::Down(_))
        ));
        assert!(matches!(answer_of(json!({}), 502), Err(Problem::Down(_))));
    }
}
