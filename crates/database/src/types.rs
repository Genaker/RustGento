//! Column and parameter types that behave the same on both databases.
//!
//! Magento's schema is the same everywhere, its column types are not: an id
//! is `int unsigned` on MySQL and `bigint` on Postgres, a flag is `smallint
//! unsigned` or `smallint`, a price `decimal` or `numeric`. sqlx refuses to
//! decode a column into any other width, sign or kind of number, so entity
//! fields are read through [`Int`], [`Real`] and [`Timestamp`]
//! (`#[sqlx(try_from = "Int")]`), which accept all of them.

use crate::query::Bindings;
use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::encode::IsNull;
use sqlx::error::{BoxDynError, UnexpectedNullError};
use sqlx::mysql::{MySqlTypeInfo, MySqlValueRef};
use sqlx::postgres::types::Oid;
use sqlx::postgres::{PgArgumentBuffer, PgTypeInfo, PgValueRef};
use sqlx::types::Decimal;
use sqlx::{Arguments, Decode, Encode, MySql, Postgres, Type, ValueRef};

/// An integer column of any width, signed or unsigned.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Int(Option<i64>);

/// A `decimal`/`numeric` or double precision column.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Real(Option<f64>);

/// A point in time. Magento keeps them in UTC: `timestamp` on MySQL (sqlx
/// sets the session's time zone to UTC), `timestamp without time zone` on
/// Postgres.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timestamp(Option<DateTime<Utc>>);

impl Type<MySql> for Int {
    fn type_info() -> MySqlTypeInfo {
        <i64 as Type<MySql>>::type_info()
    }

    fn compatible(ty: &MySqlTypeInfo) -> bool {
        <i64 as Type<MySql>>::compatible(ty) || <u64 as Type<MySql>>::compatible(ty)
    }
}

impl<'r> Decode<'r, MySql> for Int {
    fn decode(value: MySqlValueRef<'r>) -> Result<Self, BoxDynError> {
        if value.is_null() {
            return Ok(Int(None));
        }
        let unsigned = <u64 as Type<MySql>>::compatible(&value.type_info());
        Ok(Int(Some(if unsigned {
            <u64 as Decode<MySql>>::decode(value)?.try_into()?
        } else {
            <i64 as Decode<MySql>>::decode(value)?
        })))
    }
}

impl Type<Postgres> for Int {
    fn type_info() -> PgTypeInfo {
        <i64 as Type<Postgres>>::type_info()
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        <i64 as Type<Postgres>>::compatible(ty)
            || <i32 as Type<Postgres>>::compatible(ty)
            || <i16 as Type<Postgres>>::compatible(ty)
    }
}

impl<'r> Decode<'r, Postgres> for Int {
    fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
        if value.is_null() {
            return Ok(Int(None));
        }
        // sqlx reads as many bytes as the value has, so i64 fits all widths.
        Ok(Int(Some(<i64 as Decode<Postgres>>::decode(value)?)))
    }
}

/// Goes through the decimal text, so that both databases give the double
/// nearest to the stored number (9.99, not 9.990000000000002).
fn decimal_to_f64(value: Decimal) -> Result<f64, BoxDynError> {
    Ok(value.to_string().parse()?)
}

/// `Real` is the same code for both databases, only the names differ.
macro_rules! impl_real {
    ($db:ty, $type_info:ty, $value_ref:ident) => {
        impl Type<$db> for Real {
            fn type_info() -> $type_info {
                <f64 as Type<$db>>::type_info()
            }

            fn compatible(ty: &$type_info) -> bool {
                <f64 as Type<$db>>::compatible(ty) || <Decimal as Type<$db>>::compatible(ty)
            }
        }

        impl<'r> Decode<'r, $db> for Real {
            fn decode(value: $value_ref<'r>) -> Result<Self, BoxDynError> {
                if value.is_null() {
                    return Ok(Real(None));
                }
                let decimal = <Decimal as Type<$db>>::compatible(&value.type_info());
                Ok(Real(Some(if decimal {
                    decimal_to_f64(<Decimal as Decode<$db>>::decode(value)?)?
                } else {
                    <f64 as Decode<$db>>::decode(value)?
                })))
            }
        }
    };
}

