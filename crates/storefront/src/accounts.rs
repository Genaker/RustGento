use crate::magento_api::{MagentoApi, Who};
use crate::problem::{Done, Problem};
use magento::{json, Store, Value};
use std::sync::Arc;

const LOGIN: &str = "mutation($email: String!, $password: String!) { generateCustomerToken(email: $email, password: $password) { token } }";
const REGISTER: &str = "mutation($input: CustomerCreateInput!) { createCustomerV2(input: $input) { customer { email } } }";
const CUSTOMER: &str = "{ customer {
  firstname lastname email
  orders(pageSize: 20, sort: {sort_field: CREATED_AT, sort_direction: DESC}) { items {
    number order_date status total { grand_total { value currency } }
    items { product_name product_sku quantity_ordered }
  } }
} }";

/// Logins and customers of Magento: it counts the wrong passwords and sends the letters.
pub struct Accounts {
    api: Arc<MagentoApi>,
}

impl Accounts {
    pub fn new(api: Arc<MagentoApi>) -> Self {
        Accounts { api }
    }

    /// The token of the customer.
    pub async fn login(&self, email: &str, password: &str, store: &Store) -> Done<String> {
        let found = self
            .api
            .ask(
                LOGIN,
                &guest(store),
                json!({"email": email, "password": password}),
            )
            .await?;
        found["generateCustomerToken"]["token"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| Problem::Down("a login without a token".into()))
    }

    /// `customer`: `{firstname, lastname, email, password}`
    pub async fn register(&self, customer: Value, store: &Store) -> Done<()> {
        self.api
            .ask(REGISTER, &guest(store), json!({"input": customer}))
            .await
            .map(|_| ())
    }

    pub async fn logout(&self, who: &Who) -> Done<()> {
        self.api
            .ask(
                "mutation { revokeCustomerToken { result } }",
                who,
                json!({}),
            )
            .await
            .map(|_| ())
    }

    /// The customer with the last orders.
    pub async fn get(&self, who: &Who) -> Done<Value> {
        let found = self.api.ask(CUSTOMER, who, json!({})).await?;
        Ok(customer(&found["customer"]))
    }
}

fn guest(store: &Store) -> Who {
    Who {
        store: store.clone(),
        token: None,
    }
}

fn customer(found: &Value) -> Value {
    let orders = found["orders"]["items"].as_array().into_iter().flatten().map(|one| {
        let (total, lines) = (&one["total"]["grand_total"], one["items"].as_array().into_iter().flatten());
        let lines = lines.map(|line| json!({"name": line["product_name"].as_str().unwrap_or(""), "sku": line["product_sku"], "quantity": line["quantity_ordered"]}));
        json!({"number": one["number"], "date": one["order_date"], "status": one["status"], "total": total["value"], "currency": total["currency"],
               "items": lines.collect::<Vec<_>>()})
    });
    json!({"firstname": found["firstname"], "lastname": found["lastname"], "email": found["email"], "orders": orders.collect::<Vec<_>>()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_customer_with_the_orders() {
        let found = customer(
            &json!({"firstname": "Ann", "lastname": "Lee", "email": "ann@shop.test", "orders": {"items": [{
            "number": "000000012", "order_date": "2026-12-30 10:00:00", "status": "Pending", "total": {"grand_total": {"value": 37.4, "currency": "USD"}},
            "items": [{"product_name": null, "product_sku": "MH01-M", "quantity_ordered": 3.0}]}]}}),
        );
        assert_eq!(found["orders"][0]["total"], 37.4);
        assert_eq!(
            found["orders"][0]["items"],
            json!([{"name": "", "sku": "MH01-M", "quantity": 3.0}])
        );
        assert_eq!(
            customer(&json!({"firstname": "Ann", "orders": {"items": null}}))["orders"],
            json!([])
        );
    }
}
