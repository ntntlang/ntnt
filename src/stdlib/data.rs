//! Reading optional application data without turning an error into a value.

use crate::interpreter::Value;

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

/// The three outcomes are a value, no value, and failure. Match the complete
/// constructor: an application enum called `Option` may have a `None(Int)`.
pub(super) fn unpack(mut value: &Value) -> Result<Option<&Value>, &Value> {
    loop {
        match value {
            Value::Unit => return Ok(None),
            Value::EnumValue {
                enum_name,
                variant,
                values,
            } => match (enum_name.as_str(), variant.as_str(), values.as_slice()) {
                ("Option", "Some", [v]) | ("Result", "Ok", [v]) => value = v,
                ("Option", "None", []) => return Ok(None),
                ("Result", "Err", [e]) => return Err(e),
                _ => return Ok(Some(value)),
            },
            _ => return Ok(Some(value)),
        }
    }
}
