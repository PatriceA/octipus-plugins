//! check-result.json: what the `check` job hands to the `report` workflow.
//! The report trusts nothing in the artifact: it validates it here (exact keys,
//! types and sizes) and renders the comment itself (summary.rs), with escaping.

use crate::git::is_hex40;
use crate::permissions::permissions_problems;
use crate::util::{js_len, json, safe_int, sorted_keys};
use serde_json::Value;

const MAX_STR: usize = 4000;
const STATUSES: [&str; 5] = ["added", "removed", "wider", "narrower", "changed"];
const PLUGIN_KEYS: [&str; 13] = [
    "dir",
    "name",
    "version",
    "publishedVersion",
    "template",
    "ok",
    "widened",
    "firstVersion",
    "errors",
    "warnings",
    "steps",
    "permissions",
    "changes",
];

type R = std::result::Result<(), String>;

fn exact(o: &Value, keys: &[&str], at: &str) -> R {
    if !o.is_object() {
        return Err(format!("{at}: not an object"));
    }
    let have = sorted_keys(o);
    let mut want = keys.to_vec();
    want.sort();
    let want = want.join(",");
    if have != want {
        return Err(format!("{at}: keys {have}, expected {want}"));
    }
    Ok(())
}

fn str_(v: &Value, at: &str, nullable: bool, max: usize) -> R {
    if nullable && v.is_null() {
        return Ok(());
    }
    match v.as_str() {
        Some(s) if js_len(s) <= max => Ok(()),
        _ => Err(format!("{at}: not a string of at most {max}")),
    }
}

fn boolean(v: &Value, at: &str) -> R {
    if v.is_boolean() {
        Ok(())
    } else {
        Err(format!("{at}: not a boolean"))
    }
}

fn list(v: &Value, at: &str, max: usize, each: impl Fn(&Value, &str) -> R) -> R {
    match v.as_array() {
        Some(a) if a.len() <= max => a.iter().enumerate().try_for_each(|(i, x)| each(x, &format!("{at}[{i}]"))),
        _ => Err(format!("{at}: not a list of at most {max}")),
    }
}

fn plugin(p: &Value, at: &str) -> R {
    exact(p, &PLUGIN_KEYS, at)?;
    str_(&p["dir"], &format!("{at}.dir"), false, 200)?;
    for k in ["name", "version", "publishedVersion"] {
        str_(&p[k], &format!("{at}.{k}"), true, 200)?;
    }
    for k in ["template", "ok", "widened", "firstVersion"] {
        boolean(&p[k], &format!("{at}.{k}"))?;
    }
    list(&p["errors"], &format!("{at}.errors"), 200, |x, a| str_(x, a, false, MAX_STR))?;
    list(&p["warnings"], &format!("{at}.warnings"), 200, |x, a| str_(x, a, false, MAX_STR))?;
    list(&p["steps"], &format!("{at}.steps"), 50, |s, a| {
        exact(s, &["name", "status"], a)?;
        str_(&s["name"], &format!("{a}.name"), false, 200)?;
        str_(&s["status"], &format!("{a}.status"), false, 1000)
    })?;
    let perm = &p["permissions"];
    if !perm.is_null() && !perm.is_object() {
        return Err(format!("{at}.permissions"));
    }
    if !perm.is_null() && js_len(&json(perm)) > 100_000 {
        return Err(format!("{at}.permissions: too large"));
    }
    if !perm.is_null() && !permissions_problems(perm).is_empty() {
        return Err(format!("{at}.permissions: not the CLI's permissions shape"));
    }
    list(&p["changes"], &format!("{at}.changes"), 500, |c, a| {
        exact(c, &["change", "text", "widens"], a)?;
        if !c["change"].as_str().is_some_and(|s| STATUSES.contains(&s)) {
            return Err(format!("{a}.change"));
        }
        str_(&c["text"], &format!("{a}.text"), false, 1000)?;
        boolean(&c["widens"], &format!("{a}.widens"))
    })
}

/// `Err(message)` unless `r` is exactly a check-result.json v1.
pub fn validate_check_result(r: &Value) -> R {
    exact(
        r,
        &[
            "schema",
            "kind",
            "base",
            "head",
            "octipusRef",
            "ok",
            "widened",
            "needsMaintainer",
            "problems",
            "outside",
            "outsideTotal",
            "plugins",
        ],
        "result",
    )?;
    if r["schema"] != 1 || r["kind"] != "octipus-plugins-check" {
        return Err("result: not a check result v1".into());
    }
    for k in ["base", "head", "octipusRef"] {
        if !r[k].as_str().is_some_and(is_hex40) {
            return Err(format!("result.{k}: not a 40-hex commit"));
        }
    }
    for k in ["ok", "widened", "needsMaintainer"] {
        boolean(&r[k], &format!("result.{k}"))?;
    }
    list(&r["problems"], "result.problems", 200, |x, at| str_(x, at, false, MAX_STR))?;
    list(&r["outside"], "result.outside", 500, |x, at| str_(x, at, false, 1024))?;
    let outside = r["outside"].as_array().map_or(0, Vec::len) as i64;
    let total = safe_int(&r["outsideTotal"]);
    if !total.is_some_and(|t| t >= outside) {
        return Err("result.outsideTotal".into());
    }
    list(&r["plugins"], "result.plugins", 100, plugin)?;
    let plugins = r["plugins"].as_array().unwrap();
    let errs = |p: &Value| p["errors"].as_array().map_or(0, Vec::len);
    let any_errors = !r["problems"].as_array().unwrap().is_empty() || plugins.iter().any(|p| p["ok"] != true || errs(p) > 0);
    if r["ok"] == any_errors {
        return Err("result.ok contradicts its problems".into());
    }
    if plugins.iter().any(|p| (p["ok"] == true) != (errs(p) == 0)) {
        return Err("a plugin's ok contradicts its errors".into());
    }
    if r["widened"] != plugins.iter().any(|p| p["widened"] == true) {
        return Err("result.widened contradicts its plugins".into());
    }
    if r["needsMaintainer"] != (total.unwrap() > 0) {
        return Err("result.needsMaintainer contradicts outside".into());
    }
    Ok(())
}
