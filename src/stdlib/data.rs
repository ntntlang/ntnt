//! Reading optional application data without turning an error into a value.

use crate::error::IntentError;
use crate::interpreter::Value;
use std::collections::HashMap;

/// Validate the entire parameter list before either driver sends a statement.
pub(super) fn bind_parameters<'a, T>(
    params: impl IntoIterator<Item = &'a Value>,
    bind: impl Fn(&Value) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    params
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
            bind(value).map_err(|reason| format!("Parameter {} {reason}", index + 1))
        })
        .collect()
}

/// Only unwrap single-field constructors. Application enums can reuse these
/// names with different shapes and must reach ordinary validation.
pub(super) fn held(mut value: &Value) -> Result<&Value, &Value> {
    while let Value::EnumValue {
        enum_name,
        variant,
        values,
    } = value
    {
        match (enum_name.as_str(), variant.as_str(), values.as_slice()) {
            ("Option", "Some", [v]) | ("Result", "Ok", [v]) => value = v,
            ("Result", "Err", [e]) => return Err(e),
            _ => break,
        }
    }
    Ok(value)
}

/// A user-defined `Option::None(Int)` is not a request to delete a key.
pub(super) fn is_nothing(value: &Value) -> bool {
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

/// The three outcomes are a value, no value, and failure.
pub(super) fn unpack(value: &Value) -> Result<Option<&Value>, &Value> {
    let inner = held(value)?;
    Ok((!is_nothing(inner)).then_some(inner))
}

/// Apply at the configuration boundary, including errors raised after unpacking.
pub(super) fn with_private_settings<T>(
    read: impl FnOnce() -> crate::error::Result<T>,
) -> crate::error::Result<T> {
    read().map_err(IntentError::without_source)
}

/// Read a named setting without treating an Err as an omitted field. A failure
/// can hold credentials, so name only the field, never its value or error text.
pub(super) fn setting<'a>(
    fields: &'a HashMap<String, Value>,
    key: &str,
) -> crate::error::Result<Option<&'a Value>> {
    let Some(value) = fields.get(key) else {
        return Ok(None);
    };
    unpack(value)
        .map_err(|_| IntentError::type_error(format!("Setting '{key}' is an Err; handle it first")))
}

pub(super) fn text_setting(
    fields: &HashMap<String, Value>,
    key: &str,
) -> crate::error::Result<Option<String>> {
    match setting(fields, key)? {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(v) => Err(IntentError::type_error(format!(
            "Setting '{key}' must be a String, got {}",
            v.type_name()
        ))),
    }
}
