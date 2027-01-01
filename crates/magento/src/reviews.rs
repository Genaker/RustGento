use crate::{args, Fields, Magento, Result, Row, Store};
use serde_json::json;
use std::collections::HashMap;

pub struct Reviews<'a>(pub &'a Magento);

impl Reviews<'_> {
    /// id => (the rating in percent, the number of reviews)
    pub async fn summary(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, (f64, i64)>> {
        let space = format!("review summary {}", store.store_id);
        let load = |ids: Vec<i64>| async move { self.summary_of(&ids, store).await };
        self.0.of_products(space, ids, load).await
    }

    async fn summary_of(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, (f64, i64)>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = self
            .0
            .db
            .select(
                "SELECT entity_pk_value, rating_summary, reviews_count FROM review_entity_summary
                 WHERE entity_type = 1 AND store_id = :store AND entity_pk_value IN :ids",
                args! {ids: ids, store: store.store_id},
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| {
                (
                    row.int("entity_pk_value"),
                    (row.real("rating_summary"), row.int("reviews_count")),
                )
            })
            .collect())
    }

    /// id => its approved reviews, the newest first: `[{nickname, title, text, created_at, rating}]`
    pub async fn of_products(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<Row>>> {
        let space = format!("reviews {}", store.store_id);
        let load = |ids: Vec<i64>| async move { self.of_products_of(&ids, store).await };
        self.0.of_products(space, ids, load).await
    }

    async fn of_products_of(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<Row>>> {
        let mut found: HashMap<i64, Vec<Row>> = ids.iter().map(|id| (*id, Vec::new())).collect();
        if ids.is_empty()
            || self
                .0
                .stores()
                .config_or("catalog/review/active", store, "1")
                .await?
                == "0"
        {
            return Ok(found);
        }
        let sql = format!(
            "SELECT r.review_id, r.entity_pk_value AS product_id, d.title, d.detail, d.nickname,
                    CAST(r.created_at AS {text}) AS created_at,
                    (SELECT AVG(v.percent) FROM rating_option_vote v JOIN rating_store rs ON rs.rating_id = v.rating_id
                     AND rs.store_id = :store WHERE v.review_id = r.review_id) AS rating
             FROM review r JOIN review_detail d ON d.review_id = r.review_id
             JOIN review_store s ON s.review_id = r.review_id AND s.store_id = :store
             WHERE r.entity_id = 1 AND r.entity_pk_value IN :ids AND r.status_id = 1 ORDER BY r.created_at DESC, r.review_id",
            text = self.0.text_type()
        );
        for row in self
            .0
            .db
            .select(&sql, args! {ids: ids, store: store.store_id})
            .await?
        {
            let review = json!({
                "nickname": row.value("nickname"), "title": row.value("title"), "text": row.value("detail"),
                "created_at": row.text("created_at").chars().take(19).collect::<String>(),
                "rating": (row.real("rating") * 100.0).round() / 100.0,
            });
            found
                .entry(row.int("product_id"))
                .or_default()
                .push(serde_json::from_value(review).unwrap());
        }
        Ok(found)
    }
}
