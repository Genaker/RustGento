use database::Db;
use std::collections::HashMap;

/// A new product entity to insert: its SKU and its `type_id` (read from the
/// CSV's own `type_id` column, defaulting to "simple" -- see
/// `bucket_new_products` in `run.rs`).
pub struct NewProduct {
    pub sku: String,
    pub type_id: String,
}

/// Bulk-inserts new `catalog_product_entity` rows for SKUs that don't
/// already exist, returning the newly assigned `sku -> entity_id` mapping
/// (see `database::Query::insert_ids` for how each database reports the ids).
pub async fn insert_new_products(
    pool: impl Into<Db>,
    entries: &[NewProduct],
    attribute_set_id: u16,
    batch_size: usize,
) -> Result<HashMap<String, u64>, sqlx::Error> {
    let mut map = HashMap::with_capacity(entries.len());
    if entries.is_empty() {
        return Ok(map);
    }
    let pool = pool.into();

    for chunk in entries.chunks(batch_size.max(1)) {
        let mut query =
            pool.query("INSERT INTO catalog_product_entity (attribute_set_id, type_id, sku) ");
        query.push_values(chunk, |values, entry| {
            values
                .push_bind(attribute_set_id)
                .push_bind(&entry.type_id)
                .push_bind(&entry.sku);
        });

        let ids = query.insert_ids("entity_id", chunk.len()).await?;
        map.extend(chunk.iter().map(|entry| entry.sku.clone()).zip(ids));
    }

    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inserts_new_products_and_reports_their_ids() {
        let Some(pool) = crate::test_support::test_pool().await else {
            return;
        };

        // Unique, timestamp-free SKUs so repeated test runs don't collide --
        // random/time-based values are avoided per workflow constraints, so
        // use a fixed, clearly-scoped test prefix and clean up afterward.
        let entries = vec![
            NewProduct {
                sku: "RUST-IMPORT-TEST-ENTITIES-1".to_string(),
                type_id: "simple".to_string(),
            },
            NewProduct {
                sku: "RUST-IMPORT-TEST-ENTITIES-2".to_string(),
                type_id: "simple".to_string(),
            },
            NewProduct {
                sku: "RUST-IMPORT-TEST-ENTITIES-3".to_string(),
                type_id: "simple".to_string(),
            },
        ];

        // Clean up any leftovers from a prior failed run before asserting.
        pool.query(
            "DELETE FROM catalog_product_entity WHERE sku LIKE 'RUST-IMPORT-TEST-ENTITIES-%'",
        )
        .execute()
        .await
        .unwrap();

        let inserted = insert_new_products(&pool, &entries, 4, 500).await.unwrap();

        assert_eq!(inserted.len(), 3);
        for (sku, id) in &inserted {
            let stored: u64 = pool
                .query("SELECT entity_id FROM catalog_product_entity WHERE sku = ?")
                .bind(sku)
                .fetch_scalar()
                .await
                .unwrap();
            assert_eq!(*id, stored, "the id reported for {sku}");
        }

        pool.query(
            "DELETE FROM catalog_product_entity WHERE sku LIKE 'RUST-IMPORT-TEST-ENTITIES-%'",
        )
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn empty_input_inserts_nothing() {
        let Some(pool) = crate::test_support::test_pool().await else {
            return;
        };
        let result = insert_new_products(&pool, &[], 4, 500).await.unwrap();
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn each_entry_gets_its_own_type_id() {
        let Some(pool) = crate::test_support::test_pool().await else {
            return;
        };

        let entries = vec![
            NewProduct {
                sku: "RUST-IMPORT-TEST-TYPES-SIMPLE".to_string(),
                type_id: "simple".to_string(),
            },
            NewProduct {
                sku: "RUST-IMPORT-TEST-TYPES-CONFIG".to_string(),
                type_id: "configurable".to_string(),
            },
        ];
        pool.query("DELETE FROM catalog_product_entity WHERE sku LIKE 'RUST-IMPORT-TEST-TYPES-%'")
            .execute()
            .await
            .unwrap();

        insert_new_products(&pool, &entries, 4, 500).await.unwrap();

        let simple_type: String = pool
            .query("SELECT type_id FROM catalog_product_entity WHERE sku = ?")
            .bind("RUST-IMPORT-TEST-TYPES-SIMPLE")
            .fetch_scalar()
            .await
            .unwrap();
        let config_type: String = pool
            .query("SELECT type_id FROM catalog_product_entity WHERE sku = ?")
            .bind("RUST-IMPORT-TEST-TYPES-CONFIG")
            .fetch_scalar()
            .await
            .unwrap();
        assert_eq!(simple_type, "simple");
        assert_eq!(config_type, "configurable");

        pool.query("DELETE FROM catalog_product_entity WHERE sku LIKE 'RUST-IMPORT-TEST-TYPES-%'")
            .execute()
            .await
            .unwrap();
    }
}
