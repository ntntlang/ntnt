//! PostgreSQL NUMERIC has a much larger range than Rust's fixed-size Decimal.
//! Read its base-10,000 digits directly. Let the standard decimal parser round
//! once to an NTNT Float, without first squeezing the number into 96 bits.
use crate::interpreter::Value;
use std::fmt::Write;
use tokio_postgres::types::{FromSql, Type};

pub(super) struct Numeric(pub Value);

impl<'a> FromSql<'a> for Numeric {
    fn accepts(ty: &Type) -> bool {
        *ty == Type::NUMERIC
    }

    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let [a, b, c, d, e, f, _, _, digits @ ..] = raw else {
            return Err("missing NUMERIC header".into());
        };
        let count = u16::from_be_bytes([*a, *b]);
        let weight = i16::from_be_bytes([*c, *d]);
        let (groups, extra) = digits.as_chunks::<2>();
        if !extra.is_empty() || groups.len() != usize::from(count) {
            return Err("incomplete NUMERIC digits".into());
        }
        let mut text = match u16::from_be_bytes([*e, *f]) {
            0x0000 => String::new(),
            0x4000 => String::from("-"),
            0xc000 => return Ok(Self(Value::String("NaN".into()))),
            0xd000 => return Ok(Self(Value::String("Infinity".into()))),
            0xf000 => return Ok(Self(Value::String("-Infinity".into()))),
            _ => return Err("invalid NUMERIC sign".into()),
        };
        if count == 0 {
            return Ok(Self(Value::Float(0.0)));
        }
        for (i, &pair) in groups.iter().enumerate() {
            let group = u16::from_be_bytes(pair);
            if group > 9999 {
                return Err("invalid NUMERIC digit".into());
            }
            if i == 0 {
                write!(text, "{group}")?;
            } else {
                write!(text, "{group:04}")?;
            }
        }
        // The first group has weight `weight`, each following group one less.
        let mut exponent = 4 * (i32::from(weight) + 1 - i32::from(count));
        // Padding the last group to four digits can otherwise push a text
        // round trip beyond PostgreSQL's maximum fractional scale.
        while text.ends_with('0') {
            text.pop();
            exponent += 1;
        }
        write!(text, "e{exponent}")?;
        let rounded = text.parse::<f64>()?;
        // Keep a nonzero number outside the Float range rather than returning
        // zero or infinity. PostgreSQL uses a zero digit count for exact zero.
        Ok(Self(if rounded.is_finite() && rounded != 0.0 {
            Value::Float(rounded)
        } else {
            Value::String(text)
        }))
    }
}
