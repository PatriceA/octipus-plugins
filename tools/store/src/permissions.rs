//! The permissions diff between a published version and a submission, and
//! the strict check of the permissions object itself.
//!
//! The permissions object is the CLI's (`octipus plugin permissions <dir> --json`,
//! Octipus src/plugins/packages/permissions.ts, `computePermissions`), in
//! exactly this key order:
//!
//!   { name, version, apiVersion, runtime, host, network, secrets, settings,
//!     store, tools, effects, contributions, pages, ui, dashboards, trustedInput,
//!     maxProtection[, companions] }
//!
//! Nothing here computes permissions; it checks their shape and compares two
//! of them, with the rules and words of Octipus's own diff
//! (src/shared/plugin-permissions.ts, `diffPermissions`).

/// The runtimes the marketplace carries: both sandboxed.
pub const SANDBOXED_RUNTIMES: [&str; 2] = ["package", "wasm"];

use crate::js::{arr, jn, join_map, tl};
use crate::util::{js_len, json, json_opt, keys_joined, safe_int, stable, truthy, Obj, Result};
use anyhow::anyhow;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

/// The keys of a permissions object, in the CLI's order.
pub const PERMISSION_KEYS: [&str; 17] = [
    "name",
    "version",
    "apiVersion",
    "runtime",
    "host",
    "network",
    "secrets",
    "settings",
    "store",
    "tools",
    "effects",
    "contributions",
    "pages",
    "ui",
    "dashboards",
    "trustedInput",
    "maxProtection",
];
/// The widget types Octipus draws.
pub const WIDGET_TYPES: [&str; 5] = ["stat", "list", "table", "chart", "text"];
const NAME_LIST_KEYS: [&str; 2] = ["secrets", "settings"];
pub const STORE_DEFAULT_QUOTA_BYTES: i64 = 5 * 1024 * 1024;
pub const STORE_MIN_QUOTA_BYTES: i64 = 1024;
pub const STORE_MAX_QUOTA_BYTES: i64 = 20 * 1024 * 1024;
/// The host scopes that reach the store.
pub const STORE_SCOPES: [&str; 2] = ["store:read", "store:write"];

/// Tool effects from least to most consequential.
pub fn effect_rank(e: Option<&Value>) -> Option<u8> {
    match e.and_then(Value::as_str) {
        Some("read") => Some(0),
        Some("write") => Some(1),
        Some("external") => Some(2),
        _ => None,
    }
}

/// A size in words, as Octipus's `formatStoreBytes`: `5 MB`, `2.5 MB`, `512 KB`, `100 bytes` (MB = 1024²).
pub fn format_store_bytes(bytes: i64) -> String {
    // `Number(x.toFixed(n))`: rounded half up at n decimals, trailing zeros dropped.
    let fixed = |num: i128, den: i128, scale: i128| -> String {
        let n = (num * scale * 2 + den).div_euclid(den * 2);
        let (int, frac) = (n / scale, n % scale);
        if frac == 0 {
            int.to_string()
        } else {
            let width = scale.to_string().len() - 1;
            format!("{int}.{}", format!("{frac:0width$}").trim_end_matches('0'))
        }
    };
    let mb = 1024 * 1024;
    if bytes >= mb {
        format!("{} MB", fixed(bytes as i128, mb as i128, 100))
    } else if bytes >= 1024 {
        format!("{} KB", fixed(bytes as i128, 1024, 10))
    } else {
        format!("{bytes} {}", if bytes == 1 { "byte" } else { "bytes" })
    }
}

/// The store in words: "Keeps up to 5 MB of its own data per user".
pub fn store_words(quota_bytes: i64) -> String {
    format!("Keeps up to {} of its own data per user", format_store_bytes(quota_bytes))
}

static SEMVER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$").unwrap());
static COMPANION_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,39}$").unwrap());
static COMPANION_SEG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$").unwrap());

fn hex64(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// Any control character, or a bidirectional or invisible formatting one.
fn bad_text(s: &str) -> bool {
    s.chars()
        .any(|c| matches!(c as u32, 0..=0x1F | 0x7F..=0x9F | 0x061C | 0x200B..=0x200F | 0x202A..=0x202E | 0x2066..=0x2069 | 0xFEFF))
}

fn text(v: Option<&Value>, max: usize) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| js_len(s) <= max && !bad_text(s))
}

fn list(v: Option<&Value>, max: usize) -> bool {
    v.and_then(Value::as_array).is_some_and(|a| a.len() <= max)
}

fn obj(v: Option<&Value>) -> Option<&Obj> {
    v.and_then(Value::as_object)
}

fn every(v: Option<&Value>, f: impl Fn(&Value) -> bool) -> bool {
    arr(v).iter().all(f)
}

fn roles_ok(r: Option<&Value>) -> bool {
    r.is_none() || (list(r, 30) && every(r, |x| text(Some(x), 64)))
}

fn input_ok(i: Option<&Value>) -> bool {
    i.is_none() || obj(i).is_some_and(|o| o.keys().all(|k| js_len(k) <= 100) && js_len(&json(i.unwrap())) <= 4000)
}

