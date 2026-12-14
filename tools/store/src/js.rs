//! JavaScript's string conversions of JSON values, where the old messages
//! interpolated them: `${v}` in a template literal and `[…].join()`.

use crate::util::json;
use serde_json::Value;

/// `${v}` (absent is "undefined").
pub fn tl(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a.iter().map(|x| jn(Some(x))).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(other) => json(other),
    }
}

/// An element as `Array.prototype.join` writes it (null and absent are empty).
pub fn jn(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        other => tl(other),
    }
}

/// `list.map(f).join(sep)` over a JSON array (absent or not an array: empty).
pub fn join_map(v: Option<&Value>, sep: &str, f: impl Fn(&Value) -> String) -> String {
    arr(v).iter().map(f).collect::<Vec<_>>().join(sep)
}

/// The elements of a JSON array, or none.
pub fn arr(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

/// `a.includes(x)` for a JSON array and a value.
pub fn includes(list: Option<&Value>, x: &Value) -> bool {
    arr(list).contains(x)
}
