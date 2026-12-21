//! Run the changed plugins' own code in the sandbox: what CI's `test` job
//! runs, apart from the `check` job, with a read-only token and no artifact:
//! its only output is pass or fail and its log, never anything the report reads.
//!
//!   store test-plugins [--repo <git dir>] [--base <rev>] [--head <rev>] [--plugin <name>…]
//!
//! For each changed plugin directory, exported from git (regular files only)
//! into a temporary copy: its tests (`npm test --ignore-scripts` when its
//! package.json has a test script), and a smoke run of its server
//! (`initialize`, `tools/list`), both in bwrap, no network. A runtime "wasm"
//! package instead has its component rebuilt from its source in the OS
//! sandbox, offline, and compared byte for byte with the shipped one
//! (src/wasm.rs), then the shipped component's contract check
//! (`octipus plugin test --prebuilt`: initialize, tools/list against the
//! manifest, every tool against a fake host API) under wasmtime. There is no
//! unsandboxed fallback: without a working bwrap it fails.

use crate::args::{Args, Kind};
use crate::git::{changed_paths, check_commit, export_tree, git};
use crate::octi::Cli;
use crate::repo::{changed_plugin_dirs, repo_root, MANIFEST, PLUGINS_DIR};
use crate::safe_fs::{check_rel_path, read_text_under, SafeDir};
use crate::smoke::{bwrap_works, sandbox_run, smoke_run};
use crate::util::{parse_json, truthy, Result};
use crate::wasm::rebuild_problems;
use anyhow::bail;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

fn indent(text: &str, last: usize) -> String {
    let lines: Vec<&str> = text.trim().split('\n').collect();
    lines[lines.len().saturating_sub(last)..].iter().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n")
}

/// Test one exported plugin directory; returns the problems (empty when it passed).
pub fn test_plugin(dir: &Path, log: &mut dyn FnMut(&str)) -> Vec<String> {
    let mut problems = Vec::new();
    let manifest = match read_text_under(dir, MANIFEST, 256 * 1024, false).and_then(|t| parse_json(&t.unwrap_or_default(), "JSON")) {
        Ok(m) => m,
        Err(e) => return vec![format!("{MANIFEST}: {}", e.to_string().trim_start_matches("JSON: "))],
    };
    let pkg = match read_text_under(dir, "package.json", 256 * 1024, true) {
        Ok(t) => match parse_json(t.as_deref().unwrap_or("null"), "JSON") {
            Ok(v) => v,
            Err(e) => {
                problems.push(format!("package.json: {}", e.to_string().trim_start_matches("JSON: ")));
                Value::Null
            }
        },
        Err(e) => {
            problems.push(format!("package.json: {e}"));
            Value::Null
        }
    };
    if truthy(pkg.get("scripts").and_then(|s| s.get("test"))) {
        log("  npm test (sandboxed, no network)");
        let env = [
            ("npm_config_ignore_scripts", "true"),
            ("npm_config_update_notifier", "false"),
            ("npm_config_audit", "false"),
            ("npm_config_fund", "false"),
            ("npm_config_cache", "/tmp/home/.npm"),
        ];
        let r = sandbox_run(dir, true, &env, Duration::from_secs(600), "npm", &["test".into(), "--ignore-scripts".into(), "--silent".into()]);
        log(&indent(&r.output, 40));
        if r.code != Some(0) {
            let how = r.signal.clone().unwrap_or_else(|| format!("exit {}", r.code.map_or("null".into(), |c| c.to_string())));
            problems.push(format!("npm test failed ({how})"));
        }
    } else {
        log("  no test script");
    }
    if manifest.get("runtime").and_then(Value::as_str) == Some("wasm") {
        let rebuilt = match Cli::new(&repo_root()) {
            Ok(cli) => {
                let mut p = rebuild_problems(&cli, dir, &manifest, log);
                if p.is_empty() {
                    log("  contract check of the shipped component (wasmtime, fake host API)");
                    match cli.test_prebuilt(dir) {
                        Ok(t) => {
                            log(&indent(&format!("{}{}", t.stdout, t.stderr), 40));
                            if t.code != 0 {
                                p.push("octipus plugin test --prebuilt failed".into());
                            }
                        }
                        Err(e) => p.push(format!("octipus plugin test --prebuilt: {e}")),
                    }
                }
                p
            }
            Err(e) => vec![e.to_string()],
        };
        problems.extend(rebuilt);
    } else if manifest.get("runtime").and_then(Value::as_str) != Some("in-process") {
        log("  smoke run (sandboxed, no network)");
        let s = smoke_run(dir, &manifest, Duration::from_secs(20));
        if !s.ok {
            problems.push(format!("smoke run: {}", s.error.unwrap_or_default()));
            log(&indent(&s.stderr, 20));
        } else {
            let declared: Vec<&String> = manifest.get("tools").and_then(Value::as_object).map(|o| o.keys().collect()).unwrap_or_default();
            let missing: Vec<&str> = declared.into_iter().filter(|t| !s.tools.contains(t)).map(String::as_str).collect();
            if !missing.is_empty() {
                problems.push(format!("smoke run: tools/list does not offer the declared {}", missing.join(", ")));
            }
            log(&format!("    {} tools listed", s.tools.len()));
        }
    }
    problems
}

