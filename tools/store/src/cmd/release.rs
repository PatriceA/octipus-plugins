//! Local publisher assistant: one guided release, prepare → review/sign
//! locally → assemble → publish → verify, resumable after any failure.
//! The private key is opened solely by the `store sign` child. No key, token
//! or passphrase enters this state.

use crate::args::{Args, Kind};
use crate::repo::repo_root;
use crate::util::{iso_ms, now_ms, parse_iso, pretty_nl, sha256_hex, truthy, Result};
use anyhow::{anyhow, bail};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

pub const PHASES: [&str; 7] = ["prepare", "sign", "finish", "deploy", "record", "verify", "complete"];

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn hash(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

fn read_json(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path).map_err(|e| crate::util::node_err(&e, "open", path))?;
    Ok(serde_json::from_str(&text)?)
}

/// Write `value` as JSON atomically, private to the user; never through a link.
pub fn write_state(path: &Path, value: &Value) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("Refusing a symbolic-link state file.");
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = PathBuf::from(format!("{}.tmp-{}-{nanos}", path.display(), std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| crate::util::node_err(&e, "open", &tmp))?;
    f.write_all(pretty_nl(value).as_bytes())?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The sha256 of every regular file under `directory`, by relative path.
pub fn artifact_hashes(directory: &Path) -> Result<BTreeMap<String, String>> {
    fn walk(dir: &Path, prefix: &str, files: &mut BTreeMap<String, String>) -> Result<()> {
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            let rel = format!("{prefix}{}", e.file_name().to_string_lossy());
            let t = e.file_type()?;
            if t.is_symlink() {
                bail!("A release artifact is a symbolic link: {rel}");
            } else if t.is_dir() {
                walk(&e.path(), &format!("{rel}/"), files)?;
            } else if t.is_file() {
                files.insert(rel, hash(&std::fs::read(e.path())?));
            } else {
                bail!("Unsupported release artifact: {rel}");
            }
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    walk(directory, "", &mut files)?;
    Ok(files)
}

fn as_map(v: &Value) -> BTreeMap<String, String> {
    v.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect()
}

/// Refuse a directory whose files are not exactly `expected` (compared as a map: order does not matter).
pub fn verify_artifacts(directory: &Path, expected: &Value) -> Result<()> {
    if !expected.is_object() || artifact_hashes(directory)? != as_map(expected) {
        bail!("Prepared artifacts changed. Nothing will be deployed. Rebuild and review a new release.");
    }
    Ok(())
}

/// What each phase does, how a completed one is checked again, and how an interrupted one is inspected.
pub trait Operations {
    fn verify_completed(&mut self, phase: &str, state: &mut Value) -> Result<()>;
    /// Whether an interrupted phase in fact completed (an error is unknown, never permission to repeat it).
    fn reconcile(&mut self, phase: &str, state: &mut Value) -> Result<bool>;
    fn run(&mut self, phase: &str, state: &mut Value) -> Result<()>;
}

fn completed(state: &Value) -> Vec<String> {
    state["completed"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
}

fn fail(state: &mut Value, phase: &str, e: &anyhow::Error) {
    state["error"] = json!({ "phase": phase, "message": e.to_string(), "at": iso_ms(now_ms()) });
}

/// The shipping orchestration and its recovery boundaries.
pub fn run_release(state: &mut Value, ops: &mut dyn Operations, save: &mut dyn FnMut(&Value) -> Result<()>) -> Result<()> {
    for phase in &PHASES[..PHASES.len() - 1] {
        let pre = (|| -> Result<bool> {
            if completed(state).iter().any(|p| p == phase) {
                ops.verify_completed(phase, state)?;
                return Ok(true);
            }
            if state["active"] == *phase && ops.reconcile(phase, state)? {
                state["completed"].as_array_mut().ok_or_else(|| anyhow!("no completed list"))?.push(json!(phase));
                state["active"] = Value::Null;
                state["error"] = Value::Null;
                save(state)?;
                return Ok(true);
            }
            Ok(false)
        })();
        match pre {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => {
                fail(state, phase, &e);
                save(state)?;
                return Err(e);
            }
        }
        state["active"] = json!(phase);
        state["error"] = Value::Null;
        save(state)?;
        match ops.run(phase, state) {
            Ok(()) => {
                state["completed"].as_array_mut().ok_or_else(|| anyhow!("no completed list"))?.push(json!(phase));
                state["active"] = Value::Null;
                save(state)?;
            }
            Err(e) => {
                fail(state, phase, &e);
                save(state)?;
                return Err(e);
            }
        }
    }
    state["active"] = Value::Null;
    state["finishedAt"] = json!(iso_ms(now_ms()));
    save(state)
}

pub fn is_publication_commit(state: &Value, parent: &str, changed_paths: &str, record_bytes: &[u8]) -> bool {
    state["commit"].as_str() == Some(parent) && changed_paths == "published.json" && state["publishedHash"].as_str() == Some(&hash(record_bytes))
}

/// Run a program: its output (trimmed) when captured, else inherited.
fn command(exe: &str, args: &[&str], cwd: Option<&Path>, capture: bool) -> Result<String> {
    let root = repo_root();
    let mut c = Command::new(exe);
    c.args(args).current_dir(cwd.unwrap_or(&root));
    if capture {
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        // Command::output otherwise closes stdin and silently captures both streams.
        c.stdin(Stdio::inherit()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
    }
    let out = c.output().map_err(|e| anyhow!("spawn {exe} {}", e.kind().to_string().to_uppercase().replace(' ', "")))?;
    if !out.status.success() {
        let code = out.status.code().map_or("null".into(), |c| c.to_string());
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: String = {
            let cs: Vec<char> = err.chars().collect();
            cs[cs.len().saturating_sub(1500)..].iter().collect()
        };
        bail!("{exe} exited {code}{}", if capture { format!(": {tail}") } else { String::new() });
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[test]
fn guided_commands_forward_diagnostics() {
    // Capture the test process from outside the wrapper, as a terminal would.
    const CHILD: &str = "STORE_DIAGNOSTIC_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        assert!(command("sh", &["-c", "echo prepare-failed >&2; exit 1"], None, false).is_err());
        return;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["guided_commands_forward_diagnostics", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("prepare-failed"));
}

fn git(args: &[&str]) -> Result<String> {
    command("git", args, None, true)
}

fn confirm(message: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("Confirmation needs a terminal. Run store release locally.");
    }
    let a = question(&format!("{message} [y/N] "))?;
    Ok(matches!(a.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

fn question(prompt: &str) -> Result<String> {
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\n', '\r']).to_string())
}

fn regular(path: &Path) -> Result<&Path> {
    let m = std::fs::symlink_metadata(path).map_err(|e| crate::util::node_err(&e, "lstat", path))?;
    if !m.is_file() {
        bail!("Use a regular file: {}", path.display());
    }
    Ok(path)
}

fn configure(path: &Path) -> Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("Publisher setup needs a terminal.");
    }
    println!("Publisher setup — one time. Installing or privately using plugins needs no signing keys.");
    let previous = if path.exists() { read_json(regular(path)?)? } else { json!({}) };
    let prev = |a: &str, b: Option<&str>| -> String {
        let v = match b {
            Some(b) => previous.get(a).and_then(|x| x.get(b)),
            None => previous.get(a),
        };
        v.and_then(Value::as_str).unwrap_or("").to_string()
    };
    let shown = |v: String| if v.is_empty() { String::new() } else { format!(" [{v}]") };
    let expand = |v: &str| -> Result<PathBuf> { Ok(if let Some(r) = v.strip_prefix("~/") { home().join(r) } else { std::path::absolute(v)? }) };
    let pick = |typed: String, fallback: String| if typed.trim().is_empty() { fallback } else { typed.trim().to_string() };
    let root_pub = expand(&pick(question(&format!("Root public key file{}: ", shown(prev("rootPub", None))))?, prev("rootPub", None)))?;
    regular(&root_pub)?;
    let key = expand(&pick(question(&format!("Encrypted signing key file{}: ", shown(prev("key", None))))?, prev("key", None)))?;
    regular(&key)?;
    let root = repo_root();
    for f in [&root_pub, &key] {
        if f.starts_with(&root) {
            bail!("Publisher keys must stay outside the repository.");
        }
    }
    let selected = question(&format!(
        "SSH publishing host (user@host; blank keeps current, - prepares only){}: ",
        shown(prev("deploy", Some("host")))
    ))?
    .trim()
    .to_string();
    let host = if selected == "-" { String::new() } else { pick(selected, prev("deploy", Some("host"))) };
    let (mut directory, mut public_url) = (String::new(), String::new());
    if !host.is_empty() {
        directory = pick(
            question(&format!("Website directory on that host{}: ", shown(prev("deploy", Some("directory")))))?,
            prev("deploy", Some("directory")),
        );
        public_url = pick(
            question(&format!("Public marketplace URL (https://…){}: ", shown(prev("deploy", Some("publicUrl")))))?,
            prev("deploy", Some("publicUrl")),
        );
    }
    let mut config = json!({ "schema": 1, "rootPub": root_pub.display().to_string(), "key": key.display().to_string() });
    if !host.is_empty() {
        config["deploy"] = json!({ "host": host, "directory": directory, "publicUrl": public_url });
    }
    validate_config(&config)?;
    write_state(path, &config)?;
    println!("Saved publisher settings. The passphrase is never saved.");
    Ok(())
}

pub fn validate_config(config: &Value) -> Result<()> {
    if config["schema"] != 1 || !config["rootPub"].is_string() || !config["key"].is_string() {
        bail!("Run publisher setup again.");
    }
    if let Some(d) = config.get("deploy").filter(|d| truthy(Some(d))) {
        static HOST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:[A-Za-z0-9_][A-Za-z0-9_.-]*@)?[A-Za-z0-9_][A-Za-z0-9_.-]*$").unwrap());
        static DIR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^/(?:[A-Za-z0-9_.-]+/)+[A-Za-z0-9_.-]+/?$").unwrap());
        let host = d["host"].as_str().unwrap_or("undefined");
        let directory = d["directory"].as_str().unwrap_or("undefined");
        if !HOST.is_match(host) || !DIR.is_match(directory) || directory.split('/').any(|p| p == ".." || p == ".") {
            bail!("Choose a valid SSH host and an explicit website directory below the filesystem root.");
        }
        let url = d["publicUrl"].as_str().unwrap_or("");
        let rest = url.strip_prefix("https://").or_else(|| url.get(..8).filter(|p| p.eq_ignore_ascii_case("https://")).map(|_| &url[8..]));
        let authority = rest.map(|r| r.split(['/', '?', '#']).next().unwrap_or(""));
        let Some(authority) = authority.filter(|a| !a.is_empty()) else {
            if url.contains("://") || url.starts_with("http:") {
                bail!("The public marketplace URL must use HTTPS without credentials or query parameters.");
            }
            bail!("Invalid URL");
        };
        if authority.contains('@') || url.contains('?') || url.contains('#') {
            bail!("The public marketplace URL must use HTTPS without credentials or query parameters.");
        }
    }
    Ok(())
}

/// A relative artifact path as a URL path (what `new URL(path, base)` encodes).
fn url_path(p: &str) -> String {
    let mut out = String::new();
    for b in p.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// The local manifest still covers every file. nginx hides the build marker
// and header configuration. Live telemetry is preserved separately by rsync.
fn public_artifact(path: &str) -> bool {
    !matches!(path, "stats.json" | ".octipus-plugins-dist" | "_headers" | "csp.txt")
}

#[test]
fn public_checks_exclude_only_exact_host_metadata_and_telemetry() {
    for path in ["stats.json", ".octipus-plugins-dist", "_headers", "csp.txt"] {
        assert!(!public_artifact(path));
    }
    for path in [
        "index.json",
        "index.json.sig",
        "keys.json",
        "keys.json.sig",
        "dl/plugin.tar.gz",
        "_astro/site.css",
        "nested/csp.txt",
        "index.html",
    ] {
        assert!(public_artifact(path));
    }
}

/// The public files, index.json first. It differs in every release and the CDN
/// does not cache it, so a release that is not live yet stops there. Asking for
/// its new tarballs before the upload makes the CDN cache their 404.
fn live_check_order(artifacts: BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut files: Vec<_> = artifacts.into_iter().filter(|(path, _)| public_artifact(path)).collect();
    files.sort_by_key(|(path, _)| path != "index.json");
    files
}

#[test]
fn live_check_asks_for_the_index_before_any_cacheable_file() {
    let files = ["404.html", "_headers", "dl/new-1.0.0.tar.gz", "index.json", "keys.json"];
    let order = live_check_order(files.iter().map(|f| (f.to_string(), String::new())).collect());
    let paths: Vec<_> = order.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(paths, ["index.json", "404.html", "dl/new-1.0.0.tar.gz", "keys.json"]);
}

fn remote_matches(config: &Value, state: &Value, dist: &Path) -> Result<bool> {
    let Some(d) = config.get("deploy").filter(|d| d.is_object()) else { return Ok(false) };
    verify_artifacts(dist, &state["artifacts"])?;
    let base = d["publicUrl"].as_str().unwrap_or("");
    let base = format!("{}/", base.trim_end_matches('/'));
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(30)).build();
    for (path, want) in live_check_order(as_map(&state["artifacts"])) {
        let res = match agent.get(&format!("{base}{}", url_path(&path))).set("cache-control", "no-cache").call() {
            Ok(r) if (200..300).contains(&r.status()) => r,
            Ok(_) | Err(ureq::Error::Status(..)) => return Ok(false),
            Err(e) => bail!("fetch failed: {e}"),
        };
        let mut h = Sha256::new();
        let mut reader = res.into_reader();
        let mut buf = [0u8; 65536];
        let mut bytes = 0usize;
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            bytes += n;
            if bytes > 50 * 1024 * 1024 {
                bail!("Published artifact exceeded its download limit.");
            }
            h.update(&buf[..n]);
        }
        let got: String = h.finalize().iter().map(|x| format!("{x:02x}")).collect();
        if got != want {
            return Ok(false);
        }
    }
    Ok(true)
}

fn validator_checkout(state_dir: &Path) -> Result<PathBuf> {
    let r#ref = crate::octi::octipus_ref(&repo_root()).map_err(|_| anyhow!("OCTIPUS_REF is invalid."))?;
    let dest = state_dir.join("validator").join(&r#ref);
    let d = dest.display().to_string();
    if !dest.join(".git").exists() {
        std::fs::create_dir_all(dest.parent().unwrap())?;
        command("git", &["clone", "--quiet", "--no-checkout", "https://github.com/PatriceA/octipus.git", &d], None, false)?;
        command("git", &["checkout", "--quiet", "--detach", &r#ref], Some(&dest), false)?;
    }
    // Resolve the reviewed pin against the official main, never a workstation feature branch.
    command("git", &["remote", "set-url", "origin", "https://github.com/PatriceA/octipus.git"], Some(&dest), false)?;
    command("git", &["fetch", "--quiet", "origin", "main"], Some(&dest), false)?;
    command("git", &["merge-base", "--is-ancestor", &r#ref, "origin/main"], Some(&dest), false)?;
    let head = command("git", &["rev-parse", "HEAD"], Some(&dest), true)?;
    let dirty = command("git", &["status", "--porcelain"], Some(&dest), true)?;
    if head != r#ref || !dirty.is_empty() {
        bail!("The cached validator changed. Remove that managed validator directory and retry.");
    }
    let marker = PathBuf::from(format!("{d}.cli-ready"));
    if !marker.exists() || !crate::octi::cli_path(&dest).is_file() {
        println!("Building the pinned Octipus CLI (one time per version; cargo build --release -p octipus --locked)…");
        command("cargo", &["build", "--release", "-p", "octipus", "--locked"], Some(&dest.join("rust")), false)?;
        write_state(&marker, &json!({ "commit": r#ref }))?;
    }
    Ok(dest)
}

struct Ops<'a> {
    config: &'a Value,
    commit: String,
    work: PathBuf,
    plan: PathBuf,
    dist: PathBuf,
    finish_root: PathBuf,
    state_path: PathBuf,
}

impl Ops<'_> {
    fn plan_args(&self) -> Vec<String> {
        vec![
            "--plan".into(),
            self.plan.display().to_string(),
            "--root-pub".into(),
            self.config["rootPub"].as_str().unwrap_or("").into(),
        ]
    }
    fn check_source(&self) -> Result<()> {
        let branch = git(&["branch", "--show-current"])?;
        let status = git(&["status", "--porcelain"])?;
        if branch != "main" || (!status.is_empty() && status != "M published.json") || git(&["rev-parse", "origin/main"])? != git(&["rev-parse", "HEAD"])? {
            bail!("Use current main with no changes except this release’s verified publication record. Pull main before a new release.");
        }
        Ok(())
    }
    fn me(&self, args: &[String]) -> Result<()> {
        let exe = std::env::current_exe()?.display().to_string();
        command(&exe, &args.iter().map(String::as_str).collect::<Vec<_>>(), None, false).map(|_| ())
    }
}

impl Operations for Ops<'_> {
    fn verify_completed(&mut self, phase: &str, state: &mut Value) -> Result<()> {
        if ["prepare", "sign"].contains(&phase) && state["planHash"].as_str() != Some(&hash(&std::fs::read(&self.plan)?)) {
            bail!("The release plan changed.");
        }
        if ["finish", "deploy", "record", "verify"].contains(&phase) {
            verify_artifacts(&self.dist, &state["artifacts"])?;
        }
        if phase == "verify" && !remote_matches(self.config, state, &self.dist)? {
            bail!("The previously published artifacts are no longer visible at the configured URL.");
        }
        Ok(())
    }

    fn reconcile(&mut self, phase: &str, state: &mut Value) -> Result<bool> {
        match phase {
            "prepare" if self.plan.exists() => {
                if read_json(&self.plan)?["commit"].as_str() != Some(&self.commit) {
                    bail!("Prepared plan belongs to another commit.");
                }
                state["planHash"] = json!(hash(&std::fs::read(&self.plan)?));
                Ok(true)
            }
            "sign" => {
                let f = self.work.join("release/signed/signed.json");
                Ok(f.exists() && read_json(&f)?["commit"].as_str() == Some(&self.commit))
            }
            "finish" => {
                let receipt = self.work.join("finished.json");
                if !receipt.exists() {
                    return Ok(false);
                }
                let done = read_json(&receipt)?;
                verify_artifacts(&self.dist, &done["artifacts"])?;
                state["artifacts"] = done["artifacts"].clone();
                state["publishedHash"] = done["publishedHash"].clone();
                Ok(true)
            }
            "deploy" => remote_matches(self.config, state, &self.dist),
            "record" if state["recordCommit"].is_string() => {
                git(&["fetch", "--quiet", "origin", "main"])?;
                let rc = state["recordCommit"].as_str().unwrap();
                Ok(git(&["merge-base", rc, "origin/main"])? == rc)
            }
            _ => Ok(false),
        }
    }

    fn run(&mut self, phase: &str, state: &mut Value) -> Result<()> {
        let w = |p: &Path| p.display().to_string();
        match phase {
            "prepare" => {
                self.check_source()?;
                std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.work)?;
                if !git(&["status", "--porcelain"])?.is_empty() {
                    bail!("Commit or discard local publication changes before preparing a new release.");
                }
                println!("1/6 · Validate, compare CI and prepare the release");
                self.me(&[
                    "publish".into(),
                    "build".into(),
                    "--out".into(),
                    w(&self.work.join("release")),
                    "--root-pub".into(),
                    self.config["rootPub"].as_str().unwrap_or("").into(),
                ])?;
                state["planHash"] = json!(hash(&std::fs::read(&self.plan)?));
            }
            "sign" => {
                println!("2/6 · Review and sign locally · your key stays here");
                let mut a = vec!["sign".to_string()];
                a.extend(self.plan_args());
                a.extend(["--key".into(), self.config["key"].as_str().unwrap_or("").into(), "--batch".into()]);
                if self.work.join("release/signed").exists() {
                    a.push("--retry".into());
                }
                self.me(&a)?;
            }
            "finish" => {
                println!("3/6 · Verify signatures and assemble the website");
                if self.finish_root.exists() && !command("git", &["status", "--porcelain"], Some(&self.finish_root), true)?.is_empty() {
                    println!("Rechecking interrupted local assembly; signed packages are preserved.");
                    std::fs::rename(&self.finish_root, format!("{}.interrupted-{}", w(&self.finish_root), now_ms()))?;
                }
                if !self.finish_root.exists() {
                    command(
                        "git",
                        &["clone", "--quiet", "--no-hardlinks", "--branch", "main", "--single-branch", &w(&repo_root()), &w(&self.finish_root)],
                        None,
                        false,
                    )?;
                }
                if command("git", &["rev-parse", "HEAD"], Some(&self.finish_root), true)? != self.commit {
                    bail!("Finish workspace is not the reviewed commit.");
                }
                let mut a = vec!["publish".to_string(), "finish".into()];
                a.extend(self.plan_args());
                a.extend(["--workspace".into(), w(&self.finish_root), "--out".into(), w(&self.dist)]);
                self.me(&a)?;
                let artifacts = json!(artifact_hashes(&self.dist)?);
                let published_hash = hash(&std::fs::read(self.finish_root.join("published.json"))?);
                state["artifacts"] = artifacts.clone();
                state["publishedHash"] = json!(published_hash);
                write_state(&self.work.join("finished.json"), &json!({ "artifacts": artifacts, "publishedHash": published_hash }))?;
            }
            "deploy" => {
                verify_artifacts(&self.dist, &state["artifacts"])?;
                let Some(d) = self.config.get("deploy").filter(|d| d.is_object()) else {
                    bail!("Release is signed and ready. Run store release --configure to choose its publishing host, then rerun this command. Completed build/signing steps are preserved.");
                };
                if remote_matches(self.config, state, &self.dist)? {
                    println!("4/6 · This release is already live; no transfer repeated.");
                    return Ok(());
                }
                let (host, dir) = (d["host"].as_str().unwrap_or(""), d["directory"].as_str().unwrap_or(""));
                if !confirm(&format!("Publish this reviewed release to {host}:{dir} and commit/push its publication record?"))? {
                    bail!("Publication parked. Rerun the assistant to continue.");
                }
                state["externalAttempted"] = json!(true);
                write_state(&self.state_path, state)?;
                println!("4/6 · Publish the prepared website");
                command(
                    "rsync",
                    &["-a", "--delete", "--filter", "P stats.json", &format!("{}/", w(&self.dist)), &format!("{host}:{dir}/")],
                    None,
                    false,
                )?;
                if !remote_matches(self.config, state, &self.dist)? {
                    bail!("Transfer returned, but the expected signed release is not fully visible at the public URL. Check hosting/cache and resume; publication is not confirmed.");
                }
            }
            "record" => {
                println!("5/6 · Record the verified publication");
                if !remote_matches(self.config, state, &self.dist)? {
                    bail!("The signed release is not live; no publication record will be pushed.");
                }
                let expected = std::fs::read(self.finish_root.join("published.json"))?;
                let want = state["publishedHash"].as_str().unwrap_or("").to_string();
                if hash(&expected) != want {
                    bail!("The prepared publication record changed.");
                }
                let target = repo_root().join("published.json");
                let current = std::fs::read(&target)?;
                let status = git(&["status", "--porcelain"])?;
                if !status.is_empty() && (status != "M published.json" || hash(&current) != want) {
                    bail!("The worktree has unrelated changes. Resolve them before recording publication.");
                }
                if hash(&current) != want {
                    std::fs::write(&target, &expected)?;
                }
                if !git(&["diff", "HEAD", "--", "published.json"])?.is_empty() {
                    git(&["commit", "--only", "-m", "Publish reviewed plugin release", "--", "published.json"])?;
                }
                state["recordCommit"] = json!(git(&["rev-parse", "HEAD"])?);
                write_state(&self.state_path, state)?;
                command("git", &["push", "origin", "HEAD:main"], None, false)?;
            }
            "verify" => {
                println!("6/6 · Verify published artifacts and remote record");
                if !remote_matches(self.config, state, &self.dist)? {
                    bail!("Live artifacts no longer match the signed release.");
                }
                git(&["fetch", "--quiet", "origin", "main"])?;
                let rc = state["recordCommit"].as_str().unwrap_or("");
                if git(&["merge-base", rc, "origin/main"])? != rc {
                    bail!("The publication record has not reached origin/main.");
                }
            }
            _ => bail!("unknown phase {phase}"),
        }
        Ok(())
    }
}

fn session(a: &Args, state_dir: &Path, config_path: &Path) -> Result<()> {
    if !config_path.exists() {
        configure(config_path)?;
    }
    let config = read_json(regular(config_path)?)?;
    validate_config(&config)?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(state_dir)?;
    let lock = state_dir.join("active.lock");
    let take = || {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock)
            .and_then(|mut f| f.write_all(std::process::id().to_string().as_bytes()))
    };
    if let Err(e) = take() {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(e.into());
        }
        let pid: i64 = std::fs::read_to_string(regular(&lock)?)?.trim().parse().unwrap_or(-1);
        // SAFETY: signal 0 only checks whether the process exists.
        let live = pid <= 0 || pid > i32::MAX as i64 || unsafe { libc::kill(pid as i32, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
        if live {
            bail!("Another publisher may be running. Inspect {}", lock.display());
        }
        std::fs::rename(&lock, format!("{}.interrupted-{}", lock.display(), now_ms()))?;
        take()?;
    }
    let r = run_session(a, state_dir, &config);
    let _ = std::fs::remove_file(&lock);
    r
}

fn run_session(a: &Args, state_dir: &Path, config: &Value) -> Result<()> {
    let root = repo_root();
    let state_path = state_dir.join("release.json");
    git(&["fetch", "--quiet", "origin", "main"])?;
    let mut head = git(&["rev-parse", "HEAD"])?;
    let mut state: Option<Value> = if state_path.exists() { Some(read_json(regular(&state_path)?)?) } else { None };
    let finished = |s: &Option<Value>| s.as_ref().and_then(|s| s["finishedAt"].as_str()).map(String::from);
    if (state.is_none() || finished(&state).is_some()) && git(&["branch", "--show-current"])? == "main" && git(&["status", "--porcelain"])?.is_empty() {
        let upstream = git(&["rev-parse", "origin/main"])?;
        if upstream != head {
            println!("Updating clean main before preparing publication…");
            git(&["merge", "--ff-only", "origin/main"])?;
            head = git(&["rev-parse", "HEAD"])?;
        }
    }
    let stale = finished(&state).and_then(|f| parse_iso(&f)).is_some_and(|t| now_ms() - t >= 7 * 86_400_000);
    if let Some(s) = state.as_ref().filter(|_| a.flag("new") || stale) {
        let active = s["active"].as_str().unwrap_or("");
        if (s["externalAttempted"] == true && ["deploy", "record", "verify"].contains(&active)) || (completed(s).iter().any(|p| p == "deploy") && !s["finishedAt"].is_string()) {
            bail!("Reconcile the previous publication before starting another release.");
        }
        let stamp = now_ms();
        let commit = s["commit"].as_str().unwrap_or("").to_string();
        std::fs::rename(&state_path, state_dir.join(format!("release-{commit}-{stamp}.json")))?;
        let old = state_dir.join(&commit);
        if old.exists() {
            std::fs::rename(&old, format!("{}-archived-{stamp}", old.display()))?;
        }
        state = None;
    }
    if let Some(s) = state
        .as_ref()
        .filter(|s| s["finishedAt"].is_string() && s["commit"].as_str() != Some(&head) && s["recordCommit"].as_str() != Some(&head))
    {
        std::fs::rename(&state_path, state_dir.join(format!("release-{}.json", s["commit"].as_str().unwrap_or(""))))?;
        state = None;
    }
    let mut state = state.unwrap_or_else(|| json!({ "schema": 1, "commit": head, "completed": [], "active": null, "error": null }));
    // A commit may have succeeded immediately before the journal write was interrupted.
    if state["active"] == "record" && !state["recordCommit"].is_string() && state["commit"].as_str() != Some(&head) {
        let parent = git(&["rev-parse", "HEAD^"])?;
        let changed = git(&["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"])?;
        if is_publication_commit(&state, &parent, &changed, &std::fs::read(root.join("published.json"))?) {
            state["recordCommit"] = json!(head);
            write_state(&state_path, &state)?;
        }
    }
    let done = completed(&state);
    let active = state["active"].as_str();
    if done.iter().enumerate().any(|(i, p)| p != PHASES[i.min(PHASES.len() - 1)]) || active.is_some_and(|a| Some(a) != PHASES.get(done.len()).copied()) {
        bail!("The saved release sequence is inconsistent. Inspect the journal before continuing.");
    }
    let commit = state["commit"].as_str().unwrap_or("").to_string();
    if state["schema"] != 1 || !state["completed"].is_array() || !crate::git::is_hex40(&commit) || (head != commit && state["recordCommit"].as_str() != Some(&head)) {
        bail!("The source commit changed during this release. Finish or explicitly archive the old release before starting another.");
    }
    // Discover prerequisites before asking the publisher to unlock a key.
    command("gh", &["auth", "status"], None, true)?;
    if let Some(d) = config.get("deploy").filter(|d| d.is_object()) {
        command("rsync", &["--version"], None, true)?;
        let dir = d["directory"].as_str().unwrap_or("");
        command(
            "ssh",
            &[
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                d["host"].as_str().unwrap_or(""),
                &format!("test -d {dir} && test -w {dir}"),
            ],
            None,
            true,
        )?;
    }
    if std::env::var_os("OCTIPUS_CLI").is_none() {
        let v = validator_checkout(state_dir)?;
        std::env::set_var("OCTIPUS", v);
    }
    let work = state_dir.join(&commit);
    let mut ops = Ops {
        config,
        plan: work.join("release").join("release-plan.json"),
        dist: work.join("dist"),
        finish_root: work.join("finish"),
        work,
        commit,
        state_path: state_path.clone(),
    };
    run_release(&mut state, &mut ops, &mut |s| write_state(&state_path, s))?;
    println!("Release complete. The signed plugins, marketplace index, website and publication record were verified.");
    Ok(())
}

pub fn main(argv: &[String]) -> i32 {
    let run = || -> Result<()> {
        let a = Args::parse(
            argv,
            &[
                ("help", Kind::Bool, None),
                ("json", Kind::Bool, None),
                ("configure", Kind::Bool, None),
                ("new", Kind::Bool, None),
                ("status", Kind::Bool, None),
                ("config", Kind::Str, None),
                ("state", Kind::Str, None),
            ],
            false,
        )?;
        if a.flag("help") {
            println!("store release [--configure | --status | --new]\nOne guided release: prepare → review/sign locally → assemble → publish → verify.\nRun the same command after a failure. --new archives an unfinished local release; never an unknown publication.\n--configure saves key paths and hosting choices, not key contents or passphrases. --status shows progress (--json for technical details).");
            return Ok(());
        }
        if std::env::var_os("npm_lifecycle_event").is_some_and(|v| !v.is_empty()) || std::env::var_os("npm_execpath").is_some_and(|v| !v.is_empty()) {
            bail!("Run the binary directly, not through npm: store release");
        }
        let default_state = home()
            .join(".local")
            .join("state")
            .join("octipus-marketplace")
            .join(&hash(repo_root().display().to_string().as_bytes())[..16]);
        let state_dir = a.get("state").map(std::path::absolute).transpose()?.unwrap_or(default_state);
        let config_path = a
            .get("config")
            .map(std::path::absolute)
            .transpose()?
            .unwrap_or_else(|| home().join(".config").join("octipus-marketplace").join("publisher.json"));
        if a.flag("configure") {
            return configure(&config_path);
        }
        let state_path = state_dir.join("release.json");
        if a.flag("status") {
            if !state_path.exists() {
                println!("No release has started.");
                return Ok(());
            }
            let state = read_json(regular(&state_path)?)?;
            if a.flag("json") {
                println!("{}", crate::util::pretty(&state));
            } else {
                let done = completed(&state);
                let lines: Vec<String> = PHASES[..PHASES.len() - 1]
                    .iter()
                    .map(|p| {
                        format!(
                            "{}{p}",
                            if done.iter().any(|d| d == p) {
                                "✓ "
                            } else if state["active"] == *p {
                                "→ "
                            } else {
                                "  "
                            }
                        )
                    })
                    .collect();
                let err = state["error"].get("message").map(|m| format!("\nNeeds attention: {}", crate::js::tl(Some(m)))).unwrap_or_default();
                let tail = match state["finishedAt"].as_str() {
                    Some(f) => format!("Publication completed at {f}"),
                    None => "Continue with store release".into(),
                };
                println!("Release {}\n{}{err}\n{tail}", crate::util::js_slice(state["commit"].as_str().unwrap_or(""), 8), lines.join("\n"));
            }
            return Ok(());
        }
        session(&a, &state_dir, &config_path)
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("\n{e}\nFix the named step, then rerun the same command. Completed stages are preserved.");
            1
        }
    }
}
