//! The key session: sign what `store publish build` prepared.
//!
//!   store sign --plan release/release-plan.json --key <signing.key>
//!        --root-pub <root.pub>… [--passphrase-file <path|->] [--yes] [--batch] [--retry]
//!        [--keys-from <file|url>] [--index-from <file|url> | --no-previous-index]
//!        [--previous-keys-from <file|url>]
//!        [--ci-content-hash <name>@<version>=sha256:<hex>]… [--github-repo <owner/repo>]
//!
//! Run the binary directly, never through npm. The only programs it starts
//! are git, gh (when it is installed, to fetch CI's build record) and the
//! pinned Octipus CLI (src/octi.rs: $OCTIPUS at OCTIPUS_REF, clean and an
//! ancestor of its origin/main, or the binary $OCTIPUS_CLI names). No
//! passphrase is ever logged or written to disk: it goes to the CLI's stdin.
//!
//! It trusts nothing `publish build` left in release/ by itself. Each
//! package's content hash is derived three ways and must agree: from git's
//! objects at the plan's commit, from the tarball, and from CI's build record
//! (gh, or pasted by you from the Actions log; for a re-sign, the last signed
//! index).
//!
//! In order, stopping at the first doubt:
//!  1. The pinned CLI; this repository clean at the plan's commit.
//!  2. keys.json verified with the root public keys YOU hold (--root-pub,
//!     outside the repository): the endorsed signing keys come from there.
//!  3. The last signed index (the live one by default) verified with an
//!     endorsed key: the anchor.
//!  4. The git diff stat of everything outside the plugin directories since
//!     the last publish, for you to read.
//!  5. For each package: plugins/<name> exported from git's objects and hashed
//!     by the pinned CLI; the tarball extracted (regular files only), its
//!     name, version, content hash and permissions from the pinned CLI; CI's
//!     content hash. All must equal the plan's. Shown to you, confirmed by
//!     you, signed, verified, and packed again with its signature.
//!  6. The index: the plan's template with each new tarball's sha256 and key
//!     id filled in, checked against the anchor, signed and verified.
//!
//! It writes only into a new directory (<plan dir>/signed), with O_EXCL.

use crate::args::{Args, Kind};
use crate::git::{assert_no_links, cat_blobs, ls_tree_raw};
use crate::js::{arr, tl};
use crate::octi::Cli;
use crate::records::{is_hex64, is_key_id};
use crate::safe_fs::{mkdir_new, mkdtemp, mkdtemp_in, write_new};
use crate::term::{ask_line, loud, read_stdin};
use crate::trust::{expires_problem, extract_tarball, parse_sig, read_regular, read_source, safe_rel, verify_keys_json, GITHUB_REPO, INDEX_MAX_DAYS, LIVE_INDEX, LIVE_KEYS};
use crate::util::{js_slice, jstr, now_ms, pretty, pretty_nl, safe_int, sha256_hex, sorted_keys, stable, truthy, Result};
use anyhow::{anyhow, bail};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;

const BIG: u64 = 256 * 1024 * 1024;