fn clean(v: &Value, depth: usize) -> bool {
    depth <= 20
        && match v {
            Value::String(s) => !bad_text(s),
            Value::Array(a) => a.iter().all(|x| clean(x, depth + 1)),
            Value::Object(o) => o.iter().all(|(k, x)| !bad_text(k) && depth < 20 && clean(x, depth + 1)),
            _ => true,
        }
}

fn companion_ok(c: &Value) -> bool {
    const KEYS: &str = "id,title,description,optional,runsOn,platforms,requirements,dataAccess,privileges,installation,bundle,guide";
    let t = |v: Option<&Value>, n: usize| v.and_then(Value::as_str).is_some_and(|s| !s.is_empty() && js_len(s) <= n && !bad_text(s));
    let path = |v: Option<&Value>, ext: &str| {
        t(v, 300)
            && v.and_then(Value::as_str)
                .is_some_and(|s| s.ends_with(ext) && s.split('/').all(|p| COMPANION_SEG.is_match(p) && p != ".."))
    };
    let Some(o) = c.as_object() else { return false };
    let g = |k: &str| o.get(k);
    keys_joined(c) == KEYS
        && g("id").and_then(Value::as_str).is_some_and(|s| COMPANION_ID.is_match(s))
        && t(g("title"), 80)
        && t(g("description"), 1000)
        && g("optional").is_some_and(Value::is_boolean)
        && t(g("runsOn"), 300)
        && g("platforms")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty() && a.len() <= 3 && a.iter().all(|p| matches!(p.as_str(), Some("linux" | "macos" | "windows"))))
        && ["requirements", "dataAccess"]
            .iter()
            .all(|k| g(k).and_then(Value::as_array).is_some_and(|a| !a.is_empty() && a.len() <= 12 && a.iter().all(|s| t(Some(s), 300))))
        && t(g("privileges"), 500)
        && g("installation").and_then(Value::as_str) == Some("manual")
        && path(g("bundle"), ".tar.gz")
        && path(g("guide"), ".md")
}

