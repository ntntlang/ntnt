//! Numbers and Bools, sent as the type the query asks for.
//!
//! PostgreSQL reads a parameter's bytes as that type and can't tell when they
//! are something else: eight bytes of Float are also a valid BIGINT.

use super::SqlParam;
use crate::interpreter::Value;
use rust_decimal::Decimal;
use std::error::Error;
use std::str::FromStr;
use tokio_postgres::types::{private::BytesMut, FromSql, IsNull, ToSql, Type};

type Sent = Result<IsNull, Box<dyn Error + Sync + Send>>;

/// Why a value can't be sent. It names types and never the value, so it can be
/// shown where the driver hides its own cause.
#[derive(Debug)]
pub(super) struct CannotSend(String);

impl std::fmt::Display for CannotSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for CannotSend {}

pub(super) fn cannot_send(what: &str, ty: &Type) -> Box<dyn Error + Sync + Send> {
    let ty = ty.name().to_uppercase();
    Box::new(CannotSend(format!("{what} can't be sent as {ty}")))
}

/// Text and JSON take a number or a Bool as it is written.
fn takes_text(ty: &Type) -> bool {
    matches!(
        *ty,
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME | Type::JSON | Type::JSONB
    )
}

fn send_text(value: impl ToString, ty: &Type, out: &mut BytesMut) -> Sent {
    SqlParam::String(value.to_string()).to_sql(ty, out)
}

pub(super) fn send_int(n: i64, ty: &Type, out: &mut BytesMut) -> Sent {
    let too_big = |_| cannot_send("an Int this large", ty);
    match *ty {
        Type::INT2 => i16::try_from(n).map_err(too_big)?.to_sql(ty, out),
        Type::INT4 => i32::try_from(n).map_err(too_big)?.to_sql(ty, out),
        Type::INT8 => n.to_sql(ty, out),
        Type::FLOAT4 => (n as f32).to_sql(ty, out),
        Type::FLOAT8 => (n as f64).to_sql(ty, out),
        Type::NUMERIC => Decimal::from(n).to_sql(ty, out),
        _ if takes_text(ty) => send_text(n, ty, out),
        _ => Err(cannot_send("an Int", ty)),
    }
}

pub(super) fn send_float(n: f64, ty: &Type, out: &mut BytesMut) -> Sent {
    match *ty {
        Type::INT2 | Type::INT4 | Type::INT8 => {
            if n.fract() != 0.0 {
                return Err(cannot_send("a Float that isn't a whole number", ty));
            }
            // 2^63 is the first whole Float past the largest Int.
            if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&n) {
                return Err(cannot_send("a Float this large", ty));
            }
            send_int(n as i64, ty, out)
        }
        Type::FLOAT4 => {
            let narrow = n as f32;
            if narrow.is_infinite() && n.is_finite() {
                return Err(cannot_send("a Float this large", ty));
            }
            if narrow == 0.0 && n != 0.0 {
                return Err(cannot_send("a Float this small", ty));
            }
            narrow.to_sql(ty, out)
        }
        Type::FLOAT8 => n.to_sql(ty, out),
        // A Float is already rounded, so NUMERIC may round it past 28 decimals.
        // Refusing would fail a sum that ends in 1e-29 instead of zero.
        Type::NUMERIC => Decimal::from_str(&n.to_string())
            .map_err(|_| cannot_send("this Float", ty))?
            .to_sql(ty, out),
        _ if takes_text(ty) => send_text(n, ty, out),
        _ => Err(cannot_send("a Float", ty)),
    }
}

pub(super) fn send_bool(value: bool, ty: &Type, out: &mut BytesMut) -> Sent {
    match *ty {
        Type::BOOL => value.to_sql(ty, out),
        _ if takes_text(ty) => send_text(value, ty, out),
        _ => Err(cannot_send("a Bool", ty)),
    }
}

/// A Float written as text. Reading `1e500` gives infinity and `1e-500` zero,
/// which is not what it says.
pub(super) fn send_float_text(text: &str, ty: &Type, out: &mut BytesMut) -> Sent {
    let unreadable = |_| format!("Cannot coerce string \"{text}\" to FLOAT");
    // Read as what it becomes: rounding twice can end up somewhere else.
    let n = match *ty {
        Type::FLOAT4 => f64::from(text.parse::<f32>().map_err(unreadable)?),
        _ => text.parse::<f64>().map_err(unreadable)?,
    };
    let digits = text.split(['e', 'E']).next().unwrap_or(text);
    if n.is_infinite() && digits.contains(|c: char| c.is_ascii_digit()) {
        return Err(cannot_send("a number this large", ty));
    }
    if n == 0.0 && digits.contains(|c: char| ('1'..='9').contains(&c)) {
        return Err(cannot_send("a number this small", ty));
    }
    send_float(n, ty, out)
}

