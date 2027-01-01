use crate::types::{Param, Scalar};
use sqlx::error::BoxDynError;
use sqlx::mysql::{MySqlArguments, MySqlRow};
use sqlx::postgres::{PgArguments, PgRow};
use sqlx::{
    Database, FromRow, MySql, MySqlConnection, MySqlPool, PgConnection, PgPool, Pool, Postgres,
};

/// A struct (or tuple) that can be read from a row of either database.
pub trait Record:
    for<'r> FromRow<'r, MySqlRow> + for<'r> FromRow<'r, PgRow> + Send + Unpin
{
}
impl<T> Record for T where
    T: for<'r> FromRow<'r, MySqlRow> + for<'r> FromRow<'r, PgRow> + Send + Unpin
{
}

enum Source<'a, DB: Database> {
    Pool(&'a Pool<DB>),
    Connection(&'a mut DB::Connection),
}

enum Target<'a> {
    MySql(Source<'a, MySql>, MySqlArguments),
    Postgres(Source<'a, Postgres>, PgArguments),
}

/// The bound parameters of a query, in the form its database wants them.
pub enum Bindings<'a> {
    MySql(&'a mut MySqlArguments),
    Postgres(&'a mut PgArguments),
}

/// A query being built. The SQL uses `?` for every parameter; it is numbered
/// (`$1`, `$2`, ...) for Postgres right before the query runs, so the text
/// itself must not contain any other question mark.
pub struct Query<'a> {
    sql: String,
    target: Target<'a>,
    error: Option<BoxDynError>,
}

/// Runs `$make(sql, arguments).$fetch(executor)` on whichever database the
/// query belongs to.
macro_rules! run {
    ($query:expr, $make:path, $fetch:ident) => {{
        let (sql, target) = $query.prepare()?;
        match target {
            Target::MySql(Source::Pool(pool), args) => $make(&sql, args).$fetch(pool).await,
            Target::MySql(Source::Connection(conn), args) => $make(&sql, args).$fetch(conn).await,
            Target::Postgres(Source::Pool(pool), args) => $make(&sql, args).$fetch(pool).await,
            Target::Postgres(Source::Connection(conn), args) => {
                $make(&sql, args).$fetch(conn).await
            }
        }
    }};
}

impl<'a> Query<'a> {
    pub(crate) fn mysql_pool(pool: &'a MySqlPool, sql: String) -> Self {
        Query {
            sql,
            target: Target::MySql(Source::Pool(pool), MySqlArguments::default()),
            error: None,
        }
    }

    pub(crate) fn mysql_connection(conn: &'a mut MySqlConnection, sql: String) -> Self {
        Query {
            sql,
            target: Target::MySql(Source::Connection(conn), MySqlArguments::default()),
            error: None,
        }
    }

    pub(crate) fn postgres_pool(pool: &'a PgPool, sql: String) -> Self {
        Query {
            sql,
            target: Target::Postgres(Source::Pool(pool), PgArguments::default()),
            error: None,
        }
    }

    pub(crate) fn postgres_connection(conn: &'a mut PgConnection, sql: String) -> Self {
        Query {
            sql,
            target: Target::Postgres(Source::Connection(conn), PgArguments::default()),
            error: None,
        }
    }

    fn is_postgres(&self) -> bool {
        matches!(self.target, Target::Postgres(..))
    }

    /// Binds the value of the next `?` already present in the SQL.
    pub fn bind(mut self, value: impl Param) -> Self {
        self.add(value);
        self
    }

    fn add(&mut self, value: impl Param) {
        let bindings = match &mut self.target {
            Target::MySql(_, args) => Bindings::MySql(args),
            Target::Postgres(_, args) => Bindings::Postgres(args),
        };
        if let Err(e) = value.add_to(bindings) {
            self.error.get_or_insert(e);
        }
    }

    pub fn push(&mut self, sql: &str) -> &mut Self {
        self.sql.push_str(sql);
        self
    }

    /// Appends `?` and binds its value.
    pub fn push_bind(&mut self, value: impl Param) -> &mut Self {
        self.sql.push('?');
        self.add(value);
        self
    }

    /// Appends a parenthesized list for `IN`. The list must not be empty.
    pub fn push_list<P: Param>(&mut self, values: impl IntoIterator<Item = P>) -> &mut Self {
        self.sql.push('(');
        for (i, value) in values.into_iter().enumerate() {
            if i > 0 {
                self.sql.push(',');
            }
            self.push_bind(value);
        }
        self.sql.push(')');
        self
    }

    /// Appends the `VALUES (...), (...)` part of a multi-row insert;
    /// `add_row` binds the columns of one row, in order.
    pub fn push_values<I: IntoIterator>(
        &mut self,
        rows: I,
        mut add_row: impl FnMut(&mut Values<'_, 'a>, I::Item),
    ) -> &mut Self {
        self.sql.push_str("VALUES ");
        for (i, row) in rows.into_iter().enumerate() {
            self.sql.push_str(if i > 0 { ", (" } else { "(" });
            add_row(
                &mut Values {
                    query: self,
                    first: true,
                },
                row,
            );
            self.sql.push(')');
        }
        self
    }

    /// Makes the insert an upsert: a row whose unique `key` already exists
    /// gets the new values of `columns`. MySQL looks at every unique key of
    /// the table by itself, Postgres needs the one to use.
    pub fn on_conflict_update(&mut self, key: &[&str], columns: &[&str]) -> &mut Self {
        let postgres = self.is_postgres();
        if postgres {
            self.push(" ON CONFLICT (")
                .push(&key.join(", "))
                .push(") DO UPDATE SET ");
        } else {
            self.push(" ON DUPLICATE KEY UPDATE ");
        }
        for (i, column) in columns.iter().enumerate() {
            if i > 0 {
                self.push(", ");
            }
            if postgres {
                self.push(&format!("{column} = EXCLUDED.{column}"));
            } else {
                self.push(&format!("{column} = VALUES({column})"));
            }
        }
        self
    }

    /// Leaves a row whose unique key (that `column` is part of) already
    /// exists as it is.
    pub fn on_conflict_keep(&mut self, column: &str) -> &mut Self {
        if self.is_postgres() {
            self.push(" ON CONFLICT DO NOTHING")
        } else {
            self.push(&format!(" ON DUPLICATE KEY UPDATE {column} = {column}"))
        }
    }

    fn prepare(self) -> Result<(String, Target<'a>), sqlx::Error> {
        if let Some(e) = self.error {
            return Err(sqlx::Error::Encode(e));
        }
        let sql = if matches!(self.target, Target::Postgres(..)) {
            number_placeholders(&self.sql)
        } else {
            self.sql
        };
        Ok((sql, self.target))
    }

    pub async fn fetch_all<T: Record>(self) -> Result<Vec<T>, sqlx::Error> {
        run!(self, sqlx::query_as_with, fetch_all)
    }

    pub async fn fetch_optional<T: Record>(self) -> Result<Option<T>, sqlx::Error> {
        run!(self, sqlx::query_as_with, fetch_optional)
    }

    pub async fn fetch_one<T: Record>(self) -> Result<T, sqlx::Error> {
        self.fetch_optional().await?.ok_or(sqlx::Error::RowNotFound)
    }

    /// Every row as a JSON object.
    pub async fn fetch_rows(self) -> Result<Vec<crate::Row>, sqlx::Error> {
        let (sql, target) = self.prepare()?;
        match target {
            Target::MySql(Source::Pool(pool), args) => sqlx::query_with(&sql, args)
                .fetch_all(pool)
                .await?
                .into_iter()
                .map(crate::rows::mysql_row)
                .collect(),
            Target::MySql(Source::Connection(conn), args) => sqlx::query_with(&sql, args)
                .fetch_all(conn)
                .await?
                .into_iter()
                .map(crate::rows::mysql_row)
                .collect(),
            Target::Postgres(Source::Pool(pool), args) => sqlx::query_with(&sql, args)
                .fetch_all(pool)
                .await?
                .into_iter()
                .map(crate::rows::postgres_row)
                .collect(),
            Target::Postgres(Source::Connection(conn), args) => sqlx::query_with(&sql, args)
                .fetch_all(conn)
                .await?
                .into_iter()
                .map(crate::rows::postgres_row)
                .collect(),
        }
    }

    #[cfg(test)]
    pub(crate) fn sql(&self) -> &str {
        &self.sql
    }

    /// The first column of every row.
    pub async fn fetch_scalars<T: Scalar>(self) -> Result<Vec<T>, sqlx::Error> {
        let columns: Vec<T::Column> = run!(self, sqlx::query_scalar_with, fetch_all)?;
        columns.into_iter().map(scalar).collect()
    }

    pub async fn fetch_scalar_optional<T: Scalar>(self) -> Result<Option<T>, sqlx::Error> {
        let column: Option<T::Column> = run!(self, sqlx::query_scalar_with, fetch_optional)?;
        column.map(scalar).transpose()
    }

    pub async fn fetch_scalar<T: Scalar>(self) -> Result<T, sqlx::Error> {
        self.fetch_scalar_optional()
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    /// Runs the query and returns the number of rows it matched.
    pub async fn execute(self) -> Result<u64, sqlx::Error> {
        let (sql, target) = self.prepare()?;
        Ok(match target {
            Target::MySql(Source::Pool(pool), args) => sqlx::query_with(&sql, args)
                .execute(pool)
                .await?
                .rows_affected(),
            Target::MySql(Source::Connection(conn), args) => sqlx::query_with(&sql, args)
                .execute(conn)
                .await?
                .rows_affected(),
            Target::Postgres(Source::Pool(pool), args) => sqlx::query_with(&sql, args)
                .execute(pool)
                .await?
                .rows_affected(),
            Target::Postgres(Source::Connection(conn), args) => sqlx::query_with(&sql, args)
                .execute(conn)
                .await?
                .rows_affected(),
        })
    }

    /// Runs an insert of `count` rows and returns their new ids, in the
    /// order of the rows.
    ///
    /// Postgres returns them itself (`RETURNING`). MySQL reports only the
    /// first one, the others follow: InnoDB gives a single multi-row insert
    /// consecutive ids whenever the number of rows is known in advance.
    pub async fn insert_ids(
        mut self,
        id_column: &str,
        count: usize,
    ) -> Result<Vec<u64>, sqlx::Error> {
        if self.is_postgres() {
            self.push(" RETURNING ").push(id_column);
            return self.fetch_scalars().await;
        }
        let (sql, target) = self.prepare()?;
        let first = match target {
            Target::MySql(Source::Pool(pool), args) => sqlx::query_with(&sql, args)
                .execute(pool)
                .await?
                .last_insert_id(),
            Target::MySql(Source::Connection(conn), args) => sqlx::query_with(&sql, args)
                .execute(conn)
                .await?
                .last_insert_id(),
            Target::Postgres(..) => unreachable!("handled above"),
        };
        Ok((first..first + count as u64).collect())
    }

    /// Runs an insert of one row and returns its new id.
    pub async fn insert_id(self, id_column: &str) -> Result<u64, sqlx::Error> {
        self.insert_ids(id_column, 1)
            .await?
            .into_iter()
            .next()
            .ok_or(sqlx::Error::RowNotFound)
    }
}

/// One row of [`Query::push_values`].
pub struct Values<'q, 'a> {
    query: &'q mut Query<'a>,
    first: bool,
}

impl Values<'_, '_> {
    pub fn push_bind(&mut self, value: impl Param) -> &mut Self {
        if !self.first {
            self.query.sql.push_str(", ");
        }
        self.first = false;
        self.query.push_bind(value);
        self
    }
}

fn scalar<T: Scalar>(column: T::Column) -> Result<T, sqlx::Error> {
    T::from_column(column).map_err(|source| sqlx::Error::ColumnDecode {
        index: "0".to_string(),
        source,
    })
}

fn number_placeholders(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len() + 16);
    let mut parts = sql.split('?');
    out.push_str(parts.next().unwrap_or_default());
    for (i, part) in parts.enumerate() {
        out.push('$');
        out.push_str(&(i + 1).to_string());
        out.push_str(part);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mysql() -> MySqlPool {
        MySqlPool::connect_lazy("mysql://user:pass@127.0.0.1:1/db").unwrap()
    }

    fn postgres() -> PgPool {
        PgPool::connect_lazy("postgres://user:pass@127.0.0.1:1/db").unwrap()
    }

    fn upsert(mut query: Query<'_>) -> String {
        query.push_values([(1u64, "a"), (2, "b")], |row, (id, value)| {
            row.push_bind(id).push_bind(value);
        });
        query.on_conflict_update(&["id", "store"], &["value", "qty"]);
        query.prepare().unwrap().0
    }

    #[test]
    fn placeholders_are_numbered() {
        assert_eq!(
            number_placeholders("a = ? AND b IN (?,?)"),
            "a = $1 AND b IN ($2,$3)"
        );
        assert_eq!(number_placeholders("SELECT 1"), "SELECT 1");
    }

    #[tokio::test]
    async fn upsert_on_mysql() {
        assert_eq!(
            upsert(Query::mysql_pool(&mysql(), "INSERT INTO t (id, value) ".into())),
            "INSERT INTO t (id, value) VALUES (?, ?), (?, ?) ON DUPLICATE KEY UPDATE value = VALUES(value), qty = VALUES(qty)"
        );
    }

    #[tokio::test]
    async fn upsert_on_postgres() {
        assert_eq!(
            upsert(Query::postgres_pool(&postgres(), "INSERT INTO t (id, value) ".into())),
            "INSERT INTO t (id, value) VALUES ($1, $2), ($3, $4) ON CONFLICT (id, store) DO UPDATE SET value = EXCLUDED.value, qty = EXCLUDED.qty"
        );
    }

    #[tokio::test]
    async fn an_id_too_large_for_postgres_is_an_error() {
        let pool = postgres();
        let result = Query::postgres_pool(&pool, "SELECT ?".into())
            .bind(u64::MAX)
            .prepare();
        assert!(matches!(result, Err(sqlx::Error::Encode(_))));
    }
}
