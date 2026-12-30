//! A prepared statement, not the size of an NTNT value, selects the encoding.
//! The driver calls the same encoder for each element of an array.
use super::{temporal_microseconds, TemporalCoercionError};
use crate::interpreter::Value;
use crate::stdlib::data::unpack;
use bytes::BytesMut;
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime};
use rust_decimal::Decimal;
use tokio_postgres::types::{IsNull, Json, Kind, ToSql, Type};

type Error = Box<dyn std::error::Error + Sync + Send>;
type Encoded = Result<IsNull, Error>;

fn needs_labels(ty: &Type) -> bool {
    match ty.kind() {
        Kind::Enum(_) => true,
        Kind::Domain(base) | Kind::Array(base) => needs_labels(base),
        _ => false,
    }
}

/// Enum labels can change without changing the type's OID. Only those
/// statements need fresh metadata. Preparation does not execute the query.
pub(super) async fn prepare(
    client: &super::ClientWrapper,
    sql: &str,
    cached: bool,
) -> Result<tokio_postgres::Statement, tokio_postgres::Error> {
    let stmt = if cached {
        client.prepare_cached(sql).await?
    } else {
        client.prepare(sql).await?
    };
    if !stmt.params().iter().any(needs_labels) {
        return Ok(stmt);
    }
    client.clear_type_cache();
    client.prepare(sql).await
}

/// Reject text that underflows to zero, but allow zero with any exponent.
fn nonzero_mantissa(text: &str) -> bool {
    text.bytes()
        .take_while(|c| !matches!(c, b'e' | b'E'))
        .any(|c| matches!(c, b'1'..=b'9'))
}

#[derive(Debug)]
pub(super) enum SqlParam {
    Int(i64),
    Float(f64),
    String(String),
    Bool(bool),
    Null,
    Array(Vec<SqlParam>),
}

pub(super) fn value_to_sql_param(value: &Value) -> Result<SqlParam, String> {
    match unpack(value) {
        Ok(Some(Value::Array(items))) => items
            .iter()
            .enumerate()
            .map(|(i, item)| scalar(unpack(item)).map_err(|why| format!("item {} {why}", i + 1)))
            .collect::<Result<_, _>>()
            .map(SqlParam::Array),
        item => scalar(item),
    }
}

fn scalar(value: Result<Option<&Value>, &Value>) -> Result<SqlParam, String> {
    match value {
        Ok(None) => Ok(SqlParam::Null),
        Ok(Some(Value::Int(n))) => Ok(SqlParam::Int(*n)),
        Ok(Some(Value::Float(n))) if n.is_finite() => Ok(SqlParam::Float(*n)),
        Ok(Some(Value::Float(_))) => Err("must be a finite number".into()),
        Ok(Some(Value::Bool(b))) => Ok(SqlParam::Bool(*b)),
        Ok(Some(Value::String(s))) => Ok(SqlParam::String(s.clone())),
        Ok(Some(other)) => Err(format!("cannot bind {} to PostgreSQL", other.type_name())),
        Err(_) => Err("is an Err; handle it before the query".into()),
    }
}

/// Only type names may be shown to the caller, never the rejected input.
#[derive(Debug)]
pub(super) struct Mismatch(&'static str, Type);
impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot bind {} to {}", self.0, self.1)
    }
}
impl std::error::Error for Mismatch {}

impl SqlParam {
    fn mismatch(&self, ty: &Type) -> Mismatch {
        let kind = match self {
            Self::Int(_) => "Int",
            Self::Float(_) => "Float",
            Self::String(_) => "String",
            Self::Bool(_) => "Bool",
            Self::Array(_) => "Array",
            Self::Null => "NULL",
        };
        Mismatch(kind, ty.clone())
    }
}

