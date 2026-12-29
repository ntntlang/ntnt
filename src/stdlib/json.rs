//! std/json module - JSON parsing and stringification

use crate::config::{get_type_mode, type_warn_dedup, TypeMode};
use crate::error::IntentError;
use crate::interpreter::Value;
use crate::stdlib::body_values;
use serde::de::{DeserializeSeed, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;

/// Parse JSON text straight into an ntnt value.
///
/// Building a `serde_json::Value` first would hold a second tree while the
/// ntnt one is made. The result must equal `json_to_intent_value` of that tree.
pub(crate) fn parse_json_text(text: &str) -> serde_json::Result<Value> {
    parse_json_values(text, usize::MAX)
}

/// [`parse_json_text`] for text an application passes in, which can be the
/// current request's body and then holds only so many values. Data the runtime
/// loads itself, such as a stored KV value, must not use this.
pub(crate) fn parse_app_json(text: &str) -> serde_json::Result<Value> {
    parse_json_values(text, body_values::limit_for(text))
}

fn parse_json_values(text: &str, max_values: usize) -> serde_json::Result<Value> {
    let remaining = Cell::new(max_values);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let value = JsonValue(&remaining).deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(value)
}

/// Reads one JSON value and those inside it, counting down the values left.
#[derive(Clone, Copy)]
struct JsonValue<'a>(&'a Cell<usize>);

impl<'de> DeserializeSeed<'de> for JsonValue<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        let Some(remaining) = self.0.get().checked_sub(1) else {
            return Err(D::Error::custom(body_values::refuse("JSON values")));
        };
        self.0.set(remaining);
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for JsonValue<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::none())
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Int(value))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(i64::try_from(value).map_or(Value::Float(value as f64), Value::Int))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(Value::Float(value))
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = items.next_element_seed(self)? {
            values.push(value);
        }
        // A Vec starts with room for four values, which many short arrays
        // would each keep.
        values.shrink_to_fit();
        Ok(Value::array(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Value, A::Error> {
        let mut map = HashMap::new();
        while let Some(key) = entries.next_key::<String>()? {
            let value = entries.next_value_seed(self)?;
            map.insert(key, value);
        }
        Ok(Value::Map(map))
    }
}

/// Convert JSON value to Intent Value
pub fn json_to_intent_value(json: &serde_json::Value) -> Value {
    match json {
        serde_json::Value::Null => Value::none(),
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else if let Some(f) = n.as_f64() {
                Value::Float(f)
            } else {
                Value::Unit
            }
        }
        serde_json::Value::String(s) => Value::String(s.clone()),
        serde_json::Value::Array(arr) => {
            Value::Array(arr.iter().map(json_to_intent_value).collect())
        }
        serde_json::Value::Object(obj) => {
            let mut map = HashMap::new();
            for (k, v) in obj {
                map.insert(k.clone(), json_to_intent_value(v));
            }
            Value::Map(map)
        }
    }
}

/// Secret handling policy for JSON conversion.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SecretSerialization {
    Redact,
    Reject,
    Expose,
}

/// Convert an ntnt value to JSON while redacting any direct or nested secrets.
///
/// This compatibility helper is safe for diagnostics and internal metadata, but
/// public serialization boundaries should use [`intent_value_to_json_reject`].
pub fn intent_value_to_json(value: &Value) -> serde_json::Value {
    intent_value_to_json_with_policy(value, SecretSerialization::Redact)
        .unwrap_or_else(|_| serde_json::Value::String(crate::secret::REDACTED_SECRET.to_string()))
}

/// Convert an ntnt value to public JSON, rejecting direct or nested secrets.
pub fn intent_value_to_json_reject(value: &Value) -> crate::error::Result<serde_json::Value> {
    intent_value_to_json_with_policy(value, SecretSerialization::Reject)
}

/// Convert outbound HTTP request JSON, exposing secret leaves only at this audited sink.
pub(crate) fn intent_value_to_json_expose(
    value: &Value,
) -> crate::error::Result<serde_json::Value> {
    intent_value_to_json_with_policy(value, SecretSerialization::Expose)
}

