//! Check a pull request, or local commits, as data: what CI's `check` job
//! runs, from the BASE branch's build of this binary, on the pull request's
//! tree. It runs none of the pull request's code (no `npm test`, no server:
//! those run in the separate sandboxed `test` job, `store test-plugins`).
//!
//!   store check [--repo <git dir>] [--base <rev>] [--head <rev>]
//!               [--plugin <name>… | --all]
//!               [--index-from <file|url>] [--keys-from <file|url>] [--root-pub <file>…]
//!               [--summary check-summary.md] [--result check-result.json]
//!
//! --base defaults to origin/main and --head to HEAD: it checks what is
//! committed, never the working tree, reading everything from git's objects.
//!
//! For the pull request as a whole: no link or submodule anywhere;
//! published.json and revoked.json append-only against the base (a record
//! added to published.json must be one the live signed index already has);
//! every changed path outside plugins/<name>/ is listed. For each changed
//! plugin directory, exported from git into a temporary directory: the
//! manifest before anything else runs; name and version rules; `octipus plugin
//! validate`, the listing schema and text rules, README.md and CHANGELOG.md;
//! the host's install limits; no `runtime: in-process`; no dependencies; a
//! version greater than the base's published one, and the permissions diff.
//! It writes check-result.json and a Markdown summary rendered from it, and
//! exits 1 on any problem (2 when it could not check).

use crate::args::{Args, Kind};
use crate::check_result::validate_check_result;
use crate::git::{assert_tree_clean, changed_paths, check_commit, export_tree, git, ls_tree, show_file};
use crate::js::{arr, tl};
use crate::listing::{check_listing, listing_images, listing_warnings, unknown_licenses, LISTING_FILE};
use crate::octi::{octipus_ref, Cli};
use crate::permissions::{diff_permissions, network_warnings, permissions_problems};
use crate::records::{name_problem, published_diff, revoked_diff, validate_published, validate_revoked, version_problem};
use crate::repo::{
    changed_plugin_dirs, is_skipped, latest_published, measure_tree, outside_plugin_paths, record, repo_root, ICON_BYTES, MANIFEST, MAX_FILES, PLUGINS_DIR, SCREENSHOT_BYTES, TARBALL_BYTES,
    UNPACKED_BYTES,
};
use crate::safe_fs::{check_rel_path, mkdtemp, read_file_under, read_text_under, SafeDir};
use crate::semver::compare_semver;
use crate::summary::{render_summary, Run};
use crate::text::{CHANGELOG_BYTES, LISTING_BYTES, MANIFEST_BYTES, README_BYTES};
use crate::trust::{read_source, verify_keys_json, LIVE_INDEX, LIVE_KEYS};
use crate::util::{json, now_ms, parse_json, pretty_nl, stable, truthy, Result};
use anyhow::anyhow;
use regex::Regex;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// `${(n / 1024 / 1024).toFixed(1)} MB`.
fn mb(n: u64) -> String {
    let tenths = (n * 10 + 524_288) / 1_048_576;
    format!("{}.{} MB", tenths / 10, tenths % 10)
}

fn cap(s: &str, n: usize) -> String {
    crate::util::cap(s, n)
}

fn cap1(s: &str) -> String {
    cap(s, 3900)
}

/// Whether CHANGELOG.md has a heading naming `version` (`## 1.2.0`, `## [1.2.0] - 2026-11-10`).
pub fn changelog_has_version(text: &str, version: &str) -> bool {
    Regex::new(&format!(r"(?m)^#{{1,6}}\s+\[?v?{}\]?(\s|$)", regex::escape(version))).is_ok_and(|re| re.is_match(text))
}

/// A text file of the plugin: Ok(None) when absent; Err(message) when it is not a regular file or too large.
fn read_capped(dir: &Path, name: &str, max: u64) -> std::result::Result<Option<String>, String> {
    read_text_under(dir, name, max, true).map_err(|e| format!("{name}: {e}"))
}

/// The CLI, or why there is none (reported as each step's error, as before).
pub struct LazyCli(std::result::Result<Cli, String>);