impl ToSql for SqlParam {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Encoded {
        if let Kind::Domain(base) = ty.kind() {
            return self.to_sql(base, out);
        }
        let invalid = || self.mismatch(ty);
        match self {
            Self::Null => Ok(IsNull::Yes),
            Self::Array(values) if matches!(ty.kind(), Kind::Array(_)) => {
                values.to_sql_checked(ty, out)
            }
            Self::Int(n) => match *ty {
                Type::INT2 => i16::try_from(*n)
                    .map_err(|_| invalid())?
                    .to_sql_checked(ty, out),
                Type::INT4 => i32::try_from(*n)
                    .map_err(|_| invalid())?
                    .to_sql_checked(ty, out),
                Type::INT8 => n.to_sql_checked(ty, out),
                Type::FLOAT4 => (*n as f32).to_sql_checked(ty, out),
                Type::FLOAT8 => (*n as f64).to_sql_checked(ty, out),
                Type::NUMERIC => Decimal::from(*n).to_sql_checked(ty, out),
                Type::JSON | Type::JSONB => serde_json::Value::from(*n).to_sql_checked(ty, out),
                Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => {
                    n.to_string().to_sql_checked(ty, out)
                }
                _ => Err(invalid().into()),
            },
            Self::Float(n) => match *ty {
                Type::INT2 | Type::INT4 | Type::INT8 if n.fract() == 0.0 => {
                    // Casting straight to i64 would saturate just above its maximum.
                    let whole = i64::try_from(*n as i128).map_err(|_| invalid())?;
                    Self::Int(whole)
                        .to_sql(ty, out)
                        .map_err(|_| invalid().into())
                }
                Type::JSON | Type::JSONB => Self::String(n.to_string()).to_sql(ty, out),
                Type::FLOAT4 => {
                    let small = *n as f32;
                    if !small.is_finite() || (small == 0.0 && *n != 0.0) {
                        return Err(invalid().into());
                    }
                    small.to_sql_checked(ty, out)
                }
                Type::FLOAT8 => n.to_sql_checked(ty, out),
                Type::NUMERIC => Decimal::from_str_exact(&n.to_string())
                    .map_err(|_| invalid())?
                    .to_sql_checked(ty, out),
                Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => {
                    n.to_string().to_sql_checked(ty, out)
                }
                _ => Err(invalid().into()),
            },
            Self::Bool(b) => match *ty {
                Type::BOOL => b.to_sql_checked(ty, out),
                Type::JSON | Type::JSONB => serde_json::Value::from(*b).to_sql_checked(ty, out),
                Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => {
                    b.to_string().to_sql_checked(ty, out)
                }
                _ => Err(invalid().into()),
            },
            Self::String(v) => match *ty {
                Type::INT2 => v
                    .parse::<i16>()
                    .map_err(|_| invalid())?
                    .to_sql_checked(ty, out),
                Type::INT4 => v
                    .parse::<i32>()
                    .map_err(|_| invalid())?
                    .to_sql_checked(ty, out),
                Type::INT8 => v
                    .parse::<i64>()
                    .map_err(|_| invalid())?
                    .to_sql_checked(ty, out),
                Type::FLOAT4 => {
                    let number = v.parse::<f32>().map_err(|_| invalid())?;
                    if !number.is_finite() || (number == 0.0 && nonzero_mantissa(v)) {
                        return Err(invalid().into());
                    }
                    number.to_sql_checked(ty, out)
                }
                Type::FLOAT8 => {
                    let number = v.parse::<f64>().map_err(|_| invalid())?;
                    if !number.is_finite() || (number == 0.0 && nonzero_mantissa(v)) {
                        return Err(invalid().into());
                    }
                    number.to_sql_checked(ty, out)
                }
                Type::NUMERIC => Decimal::from_str_exact(v)
                    .map_err(|_| invalid())?
                    .to_sql_checked(ty, out),
                Type::BOOL => match v.to_ascii_lowercase().as_str() {
                    "true" | "t" | "1" | "yes" => true.to_sql_checked(ty, out),
                    "false" | "f" | "0" | "no" => false.to_sql_checked(ty, out),
                    _ => Err(invalid().into()),
                },
                Type::JSONB | Type::JSON => {
                    // RawValue alone accepts unpaired surrogate escapes. Require
                    // a document the normal reader can decode, but send its
                    // original tokens, not the reader's rounded numbers.
                    serde_json::from_str::<serde_json::Value>(v).map_err(|_| invalid())?;
                    let raw = serde_json::from_str::<&serde_json::value::RawValue>(v)
                        .map_err(|_| invalid())?;
                    Json(raw).to_sql_checked(ty, out)
                }
                Type::UUID => v
                    .parse::<uuid::Uuid>()
                    .map_err(|_| invalid())?
                    .to_sql_checked(ty, out),
                Type::DATE => {
                    let parsed = NaiveDate::parse_from_str(v, "%Y-%m-%d")
                        .map_err(|_| TemporalCoercionError("DATE; expected YYYY-MM-DD"))?;
                    parsed.to_sql_checked(ty, out)
                }
                Type::TIME => {
                    let parsed = NaiveTime::parse_from_str(v, "%H:%M:%S%.f")
                        .ok()
                        .and_then(temporal_microseconds)
                        .ok_or(TemporalCoercionError(
                            "TIME; expected HH:MM:SS[.fraction] without a timezone or leap second",
                        ))?;
                    parsed.to_sql_checked(ty, out)
                }
                Type::TIMESTAMP => {
                    let parsed = NaiveDateTime::parse_from_str(v, "%Y-%m-%dT%H:%M:%S%.f")
                        .or_else(|_| NaiveDateTime::parse_from_str(v, "%Y-%m-%d %H:%M:%S%.f"))
                        .ok()
                        .and_then(temporal_microseconds)
                        .ok_or(TemporalCoercionError("TIMESTAMP; expected YYYY-MM-DD[T or space]HH:MM:SS[.fraction] without a timezone or leap second"))?;
                    parsed.to_sql_checked(ty, out)
                }
                Type::TIMESTAMPTZ => {
                    let parsed = DateTime::parse_from_rfc3339(v)
                        .ok()
                        .and_then(temporal_microseconds)
                        .ok_or(TemporalCoercionError("TIMESTAMPTZ; expected RFC 3339 with Z or a numeric offset, without a leap second"))?;
                    parsed.to_sql_checked(ty, out)
                }
                Type::BYTEA => v.as_bytes().to_sql_checked(ty, out),
                Type::XML => v.to_sql(ty, out),
                _ => match ty.kind() {
                    Kind::Enum(labels) if labels.contains(v) => v.to_sql_checked(&Type::TEXT, out),
                    Kind::Enum(_) => Err(invalid().into()),
                    _ if <String as ToSql>::accepts(ty) => v.to_sql_checked(ty, out),
                    _ => Err(invalid().into()),
                },
            },
            Self::Array(_) => Err(invalid().into()),
        }
    }

    // A nullable parameter can have any SQL type; the variant decides above.
    fn accepts(_: &Type) -> bool {
        true
    }
    tokio_postgres::types::to_sql_checked!();
}