fn is_hex40(s: &str) -> bool {
    crate::git::is_hex40(s)
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn git_in(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).stdin(Stdio::null()).output()?;
    if !out.status.success() {
        bail!("Command failed: git -C {} {}\n{}", dir.display(), args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Refuse to run under npm (a lifecycle script of package.json, an .npmrc of the repository).
pub fn refuse_npm() -> Result<()> {
    if std::env::var_os("npm_lifecycle_event").is_some() || std::env::var_os("npm_execpath").is_some() {
        bail!("run this binary directly, not through npm");
    }
    Ok(())
}

// ---------------------------------------------------------------- the plan directory

/// The marker of a live signer; removed when dropped.
pub struct SigningLock(PathBuf);

impl Drop for SigningLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// Unique live-owner markers serialize signing without ever deleting another owner's lock.
pub fn acquire_signing_lock(plan_dir: &Path, log: &mut dyn FnMut(&str)) -> Result<SigningLock> {
    static MARKER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^signing-active-([1-9][0-9]*)-[a-zA-Z0-9]+$").unwrap());
    let lock = SigningLock(mkdtemp_in(plan_dir, &format!("signing-active-{}-", std::process::id()))?);
    for e in std::fs::read_dir(plan_dir)? {
        let name = e?.file_name().to_string_lossy().into_owned();
        if plan_dir.join(&name) == lock.0 || !name.starts_with("signing-active-") {
            continue;
        }
        let pid = MARKER.captures(&name).and_then(|m| m[1].parse::<i32>().ok());
        let Some(pid) = pid else {
            bail!("Unrecognized signing lock {name}; inspect it before continuing.")
        };
        // SAFETY: signal 0 only checks whether the process exists.
        if unsafe { libc::kill(pid, 0) } != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                log(&format!("Ignoring stale signing marker {name}: process {pid} has exited. Marker preserved."));
                continue;
            }
            bail!("Cannot establish that signer {pid} has exited; wait for it to finish before retrying.");
        }
        bail!("Another signing process ({pid}) is active. Wait for it to finish or stop it before retrying.");
    }
    Ok(lock)
}

/// Preserve an interrupted attempt; completed signing receipts must never be replaced.
pub fn prepare_signing_output(plan_dir: &Path, retry: bool, log: &mut dyn FnMut(&str)) -> Result<PathBuf> {
    let out = plan_dir.join("signed");
    match std::fs::symlink_metadata(&out) {
        Ok(st) => {
            if !st.is_dir() {
                bail!("signed output is not a regular directory; inspect it before retrying");
            }
            match std::fs::symlink_metadata(out.join("signed.json")) {
                Ok(_) => bail!("Signing is already complete (signed/signed.json exists). Run publish finish for this plan; completed output is never replaced."),
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                Err(_) => {}
            }
            if !retry {
                bail!("An incomplete signing attempt exists. Rerun this signing command with --retry to preserve it and start again. Nothing has been published by signing.");
            }
            let archive = mkdtemp_in(plan_dir, "signing-recovery-")?;
            std::fs::rename(&out, archive.join("signed"))?;
            log(&format!(
                "Preserved incomplete signing output in {}. All verification and confirmations will run again.",
                archive.display()
            ));
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        Err(_) => {}
    }
    mkdir_new(&out)?;
    mkdir_new(&out.join("dl"))?;
    Ok(out)
}

// ---------------------------------------------------------------- keys and git

fn inside(child: &Path, parent: &Path) -> bool {
    child.starts_with(parent)
}

fn realpath(p: &str) -> Result<PathBuf> {
    let abs = std::path::absolute(p)?;
    abs.canonicalize().map_err(|e| crate::util::node_err(&e, "realpath", &abs))
}

/// `--key`: outside the repository, an encrypted PEM, readable by its owner only. Returns its real path.
pub fn check_private_key(key: Option<&str>, repo: &Path, what: &str) -> Result<PathBuf> {
    let Some(key) = key.filter(|k| !k.is_empty()) else { bail!("--key <{what}> is required") };
    let key_path = realpath(key)?;
    if inside(&key_path, &repo.canonicalize()?) {
        bail!("--key {key} is inside the repository");
    }
    let pem = String::from_utf8_lossy(&read_regular(&key_path, 64 * 1024)?).into_owned();
    if !pem.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----") {
        bail!("--key {key} is not an encrypted key (octipus plugin keygen --passphrase-file -)");
    }
    if std::fs::symlink_metadata(&key_path)?.mode() & 0o077 != 0 {
        bail!("--key {key} is readable by other users: chmod 600 it");
    }
    Ok(key_path)
}

/// `--root-pub`: the root public keys the key holder holds, outside the repository (PEM texts).
pub fn read_root_pubs(root_pubs: &[String], repo: &Path) -> Result<Vec<String>> {
    if root_pubs.is_empty() {
        bail!("--root-pub <file> is required: the root public key(s) you hold, outside the repository");
    }
    let repo = repo.canonicalize()?;
    root_pubs
        .iter()
        .map(|p| {
            let real = realpath(p)?;
            if inside(&real, &repo) {
                bail!("--root-pub {p} is inside the repository: use your own copy (a repository change must not choose the root)");
            }
            Ok(String::from_utf8_lossy(&read_regular(&real, 64 * 1024)?).into_owned())
        })
        .collect()
}

/// Export `prefix` (a directory) of `commit` from git's objects into the new
/// directory `dest`: regular files only, each written new. Returns the number of files.
pub fn export_from_git(repo: &Path, commit: &str, prefix: &str, dest: &Path) -> Result<usize> {
    safe_rel(prefix, "export prefix")?;
    if !is_hex40(commit) {
        bail!("not a commit id: {}", jstr(commit));
    }
    let pfx = format!("{prefix}/");
    let entries: Vec<_> = ls_tree_raw(repo, commit, &[prefix])?.into_iter().filter(|e| e.path.starts_with(&pfx)).collect();
    assert_regular_tree(&entries, &format!("{prefix} at {}", js_slice(commit, 12)))?;
    let blobs = cat_blobs(repo, &entries.iter().map(|e| e.sha.as_str()).collect::<Vec<_>>())?;
    mkdir_new(dest)?;
    let mut made: BTreeSet<String> = BTreeSet::new();
    for (e, b) in entries.iter().zip(blobs) {
        let rel = &e.path[prefix.len() + 1..];
        let parts: Vec<&str> = rel.split('/').collect();
        for k in 1..parts.len() {
            let d = parts[..k].join("/");
            if made.insert(d.clone()) {
                mkdir_new(&dest.join(&d))?;
            }
        }
        write_new(&dest.join(rel), &b, if e.mode == "100755" { 0o755 } else { 0o644 })?;
    }
    Ok(entries.len())
}

fn assert_regular_tree(entries: &[crate::git::TreeEntry], where_: &str) -> Result<()> {
    for e in entries {
        if e.kind != "blob" && e.mode != "120000" && e.mode != "160000" && e.kind != "commit" {
            bail!(
                "{where_} has what this repository never accepts (no symbolic links, no submodules):\n  - {} has mode {}",
                e.path,
                e.mode
            );
        }
        if let Err(err) = safe_rel(&e.path, "tree path") {
            bail!("{where_} has what this repository never accepts (no symbolic links, no submodules):\n  - {err}");
        }
    }
    assert_no_links(entries, where_)
}

// ---------------------------------------------------------------- CI's content hash

/// `--ci-content-hash name@version=sha256:<hex>` values.
pub fn parse_ci_hashes(values: &[String]) -> Result<BTreeMap<String, String>> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([a-z][a-z0-9-]{1,49})@(\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?)=(sha256:[0-9a-f]{64})$").unwrap());
    let mut m = BTreeMap::new();
    for v in values {
        let Some(x) = RE.captures(v.trim()) else {
            bail!("--ci-content-hash {}: expected <name>@<version>=sha256:<64 hex>", jstr(v))
        };
        m.insert(format!("{}@{}", &x[1], &x[2]), x[3].to_string());
    }
    Ok(m)
}

/// CI's build record for `commit` through gh: a successful `push` run of
/// build.yml on main of `github_repo` for exactly this commit. None when gh is not installed.
pub fn fetch_ci_record(gh: &str, github_repo: &str, commit: &str, work: &Path, log: &mut dyn FnMut(&str)) -> Result<Option<(i64, Value)>> {
    if !Command::new(gh)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Ok(None);
    }
    let list = Command::new(gh)
        .args([
            "run",
            "list",
            "--repo",
            github_repo,
            "--workflow",
            "build.yml",
            "--event",
            "push",
            "--branch",
            "main",
            "--commit",
            commit,
            "--json",
            "databaseId,status,conclusion,headSha,event,headBranch",
            "--limit",
            "20",
        ])
        .stdin(Stdio::null())
        .output()?;
    if !list.status.success() {
        bail!("gh run list failed: {}", String::from_utf8_lossy(&list.stderr).trim());
    }
    let text = String::from_utf8_lossy(&list.stdout);
    let runs: Value = serde_json::from_str(if text.is_empty() { "[]" } else { &text }).map_err(|_| anyhow!("gh run list: not JSON"))?;
    let run = arr(Some(&runs))
        .iter()
        .find(|r| s(r, "headSha") == commit && s(r, "event") == "push" && s(r, "headBranch") == "main" && s(r, "status") == "completed" && s(r, "conclusion") == "success");
    let Some(id) = run.and_then(|r| safe_int(&r["databaseId"])) else {
        bail!(
            "gh: no successful build.yml push run on main for {} in {github_repo}. Wait for CI, or (without gh) pass --ci-content-hash from its log.",
            js_slice(commit, 12)
        );
    };
    let dir = mkdtemp_in(work, "ci-record-")?;
    let x = dir.join("x");
    let dl = Command::new(gh)
        .args(["run", "download", &id.to_string(), "--repo", github_repo, "--name", "build-record", "--dir"])
        .arg(&x)
        .stdin(Stdio::null())
        .output()?;
    if !dl.status.success() {
        bail!("gh run download {id} failed: {}", String::from_utf8_lossy(&dl.stderr).trim());
    }
    let bytes = read_regular(&x.join("build-record.json"), 1024 * 1024)?;
    let record: Value = serde_json::from_slice(&bytes).map_err(|_| anyhow!("CI's build-record.json is not JSON"))?;
    if !record.is_object() || s(&record, "commit") != commit || !record["packages"].is_array() {
        bail!("CI's build record (run {id}) is not for {}", js_slice(commit, 12));
    }
    log(&format!("CI build record: run {id} of {github_repo} (push to main, {})", js_slice(commit, 12)));
    Ok(Some((id, record)))
}

