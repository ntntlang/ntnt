//! The data in a value that leaves NTNT, for a job, a store, a database or a file.
//!
//! `Some(x)` and `Ok(x)` leave as `x`, and `None` as nothing. An `Err` is
//! refused, because writing it down would turn a failure into data.

use crate::error::{IntentError, Result};
use crate::interpreter::Value;
use std::borrow::Cow;
use std::collections::HashMap;

/// What `Some` and `Ok` hold, or the value itself. `Err` gives back what an
/// `Err` holds. An app's own enum can use these names with other contents, and
/// is left alone.
pub(crate) fn held(mut value: &Value) -> std::result::Result<&Value, &Value> {
    while let Value::EnumValue {
        enum_name,
        variant,
        values,
    } = value
    {
        if values.len() > 1 {
            break;
        }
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
            enum_name,
            variant,
            values,
        } => enum_name == "Option" && variant == "None" && values.is_empty(),
        _ => false,
    }
}

/// How many lists and maps may be inside each other in a stored value. The
/// readers stop at 128, and a store adds one of its own.
const MAX_DEPTH: usize = 126;

/// The fields that make a map the handle of something open in this process, and
/// what to call it. A stored copy could close it or show its address.
fn handle(fields: &HashMap<String, Value>) -> Option<&'static str> {
    [
        ("_kv_store_id", "an open store"),
        ("_pg_connection_id", "a database connection"),
        ("_sqlite_connection_id", "a database connection"),
        ("_cache_id", "a cache"),
        ("_template_id", "a compiled template"),
    ]
    .into_iter()
    .find_map(|(field, what)| fields.contains_key(field).then_some(what))
}

/// The same value with only data in it, for something that stores JSON. `what`
/// names what was asked to store it.
pub(crate) fn plain_data<'a>(value: &'a Value, what: &str) -> Result<Cow<'a, Value>> {
    convert(value, 0).map_err(|refused| {
        let place = if refused.path.is_empty() {
            "this value".to_string()
        } else {
            // The path to something very deep is long.
            let path: String = refused.path.chars().take(80).collect();
            let more = if path.len() < refused.path.len() {
                "..."
            } else {
                ""
            };
            format!("\"{path}{more}\"")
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

fn convert(value: &Value, depth: usize) -> std::result::Result<Cow<'_, Value>, Refused> {
    let refuse = |reason: String| Refused {
        path: String::new(),
        reason,
    };
    let data = held(value).map_err(|e| {
        refuse(format!(
            "it is an Err ({e}). Handle the error first, for example with `otherwise`"
        ))
    })?;
    let nests = matches!(data, Value::Array(_) | Value::Map(_) | Value::Struct { .. });
    if nests && depth >= MAX_DEPTH {
        return Err(refuse(format!(
            "lists and maps can be at most {MAX_DEPTH} deep"
        )));
    }
    match data {
        Value::Map(fields) if handle(fields).is_some() => Err(refuse(format!(
            "it is {}, which only works in this process",
            handle(fields).unwrap_or_default()
        ))),
        Value::Float(n) if !n.is_finite() => Err(refuse(format!("JSON has no {n}"))),
        Value::Bool(_) | Value::Int(_) | Value::Float(_) | Value::String(_) => {
            Ok(Cow::Borrowed(data))
        }
        Value::Array(items) => {
            let items = items.dense_values().unwrap_or_default();
            let mut changed = Vec::new();
            for (i, item) in items.iter().enumerate() {
                let plain = convert(item, depth + 1).map_err(|r| r.under(&format!("[{i}]")))?;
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
                let plain = convert(item, depth + 1).map_err(|r| r.under(key))?;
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
            match data.and_then(|data| no_err_inside(data).map_err(|e| ("holds", e))) {
                Ok(data) => Ok(data),
                Err((how, e)) => Err(format!(
                    "Parameter {} {how} an Err ({e}). Handle the error before the query",
                    i + 1
                )),
            }
        })
        .collect()
}

fn no_err_inside(value: &Value) -> std::result::Result<&Value, &Value> {
    match value {
        Value::Array(items) => {
            for item in items.dense_values().unwrap_or_default() {
                no_err_inside(held(item)?)?;
            }
        }
        Value::Map(fields) | Value::Struct { fields, .. } => {
            for item in fields.values() {
                no_err_inside(held(item)?)?;
            }
        }
        _ => {}
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn an_enum_of_the_app_is_not_taken_for_a_standard_one() {
        let own = |enum_name: &str, variant: &str, values| Value::EnumValue {
            enum_name: enum_name.into(),
            variant: variant.into(),
            values,
        };
        let none = own("Option", "None", vec![Value::Int(42)]);
        assert!(!is_nothing(&none));
        let pair = own("Result", "Ok", vec![Value::Int(11), Value::Int(12)]);
        assert!(matches!(held(&pair), Ok(Value::EnumValue { .. })));
        for value in [none, pair] {
            assert!(plain_data(&value, "KV").is_err());
        }
    }

    #[test]
    fn a_handle_is_refused_without_showing_what_is_in_it() {
        let store = map(&[
            ("_kv_store_id", Value::Int(1)),
            ("url", Value::String("redis://:secret@host".into())),
        ]);
        let got = plain_data(&map(&[("s", Value::ok(store))]), "KV").unwrap_err();
        let got = got.to_string();
        assert!(
            got.contains("can't store \"s\": it is an open store"),
            "{got}"
        );
        assert!(!got.contains("secret"), "{got}");
    }

    #[test]
    fn what_is_too_deep_to_read_back_is_refused() {
        let nested = |depth| (0..depth).fold(Value::Int(1), |v, _| Value::array(vec![v]));
        assert!(plain_data(&nested(MAX_DEPTH), "KV").is_ok());
        let got = plain_data(&nested(MAX_DEPTH + 1), "KV").unwrap_err();
        let got = got.to_string();
        assert!(got.contains("at most 126 deep"), "{got}");
        assert!(got.len() < 200, "{got}");
    }

    #[test]
    fn a_query_refuses_an_error_wherever_it_is() {
        let down = Value::err(Value::String("down".into()));
        for value in [
            map(&[("name", down.clone())]),
            Value::ok(map(&[("name", down.clone())])),
            Value::array(vec![map(&[("a", Value::array(vec![down.clone()]))])]),
        ] {
            let got = query_params([&value]).unwrap_err();
            assert!(got.contains("Parameter 1 holds an Err (down)"), "{got}");
        }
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
