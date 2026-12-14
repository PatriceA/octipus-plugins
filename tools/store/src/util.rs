//! What the JavaScript tooling got from the language: JSON.stringify,
//! UTF-16 string lengths, Date, sha256, Node's error messages.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

pub use anyhow::{anyhow, bail, Result};

pub type Obj = Map<String, Value>;

/// `s.length` in JavaScript (UTF-16 code units).
pub fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(0, n)` in JavaScript, never splitting a character.
pub fn js_slice(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > n {
            return &s[..i];
        }
    }
    s
}

/// `String(s).length > n ? `${slice}…` : s`.
pub fn cap(s: &str, n: usize) -> String {
    if js_len(s) > n {
        format!("{}…", js_slice(s, n))
    } else {
        s.to_string()
    }
}

/// `JSON.stringify(v)`.
pub fn json(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// `JSON.stringify(v ?? null)` for an optional value.
pub fn json_opt(v: Option<&Value>) -> String {
    v.map(json).unwrap_or_else(|| "null".into())
}

/// `JSON.stringify(v, null, 2)`.
pub fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

/// `JSON.stringify(v, null, 2) + "\n"`.
pub fn pretty_nl(v: &Value) -> String {
    format!("{}\n", pretty(v))
}

/// `JSON.stringify(s)` of a string.
pub fn jstr(s: &str) -> String {
    json(&Value::String(s.to_string()))
}

/// JSON with sorted object keys, so equal values compare equal (`stableStringify`).
pub fn stable(v: Option<&Value>) -> String {
    match v {
        Some(Value::Array(a)) => format!("[{}]", a.iter().map(|x| stable(Some(x))).collect::<Vec<_>>().join(",")),
        Some(Value::Object(o)) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            format!("{{{}}}", keys.iter().map(|k| format!("{}:{}", jstr(k), stable(o.get(*k)))).collect::<Vec<_>>().join(","))
        }
        other => json_opt(other),
    }
}

/// Parse JSON text, as `JSON.parse`, with the message naming `what`.
pub fn parse_json(text: &str, what: &str) -> Result<Value> {
    serde_json::from_str(text).map_err(|e| anyhow!("{what}: {e}"))
}

pub fn is_obj(v: &Value) -> bool {
    v.is_object()
}

/// `Object.keys(o).join(',')`, or '' for anything but an object.
pub fn keys_joined(v: &Value) -> String {
    v.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default()
}

/// `Object.keys(o).sort().join(',')`.
pub fn sorted_keys(v: &Value) -> String {
    let mut k: Vec<String> = v.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    k.sort();
    k.join(",")
}

/// `Number.isSafeInteger(v)`: the integer, or None.
pub fn safe_int(v: &Value) -> Option<i64> {
    const MAX: i64 = (1 << 53) - 1;
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                (i.abs() <= MAX).then_some(i)
            } else if let Some(f) = n.as_f64() {
                (f.fract() == 0.0 && f.abs() <= MAX as f64).then_some(f as i64)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `v` as a string, or None.
pub fn s(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
}

/// The value of a JavaScript `a ?? b` chain over JSON: absent or null.
pub fn nullish(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null))
}

/// JavaScript truthiness of a JSON value (absent is falsy).
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

pub fn sha256_hex(b: &[u8]) -> String {
    let d = Sha256::digest(b);
    d.iter().map(|x| format!("{x:02x}")).collect()
}

// ------------------------------------------------------------ time

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `new Date(ms).toISOString()`.
pub fn iso_ms(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z", rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000)
}

/// `toISOString()` without the milliseconds: `…:SSZ`.
pub fn iso(ms: i64) -> String {
    let t = iso_ms(ms);
    format!("{}Z", &t[..19])
}

/// `Date.parse` of an ISO UTC time (`YYYY-MM-DDTHH:MM:SS[.sss]Z`), or None.
pub fn parse_iso(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || !s.ends_with('Z') || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = s.get(r)?;
        t.bytes().all(|c| c.is_ascii_digit()).then(|| t.parse().ok())?
    };
    let (y, mo, d, h, mi, se) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    let ms = match &s[19..s.len() - 1] {
        "" => 0,
        f if f.starts_with('.') && f.len() > 1 && f[1..].bytes().all(|c| c.is_ascii_digit()) => {
            let mut x = f[1..].to_string();
            x.truncate(3);
            while x.len() < 3 {
                x.push('0');
            }
            x.parse().ok()?
        }
        _ => return None,
    };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let dim = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if !(1..=12).contains(&mo) || d < 1 || d > dim[(mo - 1) as usize] || h > 24 || mi > 59 || se > 59 || (h == 24 && (mi, se, ms) != (0, 0, 0)) {
        return None;
    }
    Some((days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se) * 1000 + ms)
}

// ------------------------------------------------------------ Node's error messages

/// An io error as Node words it: `EEXIST: file already exists, open '<path>'`.
pub fn node_err(e: &std::io::Error, syscall: &str, path: &std::path::Path) -> anyhow::Error {
    let (code, text) = match e.raw_os_error() {
        Some(libc::EEXIST) => ("EEXIST", "file already exists"),
        Some(libc::ENOENT) => ("ENOENT", "no such file or directory"),
        Some(libc::ELOOP) => ("ELOOP", "too many symbolic links encountered"),
        Some(libc::EACCES) => ("EACCES", "permission denied"),
        Some(libc::ENOTDIR) => ("ENOTDIR", "not a directory"),
        Some(libc::EISDIR) => ("EISDIR", "illegal operation on a directory"),
        Some(libc::ENOTEMPTY) => ("ENOTEMPTY", "directory not empty"),
        _ => return anyhow!("{e}, {syscall} '{}'", path.display()),
    };
    anyhow!("{code}: {text}, {syscall} '{}'", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_round_trips() {
        let t = parse_iso("2026-11-10T12:00:00Z").unwrap();
        assert_eq!(iso(t), "2026-11-10T12:00:00Z");
        assert_eq!(iso(t + 60 * 86_400_000), "2027-01-09T12:00:00Z");
        assert_eq!(iso_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(parse_iso("2026-02-30T00:00:00Z"), None);
        assert_eq!(parse_iso("2027-05-09"), None);
        assert_eq!(js_slice("aé😀b", 3), "aé");
        assert_eq!(cap("abcdef", 3), "abc…");
    }
}
