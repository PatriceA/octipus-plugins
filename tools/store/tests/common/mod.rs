//! Shared test helpers: the permissions fixtures of tests/fixtures/permissions.mjs,
//! JavaScript-style object spread, and a temporary git repository.
#![allow(dead_code)]

pub mod market;

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

/// `{ ...a, ...b }`: keys of `b` overwrite in place, new ones go last.
pub fn merge(a: &Value, b: Value) -> Value {
    let mut m = a.as_object().cloned().unwrap_or_default();
    for (k, v) in b.as_object().cloned().unwrap_or_default() {
        m.insert(k, v);
    }
    Value::Object(m)
}

/// `a` without `key`, keeping the order of the rest.
pub fn without(a: &Value, key: &str) -> Value {
    let mut m = a.as_object().cloned().unwrap_or_default();
    m.shift_remove(key);
    Value::Object(m)
}

/// `{ ...without(a, key), [key]: a[key] }`: `key` moved to the end.
pub fn moved_last(a: &Value, key: &str) -> Value {
    let mut m: Map<String, Value> = without(a, key).as_object().cloned().unwrap();
    m.insert(key.into(), a[key].clone());
    Value::Object(m)
}

/// What the pinned CLI prints for tests/fixtures/plugins/reader, at `version`.
pub fn reader_permissions(version: &str) -> Value {
    json!({
        "name": "reader", "version": version, "apiVersion": "1.0.0", "runtime": "package",
        "host": ["model:complete", "notes:write", "tasks:write", "web:read"], "network": [], "secrets": [], "settings": [], "store": null,
        "tools": [{ "name": "create_tasks", "effect": "write" }, { "name": "read_url", "effect": "read" }, { "name": "reader_action", "effect": "read" }, { "name": "save_note", "effect": "write" }],
        "effects": { "read": 2, "write": 2, "external": 0 },
        "contributions": { "commands": [], "schedules": [], "events": [], "prompt": null, "context": null },
        "pages": [{ "path": "read", "title": "Reader", "entry": "index.html" }],
        "ui": { "dir": "ui", "sha256": "be6a9400341b5851b0091846224ea4262fdbd496bc22645e2135b9c38488dbfd" },
        "dashboards": [],
        "trustedInput": false, "maxProtection": 1,
    })
}

/// A small package's permissions (smallPermissions).
pub struct Small<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub host: &'a [&'a str],
    pub tools: Option<Value>,
    pub store: Value,
}

impl Default for Small<'_> {
    fn default() -> Self {
        Small {
            name: "x",
            version: "1.0.0",
            host: &[],
            tools: None,
            store: Value::Null,
        }
    }
}

pub fn small(o: Small) -> Value {
    let tools = o.tools.unwrap_or_else(|| json!([{ "name": "t", "effect": "read" }]));
    let mut effects = json!({ "read": 0, "write": 0, "external": 0 });
    for t in tools.as_array().unwrap() {
        let e = t["effect"].as_str().unwrap();
        effects[e] = json!(effects[e].as_i64().unwrap() + 1);
    }
    let mut host: Vec<&str> = o.host.to_vec();
    host.sort();
    json!({
        "name": o.name, "version": o.version, "apiVersion": "1.0.0", "runtime": "package", "host": host, "network": [],
        "secrets": [], "settings": [], "store": o.store,
        "tools": tools, "effects": effects,
        "contributions": { "commands": [], "schedules": [], "events": [], "prompt": null, "context": null },
        "pages": [], "ui": null, "dashboards": [], "trustedInput": false, "maxProtection": 1,
    })
}

pub fn small_default() -> Value {
    small(Small::default())
}

/// A fresh temporary directory, removed on drop.
pub struct Tmp(pub PathBuf);

impl Tmp {
    pub fn new(prefix: &str) -> Tmp {
        Tmp(store::safe_fs::mkdtemp(prefix).expect("a temporary directory"))
    }
    pub fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run `git` in `repo`; panics on failure.
pub fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(repo).output().expect("git runs");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `git init` with a user, on branch main.
pub fn git_init(repo: &Path) {
    std::fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.email", "t@e"]);
    git(repo, &["config", "user.name", "t"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
}

/// The error text of a failed `Result`, for `assert_match`.
pub fn err<T>(r: anyhow::Result<T>) -> String {
    match r {
        Ok(_) => panic!("expected an error"),
        Err(e) => format!("{e:#}"),
    }
}

/// Whether `s` matches the regular expression `re`.
pub fn matches_re(s: &str, re: &str) -> bool {
    regex::Regex::new(re).unwrap().is_match(s)
}

#[macro_export]
macro_rules! assert_match {
    ($s:expr, $re:expr) => {{
        let owned = &$s;
        let s: &str = owned.as_ref();
        assert!($crate::common::matches_re(s, $re), "{:?} does not match /{}/", s, $re);
    }};
}
