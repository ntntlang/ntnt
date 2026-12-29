//! The data in a value that leaves NTNT, for a job, a store, a database or a file.
//!
//! `Some(x)` and `Ok(x)` leave as `x`, and `None` as nothing. An `Err` is
//! refused, because writing it down would turn a failure into data.

use crate::error::{IntentError, Result};
use crate::interpreter::Value;
use std::borrow::Cow;

/// What `Some` and `Ok` hold, or the value itself. `Err` gives back what an
/// `Err` holds.
pub(crate) fn held(mut value: &Value) -> std::result::Result<&Value, &Value> {
    while let Value::EnumValue {
        enum_name,
        variant,
        values,
    } = value
    {
        let inner = values.first().unwrap_or(&Value::Unit);
        match (enum_name.as_str(), variant.as_str()) {
            ("Option", "Some") | ("Result", "Ok") => value = inner,
            ("Result", "Err") => return Err(inner),
            _ => break,
        }
    }
    Ok(value)
}

/// `None` or `()`, the two ways to have no value.
pub(crate) fn is_nothing(value: &Value) -> bool {
    match value {
        Value::Unit => true,
        Value::EnumValue {
            enum_name, variant, ..
        } => enum_name == "Option" && variant == "None",
        _ => false,
    }
}

/// The same value with only data in it, for something that stores JSON. `what`
/// names what was asked to store it.
pub(crate) fn plain_data<'a>(value: &'a Value, what: &str) -> Result<Cow<'a, Value>> {
    convert(value).map_err(|refused| {
        let place = if refused.path.is_empty() {
            "this value".to_string()
        } else {
            format!("\"{}\"", refused.path)
        };
        IntentError::type_error(format!("{what} can't store {place}: {}", refused.reason))
    })
}

struct Refused {
    path: String,
    reason: String,
}

impl Refused {
    fn under(mut self, step: &str) -> Self {
        let dot = if self.path.is_empty() || self.path.starts_with('[') {
            ""
        } else {
            "."
        };
        self.path = format!("{step}{dot}{}", self.path);
        self
    }
}

fn convert(value: &Value) -> std::result::Result<Cow<'_, Value>, Refused> {
    let refuse = |reason: String| Refused {
        path: String::new(),
        reason,
    };
    let data = held(value).map_err(|e| {
        refuse(format!(
            "it is an Err ({e}). Handle the error first, for example with `otherwise`"
        ))
    })?;
    match data {
        Value::Float(n) if !n.is_finite() => Err(refuse(format!("JSON has no {n}"))),
        Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::String(_) => {
            Ok(Cow::Borrowed(data))
        }
        Value::Array(items) => {
            let items = items.dense_values().unwrap_or_default();
            let mut changed = Vec::new();
            for (i, item) in items.iter().enumerate() {
                let plain = convert(item).map_err(|r| r.under(&format!("[{i}]")))?;
                if !std::ptr::eq(plain.as_ref(), item) {
                    changed.push((i, plain.into_owned()));
                }
            }
            if changed.is_empty() {
                return Ok(Cow::Borrowed(data));
            }
            let mut items = items.to_vec();
            for (i, plain) in changed {
                items[i] = plain;
            }
            Ok(Cow::Owned(Value::array(items)))
        }
        Value::Map(fields) | Value::Struct { fields, .. } => {
            let mut changed = Vec::new();
            for (key, item) in fields {
                let plain = convert(item).map_err(|r| r.under(key))?;
                if !std::ptr::eq(plain.as_ref(), item) {
                    changed.push((key, plain.into_owned()));
                }
            }
            if changed.is_empty() && matches!(data, Value::Map(_)) {
                return Ok(Cow::Borrowed(data));
            }
            let mut fields = fields.clone();
            for (key, plain) in changed {
                fields.insert(key.clone(), plain);
            }
            Ok(Cow::Owned(Value::Map(fields)))
        }
        nothing if is_nothing(nothing) => Ok(Cow::Borrowed(data)),
        other => Err(refuse(format!("{} is not data", other.type_name()))),
    }
}

/// The data in each parameter of a query, or why one can't be sent.
pub(crate) fn query_params<'a>(
    params: impl IntoIterator<Item = &'a Value>,
) -> std::result::Result<Vec<&'a Value>, String> {
    params
        .into_iter()
        .enumerate()
        .map(|(i, value)| {
            let data = held(value).map_err(|e| ("is", e));
            match data.and_then(|data| no_err_in_list(data).map_err(|e| ("holds", e))) {
                Ok(data) => Ok(data),
                Err((how, e)) => Err(format!(
                    "Parameter {} {how} an Err ({e}). Handle the error before the query",
                    i + 1
                )),
            }
        })
        .collect()
}

fn no_err_in_list(value: &Value) -> std::result::Result<&Value, &Value> {
    if let Value::Array(items) = value {
        for item in items.dense_values().unwrap_or_default() {
            no_err_in_list(held(item)?)?;
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn map(fields: &[(&str, Value)]) -> Value {
        Value::Map(
            fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn some_and_ok_give_what_they_hold_at_any_depth() {
        let value = map(&[(
            "people",
            Value::array(vec![
                Value::some(map(&[("name", Value::ok(Value::some(Value::Int(1))))])),
                Value::none(),
            ]),
        )]);
        let plain = plain_data(&value, "KV").unwrap();
        assert_eq!(plain.to_string(), "{ people: [{ name: 1 }, none] }");
        let Value::Map(fields) = plain.as_ref() else {
            panic!("a map stays a map")
        };
        let Value::Array(people) = &fields["people"] else {
            panic!("a list stays a list")
        };
        assert!(matches!(people.dense_values().unwrap()[0], Value::Map(_)));
    }

    #[test]
    fn plain_values_are_not_copied() {
        let value = map(&[("n", Value::array(vec![Value::Int(1), Value::none()]))]);
        assert!(matches!(
            plain_data(&value, "KV").unwrap(),
            Cow::Borrowed(v) if std::ptr::eq(v, &value)
        ));
    }

    #[test]
    fn a_struct_is_stored_as_its_fields() {
        let value = Value::Struct {
            name: "Point".into(),
            fields: HashMap::from([("x".to_string(), Value::some(Value::Int(2)))]),
        };
        assert!(matches!(plain_data(&value, "KV").unwrap().as_ref(),
            Value::Map(m) if matches!(m["x"], Value::Int(2))));
    }

    #[test]
    fn what_cannot_be_stored_is_named() {
        let err = |v| Value::err(Value::String(v));
        for (value, message) in [
            (
                err("down".into()),
                "Jobs can't store this value: it is an Err (down)",
            ),
            (
                map(&[(
                    "to",
                    Value::array(vec![Value::Int(1), map(&[("a", err("down".into()))])]),
                )]),
                "Jobs can't store \"to[1].a\": it is an Err (down)",
            ),
            (
                map(&[(
                    "r",
                    Value::Range {
                        start: 0,
                        end: 2,
                        inclusive: false,
                    },
                )]),
                "Jobs can't store \"r\": Range is not data",
            ),
            (
                map(&[("n", Value::some(Value::Float(f64::NAN)))]),
                "Jobs can't store \"n\": JSON has no NaN",
            ),
        ] {
            let got = plain_data(&value, "Jobs").unwrap_err().to_string();
            assert!(got.contains(message), "{got}");
        }
    }
}
