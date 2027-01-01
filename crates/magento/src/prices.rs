use crate::{args, Entity, Fields, Magento, Result, Row, Store};
use std::collections::HashMap;

/// Money as Magento rounds it: to cents, a half up.
pub fn money(value: f64) -> f64 {
    let cents = value * 100.0;
    // 1.005 is 1.00499999999999989 as a double: a hair is added before rounding, as a decimal would round it
    (cents + cents.signum() * 1e-7).round() / 100.0
}

/// Prices of the store's website and of the visitor's customer group, from Magento's price index.
pub struct Prices<'a>(pub &'a Magento);

impl Prices<'_> {
    /// id => `{entity_id, price, final_price, min_price, max_price}`
    pub async fn index(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Row>> {
        let space = format!(
            "{} {} {}",
            "price index", store.website_id, store.customer_group_id
        );
        let load = |ids: Vec<i64>| async move { self.index_of(&ids, store).await };
        self.0.now_of_products(space, ids, load).await
    }

    async fn index_of(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Row>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = self
            .0
            .db
            .select(
                "SELECT entity_id, price, final_price, min_price, max_price FROM catalog_product_index_price
                 WHERE entity_id IN :ids AND website_id = :website AND customer_group_id = :group",
                args! {ids: ids, website: store.website_id, group: store.customer_group_id},
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.int("entity_id"), row))
            .collect())
    }

    /// id => the final price of today, only for products whose price in the index is not good any more.
    ///
    /// Magento's cron saves the prices of catalog rules for yesterday, today
    /// and tomorrow. When it did not run, the index still has the discount
    /// and Magento itself does not give it any more.
    pub async fn without_old_rules(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, f64>> {
        let space = format!(
            "{} {} {}",
            "prices without old rules", store.website_id, store.customer_group_id
        );
        let load = |ids: Vec<i64>| async move { self.without_old_rules_of(&ids, store).await };
        self.0.now_of_products(space, ids, load).await
    }

    async fn without_old_rules_of(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, f64>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let zone = self
            .0
            .stores()
            .config_or("general/locale/timezone", store, "America/Los_Angeles")
            .await?;
        let zone: chrono_tz::Tz = zone.parse().unwrap_or(chrono_tz::America::Los_Angeles);
        let today = chrono::Utc::now()
            .with_timezone(&zone)
            .date_naive()
            .to_string();
        // the date is made here, not by a visitor: as text in the SQL it is a date for both databases
        let sql = format!(
            "SELECT r.product_id AS id, p.price FROM catalogrule_product_price r
             JOIN catalog_product_index_price p ON p.entity_id = r.product_id AND p.website_id = r.website_id
               AND p.customer_group_id = r.customer_group_id
             WHERE r.product_id IN :ids AND r.website_id = :website AND r.customer_group_id = :group
             GROUP BY r.product_id, p.price HAVING MAX(r.rule_date) < '{today}'"
        );
        let rows = self
            .0
            .db
            .select(
                &sql,
                args! {ids: ids, website: store.website_id, group: store.customer_group_id},
            )
            .await?;
        if rows.is_empty() {
            return Ok(HashMap::new());
        }
        let old: Vec<i64> = rows.iter().map(|row| row.int("id")).collect();
        let codes = ["special_price", "special_from_date", "special_to_date"];
        let values = self
            .0
            .attributes()
            .values(&old, &codes, store.store_id, Entity::Product)
            .await?;
        let tiers = self.tiers(&old, store).await?;
        let mut found = HashMap::new();
        for row in &rows {
            let id = row.int("id");
            let own = &values[&id];
            let mut prices = vec![row.real("price")];
            prices.extend(
                tiers
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter(|tier| tier.real("quantity") <= 1.0)
                    .map(|tier| tier.real("price")),
            );
            let day = |code: &str| {
                own.get(code)
                    .map(|date| date.chars().take(10).collect::<String>())
            };
            let begun = day("special_from_date").is_none_or(|from| from <= today);
            let lasts = day("special_to_date").is_none_or(|to| to >= today);
            if let Some(special) = own
                .get("special_price")
                .and_then(|price| price.parse::<f64>().ok())
                .filter(|_| begun && lasts)
            {
                prices.push(special);
            }
            found.insert(id, prices.into_iter().fold(f64::INFINITY, f64::min));
        }
        Ok(found)
    }

    /// id => `[{quantity, price, percent}]` from the smallest quantity; `percent` is null for a price in money
    pub async fn tiers(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<Row>>> {
        let space = format!(
            "{} {} {}",
            "tier prices", store.website_id, store.customer_group_id
        );
        let load = |ids: Vec<i64>| async move { self.tiers_of(&ids, store).await };
        self.0.now_of_products(space, ids, load).await
    }

    async fn tiers_of(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<Row>>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = self
            .0
            .db
            .select(
                "SELECT t.entity_id, t.qty, t.value, t.percentage_value, p.price FROM catalog_product_entity_tier_price t
                 LEFT JOIN catalog_product_index_price p ON p.entity_id = t.entity_id AND p.website_id = :website
                   AND p.customer_group_id = :group
                 WHERE t.entity_id IN :ids AND t.website_id IN (0, :website) AND (t.all_groups = 1 OR t.customer_group_id = :group)
                 ORDER BY t.qty, t.value_id",
                args! {ids: ids, website: store.website_id, group: store.customer_group_id},
            )
            .await?;
        let mut found: HashMap<i64, Vec<Row>> = HashMap::new();
        for row in &rows {
            let percent = row
                .opt_real("percentage_value")
                .filter(|percent| *percent != 0.0);
            let price = money(percent.map_or(row.real("value"), |percent| {
                row.real("price") * (100.0 - percent) / 100.0
            }));
            let quantity = row.real("qty");
            let tiers = found.entry(row.int("entity_id")).or_default();
            let tier: Row = serde_json::from_value(
                serde_json::json!({"quantity": quantity, "price": price, "percent": percent}),
            )
            .unwrap();
            // one for the group and one for everybody: the lower one counts
            match tiers
                .iter_mut()
                .find(|known| known.real("quantity") == quantity)
            {
                Some(known) if price < known.real("price") => *known = tier,
                Some(_) => {}
                None => tiers.push(tier),
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn money_is_rounded_half_up() {
        assert_eq!(
            (
                super::money(1.005),
                super::money(2.675),
                super::money(19.999),
                super::money(7.0)
            ),
            (1.01, 2.68, 20.0, 7.0)
        );
    }
}
