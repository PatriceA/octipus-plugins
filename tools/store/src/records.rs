//! published.json and revoked.json: strict validation, the append-only rule,
//! and the anchor to the last signed index (C1, H4, M4, L6, L7).
//!
//! Every value in these files ends up in a path, a command line or the signed
//! index, so nothing is taken on trust: a record has exactly the fields
//! publish writes, each in its exact form.

use crate::git::is_hex40;
use crate::js::{arr, tl};
use crate::listing::check_listing;
use crate::permissions::permissions_problems;
use crate::util::{js_len, json, jstr, parse_iso, sorted_keys, stable, Result};
use anyhow::anyhow;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

/// Octipus's package name rule.
pub static NAME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{1,49}$").unwrap());

/// Names a plugin cannot take: Octipus's own reserved names, and the paths the site uses.
pub const RESERVED_NAMES: [&str; 27] = [
    "octipus",
    "mcp",
    "system",
    "plugin",
    "publish",
    "dl",
    "index",
    "schema",
    "keys",
    "design",
    "icons",
    "assets",
    "search",
    "category",
    "categories",
    "about",
    "docs",
    "_astro",
    "favicon",
    "robots",
    "sitemap",
    "well-known",
    "api",
    "csp",
    "headers",
    "release",
    "404",
];