/// CI's content hash of each new package: from `--ci-content-hash`, else
/// CI's build record through gh, else asked for on the terminal.
fn ci_content_hashes(plan: &Value, head: &str, typed: &BTreeMap<String, String>, gh: &str, github_repo: &str, work: &Path, log: &mut dyn FnMut(&str)) -> Result<BTreeMap<String, (String, String)>> {
    let fresh: Vec<&Value> = arr(plan.get("packages")).iter().filter(|p| p["kind"] == "new").collect();
    let mut out = BTreeMap::new();
    if fresh.is_empty() {
        return Ok(out);
    }
    if !typed.is_empty() {
        for p in fresh {
            let k = format!("{}@{}", s(p, "name"), s(p, "version"));
            let Some(h) = typed.get(&k) else {
                bail!("--ci-content-hash has no {k}: give one for every new package")
            };
            out.insert(k, (h.clone(), "typed by you (--ci-content-hash)".into()));
        }
        return Ok(out);
    }
    if let Some((run_id, record)) = fetch_ci_record(gh, github_repo, head, work, log)? {
        for p in fresh {
            let r = arr(record.get("packages")).iter().find(|x| x.is_object() && x["name"] == p["name"] && x["version"] == p["version"]);
            let Some(h) = r.and_then(|r| r["contentHash"].as_str()) else {
                bail!("CI's build record (run {run_id}) has no {} {}", s(p, "name"), s(p, "version"))
            };
            out.insert(format!("{}@{}", s(p, "name"), s(p, "version")), (h.to_string(), format!("CI's build record (run {run_id}, gh)")));
        }
        return Ok(out);
    }
    log(&format!(
        "gh is not installed: paste CI's content hashes from the log of build.yml's push run for {} on GitHub (its \"Build\" step, or the run summary's \"Build record\").",
        js_slice(head, 12)
    ));
    for p in fresh {
        let a = ask_line(&format!("CI's contentHash for {} {} (sha256:…): ", s(p, "name"), s(p, "version")), false)?;
        let a = a.trim();
        if !crate::records::is_content_hash(a) {
            bail!("not a content hash: {}", jstr(js_slice(a, 100)));
        }
        out.insert(format!("{}@{}", s(p, "name"), s(p, "version")), (a.to_string(), "pasted by you from the Actions log".into()));
    }
    Ok(out)
}

// ---------------------------------------------------------------- the plan

/// Check a release plan strictly.
pub fn check_plan(plan: &Value) -> Result<()> {
    let mut want = [
        "schema",
        "kind",
        "commit",
        "octipusRef",
        "createdAt",
        "lastPublishCommit",
        "previousIndex",
        "keys",
        "resignTo",
        "packages",
        "index",
        "revocations",
        "ciCompare",
    ];
    want.sort();
    let want = want.join(",");
    if !plan.is_object() || sorted_keys(plan) != want {
        bail!("the plan must have exactly {want}");
    }
    if plan["schema"] != 1 || plan["kind"] != "octipus-plugins-release-plan" {
        bail!("not a release plan (schema 1)");
    }
    if !is_hex40(s(plan, "commit")) || !is_hex40(s(plan, "octipusRef")) {
        bail!("plan: commit and octipusRef must be 40 hex");
    }
    if !plan["lastPublishCommit"].is_null() && !is_hex40(s(plan, "lastPublishCommit")) {
        bail!("plan: lastPublishCommit");
    }
    let pi = &plan["previousIndex"];
    if !pi.is_null() && (!pi.is_object() || !is_hex64(s(pi, "sha256"))) {
        bail!("plan: previousIndex");
    }
    let k = &plan["keys"];
    if !k.is_object() || !is_hex64(s(k, "sha256")) || safe_int(&k["version"]).is_none() || !k["endorsedKeyIds"].as_array().is_some_and(|a| a.iter().all(|x| x.as_str().is_some_and(is_key_id))) {
        bail!("plan: keys");
    }
    if !plan["resignTo"].is_null() && !is_key_id(s(plan, "resignTo")) {
        bail!("plan: resignTo");
    }
    if !plan["index"].is_object() || !is_hex64(s(&plan["index"], "sha256")) {
        bail!("plan: index");
    }
    match plan["index"]["template"].as_str() {
        Some(t) => {
            safe_rel(t, "plan index template")?;
        }
        None => bail!("plan index template {} is not a safe relative path", jstr(&tl(plan["index"].get("template")))),
    }
    let Some(packages) = plan["packages"].as_array().filter(|p| p.len() <= 500) else {
        bail!("plan: packages")
    };
    static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$").unwrap());
    let mut seen = BTreeSet::new();
    for p in packages {
        if !p.is_object() || sorted_keys(p) != "contentHash,kind,name,sha256,tarball,version" {
            bail!("plan: a package is {{ kind, name, version, contentHash, sha256, tarball }}: {}", js_slice(&stable(Some(p)), 200));
        }
        let ok = ["new", "resign"].contains(&s(p, "kind"))
            && crate::records::NAME_RE.is_match(s(p, "name"))
            && p["version"].as_str().is_some_and(|v| VERSION.is_match(v))
            && crate::records::is_content_hash(s(p, "contentHash"))
            && is_hex64(s(p, "sha256"));
        if !ok {
            bail!("plan: package {}", js_slice(&stable(Some(p)), 200));
        }
        let (n, v) = (s(p, "name"), s(p, "version"));
        if s(p, "tarball") != format!("unsigned/{n}-{v}.tar.gz") {
            bail!("plan: {n} {v}: tarball must be unsigned/{n}-{v}.tar.gz");
        }
        if !seen.insert(format!("{n}@{v}")) {
            bail!("plan: {n} {v} twice");
        }
    }
    let r = &plan["revocations"];
    if !r.is_object() || !r["packages"].is_array() || !r["keys"].is_array() {
        bail!("plan: revocations");
    }
    if !plan["ciCompare"].is_object() || !["ci-run", "none-needed", "bypass"].contains(&s(&plan["ciCompare"], "mode")) {
        bail!("plan: ciCompare");
    }
    Ok(())
}