pub(crate) fn reject_runtime_authority(value: &Value) -> crate::error::Result<()> {
    match value {
        Value::ProbeHandle(_) => Err(IntentError::type_error(
            "ProbeHandle cannot be serialized to JSON",
        )),
        Value::TcpListener(_) | Value::TcpStream(_) | Value::TcpReader(_) => Err(
            IntentError::type_error("TCP handles cannot be serialized to JSON"),
        ),
        Value::TempFile(_) | Value::TempDir(_) => Err(IntentError::type_error(
            "Temporary handles cannot be serialized to JSON",
        )),
        Value::WebSocket(_) => Err(IntentError::type_error(
            "WebSocket values cannot be serialized to JSON",
        )),
        Value::Array(values) => values
            .dense_values()
            .unwrap_or_default()
            .iter()
            .try_for_each(reject_runtime_authority),
        Value::EnumValue { values, .. } => values.iter().try_for_each(reject_runtime_authority),
        Value::Map(values) | Value::Struct { fields: values, .. } => {
            values.values().try_for_each(reject_runtime_authority)
        }
        Value::Return(value) => reject_runtime_authority(value),
        _ => Ok(()),
    }
}

fn intent_value_to_json_with_policy(
    value: &Value,
    policy: SecretSerialization,
) -> crate::error::Result<serde_json::Value> {
    reject_runtime_authority(value)?;
    convert_json(value, policy)
}

fn convert_json(
    value: &Value,
    policy: SecretSerialization,
) -> crate::error::Result<serde_json::Value> {
    if policy == SecretSerialization::Reject && value.contains_secret() {
        return Err(IntentError::type_error(
            "Secret values cannot be serialized to public JSON".to_string(),
        ));
    }

    Ok(match value {
        Value::ProbeHandle(_) => return Err(IntentError::type_error("ProbeHandle cannot be serialized to JSON")),
        Value::TcpListener(_) | Value::TcpStream(_) | Value::TcpReader(_) => return Err(IntentError::type_error("TCP handles cannot be serialized to JSON")),
        Value::TempFile(_) | Value::TempDir(_) => return Err(IntentError::type_error("Temporary handles cannot be serialized to JSON")),
        Value::Unit => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int(i) => serde_json::Value::Number(serde_json::Number::from(*i)),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::Secret(secret) => match policy {
            SecretSerialization::Redact => {
                serde_json::Value::String(crate::secret::REDACTED_SECRET.to_string())
            }
            SecretSerialization::Expose => {
                serde_json::Value::String(secret.expose().to_string())
            }
            SecretSerialization::Reject => unreachable!("rejected before conversion"),
        },
        Value::Array(arr) => serde_json::Value::Array(
            arr.iter()
                .map(|item| convert_json(item, policy))
                .collect::<crate::error::Result<Vec<_>>>()?,
        ),
        Value::Map(map) => {
            let obj: serde_json::Map<String, serde_json::Value> = map
                .iter()
                .map(|(key, item)| {
                    convert_json(item, policy)
                        .map(|converted| (key.clone(), converted))
                })
                .collect::<crate::error::Result<_>>()?;
            serde_json::Value::Object(obj)
        }
        Value::Struct { fields, .. } => {
            let obj: serde_json::Map<String, serde_json::Value> = fields
                .iter()
                .map(|(key, item)| {
                    convert_json(item, policy)
                        .map(|converted| (key.clone(), converted))
                })
                .collect::<crate::error::Result<_>>()?;
            serde_json::Value::Object(obj)
        }
        Value::EnumValue {
            enum_name,
            variant,
            values,
        } if enum_name == "Option" => match variant.as_str() {
            "None" => serde_json::Value::Null,
            "Some" => match values.first() {
                Some(inner) => convert_json(inner, policy)?,
                None => serde_json::Value::Null,
            },
            _ => serde_json::Value::String(value.to_string()),
        },
        Value::EnumValue {
            enum_name,
            variant,
            values,
        } if enum_name == "Result" && variant == "Ok" => match values.first() {
            Some(inner) => convert_json(inner, policy)?,
            None => serde_json::Value::Null,
        },
        other if policy == SecretSerialization::Expose && other.contains_secret() => {
            return Err(IntentError::type_error(
                "Secret values in outbound JSON must be leaves inside maps, arrays, structs, Option or Ok"
                    .to_string(),
            ))
        }
        Value::EnumValue {
            enum_name, variant, ..
        } if enum_name == "Result" && variant == "Err" => {
            // Not refused in strict mode: nothing is lost, and apps turn a whole
            // result into text on purpose, to check what an error gives away.
            if get_type_mode() != TypeMode::Forgiving {
                // Without the error itself, which may not belong in a log.
                type_warn_dedup(
                    "json:err",
                    "JSON holds an Err as text. Handle the error before writing JSON.",
                );
            }
            serde_json::Value::String(value.to_string())
        }
        // For other types, preserve the existing string representation.
        _ => serde_json::Value::String(value.to_string()),
    })
}