/// A NUMERIC that was read, as digits and an exponent. PostgreSQL's go far past
/// what `Decimal` holds, and reading `1e32` into one panics.
pub(super) struct Numeric(String);

impl Numeric {
    /// A Float, or text when it is too large for one.
    pub(super) fn into_value(self) -> Value {
        let written_out = self.0.ends_with(|c: char| c.is_ascii_digit());
        match self.0.parse::<f64>() {
            Ok(n) if n.is_finite() || !written_out => Value::Float(n),
            _ => Value::String(self.0),
        }
    }
}

impl<'a> FromSql<'a> for Numeric {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        let words: Vec<u16> = raw
            .as_chunks()
            .0
            .iter()
            .map(|word| u16::from_be_bytes(*word))
            .collect();
        let [count, weight, sign, _scale, groups @ ..] = &words[..] else {
            return Err("a NUMERIC is too short".into());
        };
        if groups.len() != usize::from(*count) {
            return Err("a NUMERIC has the wrong length".into());
        }
        let sign = match *sign {
            0x0000 => "",
            0x4000 => "-",
            0xC000 => return Ok(Self("NaN".into())),
            0xD000 => return Ok(Self("Infinity".into())),
            0xF000 => return Ok(Self("-Infinity".into())),
            _ => return Err("a NUMERIC has an unknown sign".into()),
        };
        // Groups of four digits. The first counts 10000^weight.
        let digits: String = groups.iter().map(|group| format!("{group:04}")).collect();
        let exponent = 4 * (i32::from(*weight as i16) + 1 - i32::from(*count));
        Ok(Self(match digits.trim_start_matches('0') {
            "" => "0".into(),
            digits => format!("{sign}{digits}e{exponent}"),
        }))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }
}

/// A number written as text, with every digit kept.
pub(super) fn send_numeric_text(text: &str, ty: &Type, out: &mut BytesMut) -> Sent {
    Decimal::from_str_exact(text)
        .map_err(|_| cannot_send("this text", ty))?
        .to_sql(ty, out)
}

#[cfg(test)]
mod tests {
    use super::super::value_to_sql_param;
    use super::*;

    fn sent(value: Value, ty: &Type) -> Result<BytesMut, String> {
        let mut out = BytesMut::new();
        value_to_sql_param(&value)
            .map_err(|e| e.to_string())?
            .to_sql(ty, &mut out)
            .map_err(|e| e.to_string())?;
        Ok(out)
    }

    fn arrives<T>(value: Value, ty: Type, expected: T)
    where
        T: for<'a> FromSql<'a> + PartialEq + std::fmt::Debug,
    {
        let bytes = sent(value, &ty).unwrap();
        assert_eq!(T::from_sql(&ty, &bytes).unwrap(), expected, "{ty}");
    }

    #[test]
    fn a_number_out_of_range_is_refused_not_rounded_to_zero_or_infinity() {
        let text = |t: &str| Value::String(t.into());
        for (value, ty) in [
            (Value::Float(1e-50), Type::FLOAT4),
            (Value::Float(1e50), Type::FLOAT4),
            (text("1e-50"), Type::FLOAT4),
            (text("1e500"), Type::FLOAT8),
            (text("-1e500"), Type::FLOAT4),
            (text("0.1e-500"), Type::FLOAT8),
        ] {
            let got = sent(value.clone(), &ty).unwrap_err();
            assert!(
                got.contains("this large") || got.contains("this small"),
                "{value}: {got}"
            );
        }
        arrives(Value::Float(0.0), Type::FLOAT4, 0f32);
        arrives(text("0e10"), Type::FLOAT8, 0f64);
        // Just inside the range of a REAL.
        let smallest = f32::from_bits(1);
        arrives(text("7.0064923216240855e-46"), Type::FLOAT4, smallest);
        arrives(text("3.4028235677973366e38"), Type::FLOAT4, f32::MAX);
        arrives(text("Infinity"), Type::FLOAT8, f64::INFINITY);
        arrives(text("-inf"), Type::FLOAT4, f32::NEG_INFINITY);
    }

    #[test]
    fn a_numeric_of_any_size_can_be_read() {
        let read = |words: &[u16]| {
            let raw: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
            Numeric::from_sql(&Type::NUMERIC, &raw).map(Numeric::into_value)
        };
        let minus_one = u16::MAX;
        for (words, expected) in [
            (&[0, 0, 0, 0][..], "0"),
            (&[1, 0, 0, 0, 1], "1"),
            (&[2, 0, 0x4000, 1, 12, 5000], "-12.5"),
            (&[1, minus_one, 0, 4, 1], "0.0001"),
            (&[1, 8, 0, 0, 1], &1e32.to_string()),
            (&[0, 0, 0xC000, 0], "NaN"),
            (&[0, 0, 0xF000, 0], &f64::NEG_INFINITY.to_string()),
        ] {
            let got = read(words).unwrap();
            assert!(matches!(got, Value::Float(_)), "{words:?}");
            assert_eq!(
                got.to_string(),
                Value::Float(expected.parse().unwrap()).to_string()
            );
        }
        let huge = read(&[1, 100, 0, 0, 12]).unwrap();
        assert!(matches!(huge, Value::String(text) if text == "12e400"));
        assert!(read(&[2, 0, 0, 0, 1]).is_err());
    }