impl_real!(MySql, MySqlTypeInfo, MySqlValueRef);
impl_real!(Postgres, PgTypeInfo, PgValueRef);

impl Type<MySql> for Timestamp {
    fn type_info() -> MySqlTypeInfo {
        <DateTime<Utc> as Type<MySql>>::type_info()
    }

    fn compatible(ty: &MySqlTypeInfo) -> bool {
        <DateTime<Utc> as Type<MySql>>::compatible(ty)
    }
}

impl<'r> Decode<'r, MySql> for Timestamp {
    fn decode(value: MySqlValueRef<'r>) -> Result<Self, BoxDynError> {
        if value.is_null() {
            return Ok(Timestamp(None));
        }
        Ok(Timestamp(Some(<DateTime<Utc> as Decode<MySql>>::decode(
            value,
        )?)))
    }
}

impl Type<Postgres> for Timestamp {
    fn type_info() -> PgTypeInfo {
        <NaiveDateTime as Type<Postgres>>::type_info()
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        <NaiveDateTime as Type<Postgres>>::compatible(ty)
            || <DateTime<Utc> as Type<Postgres>>::compatible(ty)
    }
}

impl<'r> Decode<'r, Postgres> for Timestamp {
    fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
        if value.is_null() {
            return Ok(Timestamp(None));
        }
        let with_zone = <DateTime<Utc> as Type<Postgres>>::compatible(&value.type_info());
        Ok(Timestamp(Some(if with_zone {
            <DateTime<Utc> as Decode<Postgres>>::decode(value)?
        } else {
            <NaiveDateTime as Decode<Postgres>>::decode(value)?.and_utc()
        })))
    }
}

/// A single-column result, read by [`crate::Query::fetch_scalars`].
pub trait Scalar: Sized + Send {
    type Column: Type<MySql>
        + Type<Postgres>
        + for<'r> Decode<'r, MySql>
        + for<'r> Decode<'r, Postgres>
        + Send
        + Unpin;

    fn from_column(column: Self::Column) -> Result<Self, BoxDynError>;
}

/// Conversions out of a column type, for entity fields and for scalars.
macro_rules! impl_from_column {
    ($column:ident => $($ty:ty),+) => {$(
        impl TryFrom<$column> for $ty {
            type Error = BoxDynError;

            fn try_from(column: $column) -> Result<Self, BoxDynError> {
                Ok(column.0.ok_or(UnexpectedNullError)?.try_into()?)
            }
        }

        impl TryFrom<$column> for Option<$ty> {
            type Error = BoxDynError;

            fn try_from(column: $column) -> Result<Self, BoxDynError> {
                Ok(column.0.map(|value| value.try_into()).transpose()?)
            }
        }

        impl Scalar for $ty {
            type Column = $column;

            fn from_column(column: $column) -> Result<Self, BoxDynError> {
                column.try_into()
            }
        }
    )+};
}

impl_from_column!(Int => u8, u16, u32, u64, i16, i32, i64);
impl_from_column!(Real => f64);
impl_from_column!(Timestamp => DateTime<Utc>);

impl Scalar for String {
    type Column = String;

    fn from_column(column: String) -> Result<Self, BoxDynError> {
        Ok(column)
    }
}

/// A value that can be bound to a query.
pub trait Param {
    #[doc(hidden)]
    fn add_to(self, bindings: Bindings<'_>) -> Result<(), BoxDynError>;
}

/// Text sent to Postgres without a type, so that the server takes the type
/// of the column it is compared with or written to. Sent as `text`, a SKU
/// would be compared case-sensitively and without the index of the `citext`
/// column.
struct UntypedText<'a>(&'a str);