/// Initialize the std/json module
pub fn init() -> HashMap<String, Value> {
    let mut module: HashMap<String, Value> = HashMap::new();

    // @ntnt parse_json
    // @module std/json
    // @module_description JSON parsing and serialization
    // @signature parse_json(json_str: String) -> Result<Any, String>
    // Parses a JSON string into a value.
    //
    // Returns Ok with the parsed value on success, or Err with a descriptive
    // parse error message. Supports all JSON types: objects become Maps,
    // arrays become Arrays, numbers become Int or Float, and null becomes None.
    // @param json_str The JSON string to parse, or None/Unit (returns Err gracefully)
    // @returns Result containing the parsed value or an error message
    // @see_also stringify, stringify_pretty
    // @since v0.1.0
    // @tags #pure
    // @example parse_json("{\"key\": \"value\"}") => Ok(map { "key": "value" }) ~ "Parse JSON object"
    // @example parse_json("null") => Ok(None) ~ "JSON null becomes None"
    // @example parse_json(None) => Err("...None/null...") ~ "None input returns Err, not thrown error"
    // @error TypeError ~ "parse_json() requires a JSON string" fix: "Pass a string argument"
    // @gotcha JSON null is parsed as None (not Unit), enabling round-trip with stringify(None) → "null"
    module.insert(
        "parse_json".to_string(),
        Value::NativeFunction {
            name: "parse_json".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| match &args[0] {
                Value::String(json_str) => match parse_app_json(json_str) {
                    Ok(value) => Ok(Value::ok(value)),
                    Err(e) => Ok(Value::err(Value::String(e.to_string()))),
                },
                // Missing KV value or ntnt None: return Err instead of throwing.
                // Internal Rust helper kv::kv_get() yields Value::Unit on missing key,
                // while the public std/kv get() API exposes missing keys as Option::None (Value::none()).
                Value::Unit => Ok(Value::err(Value::String(
                    "parse_json(): input is None/null — did you check for a missing key?"
                        .to_string(),
                ))),
                Value::EnumValue {
                    enum_name, variant, ..
                } if enum_name == "Option" && variant == "None" => Ok(Value::err(Value::String(
                    "parse_json(): input is None/null — did you check for a missing key?"
                        .to_string(),
                ))),
                _ => Err(IntentError::type_error(
                    "parse_json() requires a JSON string".to_string(),
                )),
            },
        },
    );

    // @ntnt stringify
    // @module std/json
    // @signature stringify(value: Any) -> String
    // Converts a value to a compact JSON string.
    //
    // Maps, arrays, strings, numbers, booleans, and Unit are serialized to
    // their JSON equivalents. Structs are serialized as JSON objects.
    // Some(v) and Ok(v) become v, and None becomes null. An Err becomes its text
    // with a warning.
    // @param value The value to serialize
    // @returns Compact JSON string with no extra whitespace
    // @see_also stringify_pretty, parse_json
    // @since v0.1.0
    // @tags #pure, #deterministic
    // @example stringify(map { "key": "value" }) => "{\"key\":\"value\"}" ~ "Compact JSON"
    // @example stringify(None) => "null" ~ "None serializes to null"
    // @example stringify(Some(42)) => "42" ~ "Some unwraps to inner value"
    // @gotcha Both None and Unit serialize to JSON null
    module.insert(
        "stringify".to_string(),
        Value::NativeFunction {
            name: "stringify".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                let json_val = intent_value_to_json_reject(&args[0])?;
                Ok(Value::String(json_val.to_string()))
            },
        },
    );

    // @ntnt stringify_pretty
    // @module std/json
    // @signature stringify_pretty(value: Any) -> String
    // Converts a value to a pretty-printed JSON string with indentation.
    //
    // Behaves identically to stringify() but formats the output with newlines
    // and 2-space indentation for readability. None becomes null, Some(v) becomes v.
    // @param value The value to serialize
    // @returns Indented JSON string for human readability
    // @see_also stringify, parse_json
    // @since v0.1.0
    // @tags #pure, #deterministic
    // @example stringify_pretty(map { "a": 1 }) ~ "Pretty-printed with newlines and indentation"
    module.insert(
        "stringify_pretty".to_string(),
        Value::NativeFunction {
            name: "stringify_pretty".to_string(),
            arity: 1,
            max_arity: 1,
            requires: None,
            func: |args| {
                let json_val = intent_value_to_json_reject(&args[0])?;
                match serde_json::to_string_pretty(&json_val) {
                    Ok(s) => Ok(Value::String(s)),
                    Err(e) => Ok(Value::String(format!("{{\"error\": \"{}\"}}", e))),
                }
            },
        },
    );

    module
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get_fn(
        module: &HashMap<String, Value>,
        name: &str,
    ) -> fn(&[Value]) -> crate::error::Result<Value> {
        match module.get(name) {
            Some(Value::NativeFunction { func, .. }) => *func,
            _ => panic!("Function {} not found", name),
        }
    }

    /// Text form with sorted keys and exact float bits, for comparing values.
    fn exact(value: &Value) -> String {
        match value {
            Value::Float(f) => format!("f{:x}", f.to_bits()),
            Value::Array(items) => {
                let items: Vec<_> = items.iter().map(exact).collect();
                format!("[{}]", items.join(","))
            }
            Value::Map(map) => {
                let mut entries: Vec<_> = map
                    .iter()
                    .map(|(key, value)| format!("{key:?}:{}", exact(value)))
                    .collect();
                entries.sort();
                format!("{{{}}}", entries.join(","))
            }
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn direct_parsing_matches_the_serde_json_tree() {
        let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let (deepest, too_deep) = (nested(127), nested(128));
        for text in [
            "null",
            "true",
            r#" {"a":null,"b":[1,2.5,"x",false,{}],"c":{"d":[[]]}} "#,
            r#"{"same":1,"same":{"last":"wins"}}"#,
            r#"{"":0}"#,
            r#""\u00e9\ud83d\ude00\n""#,
            "[0,-0,-0.0,1e3,0.1,1e-400,123456789012345678901234567890]",
            "[9223372036854775807,9223372036854775808,18446744073709551615,-9223372036854775808,-9223372036854775809]",
            &deepest,
            // Refused, with the same message.
            &too_deep,
            "",
            "1e999",
            "[1,]",
            r#"{"a" 1}"#,
            r#"{1:2}"#,
            r#""\ud83d""#,
            "[1] 2",
            "nul",
        ] {
            let tree = serde_json::from_str::<serde_json::Value>(text)
                .map(|json| exact(&json_to_intent_value(&json)))
                .map_err(|e| e.to_string());
            let direct = parse_json_text(text)
                .map(|value| exact(&value))
                .map_err(|e| e.to_string());
            assert_eq!(direct, tree, "{text}");
        }
    }

    #[test]
    fn test_parse_json_unit_returns_err() {
        let module = init();
        let parse = get_fn(&module, "parse_json");
        let result = parse(&[Value::Unit]).unwrap();
        // Should be Err variant, not a thrown error
        match result {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant, "Err");
                match &values[0] {
                    Value::String(s) => {
                        assert!(s.contains("None/null"), "Error should mention None: {}", s)
                    }
                    _ => panic!("Expected string error message"),
                }
            }
            _ => panic!("Expected Err result, got {:?}", result),
        }
    }

    #[test]
    fn test_parse_json_valid_object() {
        let module = init();
        let parse = get_fn(&module, "parse_json");
        let result = parse(&[Value::String(r#"{"key":"value"}"#.to_string())]).unwrap();
        match result {
            Value::EnumValue { variant, .. } => assert_eq!(variant, "Ok"),
            _ => panic!("Expected Ok result"),
        }
    }

    #[test]
    fn test_parse_json_invalid_throws_err_variant() {
        let module = init();
        let parse = get_fn(&module, "parse_json");
        let result = parse(&[Value::String("not json".to_string())]).unwrap();
        match result {
            Value::EnumValue { variant, .. } => assert_eq!(variant, "Err"),
            _ => panic!("Expected Err result"),
        }
    }

    #[test]
    fn test_parse_json_option_none_returns_err() {
        let module = init();
        let parse = get_fn(&module, "parse_json");
        // ntnt's None literal is Value::none() = EnumValue(Option, None)
        let result = parse(&[Value::none()]).unwrap();
        match result {
            Value::EnumValue {
                variant, values, ..
            } => {
                assert_eq!(variant, "Err");
                match &values[0] {
                    Value::String(s) => {
                        assert!(s.contains("None/null"), "Error should mention None: {}", s)
                    }
                    _ => panic!("Expected string error message"),
                }
            }
            _ => panic!("Expected Err result, got {:?}", result),
        }
    }

    #[test]
    fn test_parse_json_non_string_throws_type_error() {
        let module = init();
        let parse = get_fn(&module, "parse_json");
        let result = parse(&[Value::Int(42)]);
        assert!(
            result.is_err(),
            "Non-string non-None should throw TypeError"
        );
    }
}
