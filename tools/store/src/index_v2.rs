//! Index v2: the v1 fields every host reads (name, version, description, url,
//! sha256) plus the listing metadata, the CLI's permissions exactly as
//! `octipus plugin permissions --json` prints them, apiVersion, minOctipus, the
//! publisher, publishedAt, every published version, and the revocations of
//! revoked.json.
//!
//! Pure: everything comes in as arguments, so the same inputs give the same
//! bytes (the index is signed over its exact bytes).

use crate::js::{arr, tl};
use crate::permissions::assert_permissions;
use crate::semver::sort_semver_desc;
use crate::util::{nullish, parse_iso, pretty_nl, truthy, Obj, Result};
use anyhow::bail;
use serde_json::{json, Map, Value};

pub const BASE_URL: &str = "https://plugins.octipus.cc";
pub const PUBLISHER: &str = "Octipus";
/// The longest life hosts accept (days after generatedAt).
pub const INDEX_MAX_DAYS: i64 = 45;

pub fn tarball_name(name: &str, version: &str) -> String {
    format!("{name}-{version}.tar.gz")
}

/// `a ?? b`.
fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if nullish(a) {
        b
    } else {
        a
    }
}

fn put(m: &mut Obj, k: &str, v: Option<&Value>) {
    // JSON.stringify leaves out what is undefined.
    if let Some(v) = v {
        m.insert(k.into(), v.clone());
    }
}

/// Build the index from published.json (name → version → record), the
/// current listing, README and CHANGELOG of each plugin (`sources`), and
/// revoked.json. `expires` is required, after `generated_at`, at most
/// INDEX_MAX_DAYS after it.
pub fn build_index(published: &Value, sources: &Value, revoked: &Value, generated_at: &str, expires: Option<&str>, base_url: &str) -> Result<Value> {
    let life = match (expires.and_then(parse_iso), parse_iso(generated_at)) {
        (Some(e), Some(g)) => Some(e - g),
        _ => None,
    };
    let exp = expires.unwrap_or("undefined");
    if !life.is_some_and(|l| l > 0) {
        bail!("the index's expires ({exp}) must be a time after generatedAt ({generated_at})");
    }
    if life.unwrap() > INDEX_MAX_DAYS * 86_400_000 {
        bail!("the index's expires ({exp}) is more than {INDEX_MAX_DAYS} days after generatedAt: hosts refuse it");
    }
    let base = base_url.trim_end_matches('/');
    let empty = json!({});
    let mut packages = Vec::new();
    let mut names: Vec<&String> = published.as_object().map(|o| o.keys().collect()).unwrap_or_default();
    names.sort();
    for name in names {
        let versions: Vec<String> = published[name].as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
        for (i, version) in sort_semver_desc(&versions).iter().enumerate() {
            let rec = &published[name][version];
            let src = sources.get(name.as_str());
            let listing = or(or(src.and_then(|s| s.get("listing")), rec.get("listing")), Some(&empty)).unwrap();
            let l = |k: &str| listing.get(k);
            let latest = i == 0;
            let permissions = assert_permissions(&rec["permissions"], &format!("{name} {version}: permissions"))?;
            let api_version = or(rec.get("apiVersion"), permissions.get("apiVersion"));
            if permissions.get("name").and_then(Value::as_str) != Some(name) || permissions.get("version").and_then(Value::as_str) != Some(version) || permissions.get("apiVersion") != api_version {
                bail!(
                    "{name} {version}: permissions are for {} {} (apiVersion {}), not the entry's (apiVersion {})",
                    tl(permissions.get("name")),
                    tl(permissions.get("version")),
                    tl(permissions.get("apiVersion")),
                    tl(api_version)
                );
            }
            let null = Value::Null;
            let mut e = Map::new();
            e.insert("name".into(), json!(name));
            e.insert("version".into(), json!(version));
            put(&mut e, "description", or(or(rec.get("description"), l("summary")), Some(&json!(""))));
            e.insert("url".into(), json!(format!("{base}/dl/{}", tarball_name(name, version))));
            put(&mut e, "sha256", rec.get("sha256"));
            put(&mut e, "contentHash", rec.get("contentHash"));
            put(&mut e, "apiVersion", api_version);
            put(&mut e, "minOctipus", or(rec.get("minOctipus"), Some(&null)));
            put(&mut e, "title", or(l("title"), Some(&json!(name))));
            put(&mut e, "summary", or(l("summary"), Some(&json!(""))));
            put(&mut e, "category", or(l("category"), Some(&null)));
            put(&mut e, "tags", or(l("tags"), Some(&json!([]))));
            e.insert("icon".into(), if truthy(l("icon")) { json!(format!("{base}/{name}/{}", tl(l("icon")))) } else { null.clone() });
            e.insert(
                "screenshots".into(),
                Value::Array(arr(l("screenshots")).iter().map(|s| json!(format!("{base}/{name}/{}", tl(Some(s))))).collect()),
            );
            put(&mut e, "homepage", or(l("homepage"), Some(&null)));
            put(&mut e, "author", or(l("author"), Some(&null)));
            // The README and the changelog (which covers every version) ride on
            // the newest entry only, so the index stays far below a host's 1 MB cap.
            put(&mut e, "readme", if latest { or(src.and_then(|s| s.get("readme")), Some(&null)) } else { Some(&null) });
            put(&mut e, "changelog", if latest { or(src.and_then(|s| s.get("changelog")), Some(&null)) } else { Some(&null) });
            e.insert("publisher".into(), json!(PUBLISHER));
            put(&mut e, "license", or(l("license"), Some(&null)));
            put(&mut e, "publishedAt", rec.get("publishedAt"));
            put(&mut e, "keyId", or(rec.get("keyId"), Some(&null)));
            e.insert("permissions".into(), permissions.clone());
            put(&mut e, "deprecated", or(l("deprecated"), Some(&null)));
            packages.push(Value::Object(e));
        }
    }
    let mut revoked_list: Vec<Value> = arr(revoked.get("packages"))
        .iter()
        .map(|p| json!({ "name": p.get("name"), "version": p.get("version"), "reason": p.get("reason") }))
        .collect();
    revoked_list.extend(arr(revoked.get("keys")).iter().map(|k| json!({ "keyId": k.get("keyId"), "reason": k.get("reason") })));
    Ok(json!({
        "schema": 2,
        "generatedAt": generated_at,
        "expires": exp,
        "publisher": PUBLISHER,
        "url": format!("{base}/index.json"),
        "packages": packages,
        "revoked": revoked_list,
    }))
}

/// The index as the exact bytes that are signed and served.
pub fn serialize_index(index: &Value) -> String {
    pretty_nl(index)
}

/// Whether `name@version` (or `key_id`) is revoked in an index's `revoked` list.
pub fn is_revoked<'a>(index: &'a Value, name: &str, version: &str, key_id: Option<&str>) -> Option<&'a Value> {
    arr(index.get("revoked")).iter().find(|r| {
        (r.get("name").and_then(Value::as_str) == Some(name) && r.get("version").and_then(Value::as_str) == Some(version)) || key_id.is_some_and(|k| r.get("keyId").and_then(Value::as_str) == Some(k))
    })
}