impl LazyCli {
    pub fn new() -> LazyCli {
        LazyCli(Cli::new(&repo_root()).map_err(|e| e.to_string()))
    }
    fn get(&self) -> Result<&Cli> {
        self.0.as_ref().map_err(|e| anyhow!("{e}"))
    }
}

impl Default for LazyCli {
    fn default() -> Self {
        Self::new()
    }
}

fn message(p: &Value) -> String {
    match p {
        Value::String(s) => s.clone(),
        _ => match p.get("message").filter(|m| !m.is_null()) {
            Some(m) => tl(Some(m)),
            None => json(p),
        },
    }
}

/// Check the plugin exported into `dir` (from plugins/<dir_name>); a plugin entry of check-result.json.
pub fn check_plugin(cli: &LazyCli, dir: &Path, dir_name: &str, published: &Value) -> Value {
    let template = is_skipped(dir_name);
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut steps: Vec<Value> = Vec::new();
    let mut step = |name: &str, status: &str| steps.push(json!({ "name": name, "status": cap(status, 900) }));
    let mut name: Option<String> = None;
    let mut version: Option<String> = None;
    let mut published_version: Option<String> = None;
    let mut permissions = Value::Null;
    let (mut widened, mut first_version) = (false, false);
    let mut changes: Vec<Value> = Vec::new();

    // 0. A plugin package, before any tool looks at it.
    let legacy = read_capped(dir, "plugin.json", 1);
    if !matches!(legacy, Ok(None)) {
        errors.push("plugin.json is a legacy plugin, which the marketplace does not take: convert it to a plugin package with octipus-plugin.json".into());
    }
    let m = read_capped(dir, MANIFEST, MANIFEST_BYTES);
    match &m {
        Err(e) => errors.push(e.clone()),
        Ok(None) => errors.push(format!("{MANIFEST} is missing: a plugin is a plugin package (see plugins/_template-rust)")),
        Ok(Some(_)) => {}
    }
    if !errors.is_empty() {
        step("plugin package", "refused before any check");
        return finish(
            dir_name,
            template,
            name,
            version,
            published_version,
            errors,
            warnings,
            steps,
            permissions,
            widened,
            first_version,
            changes,
        );
    }

    let manifest = match parse_json(m.as_ref().unwrap().as_deref().unwrap(), MANIFEST) {
        Ok(v) => {
            name = v.get("name").and_then(Value::as_str).map(|s| cap(s, 100));
            version = v.get("version").and_then(Value::as_str).map(|s| cap(s, 100));
            Some(v)
        }
        Err(e) => {
            errors.push(e.to_string());
            None
        }
    };
    let field = |k: &str| manifest.as_ref().and_then(|m| m.get(k));
    if !template {
        if let Some(np) = name_problem(field("name")) {
            errors.push(np);
        } else if field("name").and_then(Value::as_str) != Some(dir_name) {
            errors.push(format!("the directory is plugins/{dir_name} but the manifest names \"{}\": they must match", tl(field("name"))));
        }
    }
    let vp = version_problem(field("version"));
    if let Some(vp) = &vp {
        errors.push(vp.clone());
    }
    if !matches!(read_capped(dir, "octipus-plugin.sig", 4096), Ok(None)) {
        errors.push("octipus-plugin.sig is committed: a submission carries no signature (the key holder signs on publishing); remove it".into());
    }

    // 1. The contract, by Octipus's own validator.
    match cli.get().and_then(|c| c.validate(dir)) {
        Ok(v) => {
            errors.extend(arr(v.get("problems")).iter().map(|p| format!("validate: {}", message(p))));
            warnings.extend(arr(v.get("warnings")).iter().map(|w| format!("validate: {}", message(w))));
            step("octipus plugin validate", if truthy(v.get("ok")) { "passed" } else { "failed" });
        }
        Err(e) => {
            errors.push(format!("octipus plugin validate: {e}"));
            step("octipus plugin validate", "error");
        }
    }

    // 2. The listing, README and CHANGELOG.
    match read_capped(dir, LISTING_FILE, LISTING_BYTES) {
        Err(e) => errors.push(e),
        Ok(None) => {
            errors.push(format!("{LISTING_FILE} is missing (see plugins/_template-rust/{LISTING_FILE})"));
            step(LISTING_FILE, "missing");
        }
        Ok(Some(text)) => match parse_json(&text, LISTING_FILE) {
            Err(e) => errors.push(e.to_string()),
            // `if (listing)`: a JSON null, false, 0 or "" is not checked further.
            Ok(listing) if !truthy(Some(&listing)) => {}
            Ok(listing) => {
                let problems = check_listing(&listing);
                errors.extend(problems.iter().map(|p| format!("{LISTING_FILE}: {p}")));
                if problems.is_empty() {
                    warnings.extend(listing_warnings(&listing).into_iter().map(|w| format!("{LISTING_FILE}: {w}")));
                    for id in unknown_licenses(listing.get("license").and_then(Value::as_str)) {
                        warnings.push(format!("licence {id} is not on the list of known open source licences: the reviewer checks it"));
                    }
                    for (i, img) in listing_images(&listing).iter().enumerate() {
                        let limit = if i == 0 && truthy(listing.get("icon")) { ICON_BYTES } else { SCREENSHOT_BYTES };
                        match read_file_under(dir, img, limit, true) {
                            Ok(None) => errors.push(format!("{LISTING_FILE}: {img} does not exist in the plugin directory")),
                            Ok(Some(_)) => {}
                            Err(e) => errors.push(format!("{LISTING_FILE}: {e}")),
                        }
                    }
                }
                step(LISTING_FILE, if problems.is_empty() { "passed" } else { "failed" });
            }
        },
    }
    let readme = read_capped(dir, "README.md", README_BYTES);
    let readme_ok = matches!(&readme, Ok(Some(t)) if !t.trim().is_empty());
    match &readme {
        Err(e) => errors.push(e.clone()),
        _ if !readme_ok => errors.push("README.md is missing or empty: say what it does, how to set it up and the secrets it needs".into()),
        _ => {}
    }
    let changelog = read_capped(dir, "CHANGELOG.md", CHANGELOG_BYTES);
    let changelog_ok = matches!(&changelog, Ok(Some(t)) if !t.trim().is_empty());
    match &changelog {
        Err(e) => errors.push(e.clone()),
        _ if !changelog_ok => errors.push("CHANGELOG.md is missing or empty".into()),
        Ok(Some(text)) => {
            if let Some(v) = version.as_deref().filter(|v| !v.is_empty() && vp.is_none() && !template) {
                if !changelog_has_version(text, v) {
                    errors.push(format!("CHANGELOG.md has no heading for {v} (e.g. \"## {v}\")"));
                }
            }
        }
        Ok(None) => {}
    }
    step("README.md and CHANGELOG.md", if readme_ok && changelog_ok { "present" } else { "missing" });

    // 3. Dependencies: dependency-free or vendored.
    match read_capped(dir, "package.json", 256 * 1024) {
        Err(e) => errors.push(e),
        Ok(None) => {}
        Ok(Some(text)) => match parse_json(&text, "package.json") {
            Err(e) => errors.push(e.to_string()),
            Ok(pkg) => {
                let deps: Vec<String> = match pkg.get("dependencies") {
                    Some(Value::Object(o)) => o.keys().cloned().collect(),
                    Some(Value::Array(a)) => (0..a.len()).map(|i| i.to_string()).collect(),
                    Some(Value::String(s)) => (0..crate::util::js_len(s)).map(|i| i.to_string()).collect(),
                    _ => vec![],
                };
                if !deps.is_empty() {
                    errors.push(format!(
                        "package.json declares dependencies ({}): a package installs as it is, so vendor them or bundle the server into one file",
                        deps.join(", ")
                    ));
                }
            }
        },
    }

    // 4. Permissions, in the exact shape an index carries; in-process refused.
    match cli.get().and_then(|c| c.permissions(dir)) {
        Ok(perm) => {
            let problems = permissions_problems(&perm);
            if !problems.is_empty() {
                errors.extend(problems.iter().map(|p| format!("octipus plugin permissions: {p}")));
                step("octipus plugin permissions", "not the index shape");
            } else {
                if perm.get("runtime").and_then(Value::as_str) == Some("in-process") {
                    errors.push("runtime \"in-process\" is refused: the marketplace carries sandboxed packages only".into());
                }
                // A template carries no built component (it is never published).
                if perm.get("runtime").and_then(Value::as_str) == Some("wasm") && !template {
                    let layout = manifest.as_ref().map_or_else(Vec::new, |mf| crate::wasm::layout_problems(dir, mf));
                    step("wasm source", if layout.is_empty() { "Cargo.toml, Cargo.lock and the component present" } else { "incomplete" });
                    errors.extend(layout);
                }
                warnings.extend(network_warnings(&perm));
                permissions = perm;
                step("octipus plugin permissions", "read");
            }
        }
        Err(e) => {
            errors.push(format!("octipus plugin permissions: {e}"));
            step("octipus plugin permissions", "error");
        }
    }

    // 5. The version against the base's published.json, and the diff.
    let content_hash = match cli.get().and_then(|c| c.hash(dir)) {
        Ok(h) => h.get("contentHash").filter(|c| !c.is_null()).cloned(),
        Err(e) => {
            errors.push(format!("octipus plugin hash: {e}"));
            None
        }
    };
    let hash_ok = content_hash.as_ref().is_some_and(|c| truthy(Some(c)));
    if let Some(n) = name.clone().filter(|n| !n.is_empty() && !template && name_problem(Some(&json!(n))).is_none() && vp.is_none()) {
        let v = version.clone().unwrap_or_default();
        let latest = latest_published(published, &n).ok().flatten();
        published_version = latest.clone();
        let same = record(published, &n, &v);
        let unchanged = same.is_some_and(|s| content_hash.is_some() && s.get("contentHash") == content_hash.as_ref());
        if let Some(s) = same {
            if !hash_ok || s.get("contentHash") != content_hash.as_ref() {
                errors.push(format!("{v} is already published with other content: bump the version (and add it to CHANGELOG.md)"));
            } else {
                step("version", "already published, unchanged");
            }
        } else if let Some(l) = latest.as_deref().filter(|l| compare_semver(&v, l).is_ok_and(|o| o != Ordering::Greater)) {
            errors.push(format!("version {v} is not greater than the published {l}: a new version must be greater"));
        } else {
            step(
                "version",
                &match &latest {
                    Some(l) => format!("{l} → {v}"),
                    None => format!("{v} (new plugin)"),
                },
            );
        }
        if !permissions.is_null() {
            let base = latest.as_ref().and_then(|l| record(published, &n, l)).and_then(|r| r.get("permissions"));
            if unchanged {
                (widened, first_version) = (false, false);
            } else {
                let d = diff_permissions(base, &permissions);
                widened = d.widened;
                first_version = d.first_version;
                if !d.first_version {
                    changes = d.changes.iter().map(|c| json!({ "change": c.change, "text": cap(&c.text, 900), "widens": c.widens })).collect();
                }
            }
        }
    }

    // 6. Size: the host's install limits.
    match measure_tree(dir) {
        Ok((files, bytes)) => {
            if files > MAX_FILES {
                errors.push(format!("{files} files; an install takes at most {MAX_FILES}"));
            }
            if bytes > UNPACKED_BYTES {
                errors.push(format!("{}; an install takes at most {}", mb(bytes), mb(UNPACKED_BYTES)));
            }
            // A wasm package is packed only after its sandboxed rebuild (the
            // test job, CI's build): this job runs nothing of the submission.
            let wasm = permissions.get("runtime").and_then(Value::as_str) == Some("wasm");
            if wasm {
                step("size", &format!("{files} files, {} (packed after the rebuild)", mb(bytes)));
            }
            match (!wasm).then(|| mkdtemp("octipus-check-pack-")) {
                None => {}
                Some(Err(e)) => errors.push(e.to_string()),
                Some(Ok(tmp)) => {
                    let out = tmp.join("p.tar.gz");
                    match cli.get().and_then(|c| c.pack(dir, &out)).and_then(|p| Ok((p, std::fs::metadata(&out)?.len()))) {
                        Ok((packed, size)) => {
                            if size > TARBALL_BYTES {
                                errors.push(format!("the tarball is {}; a remote install reads at most {}", mb(size), mb(TARBALL_BYTES)));
                            }
                            if hash_ok && packed.get("contentHash") != content_hash.as_ref() {
                                errors.push("pack and hash disagree on the content hash".into());
                            }
                            step("size", &format!("{files} files, {}, tarball {}", mb(bytes), mb(size)));
                        }
                        Err(e) => {
                            errors.push(format!("octipus plugin pack: {e}"));
                            step("size", &format!("{files} files, {}; pack failed", mb(bytes)));
                        }
                    }
                    let _ = std::fs::remove_dir_all(&tmp);
                }
            }
        }
        Err(e) => errors.push(e.to_string()),
    }
    finish(
        dir_name,
        template,
        name,
        version,
        published_version,
        errors,
        warnings,
        steps,
        permissions,
        widened,
        first_version,
        changes,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish(
    dir_name: &str,
    template: bool,
    name: Option<String>,
    version: Option<String>,
    published_version: Option<String>,
    errors: Vec<String>,
    warnings: Vec<String>,
    steps: Vec<Value>,
    permissions: Value,
    widened: bool,
    first_version: bool,
    changes: Vec<Value>,
) -> Value {
    let errors: Vec<String> = errors.iter().map(|e| cap1(e)).collect();
    json!({
        "dir": format!("{PLUGINS_DIR}/{dir_name}"),
        "name": name,
        "version": version,
        "publishedVersion": published_version,
        "template": template,
        "ok": errors.is_empty(),
        "widened": widened,
        "firstVersion": first_version,
        "errors": errors,
        "warnings": warnings.iter().map(|w| cap1(w)).collect::<Vec<_>>(),
        "steps": steps,
        "permissions": permissions,
        "changes": changes,
    })
}

/// The root public keys in the base commit's keys/root/.
fn base_root_pubs(repo: &Path, base: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for e in ls_tree(repo, base, &["keys/root"])?.iter().filter(|e| e.path.ends_with(".pub")) {
        out.push(show_file(repo, base, &e.path)?.unwrap_or_else(|| "null".into()));
    }
    Ok(out)
}

/// Where the signed index and keys.json come from.
pub struct Sources {
    pub index_from: String,
    pub keys_from: String,
    pub root_pubs: Option<Vec<String>>,
}

impl Default for Sources {
    fn default() -> Self {
        Sources {
            index_from: LIVE_INDEX.into(),
            keys_from: LIVE_KEYS.into(),
            root_pubs: None,
        }
    }
}

/// Records a pull request adds to published.json must be exactly entries of
/// the live signed index (verified with the root keys of the base).
fn additions_problems(cli: &LazyCli, added: &[String], head: &Value, repo: &Path, base: &str, src: &Sources) -> Vec<String> {
    if added.is_empty() {
        return vec![];
    }
    let mut p = Vec::new();
    let mut work = match SafeDir::temp("octipus-check-index-") {
        Ok(w) => w,
        Err(e) => return vec![format!("published.json adds {}, which could not be checked against the signed index: {e}", added.join(", "))],
    };
    let r = (|| -> Result<Option<String>> {
        let roots = match &src.root_pubs {
            Some(r) if !r.is_empty() => r.clone(),
            _ => base_root_pubs(repo, base)?,
        };
        let keys_bytes = read_source(&src.keys_from, 2 * 1024 * 1024)?;
        let keys_sig = String::from_utf8_lossy(&read_source(&format!("{}.sig", src.keys_from), 4096)?).into_owned();
        let keys = verify_keys_json(&keys_bytes, &keys_sig, &roots, now_ms())?;
        let bytes = read_source(&src.index_from, 2 * 1024 * 1024)?;
        let f = work.write("index.json", &bytes)?;
        let sig = read_source(&format!("{}.sig", src.index_from), 4096)?;
        work.write("index.json.sig", &sig)?;
        let mut pubs: Vec<PathBuf> = Vec::new();
        for (i, k) in keys.endorsed.iter().enumerate() {
            pubs.push(work.write(&format!("k{i}.pub"), tl(k.get("publicKey")))?);
        }
        let v = cli.get()?.verify_index(&f, &pubs)?;
        if !truthy(v.get("valid")) {
            let why = v.get("error").filter(|e| !e.is_null()).map_or("invalid".into(), |e| tl(Some(e)));
            return Ok(Some(format!("published.json adds {}, but the signed index does not verify: {why}", added.join(", "))));
        }
        let index: Value = serde_json::from_slice(&bytes)?;
        for key in added {
            let (name, version) = key.split_once('@').unwrap_or((key, ""));
            let e = arr(index.get("packages")).iter().find(|x| x["name"] == name && x["version"] == version);
            let Some(e) = e else {
                p.push(format!("published.json adds {key}, which the signed index does not have: only publish adds records"));
                continue;
            };
            let rec = &head[name][version];
            for fld in ["sha256", "contentHash", "keyId", "permissions", "publishedAt"] {
                if stable(e.get(fld)) != stable(rec.get(fld)) {
                    p.push(format!("published.json adds {key} with a {fld} other than the signed index's"));
                }
            }
        }
        Ok(None)
    })();
    work.remove();
    match r {
        Ok(Some(one)) => vec![one],
        Ok(None) => p,
        Err(e) => {
            p.push(format!("published.json adds {}, which could not be checked against the signed index: {e}", added.join(", ")));
            p
        }
    }
}

fn read_records(repo: &Path, commit: &str, file: &str, empty: Value, validate: fn(&Value) -> Result<()>) -> Result<Value> {
    let v = match show_file(repo, commit, file)? {
        None => empty,
        Some(t) => parse_json(&t, file)?,
    };
    validate(&v)?;
    Ok(v)
}

/// Check `head` against `base` in the git repository `repo`; returns check-result.json.
pub fn check_commits(repo: &Path, base: &str, head: &str, only: &[String], all: bool, src: &Sources, log: &mut dyn FnMut(&str)) -> Result<Value> {
    let cli = LazyCli::new();
    let rev = |x: &str| -> Result<String> { Ok(check_commit(&git(repo, &["rev-parse", "--verify", "--quiet", &format!("{x}^{{commit}}")]).unwrap_or_default(), x)?.to_string()) };
    let base_sha = rev(base)?;
    let head_sha = rev(head)?;
    let mut problems: Vec<String> = Vec::new();
    if let Err(e) = assert_tree_clean(repo, &head_sha) {
        problems.push(e.to_string());
    }
    let changed = changed_paths(repo, &base_sha, &head_sha)?;
    let outside = outside_plugin_paths(&changed);

    let base_published = match read_records(repo, &base_sha, "published.json", json!({}), validate_published) {
        Ok(v) => v,
        Err(e) => {
            problems.push(format!("the base's published.json: {e}"));
            json!({})
        }
    };
    match read_records(repo, &head_sha, "published.json", json!({}), validate_published) {
        Ok(head_published) => {
            let d = published_diff(&base_published, &head_published);
            for k in &d.removed {
                problems.push(format!("published.json: {k} was removed. A published version stays published; to withdraw it, add it to revoked.json"));
            }
            for k in &d.changed {
                problems.push(format!(
                    "published.json: {k} was changed. A published record never changes (re-signing it with other content is refused)"
                ));
            }
            problems.extend(additions_problems(&cli, &d.added, &head_published, repo, &base_sha, src));
        }
        Err(e) => {
            let m = e.to_string();
            problems.push(if m.starts_with("published.json") { m } else { format!("published.json: {m}") });
        }
    }
    let empty_revoked = json!({ "packages": [], "keys": [] });
    match read_records(repo, &base_sha, "revoked.json", empty_revoked.clone(), validate_revoked)
        .and_then(|b| Ok((b, read_records(repo, &head_sha, "revoked.json", empty_revoked.clone(), validate_revoked)?)))
    {
        Ok((b, h)) => problems.extend(revoked_diff(&b, &h)),
        Err(e) => problems.push(e.to_string()),
    }

    let dirs: Vec<String> = if !only.is_empty() {
        only.to_vec()
    } else if all {
        ls_tree(repo, &head_sha, &["plugins"])?
            .iter()
            .filter_map(|e| e.path.split('/').nth(1).filter(|s| !s.is_empty()).map(String::from))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    } else {
        changed_plugin_dirs(&changed)
    };
    let mut results = Vec::new();
    for d in &dirs {
        if check_rel_path(&format!("{PLUGINS_DIR}/{d}"), "path").is_err() || d.contains('/') {
            problems.push(format!("{} is not a plugin directory name", crate::util::jstr(d)));
            continue;
        }
        log(&format!("checking plugins/{d}"));
        let mut work = SafeDir::temp("octipus-check-")?;
        match export_tree(repo, &head_sha, &mut work, &format!("{PLUGINS_DIR}/{d}"), "p") {
            Err(e) => results.push(json!({ "dir": format!("{PLUGINS_DIR}/{d}"), "name": null, "version": null, "publishedVersion": null, "template": is_skipped(d), "ok": false, "widened": false, "firstVersion": false, "errors": [cap1(&e.to_string())], "warnings": [], "steps": [], "permissions": null, "changes": [] })),
            // Never published, so nothing of it is in the index.
            Ok(0) if is_skipped(d) => log(&format!("plugins/{d} was removed")),
            Ok(0) => problems.push(format!("plugins/{d} was removed. Its published versions stay in the index; to withdraw them, list them in revoked.json.")),
            Ok(_) => match work.path("p") {
                Ok(p) => results.push(check_plugin(&cli, &p, d, &base_published)),
                Err(e) => {
                    work.remove();
                    return Err(e);
                }
            },
        }
        work.remove();
    }

    let ok = problems.is_empty() && results.iter().all(|r| r["ok"] == true);
    let result = json!({
        "schema": 1,
        "kind": "octipus-plugins-check",
        "base": base_sha,
        "head": head_sha,
        "octipusRef": octipus_ref(&repo_root())?,
        "ok": ok,
        "widened": results.iter().any(|r| r["widened"] == true),
        "needsMaintainer": !outside.is_empty(),
        "problems": problems.iter().take(200).map(|p| cap1(p)).collect::<Vec<_>>(),
        "outside": outside.iter().take(500).map(|p| cap(p, 1000)).collect::<Vec<_>>(),
        "outsideTotal": outside.len(),
        "plugins": results.into_iter().take(100).collect::<Vec<_>>(),
    });
    validate_check_result(&result).map_err(|e| anyhow!(e))?;
    Ok(result)
}

pub fn main(argv: &[String]) -> i32 {
    let run = || -> Result<i32> {
        let a = Args::parse(
            argv,
            &[
                ("repo", Kind::Str, None),
                ("base", Kind::Str, Some("origin/main")),
                ("head", Kind::Str, Some("HEAD")),
                ("plugin", Kind::Many, None),
                ("all", Kind::Bool, None),
                ("index-from", Kind::Str, None),
                ("keys-from", Kind::Str, None),
                ("root-pub", Kind::Many, None),
                ("summary", Kind::Str, Some("check-summary.md")),
                ("result", Kind::Str, Some("check-result.json")),
            ],
            false,
        )?;
        let repo = a.get("repo").map(std::path::absolute).transpose()?.unwrap_or_else(repo_root);
        let root_pubs = if a.flag("root-pub") {
            Some(
                a.many("root-pub")
                    .iter()
                    .map(|p| Ok(String::from_utf8_lossy(&read_source(p, 2 * 1024 * 1024)?).into_owned()))
                    .collect::<Result<Vec<_>>>()?,
            )
        } else {
            None
        };
        let src = Sources {
            index_from: a.get("index-from").unwrap_or(LIVE_INDEX).into(),
            keys_from: a.get("keys-from").unwrap_or(LIVE_KEYS).into(),
            root_pubs,
        };
        let result = check_commits(&repo, a.get("base").unwrap(), a.get("head").unwrap(), &a.many("plugin"), a.flag("all"), &src, &mut |m| eprintln!("{m}"))?;
        let summary = render_summary(&result, &Run::default());
        std::fs::write(std::path::absolute(a.get("summary").unwrap())?, &summary)?;
        std::fs::write(std::path::absolute(a.get("result").unwrap())?, pretty_nl(&result))?;
        print!("{summary}");
        Ok(if result["ok"] == true { 0 } else { 1 })
    };
    match run() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("check: {e}");
            2
        }
    }
}