/// semver.org without build metadata (L7).
pub static VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(0|[1-9]\d{0,8})\.(0|[1-9]\d{0,8})\.(0|[1-9]\d{0,8})(?:-((?:0|[1-9]\d{0,8}|\d*[a-zA-Z-][0-9a-zA-Z-]*)(?:\.(?:0|[1-9]\d{0,8}|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?$").unwrap()
});

pub fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub fn is_content_hash(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(is_hex64)
}
pub fn is_key_id(s: &str) -> bool {
    s.strip_prefix("ed25519:").is_some_and(is_hex64)
}
pub static ISO_Z: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$").unwrap());
pub static SIGNATURE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9+/]{86}==$").unwrap());
static SHORT_SEMVER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$").unwrap());

fn str_is(v: Option<&Value>, f: impl Fn(&str) -> bool) -> bool {
    v.and_then(Value::as_str).is_some_and(f)
}

/// Why `name` cannot be a plugin name, or None.
pub fn name_problem(name: Option<&Value>) -> Option<String> {
    match name.and_then(Value::as_str) {
        Some(n) if NAME_RE.is_match(n) => RESERVED_NAMES.contains(&n).then(|| format!("\"{n}\" is reserved on plugins.octipus.cc; choose another name")),
        _ => Some(format!(
            "{} is not a plugin name (lower-case letters, digits and -, starting with a letter, 2-50)",
            crate::util::json_opt(name)
        )),
    }
}

/// Why `version` cannot be a published version, or None.
pub fn version_problem(version: Option<&Value>) -> Option<String> {
    let Some(v) = version.and_then(Value::as_str).filter(|v| js_len(v) <= 64) else {
        return Some(format!("{} is not a version", crate::util::json_opt(version)));
    };
    if v.contains('+') {
        return Some(format!("version {} has build metadata (+…): it compares equal to the version without it, so it is refused", jstr(v)));
    }
    if !VERSION_RE.is_match(v) {
        return Some(format!("version {} is not a semantic version (MAJOR.MINOR.PATCH[-pre])", jstr(v)));
    }
    None
}

/// The canonical form of a signature file (Octipus's serializeSignature).
pub fn serialize_signature(alg: &Value, key_id: &Value, signature: &Value) -> String {
    crate::util::pretty_nl(&json!({ "alg": alg, "keyId": key_id, "signature": signature }))
}

/// Parse an `octipus-plugin.sig` text, accepting only its canonical form.
pub fn parse_signature_file(text: Option<&Value>) -> Result<Value> {
    let Some(text) = text.and_then(Value::as_str).filter(|t| js_len(t) <= 1024) else {
        return Err(anyhow!("signatureFile is not a signature file (a string of at most 1 KiB)"));
    };
    let sig: Value = serde_json::from_str(text).map_err(|_| anyhow!("signatureFile is not JSON"))?;
    if !sig.is_object() || crate::util::keys_joined(&sig) != "alg,keyId,signature" {
        return Err(anyhow!("signatureFile must have exactly alg, keyId and signature"));
    }
    if sig["alg"] != "ed25519" || !str_is(sig.get("keyId"), is_key_id) || !str_is(sig.get("signature"), |s| SIGNATURE.is_match(s)) {
        return Err(anyhow!("signatureFile: alg ed25519, keyId ed25519:<64 hex>, signature base64 of 64 bytes"));
    }
    if serialize_signature(&sig["alg"], &sig["keyId"], &sig["signature"]) != text {
        return Err(anyhow!("signatureFile is not in the canonical form octipus plugin sign writes"));
    }
    Ok(sig)
}

/// The exact fields of a published.json record; `resignedAt` only after a key rotation.
const RECORD_FIELDS: [&str; 12] = [
    "sha256",
    "contentHash",
    "permissions",
    "publishedAt",
    "keyId",
    "signatureFile",
    "commit",
    "dir",
    "description",
    "apiVersion",
    "minOctipus",
    "listing",
];

/// Problems with one record (empty when it is exactly what publish writes).
pub fn record_problems(name: &str, version: &str, rec: &Value) -> Vec<String> {
    let at = format!("published.json {name} {version}");
    let Some(o) = rec.as_object() else { return vec![format!("{at}: not an object")] };
    let mut p = Vec::new();
    for k in o.keys() {
        if !RECORD_FIELDS.contains(&k.as_str()) && k != "resignedAt" {
            p.push(format!("{at}: unknown field \"{k}\""));
        }
    }
    for k in RECORD_FIELDS {
        if !o.contains_key(k) {
            p.push(format!("{at}: missing \"{k}\""));
        }
    }
    if !p.is_empty() {
        return p;
    }
    let g = |k: &str| o.get(k);
    if !str_is(g("sha256"), is_hex64) {
        p.push(format!("{at}: sha256 must be 64 lower-case hex"));
    }
    if !str_is(g("contentHash"), is_content_hash) {
        p.push(format!("{at}: contentHash must be sha256:<64 hex>"));
    }
    if !str_is(g("keyId"), is_key_id) {
        p.push(format!("{at}: keyId must be ed25519:<64 hex>"));
    }
    if !str_is(g("commit"), is_hex40) {
        p.push(format!("{at}: commit must be a 40-hex commit id"));
    }
    if g("dir").and_then(Value::as_str) != Some(name) {
        p.push(format!("{at}: dir must be \"{name}\" (plugins/<name>)"));
    }
    if !str_is(g("publishedAt"), |s| ISO_Z.is_match(s) && parse_iso(s).is_some()) {
        p.push(format!("{at}: publishedAt must be an ISO time (…Z)"));
    }
    if o.contains_key("resignedAt") && !str_is(g("resignedAt"), |s| ISO_Z.is_match(s)) {
        p.push(format!("{at}: resignedAt must be an ISO time (…Z)"));
    }
    if !str_is(g("description"), |s| js_len(s) <= 2000) {
        p.push(format!("{at}: description must be a string of at most 2000 characters"));
    }
    if g("apiVersion") != Some(&Value::Null) && !str_is(g("apiVersion"), |s| SHORT_SEMVER.is_match(s)) {
        p.push(format!("{at}: apiVersion must be x.y.z or null"));
    }
    if g("minOctipus") != Some(&Value::Null) && !str_is(g("minOctipus"), |s| SHORT_SEMVER.is_match(s)) {
        p.push(format!("{at}: minOctipus must be x.y.z or null"));
    }
    match parse_signature_file(g("signatureFile")) {
        Ok(sig) => {
            if sig.get("keyId") != g("keyId") {
                p.push(format!("{at}: signatureFile is by {}, the record says {}", tl(sig.get("keyId")), tl(g("keyId"))));
            }
        }
        Err(e) => p.push(format!("{at}: {e}")),
    }
    // Exactly the CLI's object (octipus plugin permissions --json).
    let perm = &o["permissions"];
    let pp = permissions_problems(perm);
    if !pp.is_empty() {
        p.extend(pp.into_iter().map(|x| format!("{at}: {x}")));
    } else if perm.get("name").and_then(Value::as_str) != Some(name) || perm.get("version").and_then(Value::as_str) != Some(version) {
        p.push(format!("{at}: permissions are for {} {}", tl(perm.get("name")), tl(perm.get("version"))));
    } else if g("apiVersion") != Some(&Value::Null) && perm.get("apiVersion") != g("apiVersion") {
        p.push(format!("{at}: permissions.apiVersion {} is not the record's {}", tl(perm.get("apiVersion")), tl(g("apiVersion"))));
    }
    if !o["listing"].is_object() {
        p.push(format!("{at}: listing must be an object"));
    } else {
        p.extend(check_listing(&o["listing"]).into_iter().map(|l| format!("{at}: listing: {l}")));
    }
    p
}

/// Every problem, one per line: the message of a RecordError.
fn record_error(problems: Vec<String>) -> anyhow::Error {
    anyhow!("{}", problems.join("\n"))
}

/// Validate a parsed published.json; an error with every problem.
pub fn validate_published(data: &Value) -> Result<()> {
    let Some(o) = data.as_object() else {
        return Err(record_error(vec!["published.json: expected an object of name → version → record".into()]));
    };
    let mut p = Vec::new();
    for (name, versions) in o {
        if let Some(np) = name_problem(Some(&Value::String(name.clone()))) {
            p.push(format!("published.json: {np}"));
            continue;
        }
        let Some(vs) = versions.as_object().filter(|v| !v.is_empty()) else {
            p.push(format!("published.json {name}: expected an object of version → record"));
            continue;
        };
        for (version, rec) in vs {
            if let Some(vp) = version_problem(Some(&Value::String(version.clone()))) {
                p.push(format!("published.json {name}: {vp}"));
                continue;
            }
            p.extend(record_problems(name, version, rec));
        }
    }
    if !p.is_empty() {
        return Err(record_error(p));
    }
    Ok(())
}

/// Validate a parsed revoked.json (`{ packages: [{ name, version, reason }], keys: [{ keyId, reason }] }`).
pub fn validate_revoked(data: &Value) -> Result<()> {
    if !data.is_object() || sorted_keys(data) != "keys,packages" {
        return Err(record_error(vec!["revoked.json: expected exactly { \"packages\": [...], \"keys\": [...] }".into()]));
    }
    let mut p = Vec::new();
    if !data["packages"].is_array() {
        p.push("revoked.json: \"packages\" must be a list".to_string());
    }
    if !data["keys"].is_array() {
        p.push("revoked.json: \"keys\" must be a list".to_string());
    }
    if !p.is_empty() {
        return Err(record_error(p));
    }
    let reason_ok = |r: Option<&Value>| str_is(r, |r| !r.trim().is_empty() && js_len(r) <= 300 && !r.chars().any(|c| c.is_control() || is_format(c)));
    let mut seen = HashSet::new();
    for e in arr(data.get("packages")) {
        let at = format!("revoked.json package {}", json(e));
        if !e.is_object() || sorted_keys(e) != "name,reason,version" {
            p.push(format!("{at}: needs exactly name, version and reason"));
            continue;
        }
        let np = (!str_is(e.get("name"), |n| NAME_RE.is_match(n))).then(|| "not a plugin name".to_string());
        if let Some(x) = np.or_else(|| version_problem(e.get("version"))) {
            p.push(format!("{at}: {x}"));
        }
        if !reason_ok(e.get("reason")) {
            p.push(format!("{at}: reason must be plain text of at most 300 characters"));
        }
        let k = format!("{}@{}", tl(e.get("name")), tl(e.get("version")));
        if !seen.insert(k) {
            p.push(format!("{at}: listed twice"));
        }
    }
    for e in arr(data.get("keys")) {
        let at = format!("revoked.json key {}", json(e));
        if !e.is_object() || sorted_keys(e) != "keyId,reason" {
            p.push(format!("{at}: needs exactly keyId and reason"));
            continue;
        }
        if !str_is(e.get("keyId"), is_key_id) {
            p.push(format!("{at}: keyId must be ed25519:<64 hex>"));
        }
        if !reason_ok(e.get("reason")) {
            p.push(format!("{at}: reason must be plain text of at most 300 characters"));
        }
        if !seen.insert(tl(e.get("keyId"))) {
            p.push(format!("{at}: listed twice"));
        }
    }
    if !p.is_empty() {
        return Err(record_error(p));
    }
    Ok(())
}

/// Unicode general category Cf (format characters), as `\p{Cf}`.
fn is_format(c: char) -> bool {
    static CF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Cf}").unwrap());
    let mut b = [0u8; 4];
    CF.is_match(c.encode_utf8(&mut b))
}