/// Why `p` is not a permissions object as the CLI prints it and an index
/// must carry it, as a list of problems (empty when it is).
pub fn permissions_problems(p: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(po) = p.as_object() else { return vec!["permissions must be an object".into()] };
    let g = |k: &str| po.get(k);
    let c = obj(g("contributions"));
    if g("pages").is_some_and(Value::is_number) || c.and_then(|c| c.get("prompt")).is_some_and(Value::is_boolean) || c.and_then(|c| c.get("context")).is_some_and(Value::is_boolean) {
        return vec!["permissions are in the old shape (pages a count, prompt or context a boolean), which hosts refuse: they come from an Octipus CLI older than the pinned OCTIPUS_REF".into()];
    }
    let keys: Vec<&str> = po.keys().map(String::as_str).collect();
    let mut expected: Vec<&str> = PERMISSION_KEYS.to_vec();
    if g("companions").is_some() {
        expected.push("companions");
    }
    if keys != expected {
        return vec![format!(
            "permissions must have exactly {}, in that order, as the pinned CLI prints them (has {})",
            PERMISSION_KEYS.join(", "),
            keys.join(", ")
        )];
    }
    for k in NAME_LIST_KEYS {
        if !(list(g(k), 100) && every(g(k), |x| text(Some(x), 100) && x.as_str().is_some_and(|s| !s.is_empty()))) {
            out.push(format!("permissions.{k}"));
        }
    }
    let semver = |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|s| js_len(s) <= 100 && SEMVER.is_match(s));
    if !g("name").and_then(Value::as_str).is_some_and(|s| js_len(s) <= 50) {
        out.push("permissions.name".into());
    }
    if !semver(g("version")) {
        out.push("permissions.version".into());
    }
    if !semver(g("apiVersion")) {
        out.push("permissions.apiVersion".into());
    }
    if !matches!(g("runtime").and_then(Value::as_str), Some("package" | "wasm" | "in-process")) {
        out.push("permissions.runtime".into());
    }
    if !list(g("host"), 30) || !every(g("host"), |x| text(Some(x), 40)) {
        out.push("permissions.host".into());
    }
    if !list(g("network"), 50) || !every(g("network"), |x| text(Some(x), 300)) {
        out.push("permissions.network".into());
    }
    if !list(g("tools"), 200) || !every(g("tools"), |t| t.is_object() && text(t.get("name"), 64) && effect_rank(t.get("effect")).is_some()) {
        out.push("permissions.tools".into());
    }
    if !obj(g("effects")).is_some_and(|e| ["read", "write", "external"].iter().all(|k| e.get(*k).and_then(safe_int).is_some_and(|n| (0..=200).contains(&n)))) {
        out.push("permissions.effects".into());
    }
    match c {
        None => out.push("permissions.contributions".into()),
        Some(c) => {
            let cg = |k: &str| c.get(k);
            if !list(cg("commands"), 100) || !every(cg("commands"), |x| x.is_object() && text(x.get("name"), 64) && text(x.get("tool"), 64) && input_ok(x.get("input"))) {
                out.push("permissions.contributions.commands".into());
            }
            if !list(cg("schedules"), 100)
                || !every(cg("schedules"), |x| {
                    x.is_object() && text(x.get("id"), 64) && text(x.get("cron"), 100) && text(x.get("tool"), 64) && input_ok(x.get("input"))
                })
            {
                out.push("permissions.contributions.schedules".into());
            }
            if !list(cg("events"), 100) || !every(cg("events"), |x| x.is_object() && text(x.get("on"), 64) && text(x.get("tool"), 64)) {
                out.push("permissions.contributions.events".into());
            }
            let pr = cg("prompt");
            if pr != Some(&Value::Null) && !obj(pr).is_some_and(|o| text(o.get("file"), 300) && hex64(o.get("sha256")) && roles_ok(o.get("roles"))) {
                out.push("permissions.contributions.prompt (null, or { file, sha256 (64 lower-case hex), roles? })".into());
            }
            let cx = cg("context");
            if cx != Some(&Value::Null) && !obj(cx).is_some_and(|o| text(o.get("tool"), 64) && roles_ok(o.get("roles"))) {
                out.push("permissions.contributions.context (null, or { tool, roles? })".into());
            }
        }
    }
    if !list(g("pages"), 100) || !every(g("pages"), |x| x.is_object() && text(x.get("path"), 200) && text(x.get("title"), 100) && text(x.get("entry"), 300)) {
        out.push("permissions.pages".into());
    }
    if g("ui") != Some(&Value::Null) && !obj(g("ui")).is_some_and(|o| text(o.get("dir"), 300) && hex64(o.get("sha256"))) {
        out.push("permissions.ui (null, or { dir, sha256 (64 lower-case hex) })".into());
    }
    let widget_input = |i: Option<&Value>| i.is_none() || (input_ok(i) && clean(i.unwrap(), 0));
    let widget = |w: &Value| {
        w.as_object().is_some_and(|o| o.keys().all(|k| ["id", "type", "title", "tool", "input"].contains(&k.as_str())))
            && text(w.get("id"), 40)
            && w.get("type").and_then(Value::as_str).is_some_and(|t| WIDGET_TYPES.contains(&t))
            && text(w.get("title"), 80)
            && text(w.get("tool"), 64)
            && widget_input(w.get("input"))
    };
    if !list(g("dashboards"), 10)
        || !every(g("dashboards"), |d| {
            d.is_object()
                && keys_joined(d) == "id,title,widgets"
                && text(d.get("id"), 40)
                && text(d.get("title"), 60)
                && list(d.get("widgets"), 24)
                && !arr(d.get("widgets")).is_empty()
                && arr(d.get("widgets")).iter().all(widget)
        })
    {
        out.push("permissions.dashboards ([{ id, title, widgets: [{ id, type, title, tool, input? }] }], at most 10 of 24 widgets)".into());
    }
    let store = g("store");
    if store != Some(&Value::Null)
        && !store.is_some_and(|s| keys_joined(s) == "quotaBytes" && s.get("quotaBytes").and_then(safe_int).is_some_and(|q| (STORE_MIN_QUOTA_BYTES..=STORE_MAX_QUOTA_BYTES).contains(&q)))
    {
        out.push(format!(
            "permissions.store (null, or {{ quotaBytes: a whole number of bytes from {STORE_MIN_QUOTA_BYTES} to {STORE_MAX_QUOTA_BYTES} }})"
        ));
    }
    if !g("trustedInput").is_some_and(Value::is_boolean) {
        out.push("permissions.trustedInput".into());
    }
    if !g("maxProtection").and_then(Value::as_f64).is_some_and(|m| [1.0, 2.0, 3.0, 4.0].contains(&m)) {
        out.push("permissions.maxProtection".into());
    }
    if let Some(cs) = g("companions") {
        let ids: Vec<String> = arr(Some(cs)).iter().map(|c| json_opt(c.get("id"))).collect();
        let mut uniq = ids.clone();
        uniq.sort();
        uniq.dedup();
        if !list(Some(cs), 10) || arr(Some(cs)).is_empty() || !arr(Some(cs)).iter().all(companion_ok) || uniq.len() != ids.len() {
            out.push("permissions.companions".into());
        }
    }
    if !out.is_empty() {
        return out;
    }
    // The CLI validates the manifest first: a store comes with a store scope, and a store scope with a store.
    let has_store = store != Some(&Value::Null);
    if has_store != arr(g("host")).iter().any(|s| s.as_str().is_some_and(|s| STORE_SCOPES.contains(&s))) {
        out.push(
            if has_store {
                "permissions.store without the host scope store:read or store:write"
            } else {
                "permissions.host has a store scope but store is null"
            }
            .into(),
        );
    }
    let canonical = canonical_permissions(po);
    if json(&Value::Object(canonical.clone())) != json(p) {
        let which: Vec<&str> = keys.iter().copied().filter(|k| json_opt(canonical.get(*k)) != json_opt(po.get(*k))).collect();
        out.push(format!(
            "permissions are not in the CLI's exact form ({}: key order, sorting, duplicates, the effect counts or ui)",
            which.join(", ")
        ));
    }
    let ids = |v: Option<&Value>, k: &str| -> Vec<String> { arr(v).iter().map(|x| json_opt(x.get(k))).collect() };
    let strs = |v: Option<&Value>| -> Vec<String> { arr(v).iter().map(json).collect() };
    let c = c.unwrap();
    let mut lists: Vec<(String, Vec<String>)> = vec![
        ("host".into(), strs(g("host"))),
        ("network".into(), strs(g("network"))),
        ("tools".into(), ids(g("tools"), "name")),
        ("commands".into(), ids(c.get("commands"), "name")),
        ("schedules".into(), ids(c.get("schedules"), "id")),
        ("pages".into(), ids(g("pages"), "path")),
        ("dashboards".into(), ids(g("dashboards"), "id")),
    ];
    for d in arr(g("dashboards")) {
        lists.push((format!("dashboard {} widgets", tl(d.get("id"))), ids(d.get("widgets"), "id")));
    }
    for k in NAME_LIST_KEYS {
        lists.push((k.into(), strs(g(k))));
    }
    for (k, l) in lists {
        let mut u = l.clone();
        u.sort();
        u.dedup();
        if u.len() != l.len() {
            out.push(format!("permissions: {k} lists one twice"));
        }
    }
    out
}