/// `new URL(url).origin`.
fn origin(url: &str) -> Result<String> {
    let (scheme, rest) = url.split_once("://").ok_or_else(|| anyhow!("Invalid URL"))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h).to_ascii_lowercase();
    if host.is_empty() {
        bail!("Invalid URL");
    }
    let scheme = scheme.to_ascii_lowercase();
    let host = match (scheme.as_str(), host.rsplit_once(':')) {
        ("https", Some((h, "443"))) | ("http", Some((h, "80"))) => h.to_string(),
        _ => host,
    };
    Ok(format!("{scheme}://{host}"))
}

/// The anchor: every entry of the previous index is in the new one with the
/// same contentHash, permissions and publishedAt (and sha256 and keyId unless
/// re-signed now); every new entry is signed now; no revocation is undone.
/// Returns the new revocations.
pub fn anchor_check(prev: Option<&Value>, next: &Value, plan: &Value, signing_key_id: Option<&str>) -> Result<Vec<Value>> {
    let key = |e: &Value| format!("{}@{}", tl(e.get("name")), tl(e.get("version")));
    let by_key: BTreeMap<String, &Value> = arr(next.get("packages")).iter().map(|e| (key(e), e)).collect();
    let planned: BTreeMap<String, &Value> = arr(plan.get("packages")).iter().map(|p| (key(p), p)).collect();
    let mut prev_keys = BTreeSet::new();
    for e in arr(prev.and_then(|p| p.get("packages"))) {
        let k = key(e);
        prev_keys.insert(k.clone());
        let Some(n) = by_key.get(&k) else {
            bail!("{k} is in the last signed index and not in the new one: a published version is never dropped")
        };
        for f in ["contentHash", "permissions", "publishedAt"] {
            if stable(n.get(f)) != stable(e.get(f)) {
                bail!("{k}: {f} differs from the last signed index");
            }
        }
        let kind = planned.get(&k).map(|p| s(p, "kind"));
        if kind == Some("new") {
            bail!("{k} is already published: it cannot be signed as new");
        }
        if kind == Some("resign") {
            if n.get("keyId").and_then(Value::as_str) != signing_key_id {
                bail!("{k}: re-signed, but not by {}", signing_key_id.unwrap_or("null"));
            }
        } else if n.get("sha256") != e.get("sha256") || n.get("keyId") != e.get("keyId") {
            bail!("{k}: sha256 or keyId differs from the last signed index");
        }
    }
    for (k, p) in &planned {
        if s(p, "kind") == "resign" && !prev_keys.contains(k) {
            bail!("{k} is to be re-signed but is not in the last signed index");
        }
    }
    for k in by_key.keys() {
        if !prev_keys.contains(k) && planned.get(k).map(|p| s(p, "kind")) != Some("new") {
            bail!("{k} is in the new index but neither published before nor signed now");
        }
    }
    let prev_revoked = arr(prev.and_then(|p| p.get("revoked")));
    let next_revoked: BTreeSet<String> = arr(next.get("revoked")).iter().map(|r| stable(Some(r))).collect();
    for r in prev_revoked {
        if !next_revoked.contains(&stable(Some(r))) {
            bail!("the revocation {} of the last signed index is missing: a revocation is never undone", stable(Some(r)));
        }
    }
    if let Some(p) = prev {
        if next.get("url") != p.get("url") {
            bail!("the index url changed: {} → {}", tl(p.get("url")), tl(next.get("url")));
        }
    }
    let o = origin(&tl(next.get("url")))?;
    for e in arr(next.get("packages")) {
        let want = format!("{o}/dl/{}-{}.tar.gz", tl(e.get("name")), tl(e.get("version")));
        if e.get("url").and_then(Value::as_str) != Some(&want) {
            bail!("{}@{}: url {} is not {want}", tl(e.get("name")), tl(e.get("version")), tl(e.get("url")));
        }
    }
    Ok(arr(next.get("revoked"))
        .iter()
        .filter(|r| !prev_revoked.iter().any(|q| stable(Some(q)) == stable(Some(r))))
        .cloned()
        .collect())
}

/// The newest commit published.json at HEAD names (the last publish), or None.
fn last_publish_commit(repo: &Path) -> Result<Option<String>> {
    let Ok(text) = git_in(repo, &["show", "HEAD:published.json"]) else { return Ok(None) };
    let data: Value = serde_json::from_str(&text)?;
    let mut best: Option<(String, String)> = None;
    for versions in data.as_object().into_iter().flat_map(|o| o.values()) {
        for r in versions.as_object().into_iter().flat_map(|o| o.values()) {
            if !r.is_object() || !is_hex40(s(r, "commit")) {
                bail!("published.json at HEAD has a record without a 40-hex commit");
            }
            let at = r.get("resignedAt").filter(|v| !v.is_null()).or(r.get("publishedAt")).map(|v| tl(Some(v))).unwrap_or_default();
            if best.as_ref().is_none_or(|(b, _)| at > *b) {
                best = Some((at, s(r, "commit").to_string()));
            }
        }
    }
    Ok(best.map(|(_, c)| c))
}

// ---------------------------------------------------------------- the session

/// The options of a key session (`store sign`).
pub struct SignOpts<'a> {
    pub repo: PathBuf,
    pub plan_file: String,
    pub key: Option<String>,
    pub root_pubs: Vec<String>,
    pub passphrase_file: Option<String>,
    pub yes: bool,
    pub batch: bool,
    /// Approves the reviewed batch (the terminal when None).
    pub confirm_batch: Option<&'a mut dyn FnMut(&Value) -> bool>,
    pub retry: bool,
    pub keys_from: String,
    pub index_from: String,
    pub no_previous_index: bool,
    pub previous_keys_from: Option<String>,
    pub ci_content_hash: Vec<String>,
    pub gh: String,
    pub github_repo: String,
    pub log: &'a mut dyn FnMut(&str),
    pub now_ms: i64,
}