    #[test]
    fn a_number_arrives_as_itself_in_every_numeric_type() {
        for value in [
            Value::Int(5),
            Value::Float(5.0),
            Value::some(Value::Int(5)),
            Value::ok(Value::Int(5)),
            Value::String("5".into()),
        ] {
            arrives(value.clone(), Type::INT2, 5i16);
            arrives(value.clone(), Type::INT4, 5i32);
            arrives(value.clone(), Type::INT8, 5i64);
            arrives(value.clone(), Type::FLOAT4, 5f32);
            arrives(value.clone(), Type::FLOAT8, 5f64);
            arrives(value.clone(), Type::NUMERIC, Decimal::from(5));
            arrives(value.clone(), Type::TEXT, "5".to_string());
            arrives(value, Type::JSONB, serde_json::json!(5));
        }
        arrives(Value::Float(2.5), Type::NUMERIC, Decimal::new(25, 1));
        arrives(Value::Float(1e-28), Type::NUMERIC, Decimal::new(1, 28));
        arrives(Value::Float(1e-29), Type::NUMERIC, Decimal::ZERO);
        arrives(Value::Float(2.5), Type::TEXT, "2.5".to_string());
        arrives(Value::Int(5_000_000_000), Type::FLOAT8, 5e9);
    }

    #[test]
    fn a_bool_arrives_as_itself() {
        arrives(Value::Bool(true), Type::BOOL, true);
        arrives(Value::Bool(true), Type::TEXT, "true".to_string());
        arrives(Value::Bool(false), Type::JSON, serde_json::json!(false));
    }

    #[test]
    fn a_value_that_does_not_fit_is_refused_without_showing_it() {
        let fraction = "a Float that isn't a whole number can't be sent as INT8";
        let text = Value::String("five".into());
        let list = Value::array(vec![Value::Int(1)]);
        for (value, ty, message) in [
            (
                Value::Int(40_000),
                Type::INT2,
                "an Int this large can't be sent as INT2",
            ),
            (
                Value::Int(1 << 40),
                Type::INT4,
                "an Int this large can't be sent as INT4",
            ),
            (Value::Float(2.5), Type::INT8, fraction),
            (Value::Float(f64::NAN), Type::INT8, fraction),
            (
                Value::Float(9.3e18),
                Type::INT8,
                "a Float this large can't be sent as INT8",
            ),
            (
                Value::Float(1e300),
                Type::FLOAT4,
                "a Float this large can't be sent as FLOAT4",
            ),
            (
                Value::Float(1e300),
                Type::NUMERIC,
                "this Float can't be sent as NUMERIC",
            ),
            (
                Value::Int(5),
                Type::TIMESTAMP,
                "an Int can't be sent as TIMESTAMP",
            ),
            (Value::Int(5), Type::BOOL, "an Int can't be sent as BOOL"),
            (
                Value::Float(5.0),
                Type::TIMESTAMPTZ,
                "a Float can't be sent as TIMESTAMPTZ",
            ),
            (
                Value::Bool(true),
                Type::INT4,
                "a Bool can't be sent as INT4",
            ),
            (text, Type::NUMERIC, "this text can't be sent as NUMERIC"),
            (list, Type::TEXT, "a list can't be sent as TEXT"),
        ] {
            assert_eq!(sent(value, &ty).unwrap_err(), message);
        }
    }

    #[test]
    fn each_item_of_a_list_is_sent_as_the_type_of_the_list() {
        let items = || {
            Value::array(vec![
                Value::some(Value::Int(1)),
                Value::none(),
                Value::Int(3),
            ])
        };
        arrives(items(), Type::INT4_ARRAY, vec![Some(1i32), None, Some(3)]);
        arrives(items(), Type::INT8_ARRAY, vec![Some(1i64), None, Some(3)]);
        let text = |s: &str| Some(s.to_string());
        arrives(items(), Type::TEXT_ARRAY, vec![text("1"), None, text("3")]);
        arrives(
            Value::array(vec![Value::Int(1), Value::Float(2.5)]),
            Type::FLOAT8_ARRAY,
            vec![1.0, 2.5],
        );
        arrives(Value::array(vec![]), Type::INT4_ARRAY, Vec::<i32>::new());
    }
}