pub struct Tested {
    pub tested: Vec<String>,
    pub failed: Vec<String>,
}

pub fn test_commits(repo: &Path, base: &str, head: &str, only: &[String], log: &mut dyn FnMut(&str)) -> Result<Tested> {
    if !bwrap_works() {
        bail!("bwrap cannot start a sandbox here: the plugins' code never runs without one (install bubblewrap; on Ubuntu 24.04 allow unprivileged user namespaces)");
    }
    let rev = |x: &str| -> Result<String> { Ok(check_commit(&git(repo, &["rev-parse", "--verify", "--quiet", &format!("{x}^{{commit}}")]).unwrap_or_default(), x)?.to_string()) };
    let head_sha = rev(head)?;
    let dirs = if only.is_empty() {
        changed_plugin_dirs(&changed_paths(repo, &rev(base)?, &head_sha)?)
    } else {
        only.to_vec()
    };
    let mut failed = Vec::new();
    for d in &dirs {
        check_rel_path(&format!("{PLUGINS_DIR}/{d}"), "path")?;
        log(&format!("plugins/{d}"));
        let mut work = SafeDir::temp("octipus-test-")?;
        let r = (|| -> Result<Option<Vec<String>>> {
            let n = export_tree(repo, &head_sha, &mut work, &format!("{PLUGINS_DIR}/{d}"), "p")?;
            if n == 0 {
                return Ok(None);
            }
            Ok(Some(test_plugin(&work.path("p")?, log)))
        })();
        match r {
            Ok(None) => log("  removed"),
            Ok(Some(problems)) => {
                for p in &problems {
                    log(&format!("  ✗ {p}"));
                }
                if !problems.is_empty() {
                    failed.push(d.clone());
                }
            }
            Err(e) => {
                log(&format!("  ✗ {e}"));
                failed.push(d.clone());
            }
        }
        work.remove();
    }
    Ok(Tested { tested: dirs, failed })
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
            ],
            false,
        )?;
        let repo = a.get("repo").map(std::path::absolute).transpose()?.unwrap_or_else(repo_root);
        let r = test_commits(&repo, a.get("base").unwrap(), a.get("head").unwrap(), &a.many("plugin"), &mut |m| println!("{m}"))?;
        if r.failed.is_empty() {
            println!("\nPassed: {} plugin(s).", r.tested.len());
        } else {
            println!("\nFailed: {}", r.failed.join(", "));
        }
        Ok(if r.failed.is_empty() { 0 } else { 1 })
    };
    match run() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("test-plugins: {e}");
            2
        }
    }
}