impl<'a> SignOpts<'a> {
    pub fn new(repo: PathBuf, plan_file: String, log: &'a mut dyn FnMut(&str)) -> Self {
        SignOpts {
            repo,
            plan_file,
            key: None,
            root_pubs: vec![],
            passphrase_file: None,
            yes: false,
            batch: false,
            confirm_batch: None,
            retry: false,
            keys_from: LIVE_KEYS.into(),
            index_from: LIVE_INDEX.into(),
            no_previous_index: false,
            previous_keys_from: None,
            ci_content_hash: vec![],
            gh: "gh".into(),
            github_repo: GITHUB_REPO.into(),
            log,
            now_ms: now_ms(),
        }
    }
}

/// What a key session signed.
pub struct Signed {
    pub out: PathBuf,
    pub records: Vec<Value>,
    pub key_id: String,
}

fn src(spec: &str) -> Result<Vec<u8>> {
    read_source(spec, 2 * 1024 * 1024)
}

fn sig_of(spec: &str) -> Result<Vec<u8>> {
    read_source(&format!("{spec}.sig"), 4096)
}

pub fn sign(o: SignOpts) -> Result<Signed> {
    let SignOpts {
        repo,
        plan_file,
        key,
        root_pubs,
        passphrase_file,
        yes,
        batch,
        mut confirm_batch,
        retry,
        keys_from,
        index_from,
        no_previous_index,
        previous_keys_from,
        ci_content_hash,
        gh,
        github_repo,
        log,
        now_ms,
    } = o;
    // 1. The CLI and the repository.
    let cli = Cli::pinned(&repo, &repo)?;
    match &cli.binary {
        Some(b) => log(&format!("Octipus CLI: {} (OCTIPUS_CLI; not checked against OCTIPUS_REF {})", b.display(), cli.r#ref)),
        None => log(&format!("Octipus CLI: {} at {} (clean, on origin/main)", crate::octi::octipus_dir(&repo).display(), cli.r#ref)),
    }
    if !git_in(&repo, &["status", "--porcelain", "--untracked-files=all"])?.is_empty() {
        bail!("{} is not clean", repo.display());
    }
    let head = git_in(&repo, &["rev-parse", "HEAD"])?;
    let plan_path = std::path::absolute(&plan_file)?;
    let plan_dir = plan_path.parent().unwrap_or(Path::new("/")).to_path_buf();
    let plan: Value = serde_json::from_slice(&read_regular(&plan_path, 4 * 1024 * 1024)?)?;
    check_plan(&plan)?;
    if s(&plan, "commit") != head {
        bail!("the plan is for {}, this checkout is at {head}", s(&plan, "commit"));
    }
    if s(&plan, "octipusRef") != cli.r#ref {
        bail!("the plan was built with Octipus {}, OCTIPUS_REF is {}", s(&plan, "octipusRef"), cli.r#ref);
    }
    if last_publish_commit(&repo)?.as_deref() != plan["lastPublishCommit"].as_str() {
        bail!("the plan names another last publish commit than published.json does");
    }
    let key_path = check_private_key(key.as_deref(), &repo, "signing key")?;
    let key_arg = key_path.display().to_string();

    // 2. keys.json, with the root keys the key holder holds.
    let roots = read_root_pubs(&root_pubs, &repo)?;
    let keys_bytes = src(&keys_from)?;
    let keys = verify_keys_json(&keys_bytes, &String::from_utf8_lossy(&sig_of(&keys_from)?), &roots, now_ms)?;
    if sha256_hex(&keys_bytes) != s(&plan["keys"], "sha256") {
        bail!("keys.json is not the one the plan was built with");
    }
    let endorsed_ids: Vec<Value> = keys.endorsed.iter().map(|k| k["keyId"].clone()).collect();
    if stable(Some(&Value::Array(endorsed_ids.clone()))) != stable(plan["keys"].get("endorsedKeyIds")) {
        bail!("the endorsed keys differ from the plan");
    }
    let ids_text = endorsed_ids.iter().map(|k| tl(Some(k))).collect::<Vec<_>>().join(", ");
    log(&format!(
        "keys.json v{}, signed by root {}; endorsed: {}",
        tl(keys.doc.get("version")),
        keys.root_key_id,
        if ids_text.is_empty() { "none" } else { &ids_text }
    ));
    if keys.endorsed.is_empty() {
        bail!("keys.json endorses no signing key");
    }

    let _lock = acquire_signing_lock(&plan_dir, log)?;
    let work = mkdtemp("octipus-sign-")?;
    let r = (|| -> Result<Signed> {
        let mut pub_files: Vec<(String, PathBuf)> = Vec::new();
        for (i, k) in keys.endorsed.iter().enumerate() {
            let f = work.join(format!("endorsed-{i}.pub"));
            write_new(&f, s(k, "publicKey").as_bytes(), 0o644)?;
            pub_files.push((s(k, "keyId").to_string(), f));
        }
        let pub_args = |files: &[(String, PathBuf)]| -> Vec<String> { files.iter().flat_map(|(_, f)| ["--pub".to_string(), f.display().to_string()]).collect() };

        // 3. The anchor.
        let mut prev: Option<Value> = None;
        if no_previous_index {
            if !plan["previousIndex"].is_null() {
                bail!("--no-previous-index, but the plan was built against a previous index");
            }
            log(&loud(&[
                "--no-previous-index: there is no signed index to anchor to.".into(),
                "Use it ONLY for the very first publish of the marketplace.".into(),
            ]));
        } else {
            if plan["previousIndex"].is_null() {
                bail!("the plan was built without a previous index: pass --no-previous-index (first publish only)");
            }
            let bytes = src(&index_from)?;
            if sha256_hex(&bytes) != s(&plan["previousIndex"], "sha256") {
                bail!("the last signed index is not the one the plan was built against");
            }
            let f = work.join("previous-index.json");
            write_new(&f, &bytes, 0o644)?;
            write_new(&work.join("previous-index.json.sig"), &sig_of(&index_from)?, 0o644)?;
            let mut verifiers = pub_files.clone();
            if let Some(pk) = &previous_keys_from {
                let old = src(pk)?;
                let ok = verify_keys_json(&old, &String::from_utf8_lossy(&sig_of(pk)?), &roots, 0)?;
                if safe_int(&ok.doc["version"]) >= safe_int(&keys.doc["version"]) {
                    bail!("--previous-keys-from must be an older keys.json");
                }
                log(&loud(&[
                    format!("--previous-keys-from: the last index may be signed by a key of keys.json v{}.", tl(ok.doc.get("version"))),
                    "Only for a rotation after an emergency revocation.".into(),
                ]));
                for (i, k) in arr(ok.doc.get("signingKeys")).iter().enumerate() {
                    let g = work.join(format!("previous-{i}.pub"));
                    write_new(&g, s(k, "publicKey").as_bytes(), 0o644)?;
                    verifiers.push((s(k, "keyId").to_string(), g));
                }
            }
            let mut a = vec![f.display().to_string()];
            a.extend(pub_args(&verifiers));
            let v = cli.json("verify-index", &a.iter().map(String::as_str).collect::<Vec<_>>(), &[0, 1])?;
            if !truthy(v.get("valid")) {
                bail!(
                    "the last signed index does not verify with an endorsed key: {}",
                    v.get("error").filter(|e| truthy(Some(e))).map_or("invalid".into(), |e| tl(Some(e)))
                );
            }
            let p: Value = serde_json::from_slice(&bytes)?;
            log(&format!(
                "last signed index: {} versions, signed by {}",
                p.get("packages").and_then(Value::as_array).map_or(0, Vec::len),
                tl(v.get("keyId"))
            ));
            prev = Some(p);
        }

        // 4. What changed outside the plugins since the last publish.
        let since = plan["lastPublishCommit"].as_str().unwrap_or("4b825dc642cb6eb9a060e54bf8d69288fbee4904").to_string();
        let stat = git_in(&repo, &["diff", "--stat=160", &format!("{since}..{head}"), "--", ".", ":(exclude,glob)plugins/[!_]*/**"])?;
        let what = if plan["lastPublishCommit"].is_null() {
            "the first commit".to_string()
        } else {
            format!("the last publish ({})", js_slice(&since, 12))
        };
        log(&format!("\nChanged outside plugins/<name>/ since {what}:\n{}\n", if stat.is_empty() { "  (nothing)" } else { &stat }));
        if plan["ciCompare"]["mode"] == "bypass" {
            log(&loud(&[
                "The CI compare was BYPASSED when this plan was built:".into(),
                format!("  {}", js_slice(&stable(plan.get("ciCompare")), 300)),
            ]));
        }

        // The index template, read first: each package's permissions in it are checked at 5.
        let template_rel = s(&plan["index"], "template").to_string();
        let t_bytes = read_regular(&plan_dir.join(&template_rel), 2 * 1024 * 1024)?;
        if sha256_hex(&t_bytes) != s(&plan["index"], "sha256") {
            bail!("the index template is not the one the plan names");
        }
        let mut template: Value = serde_json::from_slice(&t_bytes)?;
        if !template.is_object() || template["schema"] != 2 || !template["packages"].is_array() || !template["revoked"].is_array() {
            bail!("the index template is not an index v2");
        }
        if let Some(ep) = expires_problem(&template, INDEX_MAX_DAYS) {
            bail!("the index template: {ep}");
        }
        log(&format!(
            "The index expires at {}: hosts refuse it after that, and warn after 7 days. Publish again within a week (a reminder is yours to set).",
            tl(template.get("expires"))
        ));

        // What each package's content hash is checked against, besides the tarball.
        assert_regular_tree(&ls_tree_raw(&repo, &head, &[])?, &format!("commit {}", js_slice(&head, 12)))?;
        let published_at_head: Value = git_in(&repo, &["show", &format!("{head}:published.json")])
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(json!({}));
        let ci = ci_content_hashes(&plan, &head, &parse_ci_hashes(&ci_content_hash)?, &gh, &github_repo, &work, log)?;

        // 5. Each package.
        let out = prepare_signing_output(&plan_dir, retry, log)?;
        let mut records: Vec<Value> = Vec::new();
        let mut prepared: Vec<(Value, PathBuf)> = Vec::new();
        let mut signing_key_id: Option<String> = None;
        for p in arr(plan.get("packages")) {
            let (name, version, kind, content_hash) = (s(p, "name"), s(p, "version"), s(p, "kind"), s(p, "contentHash"));
            let tarball = s(p, "tarball");
            let gz = read_regular(&plan_dir.join(safe_rel(tarball, "path")?), BIG)?;
            if sha256_hex(&gz) != s(p, "sha256") {
                bail!("{tarball} is not the tarball the plan names");
            }
            let x = work.join(format!("x-{name}-{version}"));
            std::fs::DirBuilder::new().mode(0o777).create(&x)?;
            let top = extract_tarball(&gz, &x)?;
            if top != format!("{name}-{version}") {
                bail!("{tarball}: its directory is {top}");
            }
            let dir = x.join(&top);
            if std::fs::symlink_metadata(dir.join("octipus-plugin.sig")).is_ok() {
                bail!("{tarball} is already signed");
            }
            read_regular(&dir.join("octipus-plugin.json"), 256 * 1024)?;
            let dir_s = dir.display().to_string();
            let h = cli.json("hash", &[&dir_s], &[0])?;
            if s(&h, "name") != name || s(&h, "version") != version || s(&h, "contentHash") != content_hash {
                bail!(
                    "{tarball}: the CLI hashes it as {} {} {}, the plan says {name} {version} {content_hash}",
                    tl(h.get("name")),
                    tl(h.get("version")),
                    tl(h.get("contentHash"))
                );
            }
            let repack = x.join("repack.tar.gz").display().to_string();
            let again = cli.json("pack", &[&dir_s, "--out", &repack], &[0])?;
            if s(&again, "sha256").trim_start_matches("sha256:") != s(p, "sha256") {
                bail!("{tarball}: repacking it here gives another tarball");
            }
            // The same package from git's objects: never from release/.
            let known = prev
                .as_ref()
                .and_then(|pv| arr(pv.get("packages")).iter().find(|e| s(e, "name") == name && s(e, "version") == version))
                .cloned();
            let mut src_commit = head.clone();
            if kind == "resign" {
                let rec = &published_at_head[name][version];
                if !rec.is_object() || !is_hex40(s(rec, "commit")) || s(rec, "dir") != name {
                    bail!("{name} {version}: published.json at {} has no record of it to re-sign from", js_slice(&head, 12));
                }
                src_commit = s(rec, "commit").to_string();
            }
            let src_dir = work.join(format!("git-{name}-{version}"));
            if export_from_git(&repo, &src_commit, &format!("plugins/{name}"), &src_dir)? == 0 {
                bail!("plugins/{name} is empty at {}", js_slice(&src_commit, 12));
            }
            if std::fs::symlink_metadata(src_dir.join("octipus-plugin.sig")).is_ok() {
                bail!("plugins/{name}/octipus-plugin.sig is committed at {}", js_slice(&src_commit, 12));
            }
            let from_git = cli.json("hash", &[&src_dir.display().to_string()], &[0])?;
            if s(&from_git, "name") != name || s(&from_git, "version") != version {
                bail!(
                    "plugins/{name} at {} is {} {}, not {name} {version}",
                    js_slice(&src_commit, 12),
                    tl(from_git.get("name")),
                    tl(from_git.get("version"))
                );
            }
            let third: Option<(String, String)> = if kind == "new" {
                ci.get(&format!("{name}@{version}")).cloned()
            } else {
                Some((known.as_ref().and_then(|k| k["contentHash"].as_str()).unwrap_or("").to_string(), "the last signed index".into()))
            };
            let third_hash = third.as_ref().map(|t| t.0.clone()).filter(|h| !h.is_empty());
            let hashes: Vec<(String, String)> = vec![
                (format!("git, plugins/{name} at {}", js_slice(&src_commit, 12)), tl(from_git.get("contentHash"))),
                ("the tarball".into(), tl(h.get("contentHash"))),
                (third.as_ref().map_or("CI".into(), |t| t.1.clone()), third_hash.clone().unwrap_or_else(|| "(none)".into())),
                ("the plan".into(), content_hash.to_string()),
            ];
            if hashes.iter().any(|(_, x)| x != content_hash) {
                bail!(
                    "{name} {version}: the content hashes do not agree, nothing is signed:\n{}\nDo not sign it. Find out which side changed (release/ is written by publish build, which runs the Octipus CLI).",
                    hashes.iter().map(|(w, x)| format!("  {x}  {w}")).collect::<Vec<_>>().join("\n")
                );
            }
            let perm = cli.json("permissions", &[&dir_s], &[0])?;
            // The index carries the CLI's object as it prints it; the host compares it whole.
            let entry = arr(template.get("packages")).iter().find(|e| s(e, "name") == name && s(e, "version") == version);
            if !entry.is_some_and(|e| e.get("permissions").map(crate::util::json) == Some(crate::util::json(&perm))) {
                bail!("{name} {version}: the index template's permissions are not what the pinned CLI computes for the tarball");
            }
            if kind == "new" && known.is_some() {
                bail!("{name} {version} is already published");
            }
            if kind == "resign" && !known.as_ref().is_some_and(|k| s(k, "contentHash") == content_hash) {
                bail!("{name} {version}: re-signing must keep the published content hash");
            }
            let mut lines = vec![
                String::new(),
                format!("── {} {name} {version}", if kind == "new" { "NEW" } else { "RE-SIGN" }),
                format!("   content hash  {content_hash}, the same from"),
            ];
            lines.extend(hashes[..3].iter().map(|(w, _)| format!("                   - {w}")));
            lines.push(format!("   tarball       sha256 {} (unsigned)", s(p, "sha256")));
            lines.push(format!("   permissions   {}", pretty(&perm).split('\n').collect::<Vec<_>>().join("\n                 ")));
            log(&lines.join("\n"));
            prepared.push((p.clone(), dir));
        }
        // Validate every package before one batch approval and before any signature.
        if batch && !yes {
            log(&format!("\nRelease review: {} package(s), plus the marketplace index.", prepared.len()));
            log(&prepared
                .iter()
                .map(|(p, _)| format!("  {} {} — {}", s(p, "name"), s(p, "version"), s(p, "contentHash")))
                .collect::<Vec<_>>()
                .join("\n"));
            log(&format!(
                "Index template: {}; expires {}. Nothing is uploaded by signing.",
                s(&plan["index"], "sha256"),
                tl(template.get("expires"))
            ));
            let approved = match confirm_batch.as_mut() {
                Some(f) => f(&plan),
                None => {
                    let a = ask_line("Sign this reviewed release and its index? [y/N] ", false)?;
                    matches!(a.trim().to_ascii_lowercase().as_str(), "y" | "yes")
                }
            };
            if !approved {
                bail!("Signing cancelled. No signatures were created.");
            }
        }
        // The passphrase: never logged, never written; it goes to the CLI's stdin.
        let passphrase = match passphrase_file.as_deref() {
            Some("-") => {
                if !yes {
                    bail!("--passphrase-file - reads stdin: pass --yes too (there is no terminal left to confirm on)");
                }
                read_stdin()?
            }
            Some(f) => String::from_utf8_lossy(&read_regular(&std::path::absolute(f)?, 4096)?).into_owned(),
            None => ask_line("Passphrase for the signing key: ", true)?,
        };
        if yes {
            log(&loud(&["--yes: every package below is signed WITHOUT asking you.".into()]));
        }

        for (p, dir) in &prepared {
            let (name, version, content_hash) = (s(p, "name"), s(p, "version"), s(p, "contentHash"));
            if !yes && !batch {
                let a = ask_line(&format!("Sign {name} {version}? Type \"sign {name} {version}\": "), false)?;
                if a.trim() != format!("sign {name} {version}") {
                    bail!("not confirmed: {name} {version} is not signed. Rerun the same signing command with --retry to preserve this incomplete attempt and try again.");
                }
            }
            let dir_s = dir.display().to_string();
            cli.with_passphrase("sign", &[&dir_s, "--key", &key_arg], &passphrase)?;
            let sig_text = String::from_utf8_lossy(&read_regular(&dir.join("octipus-plugin.sig"), 1024)?).into_owned();
            let sig = parse_sig(&sig_text)?;
            let sig_key = s(&sig, "keyId").to_string();
            let Some((_, pub_file)) = pub_files.iter().find(|(k, _)| *k == sig_key) else {
                bail!("--key is {sig_key}, which keys.json does not endorse")
            };
            if signing_key_id.as_ref().is_some_and(|k| *k != sig_key) {
                bail!("the key changed between packages");
            }
            signing_key_id = Some(sig_key.clone());
            if let Some(rt) = plan["resignTo"].as_str() {
                if rt != sig_key {
                    bail!("the plan re-signs with {rt}, --key is {sig_key}");
                }
            }
            let v = cli.json("verify", &[&dir_s, "--pub", &pub_file.display().to_string()], &[0, 1])?;
            if !truthy(v.get("valid")) || s(&v, "contentHash") != content_hash || s(&v, "keyId") != sig_key {
                bail!(
                    "{name} {version}: the signature does not verify ({})",
                    v.get("error").filter(|e| truthy(Some(e))).map_or("mismatch".into(), |e| tl(Some(e)))
                );
            }
            let file = out.join("dl").join(format!("{name}-{version}.tar.gz"));
            let packed = cli.json("pack", &[&dir_s, "--out", &file.display().to_string()], &[0])?;
            if s(&packed, "contentHash") != content_hash {
                bail!("{name} {version}: the signed tarball has another content hash");
            }
            let sha256 = sha256_hex(&read_regular(&file, BIG)?);
            records.push(json!({ "name": name, "version": version, "kind": s(p, "kind"), "sha256": sha256, "keyId": sig_key, "signatureFile": sig_text }));
            log(&format!("   signed by {sig_key} → dl/{name}-{version}.tar.gz (sha256 {sha256})"));
        }

        // 6. The index.
        for e in template["packages"].as_array_mut().unwrap() {
            let r = records.iter().find(|x| x["name"] == e["name"] && x["version"] == e["version"]);
            if let Some(r) = r {
                if !e["sha256"].is_null() || !e["keyId"].is_null() {
                    bail!("template {} {}: sha256 and keyId must be null, to be filled in here", tl(e.get("name")), tl(e.get("version")));
                }
                e["sha256"] = r["sha256"].clone();
                e["keyId"] = r["keyId"].clone();
            } else if !is_hex64(s(e, "sha256")) || !is_key_id(s(e, "keyId")) {
                bail!("template {} {}: no sha256 or keyId, and it is not signed now", tl(e.get("name")), tl(e.get("version")));
            }
        }
        for r in &records {
            if !arr(template.get("packages")).iter().any(|e| e["name"] == r["name"] && e["version"] == r["version"]) {
                bail!("the template has no entry for {} {}", s(r, "name"), s(r, "version"));
            }
        }
        let mut want: Vec<Value> = arr(plan["revocations"].get("packages"))
            .iter()
            .map(|p| json!({ "name": p.get("name"), "version": p.get("version"), "reason": p.get("reason") }))
            .collect();
        want.extend(arr(plan["revocations"].get("keys")).iter().map(|k| json!({ "keyId": k.get("keyId"), "reason": k.get("reason") })));
        if stable(template.get("revoked")) != stable(Some(&Value::Array(want))) {
            bail!("the index revocations differ from the plan");
        }
        let fresh = anchor_check(prev.as_ref(), &template, &plan, signing_key_id.as_deref())?;
        log(&format!("\nIndex: {} versions at {}", arr(template.get("packages")).len(), tl(template.get("url"))));
        log(&if fresh.is_empty() {
            "No new revocations.".to_string()
        } else {
            format!(
                "New revocations:\n{}",
                fresh
                    .iter()
                    .map(|r| format!(
                        "  - {}: {}",
                        r.get("keyId")
                            .filter(|k| !k.is_null())
                            .map_or_else(|| format!("{} {}", tl(r.get("name")), tl(r.get("version"))), |k| tl(Some(k))),
                        tl(r.get("reason"))
                    ))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        });
        if !yes && !batch {
            let a = ask_line("Sign the index? Type \"sign the index\": ", false)?;
            if a.trim() != "sign the index" {
                bail!("not confirmed: the index is not signed. Rerun the same signing command with --retry to preserve this incomplete attempt and try again.");
            }
        }
        let bytes = pretty_nl(&template);
        let index_file = out.join("index.json");
        write_new(&index_file, bytes.as_bytes(), 0o644)?;
        let index_s = index_file.display().to_string();
        // With no package to sign, --key still signs the index, and must be endorsed.
        cli.with_passphrase("sign-index", &[&index_s, "--key", &key_arg], &passphrase)?;
        let mut a = vec![index_s.clone()];
        a.extend(pub_args(&pub_files));
        let vi = cli.json("verify-index", &a.iter().map(String::as_str).collect::<Vec<_>>(), &[0, 1])?;
        if !truthy(vi.get("valid")) {
            bail!(
                "the new index does not verify with an endorsed key: {}",
                vi.get("error").filter(|e| truthy(Some(e))).map_or("invalid".into(), |e| tl(Some(e)))
            );
        }
        let key_id = s(&vi, "keyId").to_string();
        if signing_key_id.as_ref().is_some_and(|k| *k != key_id) {
            bail!("the index is signed by another key than the packages");
        }
        let receipt = json!({ "schema": 1, "kind": "octipus-plugins-signed", "commit": head, "keyId": vi["keyId"], "indexSha256": sha256_hex(bytes.as_bytes()), "records": records });
        write_new(&out.join("signed.json"), pretty_nl(&receipt).as_bytes(), 0o644)?;
        log(&format!(
            "\nSigned: {} package(s) and the index ({key_id}), in {}.\nNext (no key needed): store publish finish --plan {plan_file}",
            records.len(),
            out.display()
        ));
        Ok(Signed { out, records, key_id })
    })();
    let _ = std::fs::remove_dir_all(&work);
    r
}

pub fn main(argv: &[String]) -> i32 {
    let run = || -> Result<()> {
        let a = Args::parse(
            argv,
            &[
                ("plan", Kind::Str, None),
                ("key", Kind::Str, None),
                ("root-pub", Kind::Many, None),
                ("passphrase-file", Kind::Str, None),
                ("ci-content-hash", Kind::Many, None),
                ("github-repo", Kind::Str, None),
                ("yes", Kind::Bool, None),
                ("batch", Kind::Bool, None),
                ("retry", Kind::Bool, None),
                ("keys-from", Kind::Str, None),
                ("index-from", Kind::Str, None),
                ("no-previous-index", Kind::Bool, None),
                ("previous-keys-from", Kind::Str, None),
            ],
            false,
        )?;
        refuse_npm()?;
        let Some(plan) = a.get("plan") else { bail!("--plan <release/release-plan.json> is required") };
        let mut log = |m: &str| eprintln!("{m}");
        let mut o = SignOpts::new(crate::repo::repo_root(), plan.into(), &mut log);
        o.key = a.get("key").map(String::from);
        o.root_pubs = a.many("root-pub");
        o.passphrase_file = a.get("passphrase-file").map(String::from);
        o.yes = a.flag("yes");
        o.batch = a.flag("batch");
        o.retry = a.flag("retry");
        o.keys_from = a.get("keys-from").unwrap_or(LIVE_KEYS).into();
        o.index_from = a.get("index-from").unwrap_or(LIVE_INDEX).into();
        o.no_previous_index = a.flag("no-previous-index");
        o.previous_keys_from = a.get("previous-keys-from").map(String::from);
        o.ci_content_hash = a.many("ci-content-hash");
        o.github_repo = a.get("github-repo").unwrap_or(GITHUB_REPO).into();
        sign(o).map(|_| ())
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("\nsign stopped: {e}");
            1
        }
    }
}
