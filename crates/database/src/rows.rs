//! Rows read without a struct, and SQL with named parameters: for code that
//! reads many small tables of Magento, where a struct per query would be
//! most of the code.
//!
//! ```ignore
//! let rows = db.select("SELECT sku FROM catalog_product_entity WHERE entity_id IN :ids", args! {ids: ids}).await?;
//! let sku = rows[0].text("sku");
//! ```

use crate::query::Query;
use serde_json::{Map, Number, Value};
use sqlx::mysql::MySqlRow;
use sqlx::postgres::PgRow;
use sqlx::types::chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use sqlx::types::Decimal;
use sqlx::{Column, Row as _, TypeInfo, ValueRef};

/// A row as a JSON object: whole numbers and decimals are numbers, dates
/// are text (`2026-01-31 10:00:00`), NULL is null.
pub type Row = Map<String, Value>;

/// A value of a named parameter. A list becomes `(?, ?, ...)` for `IN`.
#[derive(Debug, Clone, PartialEq)]
pub enum Arg {
    Int(i64),
    Real(f64),
    Text(String),
    Ints(Vec<i64>),
    Texts(Vec<String>),
}

macro_rules! arg_from {
    ($variant:ident: $($ty:ty),+) => {$(
        impl From<$ty> for Arg {
            fn from(value: $ty) -> Self {
                Arg::$variant(value.into())
            }
        }
    )+};
}
arg_from!(Int: i64, i32, u32, u16, u8);
arg_from!(Real: f64);
arg_from!(Text: String, &str, &String);

impl From<Vec<i64>> for Arg {
    fn from(values: Vec<i64>) -> Self {
        Arg::Ints(values)
    }
}

impl From<&[i64]> for Arg {
    fn from(values: &[i64]) -> Self {
        Arg::Ints(values.to_vec())
    }
}

impl From<&Vec<i64>> for Arg {
    fn from(values: &Vec<i64>) -> Self {
        Arg::Ints(values.clone())
    }
}

impl From<Vec<String>> for Arg {
    fn from(values: Vec<String>) -> Self {
        Arg::Texts(values)
    }
}

impl From<&[String]> for Arg {
    fn from(values: &[String]) -> Self {
        Arg::Texts(values.to_vec())
    }
}

impl From<&[&str]> for Arg {
    fn from(values: &[&str]) -> Self {
        Arg::Texts(values.iter().map(|value| value.to_string()).collect())
    }
}

/// `args! {ids: ids, store: 1}`: the named parameters of [`crate::Db::select`].
#[macro_export]
macro_rules! args {
    ($($name:ident: $value:expr),* $(,)?) => {
        &[$((stringify!($name), $crate::Arg::from($value))),*][..]
    };
}

/// Puts the SQL with its `:name` parameters into a query. A name is a colon
/// followed by a letter, so `::` casts and times in text must not be used.
pub(crate) fn bind_named<'a>(
    mut query: Query<'a>,
    sql: &str,
    args: &[(&str, Arg)],
) -> Result<Query<'a>, sqlx::Error> {
    let bytes = sql.as_bytes();
    let (mut at, mut from) = (0, 0);
    while at < bytes.len() {
        let starts = bytes[at] == b':'
            && at + 1 < bytes.len()
            && (bytes[at + 1].is_ascii_alphabetic() || bytes[at + 1] == b'_')
            && (at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b':'));
        if !starts {
            at += 1;
            continue;
        }
        let end = (at + 1..bytes.len())
            .find(|&i| !(bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_'))
            .unwrap_or(bytes.len());
        let name = &sql[at + 1..end];
        let (_, arg) = args
            .iter()
            .find(|(known, _)| *known == name)
            .ok_or_else(|| {
                sqlx::Error::Protocol(format!(
                    "the query has :{name} and no such parameter was given"
                ))
            })?;
        query.push(&sql[from..at]);
        match arg {
            Arg::Int(value) => drop(query.push_bind(*value)),
            Arg::Real(value) => drop(query.push_bind(*value)),
            Arg::Text(value) => drop(query.push_bind(value.as_str())),
            Arg::Ints(values) if values.is_empty() => drop(query.push("(NULL)")),
            Arg::Texts(values) if values.is_empty() => drop(query.push("(NULL)")),
            Arg::Ints(values) => drop(query.push_list(values.iter().copied())),
            Arg::Texts(values) => drop(query.push_list(values.iter().map(String::as_str))),
        }
        at = end;
        from = end;
    }
    query.push(&sql[from..]);
    Ok(query)
}

