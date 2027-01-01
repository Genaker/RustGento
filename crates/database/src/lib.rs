//! Database layer -- one way to query a Magento database on MySQL or
//! Postgres. Everything that differs between the two lives in this crate:
//! placeholders, upserts, new ids, parameter types and column decoding. The
//! other crates write SQL that is valid on both.

mod kept;
mod meter;
mod query;
mod rows;
mod types;

pub use kept::Kept;
pub use meter::{server_timing, Meter, Part};
pub use query::{Query, Record, Values};
pub use rows::{Arg, Fields, Row};
pub use types::{Int, Param, Real, Scalar, Timestamp};

use sqlx::mysql::MySqlPoolOptions;
use sqlx::postgres::PgPoolOptions;
use sqlx::{MySql, MySqlPool, PgPool, Postgres, Transaction};
use std::collections::HashMap;
use std::hash::Hash;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Driver {
    MySql,
    Postgres,
}

impl Driver {
    /// Display name, as shown on the storefront's homepage.
    pub fn name(&self) -> &'static str {
        match self {
            Driver::MySql => "MySQL",
            Driver::Postgres => "Postgres",
        }
    }

    /// The case-insensitive `LIKE`: MySQL's own `LIKE` already ignores case
    /// under Magento's collations, Postgres has a separate operator for it.
    pub fn like(&self) -> &'static str {
        match self {
            Driver::MySql => "LIKE",
            Driver::Postgres => "ILIKE",
        }
    }
}

/// A connection pool for either database. Cloning is cheap, both pools are
/// an `Arc` inside.
///
/// Public functions of the other crates take `impl Into<Db>`, so a plain
/// `&MySqlPool` or `&PgPool` can be passed as well.
#[derive(Debug, Clone)]
pub enum Db {
    MySql(MySqlPool),
    Postgres(PgPool),
}

impl Db {
    /// Connects by URL (`mysql://` or `postgres://`), giving up after
    /// `timeout`.
    pub async fn connect(url: &str, timeout: Duration) -> Result<Self, sqlx::Error> {
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            Ok(Db::Postgres(
                PgPoolOptions::new()
                    .acquire_timeout(timeout)
                    .connect(url)
                    .await?,
            ))
        } else {
            Ok(Db::MySql(
                MySqlPoolOptions::new()
                    .acquire_timeout(timeout)
                    .connect(url)
                    .await?,
            ))
        }
    }

    pub fn driver(&self) -> Driver {
        match self {
            Db::MySql(_) => Driver::MySql,
            Db::Postgres(_) => Driver::Postgres,
        }
    }

    pub fn query(&self, sql: impl Into<String>) -> Query<'_> {
        match self {
            Db::MySql(pool) => Query::mysql_pool(pool, sql.into()),
            Db::Postgres(pool) => Query::postgres_pool(pool, sql.into()),
        }
    }

    /// Rows as JSON objects, of SQL with `:name` parameters (see [`args!`]).
    pub async fn select(&self, sql: &str, args: &[(&str, Arg)]) -> Result<Vec<Row>, sqlx::Error> {
        let started = std::time::Instant::now();
        let rows = match self {
            Db::MySql(pool) => {
                let mut connection = Kept::take(pool).await?;
                let query = Query::mysql_connection(&mut connection, String::new());
                let rows = rows::bind_named(query, sql, args)?.fetch_rows().await;
                if rows.is_ok() {
                    Kept::put(pool, connection);
                }
                rows
            }
            Db::Postgres(pool) => {
                let mut connection = Kept::take(pool).await?;
                let query = Query::postgres_connection(&mut connection, String::new());
                let rows = rows::bind_named(query, sql, args)?.fetch_rows().await;
                if rows.is_ok() {
                    Kept::put(pool, connection);
                }
                rows
            }
        };
        Meter::add("sql", sql, started);
        rows
    }

    /// The first row of [`Db::select`].
    pub async fn one(&self, sql: &str, args: &[(&str, Arg)]) -> Result<Option<Row>, sqlx::Error> {
        Ok(self.select(sql, args).await?.into_iter().next())
    }

    pub async fn begin(&self) -> Result<Tx, sqlx::Error> {
        Ok(match self {
            Db::MySql(pool) => Tx::MySql(pool.begin().await?),
            Db::Postgres(pool) => Tx::Postgres(pool.begin().await?),
        })
    }

    /// The rows to put into a batched upsert. MySQL accepts the same key
    /// twice in one statement and keeps the last row; Postgres rejects the
    /// statement, so there the earlier rows are left out.
    pub fn upsert_rows<'r, T, K: Eq + Hash>(
        &self,
        rows: &'r [T],
        key: impl Fn(&T) -> K,
    ) -> Vec<&'r T> {
        match self.driver() {
            Driver::MySql => rows.iter().collect(),
            Driver::Postgres => last_by_key(rows, key),
        }
    }
}

fn last_by_key<T, K: Eq + Hash>(rows: &[T], key: impl Fn(&T) -> K) -> Vec<&T> {
    let last: HashMap<K, usize> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| (key(row), i))
        .collect();
    if last.len() == rows.len() {
        return rows.iter().collect();
    }
    rows.iter()
        .enumerate()
        .filter(|(i, row)| last[&key(row)] == *i)
        .map(|(_, row)| row)
        .collect()
}

impl From<MySqlPool> for Db {
    fn from(pool: MySqlPool) -> Self {
        Db::MySql(pool)
    }
}

impl From<&MySqlPool> for Db {
    fn from(pool: &MySqlPool) -> Self {
        Db::MySql(pool.clone())
    }
}

impl From<PgPool> for Db {
    fn from(pool: PgPool) -> Self {
        Db::Postgres(pool)
    }
}

impl From<&PgPool> for Db {
    fn from(pool: &PgPool) -> Self {
        Db::Postgres(pool.clone())
    }
}

impl From<&Db> for Db {
    fn from(db: &Db) -> Self {
        db.clone()
    }
}

/// An open transaction. Dropped without [`Tx::commit`], it is rolled back.
pub enum Tx {
    MySql(Transaction<'static, MySql>),
    Postgres(Transaction<'static, Postgres>),
}

impl Tx {
    pub fn query(&mut self, sql: impl Into<String>) -> Query<'_> {
        match self {
            Tx::MySql(tx) => Query::mysql_connection(tx, sql.into()),
            Tx::Postgres(tx) => Query::postgres_connection(tx, sql.into()),
        }
    }

    pub async fn commit(self) -> Result<(), sqlx::Error> {
        match self {
            Tx::MySql(tx) => tx.commit().await,
            Tx::Postgres(tx) => tx.commit().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_by_key_keeps_the_last_row_of_each_key_in_order() {
        let rows = [(1, "a"), (2, "b"), (1, "c"), (3, "d")];
        assert_eq!(
            last_by_key(&rows, |r| r.0),
            vec![&(2, "b"), &(1, "c"), &(3, "d")]
        );
    }

    #[test]
    fn last_by_key_leaves_unique_rows_alone() {
        let rows = [3, 1, 2];
        assert_eq!(last_by_key(&rows, |r| *r), vec![&3, &1, &2]);
    }
}
