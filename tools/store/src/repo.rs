//! The repository's plugins, published.json and revoked.json, and which
//! changed paths are a plugin's and which need a maintainer (H5).

use crate::records::{validate_published, validate_revoked};
use crate::safe_fs::{read_text_under, walk_regular};
use crate::semver::{compare_semver, max_semver};
use crate::util::{parse_json, Obj, Result};
use anyhow::bail;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub const PLUGINS_DIR: &str = "plugins";
pub const MANIFEST: &str = "octipus-plugin.json";

/// The install limits of an Octipus host (docs/PLUGIN-PACKAGES.md#remote-install).
pub const UNPACKED_BYTES: u64 = 200 * 1024 * 1024;
pub const MAX_FILES: usize = 20_000;
pub const TARBALL_BYTES: u64 = 50 * 1024 * 1024;
pub const ICON_BYTES: u64 = 256 * 1024;
pub const SCREENSHOT_BYTES: u64 = 1024 * 1024;
pub const INDEX_BYTES: u64 = 1024 * 1024;

/// A plugin directory that is never published: `_template`, `.anything`.
pub fn is_skipped(dir_name: &str) -> bool {
    dir_name.starts_with('_') || dir_name.starts_with('.')
}

fn plugin_of(p: &str, need_rest: bool) -> Option<&str> {
    let rest = p.strip_prefix("plugins/")?;
    let (name, tail) = rest.split_once('/')?;
    (!name.is_empty() && (!need_rest || !tail.is_empty())).then_some(name)
}

/// The plugin directory names touched by a list of changed paths (sorted).
pub fn changed_plugin_dirs<S: AsRef<str>>(paths: &[S]) -> Vec<String> {
    let mut out: Vec<String> = paths.iter().filter_map(|p| plugin_of(p.as_ref(), false)).map(String::from).collect();
    out.sort();
    out.dedup();
    out
}

/// The changed paths that are not inside one publishable plugin directory.
pub fn outside_plugin_paths<S: AsRef<str>>(paths: &[S]) -> Vec<String> {
    paths.iter().map(AsRef::as_ref).filter(|p| plugin_of(p, true).is_none_or(is_skipped)).map(String::from).collect()
}

/// The plugin directory names under `root`/plugins (sorted; real directories only), without the skipped ones unless asked.
pub fn plugin_dirs(root: &Path, include_skipped: bool) -> Result<Vec<String>> {
    let dir = root.join(PLUGINS_DIR);
    let Ok(st) = fs::symlink_metadata(&dir) else { return Ok(vec![]) };
    if !st.is_dir() {
        bail!("plugins/ is not a directory");
    }
    let mut out = Vec::new();
    for e in fs::read_dir(&dir)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if e.file_type()?.is_dir() && (include_skipped || !is_skipped(&name)) {
            out.push(name);
        }
    }
    out.sort();
    Ok(out)
}

/// published.json under `root`, read without following links and validated strictly.
pub fn read_published(root: &Path) -> Result<Value> {
    let text = read_text_under(root, "published.json", 16 * 1024 * 1024, true)?;
    let v = match text {
        None => json!({}),
        Some(t) => parse_json(&t, "published.json")?,
    };
    validate_published(&v)?;
    Ok(v)
}

/// revoked.json under `root`, read without following links and validated strictly.
pub fn read_revoked(root: &Path) -> Result<Value> {
    let text = read_text_under(root, "revoked.json", 4 * 1024 * 1024, true)?;
    let v = match text {
        None => json!({ "packages": [], "keys": [] }),
        Some(t) => parse_json(&t, "revoked.json")?,
    };
    validate_revoked(&v)?;
    Ok(v)
}

/// The newest published version of `name`, or None.
pub fn latest_published(published: &Value, name: &str) -> Result<Option<String>> {
    match published.get(name).and_then(Value::as_object) {
        Some(o) if !o.is_empty() => max_semver(o.keys().map(String::as_str)),
        _ => Ok(None),
    }
}

/// published.json with `record` added under name and version (a new value; keys sorted).
pub fn with_published(published: &Value, name: &str, version: &str, record: Value) -> Result<Value> {
    let mut next = published.as_object().cloned().unwrap_or_default();
    let mut versions = next.get(name).and_then(Value::as_object).cloned().unwrap_or_default();
    versions.insert(version.to_string(), record);
    let mut vs: Vec<(String, Value)> = versions.into_iter().collect();
    let mut err = None;
    vs.sort_by(|(a, _), (b, _)| {
        compare_semver(a, b).unwrap_or_else(|e| {
            err.get_or_insert(e);
            std::cmp::Ordering::Equal
        })
    });
    if let Some(e) = err {
        return Err(e);
    }
    next.insert(name.to_string(), Value::Object(vs.into_iter().collect()));
    let mut all: Vec<(String, Value)> = next.into_iter().collect();
    all.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok(Value::Object(all.into_iter().collect::<Obj>()))
}

/// The text published.json is written as.
pub fn serialize_published(data: &Value) -> String {
    crate::util::pretty_nl(data)
}

/// Overwrite the regular file `root/name` (never through a link).
pub fn overwrite_regular(root: &Path, name: &str, text: &str) -> Result<()> {
    let p = root.join(name);
    let mut f = OpenOptions::new()
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&p)
        .map_err(|e| crate::util::node_err(&e, "open", &p))?;
    f.write_all(text.as_bytes())?;
    Ok(())
}

/// Count the files and bytes under `dir`; a link or special file is an error.
pub fn measure_tree(dir: &Path) -> Result<(usize, u64)> {
    let (files, _) = walk_regular(dir)?;
    Ok((files.len(), files.iter().map(|f| f.size).sum()))
}

/// `published[name][version]`, when there.
pub fn record<'a>(published: &'a Value, name: &str, version: &str) -> Option<&'a Value> {
    published.get(name)?.get(version)
}

/// Every (name, version, record) of published.json, in its order.
pub fn records(published: &Value) -> Vec<(String, String, Value)> {
    let mut out = Vec::new();
    for (name, versions) in published.as_object().into_iter().flatten() {
        for (version, rec) in versions.as_object().into_iter().flatten() {
            out.push((name.clone(), version.clone(), rec.clone()));
        }
    }
    out
}

/// This repository: the nearest directory above the running binary that has
/// OCTIPUS_REF and tools/store/Cargo.toml (the binary is built in the
/// repository), else the current directory.
pub fn repo_root() -> std::path::PathBuf {
    let exe = std::env::current_exe().ok().and_then(|e| e.canonicalize().ok());
    exe.as_deref()
        .and_then(|e| {
            e.ancestors()
                .find(|d| d.join("OCTIPUS_REF").is_file() && d.join("tools/store/Cargo.toml").is_file())
                .map(Path::to_path_buf)
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
}

/// Write a new file (`fs.writeFileSync(f, data, { flag: 'wx' })`).
pub fn write_exclusive(file: &Path, data: &[u8]) -> Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).open(file).map_err(|e| crate::util::node_err(&e, "open", file))?;
    f.write_all(data)?;
    Ok(())
}
