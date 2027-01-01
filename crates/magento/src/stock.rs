use crate::{args, Error, Fields, Magento, Result, Store, REMEMBERED};
use std::collections::HashSet;

/// What can be bought, from Magento's stock index. For shops with one stock.
pub struct Stock<'a>(pub &'a Magento);

impl Stock<'_> {
    pub async fn check(&self) -> Result<()> {
        let count = async {
            if !self.0.has_table("inventory_stock").await? {
                return Ok(1);
            }
            Ok(self
                .0
                .db
                .one("SELECT COUNT(*) AS total FROM inventory_stock", args! {})
                .await?
                .map_or(1, |row| row.int("total")))
        };
        if *self.0.cache.remember("stocks", REMEMBERED, count).await? > 1 {
            return Err(Error::not_answered("several stocks"));
        }
        Ok(())
    }

    /// The ids that are in stock.
    pub async fn available(&self, ids: &[i64]) -> Result<HashSet<i64>> {
        self.check().await?;
        if ids.is_empty() {
            return Ok(HashSet::new());
        }
        let load = |ids: Vec<i64>| async move {
            let sql = "SELECT product_id FROM cataloginventory_stock_status WHERE product_id IN :ids AND stock_status = 1";
            let rows = self.0.db.select(sql, args! {ids: ids}).await?;
            Ok(rows
                .iter()
                .map(|row| (row.int("product_id"), true))
                .collect())
        };
        let found: std::collections::HashMap<i64, bool> = self
            .0
            .now_of_products("in stock".to_string(), ids, load)
            .await?;
        Ok(found.into_keys().collect())
    }

    pub async fn shows_sold_out(&self, store: &Store) -> Result<bool> {
        self.0
            .stores()
            .is_on("cataloginventory/options/show_out_of_stock", store)
            .await
    }
}