pub struct PublishedDiff {
    pub changed: Vec<String>,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

/// The append-only rule between a base and a head published.json (CI, H4).
pub fn published_diff(base: &Value, head: &Value) -> PublishedDiff {
    let mut d = PublishedDiff {
        changed: vec![],
        removed: vec![],
        added: vec![],
    };
    for (name, versions) in base.as_object().into_iter().flatten() {
        for (version, rec) in versions.as_object().into_iter().flatten() {
            match head.get(name).and_then(|v| v.get(version)) {
                None => d.removed.push(format!("{name}@{version}")),
                Some(now) if stable(Some(now)) != stable(Some(rec)) => d.changed.push(format!("{name}@{version}")),
                _ => {}
            }
        }
    }
    for (name, versions) in head.as_object().into_iter().flatten() {
        for version in versions.as_object().into_iter().flatten().map(|(k, _)| k) {
            if base.get(name).and_then(|v| v.get(version)).is_none() {
                d.added.push(format!("{name}@{version}"));
            }
        }
    }
    d
}

/// The append-only rule for revoked.json (M4): head's lists start with base's lists, entry for entry.
pub fn revoked_diff(base: &Value, head: &Value) -> Vec<String> {
    let mut p = Vec::new();
    for list in ["packages", "keys"] {
        let (b, h) = (arr(base.get(list)), arr(head.get(list)));
        for (i, x) in b.iter().enumerate() {
            match h.get(i) {
                None => p.push(format!("revoked.json: {list} entry {} was removed (un-revoking is refused)", stable(Some(x)))),
                Some(y) if stable(Some(x)) != stable(Some(y)) => p.push(format!("revoked.json: {list} entry {} was changed or moved (entries are append-only)", stable(Some(x)))),
                _ => {}
            }
        }
    }
    p
}

/// The fields of an index entry that never change once a version is published.
pub const ANCHORED_FIELDS: [&str; 3] = ["contentHash", "permissions", "publishedAt"];

/// The anchor (C1, H4, M4): the local published.json and revoked.json against
/// the last signed index. Returns the problems.
pub fn anchor_problems(signed_index: &Value, published: &Value, revoked: &Value) -> Vec<String> {
    let mut p = Vec::new();
    let mut in_index = HashSet::new();
    for e in arr(signed_index.get("packages")) {
        let key = format!("{}@{}", tl(e.get("name")), tl(e.get("version")));
        in_index.insert(key.clone());
        let rec = published.get(crate::js::tl(e.get("name"))).and_then(|v| v.get(crate::js::tl(e.get("version"))));
        let Some(rec) = rec.filter(|r| crate::util::truthy(Some(r))) else {
            p.push(format!(
                "{key} is in the last signed index but not in published.json: a published version is never dropped (commit the published.json of the last publish)"
            ));
            continue;
        };
        for f in ANCHORED_FIELDS.iter().chain(["sha256", "keyId"].iter()) {
            let a = if *f == "sha256" {
                let s = match e.get("sha256") {
                    None | Some(Value::Null) => String::new(),
                    v => tl(v),
                };
                Some(Value::String(s.strip_prefix("sha256:").unwrap_or(&s).to_string()))
            } else {
                e.get(*f).cloned()
            };
            if stable(a.as_ref()) != stable(rec.get(*f)) {
                p.push(format!("{key}: published.json's {f} differs from the last signed index"));
            }
        }
    }
    for (name, versions) in published.as_object().into_iter().flatten() {
        for version in versions.as_object().into_iter().flatten().map(|(k, _)| k) {
            if !in_index.contains(&format!("{name}@{version}")) {
                p.push(format!(
                    "{name}@{version} is in published.json but not in the last signed index: only publish adds records, after it signs"
                ));
            }
        }
    }
    let mut revoked_keys: HashSet<String> = arr(revoked.get("packages")).iter().map(|r| format!("{}@{}", tl(r.get("name")), tl(r.get("version")))).collect();
    revoked_keys.extend(arr(revoked.get("keys")).iter().map(|r| tl(r.get("keyId"))));
    for r in arr(signed_index.get("revoked")) {
        let k = match r.get("keyId") {
            None | Some(Value::Null) => format!("{}@{}", tl(r.get("name")), tl(r.get("version"))),
            v => tl(v),
        };
        if !revoked_keys.contains(&k) {
            p.push(format!("{k} is revoked in the last signed index but not in revoked.json: a revocation is never undone"));
        }
    }
    p
}