fn real(value: f64) -> Value {
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

fn decimal(value: Decimal) -> Value {
    value.to_string().parse().map_or(Value::Null, real)
}

fn text(bytes: Vec<u8>) -> Value {
    Value::String(String::from_utf8_lossy(&bytes).into_owned())
}

const TIME: &str = "%Y-%m-%d %H:%M:%S";

macro_rules! get {
    ($row:expr, $at:expr, $ty:ty) => {
        $row.try_get::<$ty, _>($at)
    };
}

pub(crate) fn mysql_row(row: MySqlRow) -> Result<Row, sqlx::Error> {
    let mut found = Row::new();
    for (at, column) in row.columns().iter().enumerate() {
        let value = if row.try_get_raw(at)?.is_null() {
            Value::Null
        } else {
            match column.type_info().name() {
                "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" | "BOOLEAN" => {
                    Value::from(get!(row, at, i64)?)
                }
                "TINYINT UNSIGNED" | "SMALLINT UNSIGNED" | "MEDIUMINT UNSIGNED"
                | "INT UNSIGNED" | "BIGINT UNSIGNED" | "YEAR" => Value::from(get!(row, at, u64)?),
                "DECIMAL" => decimal(get!(row, at, Decimal)?),
                "FLOAT" => real(get!(row, at, f32)?.into()),
                "DOUBLE" => real(get!(row, at, f64)?),
                "DATETIME" => Value::String(get!(row, at, NaiveDateTime)?.format(TIME).to_string()),
                "TIMESTAMP" => {
                    Value::String(get!(row, at, DateTime<Utc>)?.format(TIME).to_string())
                }
                "DATE" => Value::String(get!(row, at, NaiveDate)?.to_string()),
                _ => text(row.try_get_unchecked::<Vec<u8>, _>(at)?),
            }
        };
        found.insert(column.name().to_string(), value);
    }
    Ok(found)
}

pub(crate) fn postgres_row(row: PgRow) -> Result<Row, sqlx::Error> {
    let mut found = Row::new();
    for (at, column) in row.columns().iter().enumerate() {
        let value = if row.try_get_raw(at)?.is_null() {
            Value::Null
        } else {
            match column.type_info().name() {
                "INT2" => Value::from(get!(row, at, i16)?),
                "INT4" => Value::from(get!(row, at, i32)?),
                "INT8" => Value::from(get!(row, at, i64)?),
                "BOOL" => Value::from(i64::from(get!(row, at, bool)?)),
                "NUMERIC" => decimal(get!(row, at, Decimal)?),
                "FLOAT4" => real(get!(row, at, f32)?.into()),
                "FLOAT8" => real(get!(row, at, f64)?),
                "TIMESTAMP" => {
                    Value::String(get!(row, at, NaiveDateTime)?.format(TIME).to_string())
                }
                "TIMESTAMPTZ" => {
                    Value::String(get!(row, at, DateTime<Utc>)?.format(TIME).to_string())
                }
                "DATE" => Value::String(get!(row, at, NaiveDate)?.to_string()),
                // the binary form of jsonb begins with its version
                "JSONB" => text(row.try_get_unchecked::<Vec<u8>, _>(at)?.split_off(1)),
                _ => text(row.try_get_unchecked::<Vec<u8>, _>(at)?),
            }
        };
        found.insert(column.name().to_string(), value);
    }
    Ok(found)
}

/// Reading the fields of a [`Row`] without a `match` at every place.
pub trait Fields {
    fn value(&self, name: &str) -> &Value;

    /// The whole number; text that is a number counts; 0 without one.
    fn int(&self, name: &str) -> i64 {
        self.opt_int(name).unwrap_or(0)
    }

    fn opt_int(&self, name: &str) -> Option<i64> {
        match self.value(name) {
            Value::Number(number) => number
                .as_i64()
                .or_else(|| number.as_f64().map(|real| real as i64)),
            Value::String(text) => text.trim().parse().ok(),
            Value::Bool(yes) => Some(i64::from(*yes)),
            _ => None,
        }
    }

    fn real(&self, name: &str) -> f64 {
        self.opt_real(name).unwrap_or(0.0)
    }

    fn opt_real(&self, name: &str) -> Option<f64> {
        match self.value(name) {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.trim().parse().ok(),
            _ => None,
        }
    }

    /// The text, empty without one.
    fn text(&self, name: &str) -> &str {
        self.opt_text(name).unwrap_or("")
    }

    /// The text when the field has one that is not empty.
    fn opt_text(&self, name: &str) -> Option<&str> {
        self.value(name).as_str().filter(|text| !text.is_empty())
    }
}

impl Fields for Row {
    fn value(&self, name: &str) -> &Value {
        self.get(name).unwrap_or(&Value::Null)
    }
}

impl Fields for Value {
    fn value(&self, name: &str) -> &Value {
        self.get(name).unwrap_or(&Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::MySqlPool;

    fn sql_of(sql: &str, args: &[(&str, Arg)]) -> Result<String, sqlx::Error> {
        let pool = MySqlPool::connect_lazy("mysql://user:pass@127.0.0.1:1/db").unwrap();
        Ok(
            bind_named(Query::mysql_pool(&pool, String::new()), sql, args)?
                .sql()
                .to_string(),
        )
    }

    #[tokio::test]
    async fn names_become_placeholders_and_lists_are_spread() {
        let sql = sql_of(
            "a = :one AND b IN :many AND c IN :none AND d = :one",
            args! {one: 1, many: vec![1, 2, 3], none: Vec::<i64>::new()},
        );
        assert_eq!(
            sql.unwrap(),
            "a = ? AND b IN (?,?,?) AND c IN (NULL) AND d = ?"
        );
    }

    #[tokio::test]
    async fn a_name_without_a_value_is_an_error_and_a_cast_is_not_a_name() {
        assert!(sql_of("a = :missing", args! {}).is_err());
        assert_eq!(
            sql_of("a::text = 'x' AND b = :b", args! {b: "y"}).unwrap(),
            "a::text = 'x' AND b = ?"
        );
    }

    #[test]
    fn fields_are_read_leniently() {
        let row: Row = serde_json::from_str(
            r#"{"id": 7, "price": 9.5, "status": "1", "name": "", "none": null}"#,
        )
        .unwrap();
        assert_eq!(
            (
                row.int("id"),
                row.int("status"),
                row.int("none"),
                row.real("price")
            ),
            (7, 1, 0, 9.5)
        );
        assert_eq!(
            (
                row.text("name"),
                row.opt_text("name"),
                row.opt_int("missing")
            ),
            ("", None, None)
        );
    }
}
