//! What only the Postgres import has: a second way to write the EAV value
//! tables, streaming them with `COPY`. Everything else is the same code for
//! both databases, see `run.rs` and the `database` crate.

use crate::eav_bucket::EavValue;
use crate::error::ImportError;
use crate::flush::eav_key;
use crate::run::{run_import, ImportOptions, ImportResult};
use chrono::NaiveDateTime;
use database::Db;
use sqlx::PgPool;
use std::io::Read;

/// Which strategy the 5 EAV value-table flushes use. `Insert` -- plain
/// batched `INSERT ... ON CONFLICT`, the same shape as the MySQL path --
/// is the default: it's the simpler, longer-exercised code path (no
/// temporary tables, no `COPY` protocol handshake), so it's the safer
/// choice when correctness matters more than the last ~30% of throughput.
/// `Copy` trades that simplicity for speed (see the top-level README's
/// Postgres performance section for the measured difference) via a
/// `COPY FROM STDIN` + temp-table + merge strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PgWriteMode {
    #[default]
    Insert,
    Copy,
}

/// Per-value-type text rendering for the `COPY ... FORMAT csv` staging step
/// below -- every EAV value type stages through a `TEXT` column and gets
/// cast to its real column type in the merge `INSERT`, so this only needs
/// to produce a string Postgres's implicit `text -> $pg_type` cast accepts.
trait CopyText {
    fn copy_text(&self) -> String;
}
impl CopyText for String {
    fn copy_text(&self) -> String {
        self.clone()
    }
}
impl CopyText for i32 {
    fn copy_text(&self) -> String {
        self.to_string()
    }
}
impl CopyText for f64 {
    fn copy_text(&self) -> String {
        self.to_string()
    }
}
impl CopyText for NaiveDateTime {
    fn copy_text(&self) -> String {
        self.format("%Y-%m-%d %H:%M:%S%.f").to_string()
    }
}

/// Generates one `copy_<name>` function per EAV value table -- the
/// `PgWriteMode::Copy` strategy.
///
/// Measured ~38% faster than the equivalent batched
/// `INSERT ... ON CONFLICT` (see the top-level README's Postgres
/// performance section) for a fresh-insert workload: `COPY FROM STDIN`
/// streams every row into a per-transaction, `ON COMMIT DROP` temporary
/// table with no indexes/constraints to check and no chunking limit, and
/// only the single set-based merge `INSERT ... SELECT ... ON CONFLICT`
/// that follows pays the "conflict arbiter" cost `ON CONFLICT` always
/// carries -- once, as one statement, instead of once per chunked
/// round trip. No `EavValue` in this pipeline is ever null (`bucket_rows`
/// only emits a row when a cell resolves to a real value), so the CSV
/// staging step never needs to represent `NULL`.
macro_rules! impl_eav_flush_pg_copy {
    ($fn_name:ident, $table:literal, $pg_type:literal, $value_ty:ty) => {
        pub(crate) async fn $fn_name(pool: &PgPool, rows: &[EavValue<$value_ty>], _batch_size: usize) -> Result<(), sqlx::Error> {
            if rows.is_empty() {
                return Ok(());
            }
            let mut tx = pool.begin().await?;

            let staging = format!("pg_copy_stage_{}", $table);
            sqlx::query(&format!(
                "CREATE TEMPORARY TABLE {staging} (entity_id BIGINT, attribute_id INTEGER, store_id INTEGER, value TEXT) ON COMMIT DROP"
            ))
            .execute(&mut *tx)
            .await?;

            let mut writer = csv::WriterBuilder::new().has_headers(false).from_writer(Vec::new());
            // One statement may not touch the same key twice.
            for row in Db::from(pool).upsert_rows(rows, eav_key) {
                writer
                    .write_record([row.entity_id.to_string(), row.attribute_id.to_string(), row.store_id.to_string(), row.value.copy_text()])
                    .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
            }
            let csv_bytes = writer.into_inner().map_err(|e| sqlx::Error::Protocol(e.to_string()))?;

            let mut copy_in = tx.copy_in_raw(&format!("COPY {staging} (entity_id, attribute_id, store_id, value) FROM STDIN WITH (FORMAT csv)")).await?;
            copy_in.send(csv_bytes.as_slice()).await?;
            copy_in.finish().await?;

            sqlx::query(&format!(
                "INSERT INTO {} (entity_id, attribute_id, store_id, value) \
                 SELECT entity_id, attribute_id, store_id, value::{} FROM {staging} \
                 ON CONFLICT (entity_id, attribute_id, store_id) DO UPDATE SET value = EXCLUDED.value",
                $table, $pg_type,
            ))
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(())
        }
    };
}