fn pick(o: &Value, keys: &[&str]) -> Value {
    let mut m = Map::new();
    for k in keys {
        if let Some(v) = o.get(*k) {
            m.insert((*k).into(), v.clone());
        }
    }
    Value::Object(m)
}

fn sorted_strs(v: Option<&Value>) -> Value {
    let mut a = arr(v).to_vec();
    a.sort_by_key(|x| jn(Some(x)));
    Value::Array(a)
}

fn sorted_by(mut a: Vec<Value>, keys: &[&str]) -> Value {
    a.sort_by(|x, y| keys.iter().map(|k| jn(x.get(*k)).cmp(&jn(y.get(*k)))).find(|o| o.is_ne()).unwrap_or(std::cmp::Ordering::Equal));
    Value::Array(a)
}

/// `p` rebuilt in the CLI's form (computePermissions): key order, sorted
/// lists, effects from the tools; `store` is `{ quotaBytes }` or null.
fn canonical_permissions(p: &Obj) -> Obj {
    let g = |k: &str| p.get(k);
    let with_roles = |o: &Value, keys: &[&str]| {
        let mut v = pick(o, keys);
        if let Some(r) = o.get("roles") {
            v["roles"] = sorted_strs(Some(r));
        }
        v
    };
    let c = g("contributions").cloned().unwrap_or(Value::Null);
    let mut effects = Map::new();
    for k in ["read", "write", "external"] {
        effects.insert(k.into(), Value::from(arr(g("tools")).iter().filter(|t| t.get("effect").and_then(Value::as_str) == Some(k)).count()));
    }
    let pages = sorted_by(arr(g("pages")).iter().map(|x| pick(x, &["path", "title", "entry"])).collect(), &["path"]);
    let ui = if arr(Some(&pages)).is_empty() {
        Value::Null
    } else {
        g("ui").map(|u| pick(u, &["dir", "sha256"])).unwrap_or_else(|| Value::Object(Map::new()))
    };
    let mut contributions = Map::new();
    contributions.insert(
        "commands".into(),
        sorted_by(arr(c.get("commands")).iter().map(|x| pick(x, &["name", "tool", "input"])).collect(), &["name"]),
    );
    contributions.insert(
        "schedules".into(),
        sorted_by(arr(c.get("schedules")).iter().map(|x| pick(x, &["id", "cron", "tool", "input"])).collect(), &["id"]),
    );
    contributions.insert("events".into(), sorted_by(arr(c.get("events")).iter().map(|x| pick(x, &["on", "tool"])).collect(), &["on", "tool"]));
    contributions.insert("prompt".into(), if truthy(c.get("prompt")) { with_roles(&c["prompt"], &["file", "sha256"]) } else { Value::Null });
    contributions.insert("context".into(), if truthy(c.get("context")) { with_roles(&c["context"], &["tool"]) } else { Value::Null });
    let dashboards = sorted_by(
        arr(g("dashboards"))
            .iter()
            .map(|d| {
                let mut x = pick(d, &["id", "title"]);
                x["widgets"] = Value::Array(arr(d.get("widgets")).iter().map(|w| pick(w, &["id", "type", "title", "tool", "input"])).collect());
                x
            })
            .collect(),
        &["id"],
    );
    let mut out = Map::new();
    for k in p.keys() {
        let v = match k.as_str() {
            "secrets" | "settings" => sorted_strs(g(k)),
            "store" => g("store").filter(|s| truthy(Some(s))).map(|s| pick(s, &["quotaBytes"])).unwrap_or(Value::Null),
            "name" | "version" | "apiVersion" | "runtime" | "trustedInput" | "maxProtection" => g(k).cloned().unwrap_or(Value::Null),
            "host" | "network" => sorted_strs(g(k)),
            "tools" => sorted_by(arr(g("tools")).iter().map(|t| pick(t, &["name", "effect"])).collect(), &["name"]),
            "effects" => Value::Object(effects.clone()),
            "contributions" => Value::Object(contributions.clone()),
            "pages" => pages.clone(),
            "ui" => ui.clone(),
            "dashboards" => dashboards.clone(),
            "companions" if truthy(g("companions")) => sorted_by(arr(g("companions")).to_vec(), &["id"]),
            _ => continue,
        };
        out.insert(k.clone(), v);
    }
    out
}

