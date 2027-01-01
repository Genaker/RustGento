//! The ways to pay. Those that need nothing from the customer come with the shop; another one is a type of your own.
use crate::problem::{Done, Problem};
use magento::{json, Fields, Magento, Result, Store, Value};
use std::collections::{BTreeMap, HashMap};

/// One way to pay. As it is, it needs nothing from the customer.
pub trait Payment: Send + Sync {
    /// Magento's code of the method.
    fn code(&self) -> &'static str;

    /// The settings `payment/<code>/<name>` of Magento's admin that `instructions` reads.
    fn settings(&self) -> &'static [&'static str] {
        &[]
    }

    /// What the customer has to know.
    fn instructions(&self, _settings: &HashMap<&str, String>) -> String {
        String::new()
    }

    /// What Magento's module needs besides the code, from the checkout form.
    fn data(&self, _form: &BTreeMap<String, String>) -> Value {
        json!({})
    }
}

struct Free;
struct CashOnDelivery;
struct BankTransfer;
struct MoneyOrder;

impl Payment for Free {
    fn code(&self) -> &'static str {
        "free"
    }
}

impl Payment for CashOnDelivery {
    fn code(&self) -> &'static str {
        "cashondelivery"
    }
    fn settings(&self) -> &'static [&'static str] {
        &["instructions"]
    }
    fn instructions(&self, settings: &HashMap<&str, String>) -> String {
        settings["instructions"].clone()
    }
}

impl Payment for BankTransfer {
    fn code(&self) -> &'static str {
        "banktransfer"
    }
    fn settings(&self) -> &'static [&'static str] {
        &["instructions"]
    }
    fn instructions(&self, settings: &HashMap<&str, String>) -> String {
        settings["instructions"].clone()
    }
}

impl Payment for MoneyOrder {
    fn code(&self) -> &'static str {
        "checkmo"
    }
    fn settings(&self) -> &'static [&'static str] {
        &["payable_to", "mailing_address"]
    }
    fn instructions(&self, settings: &HashMap<&str, String>) -> String {
        let lines = [
            ("Make it payable to", &settings["payable_to"]),
            ("Send it to", &settings["mailing_address"]),
        ];
        lines
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(label, value)| format!("{label} {value}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Those of the shop that this storefront knows: a method that Magento offers and nobody handles here is not shown.
pub struct Payments(Vec<Box<dyn Payment>>);

impl Payments {
    pub fn new(methods: Vec<Box<dyn Payment>>) -> Self {
        Payments(methods)
    }

    /// No payment, a check or money order, a bank transfer and cash on delivery.
    pub fn offline() -> Self {
        Payments(vec![
            Box::new(Free),
            Box::new(MoneyOrder),
            Box::new(BankTransfer),
            Box::new(CashOnDelivery),
        ])
    }

    /// With one more way to pay.
    pub fn and(mut self, method: Box<dyn Payment>) -> Self {
        self.0.push(method);
        self
    }

    pub fn get(&self, code: &str) -> Done<&dyn Payment> {
        let found = self.0.iter().find(|method| method.code() == code);
        found
            .map(|method| method.as_ref())
            .ok_or_else(|| Problem::refused("Choose another way to pay."))
    }

    /// The methods of a cart, from Magento's `[{code, title}]`.
    pub async fn offered(
        &self,
        rows: &[Value],
        store: &Store,
        magento: &Magento,
    ) -> Result<Vec<Value>> {
        let mut offered = Vec::new();
        for row in rows {
            let Ok(method) = self.get(row.text("code")) else {
                continue;
            };
            let mut settings = HashMap::new();
            for name in method.settings() {
                let path = format!("payment/{}/{name}", method.code());
                settings.insert(
                    *name,
                    magento
                        .stores()
                        .config(&path, store)
                        .await?
                        .unwrap_or_default(),
                );
            }
            offered.push(json!({"code": row["code"], "title": row["title"], "instructions": method.instructions(&settings)}));
        }
        Ok(offered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_money_order_tells_where_to_send_it() {
        let settings = HashMap::from([
            ("payable_to", "The Shop".to_string()),
            ("mailing_address", String::new()),
        ]);
        assert_eq!(
            MoneyOrder.instructions(&settings),
            "Make it payable to The Shop"
        );
        assert_eq!(Free.instructions(&HashMap::new()), "");
    }

    #[test]
    fn a_way_to_pay_that_nobody_handles_is_refused() {
        struct Card;
        impl Payment for Card {
            fn code(&self) -> &'static str {
                "card"
            }
            fn data(&self, form: &BTreeMap<String, String>) -> Value {
                json!({"card": {"token": form.get("card_token")}})
            }
        }
        let payments = Payments::offline();
        assert!(payments.get("checkmo").is_ok());
        assert!(payments.get("card").is_err());
        let payments = payments.and(Box::new(Card));
        let form = BTreeMap::from([("card_token".to_string(), "tok_1".to_string())]);
        assert_eq!(
            payments.get("card").unwrap().data(&form),
            json!({"card": {"token": "tok_1"}})
        );
    }
}