impl_eav_flush_pg_copy!(
    copy_varchar,
    "catalog_product_entity_varchar",
    "varchar",
    String
);
impl_eav_flush_pg_copy!(copy_int, "catalog_product_entity_int", "integer", i32);
impl_eav_flush_pg_copy!(
    copy_decimal,
    "catalog_product_entity_decimal",
    "numeric",
    f64
);
impl_eav_flush_pg_copy!(copy_text, "catalog_product_entity_text", "text", String);
impl_eav_flush_pg_copy!(
    copy_datetime,
    "catalog_product_entity_datetime",
    "timestamp",
    NaiveDateTime
);

/// [`crate::import_products`] on Postgres, with a choice of `write_mode`. It
/// only affects the 5 EAV value-table flushes.
pub async fn import_products_pg<R: Read>(
    pool: &PgPool,
    reader: R,
    opts: ImportOptions,
    write_mode: PgWriteMode,
) -> Result<ImportResult, ImportError> {
    run_import(&pool.into(), reader, opts, write_mode).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const SYNTHETIC_CSV: &str = include_str!("../../../fixtures/synthetic_products.csv");

    /// Runs the same create-then-reimport-and-upsert assertions against a
    /// live Postgres instance for a given [`PgWriteMode`] and SKU prefix --
    /// shared by the `Insert` and `Copy` mode tests below so both strategies
    /// get identical correctness coverage, not just the default.
    async fn assert_full_pipeline_upserts_correctly(write_mode: PgWriteMode, sku_prefix: &str) {
        let Some(pool) = crate::test_support_pg::test_pool().await else {
            return;
        };

        let csv = SYNTHETIC_CSV.replace("SYN-TEST-", sku_prefix);
        let delete_sql =
            format!("DELETE FROM catalog_product_entity WHERE sku LIKE '{sku_prefix}%'");
        sqlx::query(&delete_sql).execute(&pool).await.unwrap();

        let result = import_products_pg(
            &pool,
            Cursor::new(csv.as_bytes().to_vec()),
            ImportOptions::default(),
            write_mode,
        )
        .await
        .unwrap();

        assert_eq!(result.total_rows, 20);
        assert_eq!(result.created, 20, "all synthetic SKUs are new");
        assert_eq!(result.updated, 0);
        assert!(
            result.warnings.is_empty(),
            "warnings: {:?}",
            result.warnings
        );
        assert_eq!(result.stock_count, 0, "fixture has no stock columns");
        assert!(result.total_eav_rows() > 0);

        let name: String = sqlx::query_scalar(&format!(
            "SELECT v.value FROM catalog_product_entity_varchar v \
             JOIN catalog_product_entity p ON p.entity_id = v.entity_id \
             JOIN eav_attribute a ON a.attribute_id = v.attribute_id \
             WHERE p.sku = '{sku_prefix}0000' AND a.attribute_code = 'name'"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(name, "Synthetic Test Product 0");

        // Re-running should now report updates, not creates -- same
        // upsert-not-duplicate contract as the MySQL path.
        let result2 = import_products_pg(
            &pool,
            Cursor::new(csv.as_bytes().to_vec()),
            ImportOptions::default(),
            write_mode,
        )
        .await
        .unwrap();
        assert_eq!(result2.created, 0);
        assert_eq!(result2.updated, 20);

        let varchar_row_count: i64 = sqlx::query_scalar(&format!(
            "SELECT COUNT(*) FROM catalog_product_entity_varchar v \
             JOIN catalog_product_entity p ON p.entity_id = v.entity_id \
             WHERE p.sku LIKE '{sku_prefix}%'"
        ))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            varchar_row_count, result.eav_counts["varchar"] as i64,
            "re-import must upsert in place, not duplicate rows"
        );

        sqlx::query(&delete_sql).execute(&pool).await.unwrap();
    }

    #[tokio::test]
    async fn full_pipeline_creates_updates_and_flushes_against_live_postgres_insert_mode() {
        assert_full_pipeline_upserts_correctly(PgWriteMode::Insert, "SYN-INS-").await;
    }

    #[tokio::test]
    async fn full_pipeline_creates_updates_and_flushes_against_live_postgres_copy_mode() {
        assert_full_pipeline_upserts_correctly(PgWriteMode::Copy, "SYN-CPY-").await;
    }

    #[test]
    fn insert_is_the_default_write_mode() {
        assert_eq!(
            PgWriteMode::default(),
            PgWriteMode::Insert,
            "Insert must stay the default -- it's the simpler, safer strategy"
        );
    }

    /// The literal ask this module exists for: the same synthetic CSV, run
    /// through this project's importer, lands correctly in both a MySQL
    /// and a Postgres database. Skips gracefully (not fail) unless both
    /// `GOGENTO_TEST_DATABASE_URL` (MySQL) and `GOGENTO_TEST_POSTGRES_URL`
    /// are reachable.
    ///
    /// Uses its own `SYN-DUAL-*` SKU prefix rather than the shared
    /// `SYN-TEST-*` fixture data -- `cargo test` runs tests in parallel
    /// threads by default, and this test's own DB instances are the same
    /// ones `full_pipeline_creates_updates_and_flushes_against_live_postgres`
    /// exercises, so reusing the same SKUs would race that test's
    /// insert/cleanup the same way `flush.rs`'s per-test scratch products do.
    #[tokio::test]
    async fn same_synthetic_csv_imports_into_both_mysql_and_postgres() {
        let Some(mysql_pool) = crate::test_support::test_pool().await else {
            return;
        };
        if mysql_pool.driver() != database::Driver::MySql {
            return;
        }
        let Some(pg_pool) = crate::test_support_pg::test_pool().await else {
            return;
        };

        let dual_csv = SYNTHETIC_CSV.replace("SYN-TEST-", "SYN-DUAL-");

        mysql_pool
            .query("DELETE FROM catalog_product_entity WHERE sku LIKE 'SYN-DUAL-%'")
            .execute()
            .await
            .unwrap();
        sqlx::query("DELETE FROM catalog_product_entity WHERE sku LIKE 'SYN-DUAL-%'")
            .execute(&pg_pool)
            .await
            .unwrap();

        let mysql_result = crate::run::import_products(
            &mysql_pool,
            Cursor::new(dual_csv.as_bytes().to_vec()),
            ImportOptions::default(),
        )
        .await
        .unwrap();
        let pg_result = import_products_pg(
            &pg_pool,
            Cursor::new(dual_csv.as_bytes().to_vec()),
            ImportOptions::default(),
            PgWriteMode::default(),
        )
        .await
        .unwrap();

        assert_eq!(mysql_result.total_rows, pg_result.total_rows);
        assert_eq!(mysql_result.created, pg_result.created);
        assert_eq!(mysql_result.created, 20);
        assert_eq!(
            mysql_result.eav_counts["varchar"],
            pg_result.eav_counts["varchar"]
        );
        assert_eq!(
            mysql_result.eav_counts["decimal"],
            pg_result.eav_counts["decimal"]
        );

        mysql_pool
            .query("DELETE FROM catalog_product_entity WHERE sku LIKE 'SYN-DUAL-%'")
            .execute()
            .await
            .unwrap();
        sqlx::query("DELETE FROM catalog_product_entity WHERE sku LIKE 'SYN-DUAL-%'")
            .execute(&pg_pool)
            .await
            .unwrap();
    }
}