/// An error with every problem unless `p` is a permissions object in the CLI's exact form.
pub fn assert_permissions<'a>(p: &'a Value, what: &str) -> Result<&'a Value> {
    let problems = permissions_problems(p);
    if !problems.is_empty() {
        return Err(anyhow!("{what}: {}", problems.join("; ")));
    }
    Ok(p)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub kind: String,
    pub change: String,
    pub text: String,
    pub widens: bool,
}

pub struct Diff {
    pub widened: bool,
    pub first_version: bool,
    pub changes: Vec<Change>,
}

fn roles_text(r: Option<&Value>) -> String {
    if truthy(r) {
        format!("roles {}", join_map(r, ", ", |x| jn(Some(x))))
    } else {
        "every role".into()
    }
}

/// Whether `after` reaches a role `before` did not (no roles: every role).
fn reaches_more(before: Option<&Value>, after: Option<&Value>) -> bool {
    before.is_some() && (after.is_none() || arr(after).iter().any(|r| !arr(before).contains(r)))
}

/// An ordered map by `key`, as `new Map(list.map(x => [x[key], x]))`.
fn by(list: Option<&Value>, key: &str) -> Map<String, Value> {
    let mut m = Map::new();
    for x in arr(list) {
        m.insert(tl(x.get(key)), x.clone());
    }
    m
}

/// What changed between `before` (the published version's permissions, or
/// None for a plugin not published yet) and `after`.
pub fn diff_permissions(before: Option<&Value>, after: &Value) -> Diff {
    let Some(before) = before.filter(|b| truthy(Some(b))) else {
        return Diff {
            widened: true,
            first_version: true,
            changes: describe_all(after)
                .into_iter()
                .map(|text| Change {
                    kind: "new".into(),
                    change: "added".into(),
                    text,
                    widens: true,
                })
                .collect(),
        };
    };
    let mut changes: Vec<Change> = Vec::new();
    let mut add = |kind: &str, change: &str, text: String, widens: bool| {
        changes.push(Change {
            kind: kind.into(),
            change: change.into(),
            text,
            widens,
        })
    };

    let old_c = by(before.get("companions"), "id");
    let new_c = by(after.get("companions"), "id");
    for (id, c) in &new_c {
        match old_c.get(id) {
            None => add("companions", "added", format!("companion service {id} (manual installation)"), true),
            Some(old) if json(old) != json(c) => add("companions", "changed", format!("companion service {id} metadata or bundle path"), true),
            _ => {}
        }
    }
    for id in old_c.keys() {
        if !new_c.contains_key(id) {
            add("companions", "removed", format!("companion service {id}"), false);
        }
    }
    // The marketplace carries sandboxed packages only (`package` in the OS
    // sandbox, `wasm` under wasmtime): a move between them does not widen,
    // any other runtime does.
    if before.get("runtime") != after.get("runtime") {
        add(
            "runtime",
            "changed",
            format!("runtime {} → {}", tl(before.get("runtime")), tl(after.get("runtime"))),
            !SANDBOXED_RUNTIMES.contains(&after.get("runtime").and_then(Value::as_str).unwrap_or("")),
        );
    }
    if before.get("apiVersion") != after.get("apiVersion") {
        add("apiVersion", "changed", format!("apiVersion {} → {}", tl(before.get("apiVersion")), tl(after.get("apiVersion"))), false);
    }
    for (kind, label) in [("host", "host API scope"), ("network", "network host")] {
        for v in arr(after.get(kind)) {
            if !arr(before.get(kind)).contains(v) {
                add(kind, "added", format!("{label} {}", tl(Some(v))), true);
            }
        }
        for v in arr(before.get(kind)) {
            if !arr(after.get(kind)).contains(v) {
                add(kind, "removed", format!("{label} {}", tl(Some(v))), false);
            }
        }
    }
    let tool_map = |v: Option<&Value>| {
        let mut m = Map::new();
        for t in arr(v) {
            m.insert(tl(t.get("name")), t.get("effect").cloned().unwrap_or(Value::Null));
        }
        m
    };
    let was = tool_map(before.get("tools"));
    let now = tool_map(after.get("tools"));
    for (name, effect) in &now {
        match was.get(name) {
            None => add("tool", "added", format!("tool {name} ({})", tl(Some(effect))), true),
            Some(old) if old != effect => {
                let wider = effect_rank(Some(effect)).unwrap_or(3) > effect_rank(Some(old)).unwrap_or(3);
                if wider {
                    add("tool", "wider", format!("tool {name}: {} → {}", tl(Some(old)), tl(Some(effect))), true);
                } else if effect.as_str() == Some("read") {
                    add(
                        "tool",
                        "changed",
                        format!("tool {name}: {} → {} (no per-call approval any more: it can run unattended)", tl(Some(old)), tl(Some(effect))),
                        true,
                    );
                } else {
                    add("tool", "narrower", format!("tool {name}: {} → {}", tl(Some(old)), tl(Some(effect))), false);
                }
            }
            _ => {}
        }
    }
    for (name, effect) in &was {
        if !now.contains_key(name) {
            add("tool", "removed", format!("tool {name} ({})", tl(Some(effect))), false);
        }
    }
    // Absent (an older CLI) reads as none.
    for (kind, label, widens) in [("secrets", "secret", true), ("settings", "setting", false)] {
        let (b, a) = (arr(before.get(kind)), arr(after.get(kind)));
        for v in a {
            if !b.contains(v) {
                add(kind, "added", format!("{label} {}", tl(Some(v))), widens);
            }
        }
        for v in b {
            if !a.contains(v) {
                add(kind, "removed", format!("{label} {}", tl(Some(v))), false);
            }
        }
    }
    let quota = |v: Option<&Value>| v.filter(|s| truthy(Some(s))).map(|s| s.get("quotaBytes").and_then(safe_int).unwrap_or(0));
    match (quota(before.get("store")), quota(after.get("store"))) {
        (None, Some(n)) => add("store", "added", format!("store ({} per user)", format_store_bytes(n)), true),
        (Some(w), None) => add("store", "removed", format!("store ({} per user)", format_store_bytes(w)), false),
        (Some(w), Some(n)) if w != n => {
            let wider = n > w;
            add(
                "store",
                if wider { "wider" } else { "narrower" },
                format!("store quota {} → {} per user", format_store_bytes(w), format_store_bytes(n)),
                wider,
            );
        }
        _ => {}
    }
    diff_contributions(before, after, &mut add);
    let ti = |v: &Value| truthy(v.get("trustedInput"));
    if !ti(before) && ti(after) {
        add("trustedInput", "added", "model.trustedInput (its model calls may be approved to run on CLI lanes)".into(), true);
    }
    if ti(before) && !ti(after) {
        add("trustedInput", "removed", "model.trustedInput".into(), false);
    }
    if before.get("maxProtection") != after.get("maxProtection") {
        let n = |v: &Value| v.get("maxProtection").and_then(Value::as_f64).unwrap_or(f64::NAN);
        let wider = n(after) > n(before);
        add(
            "maxProtection",
            if wider { "wider" } else { "narrower" },
            format!("maxProtection {} → {}", tl(before.get("maxProtection")), tl(after.get("maxProtection"))),
            wider,
        );
    }
    let widened = changes.iter().any(|c| c.widens);
    Diff {
        widened,
        first_version: false,
        changes,
    }
}