const UNKNOWN_TYPE: Oid = Oid(705);

impl Type<Postgres> for UntypedText<'_> {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(UNKNOWN_TYPE)
    }
}

impl Encode<'_, Postgres> for UntypedText<'_> {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        buf.extend_from_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }
}

/// Integers keep their type on MySQL. Postgres has no unsigned ones and
/// converts `bigint` to the type of the column by itself.
macro_rules! impl_int_param {
    ($($ty:ty),+) => {$(
        impl Param for $ty {
            fn add_to(self, bindings: Bindings<'_>) -> Result<(), BoxDynError> {
                match bindings {
                    Bindings::MySql(args) => args.add(self),
                    Bindings::Postgres(args) => args.add(i64::try_from(self)?),
                }
            }
        }

        impl Param for Option<$ty> {
            fn add_to(self, bindings: Bindings<'_>) -> Result<(), BoxDynError> {
                match bindings {
                    Bindings::MySql(args) => args.add(self),
                    Bindings::Postgres(args) => args.add(self.map(i64::try_from).transpose()?),
                }
            }
        }
    )+};
}

impl_int_param!(u8, u16, u32, u64, i16, i32, i64);

macro_rules! impl_same_param {
    ($($ty:ty),+) => {$(
        impl Param for $ty {
            fn add_to(self, bindings: Bindings<'_>) -> Result<(), BoxDynError> {
                match bindings {
                    Bindings::MySql(args) => args.add(self),
                    Bindings::Postgres(args) => args.add(self),
                }
            }
        }
    )+};
}

impl_same_param!(f64, Option<f64>, NaiveDateTime);

impl Param for Option<&str> {
    fn add_to(self, bindings: Bindings<'_>) -> Result<(), BoxDynError> {
        match bindings {
            Bindings::MySql(args) => args.add(self),
            Bindings::Postgres(args) => args.add(self.map(UntypedText)),
        }
    }
}

impl Param for &str {
    fn add_to(self, bindings: Bindings<'_>) -> Result<(), BoxDynError> {
        Some(self).add_to(bindings)
    }
}

impl Param for &String {
    fn add_to(self, bindings: Bindings<'_>) -> Result<(), BoxDynError> {
        self.as_str().add_to(bindings)
    }
}

impl Param for &Option<String> {
    fn add_to(self, bindings: Bindings<'_>) -> Result<(), BoxDynError> {
        self.as_deref().add_to(bindings)
    }
}

impl Param for &f64 {
    fn add_to(self, bindings: Bindings<'_>) -> Result<(), BoxDynError> {
        (*self).add_to(bindings)
    }
}

impl Param for &i32 {
    fn add_to(self, bindings: Bindings<'_>) -> Result<(), BoxDynError> {
        (*self).add_to(bindings)
    }
}

impl Param for &NaiveDateTime {
    fn add_to(self, bindings: Bindings<'_>) -> Result<(), BoxDynError> {
        (*self).add_to(bindings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimals_become_the_nearest_double() {
        assert_eq!(decimal_to_f64("9.990000".parse().unwrap()).unwrap(), 9.99);
        assert_eq!(
            decimal_to_f64("99999999.999999".parse().unwrap()).unwrap(),
            99999999.999999
        );
    }

    #[test]
    fn a_number_that_does_not_fit_the_field_is_an_error() {
        assert_eq!(u16::try_from(Int(Some(4))).unwrap(), 4);
        assert!(u16::try_from(Int(Some(-1))).is_err());
        assert!(u16::try_from(Int(Some(70_000))).is_err());
    }

    #[test]
    fn null_needs_an_optional_field() {
        assert!(u64::try_from(Int(None)).is_err());
        assert_eq!(Option::<u64>::try_from(Int(None)).unwrap(), None);
        assert_eq!(Option::<f64>::try_from(Real(Some(1.5))).unwrap(), Some(1.5));
    }
}
