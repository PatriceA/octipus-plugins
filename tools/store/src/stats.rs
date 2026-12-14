//! stats.json: download counts, unsigned and display only.
//! `{ generatedAt, downloads: { "<name>": n } }`.

use crate::records::{ISO_Z, NAME_RE};
use crate::util::{iso, js_slice, json, safe_int, sorted_keys, Result};
use anyhow::bail;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::LazyLock;

const VERSION: &str = r"(?:0|[1-9]\d{0,8})\.(?:0|[1-9]\d{0,8})\.(?:0|[1-9]\d{0,8})(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?";
static LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r#""GET /dl/([a-z][a-z0-9-]{{1,49}})-({VERSION})\.tar\.gz HTTP/[0-9.]{{1,3}}" 200 "#)).unwrap());

/// One nginx access-log line: the plugin name of a `GET /dl/<name>-<version>.tar.gz` answered 200, or None.
pub fn download_of(line: &str) -> Option<String> {
    let name = LINE.captures(line)?.get(1)?.as_str();
    NAME_RE.is_match(name).then(|| name.to_string())
}

/// Count the downloads in log texts: `{ generatedAt, downloads }`, names sorted.
pub fn aggregate(texts: &[String], now_ms: i64) -> Value {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for text in texts {
        for line in text.split('\n') {
            if let Some(name) = download_of(line) {
                *counts.entry(name).or_default() += 1;
            }
        }
    }
    json!({ "generatedAt": iso(now_ms), "downloads": counts.into_iter().map(|(k, v)| (k, json!(v))).collect::<Map<_, _>>() })
}

/// Check a parsed stats.json strictly.
pub fn validate_stats(s: &Value) -> Result<()> {
    if !s.is_object() || sorted_keys(s) != "downloads,generatedAt" {
        bail!("stats.json must be exactly {{ generatedAt, downloads }}");
    }
    if !s["generatedAt"].as_str().is_some_and(|g| ISO_Z.is_match(g)) {
        bail!("stats.json: generatedAt must be an ISO time (…Z)");
    }
    let Some(d) = s["downloads"].as_object().filter(|d| d.len() <= 10_000) else {
        bail!("stats.json: downloads must be an object of name → count")
    };
    for (name, n) in d {
        if !NAME_RE.is_match(name) || !safe_int(n).is_some_and(|n| n >= 0) {
            bail!("stats.json: {} → {} is not a plugin name and a count", js_slice(&json(&json!(name)), 60), json(n));
        }
    }
    Ok(())
}

pub fn serialize_stats(s: &Value) -> String {
    crate::util::pretty_nl(s)
}