/// Commands, schedules, events, prompt, context, pages, page files and dashboards.
fn diff_contributions(before: &Value, after: &Value, add: &mut impl FnMut(&str, &str, String, bool)) {
    let null = Value::Null;
    let b = before.get("contributions").unwrap_or(&null);
    let a = after.get("contributions").unwrap_or(&null);
    let was = by(b.get("commands"), "name");
    let now = by(a.get("commands"), "name");
    for (name, c) in &now {
        match was.get(name) {
            None => add("contribution", "added", format!("command /{name} → {}", tl(c.get("tool"))), true),
            Some(old) => {
                if old.get("tool") != c.get("tool") {
                    add("contribution", "changed", format!("command /{name}: {} → {}", tl(old.get("tool")), tl(c.get("tool"))), true);
                }
                if stable(old.get("input")) != stable(c.get("input")) {
                    add(
                        "contribution",
                        "changed",
                        format!("command /{name}: input {} → {}", json_opt(old.get("input")), json_opt(c.get("input"))),
                        false,
                    );
                }
            }
        }
    }
    for (name, c) in &was {
        if !now.contains_key(name) {
            add("contribution", "removed", format!("command /{name} → {}", tl(c.get("tool"))), false);
        }
    }
    let was_s = by(b.get("schedules"), "id");
    let now_s = by(a.get("schedules"), "id");
    for (id, x) in &now_s {
        let Some(old) = was_s.get(id) else {
            add("contribution", "added", format!("schedule {id} ({} UTC) → {}", tl(x.get("cron")), tl(x.get("tool"))), true);
            continue;
        };
        if old.get("tool") != x.get("tool") {
            add("contribution", "changed", format!("schedule {id}: tool {} → {}", tl(old.get("tool")), tl(x.get("tool"))), true);
        }
        if old.get("cron") != x.get("cron") {
            add("contribution", "changed", format!("schedule {id}: cron {} → {} (UTC)", tl(old.get("cron")), tl(x.get("cron"))), true);
        }
        if stable(old.get("input")) != stable(x.get("input")) {
            add(
                "contribution",
                "changed",
                format!("schedule {id}: input {} → {}", json_opt(old.get("input")), json_opt(x.get("input"))),
                false,
            );
        }
    }
    for (id, x) in &was_s {
        if !now_s.contains_key(id) {
            add("contribution", "removed", format!("schedule {id} ({} UTC) → {}", tl(x.get("cron")), tl(x.get("tool"))), false);
        }
    }
    let ev = |v: Option<&Value>| {
        let mut out: Vec<String> = Vec::new();
        for e in arr(v) {
            let k = format!("{} → {}", tl(e.get("on")), tl(e.get("tool")));
            if !out.contains(&k) {
                out.push(k);
            }
        }
        out
    };
    let (was_e, now_e) = (ev(b.get("events")), ev(a.get("events")));
    for e in &now_e {
        if !was_e.contains(e) {
            add("contribution", "added", format!("event {e}"), true);
        }
    }
    for e in &was_e {
        if !now_e.contains(e) {
            add("contribution", "removed", format!("event {e}"), false);
        }
    }
    let (bp, ap) = (b.get("prompt").filter(|x| truthy(Some(x))), a.get("prompt").filter(|x| truthy(Some(x))));
    match (bp, ap) {
        (None, Some(ap)) => add("contribution", "added", format!("prompt {} ({})", tl(ap.get("file")), roles_text(ap.get("roles"))), true),
        (Some(bp), None) => add("contribution", "removed", format!("prompt {}", tl(bp.get("file"))), false),
        (Some(bp), Some(ap)) => {
            if bp.get("file") != ap.get("file") || bp.get("sha256") != ap.get("sha256") {
                add("contribution", "changed", format!("prompt text ({})", tl(ap.get("file"))), true);
            }
            if json_opt(bp.get("roles")) != json_opt(ap.get("roles")) {
                add(
                    "contribution",
                    "changed",
                    format!("prompt {} → {}", roles_text(bp.get("roles")), roles_text(ap.get("roles"))),
                    reaches_more(bp.get("roles"), ap.get("roles")),
                );
            }
        }
        _ => {}
    }
    let (bc, ac) = (b.get("context").filter(|x| truthy(Some(x))), a.get("context").filter(|x| truthy(Some(x))));
    match (bc, ac) {
        (None, Some(ac)) => add("contribution", "added", format!("context → {} ({})", tl(ac.get("tool")), roles_text(ac.get("roles"))), true),
        (Some(bc), None) => add("contribution", "removed", format!("context → {}", tl(bc.get("tool"))), false),
        (Some(bc), Some(ac)) => {
            if bc.get("tool") != ac.get("tool") {
                add("contribution", "changed", format!("context tool {} → {}", tl(bc.get("tool")), tl(ac.get("tool"))), true);
            }
            if json_opt(bc.get("roles")) != json_opt(ac.get("roles")) {
                add(
                    "contribution",
                    "changed",
                    format!("context {} → {}", roles_text(bc.get("roles")), roles_text(ac.get("roles"))),
                    reaches_more(bc.get("roles"), ac.get("roles")),
                );
            }
        }
        _ => {}
    }
    let was_p = by(before.get("pages"), "path");
    let now_p = by(after.get("pages"), "path");
    for (path, p) in &now_p {
        match was_p.get(path) {
            None => add("pages", "added", format!("page {path} (\"{}\")", tl(p.get("title"))), true),
            Some(old) if old.get("title") != p.get("title") || old.get("entry") != p.get("entry") => add(
                "pages",
                "changed",
                format!("page {path}: \"{}\" {} → \"{}\" {}", tl(old.get("title")), tl(old.get("entry")), tl(p.get("title")), tl(p.get("entry"))),
                true,
            ),
            _ => {}
        }
    }
    for (path, p) in &was_p {
        if !now_p.contains_key(path) {
            add("pages", "removed", format!("page {path} (\"{}\")", tl(p.get("title"))), false);
        }
    }
    if let (Some(bu), Some(au)) = (before.get("ui").filter(|x| truthy(Some(x))), after.get("ui").filter(|x| truthy(Some(x)))) {
        if bu.get("dir") != au.get("dir") || bu.get("sha256") != au.get("sha256") {
            add("pages", "changed", format!("page files ({}/)", tl(au.get("dir"))), true);
        }
    }
    // Dashboards: a new one, or a widget fed by another tool or input, widens.
    let was_d = by(before.get("dashboards"), "id");
    let now_d = by(after.get("dashboards"), "id");
    for (id, d) in &now_d {
        let Some(old) = was_d.get(id) else {
            add(
                "dashboards",
                "added",
                format!("dashboard {id} (\"{}\"): {}", tl(d.get("title")), join_map(d.get("widgets"), ", ", |w| jn(w.get("tool")))),
                true,
            );
            continue;
        };
        let old_w = by(old.get("widgets"), "id");
        for w in arr(d.get("widgets")) {
            let wid = tl(w.get("id"));
            match old_w.get(&wid) {
                None => add("dashboards", "added", format!("dashboard {id}: widget {wid} → {}", tl(w.get("tool"))), true),
                Some(ow) if ow.get("tool") != w.get("tool") || json_opt(ow.get("input")) != json_opt(w.get("input")) => add(
                    "dashboards",
                    "changed",
                    format!(
                        "dashboard {id}: widget {wid} {} {} → {} {}",
                        tl(ow.get("tool")),
                        json_opt(ow.get("input")),
                        tl(w.get("tool")),
                        json_opt(w.get("input"))
                    ),
                    true,
                ),
                Some(ow) if ow.get("type") != w.get("type") || ow.get("title") != w.get("title") => add(
                    "dashboards",
                    "changed",
                    format!("dashboard {id}: widget {wid} (\"{}\", {})", tl(w.get("title")), tl(w.get("type"))),
                    false,
                ),
                _ => {}
            }
        }
        let now_ids: Vec<String> = arr(d.get("widgets")).iter().map(|w| tl(w.get("id"))).collect();
        for w in arr(old.get("widgets")) {
            if !now_ids.contains(&tl(w.get("id"))) {
                add("dashboards", "removed", format!("dashboard {id}: widget {} → {}", tl(w.get("id")), tl(w.get("tool"))), false);
            }
        }
        if old.get("title") != d.get("title") {
            add("dashboards", "changed", format!("dashboard {id}: \"{}\" → \"{}\"", tl(old.get("title")), tl(d.get("title"))), false);
        }
    }
    for (id, d) in &was_d {
        if !now_d.contains_key(id) {
            add("dashboards", "removed", format!("dashboard {id} (\"{}\")", tl(d.get("title"))), false);
        }
    }
}

fn with_input(v: &Value, sep: &str) -> String {
    v.get("input").map(|i| format!("{sep}{}", json(i))).unwrap_or_default()
}

/// Every permission of a first version, as lines.
fn describe_all(a: &Value) -> Vec<String> {
    let null = Value::Null;
    let c = a.get("contributions").unwrap_or(&null);
    let mut lines = vec![format!("runtime {}", tl(a.get("runtime")))];
    lines.extend(arr(a.get("host")).iter().map(|s| format!("host API scope {}", tl(Some(s)))));
    lines.extend(arr(a.get("network")).iter().map(|h| format!("network host {}", tl(Some(h)))));
    lines.extend(arr(a.get("tools")).iter().map(|t| format!("tool {} ({})", tl(t.get("name")), tl(t.get("effect")))));
    lines.extend(arr(a.get("secrets")).iter().map(|s| format!("secret {}", tl(Some(s)))));
    lines.extend(arr(a.get("settings")).iter().map(|s| format!("setting {}", tl(Some(s)))));
    if let Some(s) = a.get("store").filter(|s| truthy(Some(s))) {
        lines.push(format!("store ({} per user)", format_store_bytes(s.get("quotaBytes").and_then(safe_int).unwrap_or(0))));
    }
    lines.extend(
        arr(c.get("commands"))
            .iter()
            .map(|x| format!("command /{} → {}{}", tl(x.get("name")), tl(x.get("tool")), with_input(x, " with "))),
    );
    lines.extend(
        arr(c.get("schedules"))
            .iter()
            .map(|x| format!("schedule {} ({} UTC) → {}{}", tl(x.get("id")), tl(x.get("cron")), tl(x.get("tool")), with_input(x, " with "))),
    );
    lines.extend(arr(c.get("events")).iter().map(|x| format!("event {} → {}", tl(x.get("on")), tl(x.get("tool")))));
    if let Some(p) = c.get("prompt").filter(|x| truthy(Some(x))) {
        lines.push(format!("prompt {} ({}), sha256 {}", tl(p.get("file")), roles_text(p.get("roles")), tl(p.get("sha256"))));
    }
    if let Some(x) = c.get("context").filter(|x| truthy(Some(x))) {
        lines.push(format!("context → {} ({})", tl(x.get("tool")), roles_text(x.get("roles"))));
    }
    lines.extend(
        arr(a.get("pages"))
            .iter()
            .map(|p| format!("page {} (\"{}\") → {}", tl(p.get("path")), tl(p.get("title")), tl(p.get("entry")))),
    );
    if let Some(u) = a.get("ui").filter(|x| truthy(Some(x))) {
        lines.push(format!("page files ({}/), sha256 {}", tl(u.get("dir")), tl(u.get("sha256"))));
    }
    for d in arr(a.get("dashboards")) {
        lines.push(format!(
            "dashboard {} (\"{}\"): {}",
            tl(d.get("id")),
            tl(d.get("title")),
            join_map(d.get("widgets"), "; ", |w| format!(
                "{} ({}) ← {}{}",
                tl(w.get("id")),
                tl(w.get("type")),
                tl(w.get("tool")),
                with_input(w, " ")
            ))
        ));
    }
    lines.extend(
        arr(a.get("companions"))
            .iter()
            .map(|c| format!("companion service {} (manual installation on {})", jn(c.get("id")), jn(c.get("runsOn")))),
    );
    if truthy(a.get("trustedInput")) {
        lines.push("model.trustedInput".into());
    }
    lines.push(format!("maxProtection {}", tl(a.get("maxProtection"))));
    lines
}

/// Warnings about the network hosts: a wildcard on a public suffix
/// (`*.github.io`, `*.co.uk`) reaches every site anyone registers under it.
pub fn network_warnings(p: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for h in arr(p.get("network")) {
        let Some(h) = h.as_str().filter(|h| h.starts_with('*')) else { continue };
        let host = match h.rfind(':') {
            Some(i) if i + 1 < h.len() && h[i + 1..].bytes().all(|b| b.is_ascii_digit()) => &h[..i],
            _ => h,
        };
        let labels: Vec<&str> = if host == "*" {
            vec![]
        } else {
            host.strip_prefix("*.")
                .or_else(|| host.strip_prefix('*'))
                .unwrap_or(host)
                .split('.')
                .filter(|s| !s.is_empty())
                .collect()
        };
        if labels.len() < 3 {
            let joined = labels.join(".");
            out.push(format!(
                "network host {h} is a wildcard over {}: on a public suffix (such as *.github.io or *.co.uk) it reaches every site anyone registers there. Name the hosts, or check that {} is one owner's domain.",
                if labels.is_empty() { "every host".to_string() } else { format!("*.{joined}") },
                if joined.is_empty() { "it" } else { &joined }
            ));
        }
    }
    out
}
