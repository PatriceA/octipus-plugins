//! The one door to the Octipus CLI (`octi plugin …`).
//!
//! Hashing, packing, signing, permissions and validation are Octipus's own:
//! this repository never reimplements them, it calls the CLI. Two ways:
//!
//! - `OCTIPUS_CLI` names an executable (the Rust `octipus`): it runs as
//!   `$OCTIPUS_CLI plugin <cmd> <args…>`. A binary carries no commit, so it is
//!   not checked against OCTIPUS_REF: whoever sets it vouches for it.
//! - otherwise the Node CLI of an Octipus checkout ($OCTIPUS, default
//!   ../octipus): `$OCTIPUS/node_modules/.bin/tsx --tsconfig
//!   $OCTIPUS/tsconfig.json $OCTIPUS/scripts/plugin.ts <cmd> <args…>`, never
//!   through npx, after checking the checkout: HEAD is exactly OCTIPUS_REF and
//!   `git status` shows nothing. The key session (`strict`) also requires
//!   OCTIPUS_REF to be an ancestor of the checkout's origin/main.
//!
//! `OCTI_CLI` (the old override) is refused. The CLI's environment is the
//! caller's without NODE_OPTIONS (which could load code into it).

use crate::git::is_hex40;
use crate::safe_fs::read_regular_file;
use crate::util::{js_slice, jstr, Result};
use anyhow::{anyhow, bail};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub const REQUIRED_SUBCOMMANDS: [&str; 9] = ["validate", "hash", "pack", "permissions", "verify", "verify-index", "sign", "sign-index", "keygen"];
const TIMEOUT: Duration = Duration::from_secs(300);

/// The commit in OCTIPUS_REF: its first line that is neither blank nor a comment, 40 lower-case hex.
pub fn octipus_ref(root: &Path) -> Result<String> {
    let text = String::from_utf8_lossy(&read_regular_file(&root.join("OCTIPUS_REF"), 4096)?).into_owned();
    let Some(line) = text.split('\n').map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#')) else {
        bail!("OCTIPUS_REF names no commit")
    };
    if !is_hex40(line) {
        bail!("OCTIPUS_REF must be a full 40-hex commit id, not {} (a branch, tag or refs/pull/… can move)", jstr(js_slice(line, 80)));
    }
    Ok(line.to_string())
}

/// The Octipus checkout the Node CLI runs from.
pub fn octipus_dir(root: &Path) -> PathBuf {
    match std::env::var_os("OCTIPUS").filter(|v| !v.is_empty()) {
        Some(d) => std::path::absolute(d).unwrap_or_default(),
        None => root.parent().unwrap_or(root).join("octipus"),
    }
}

fn git_in(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).stdin(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// What `octi plugin <cmd>` printed and how it exited.
pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub struct Cli {
    exe: PathBuf,
    pre: Vec<String>,
    /// The commit in OCTIPUS_REF.
    pub r#ref: String,
    /// The key session's messages and checks.
    strict: bool,
    /// A binary from OCTIPUS_CLI: not checked against OCTIPUS_REF.
    pub binary: Option<PathBuf>,
}

impl Cli {
    /// The CLI for check, build, publish and test-plugins (`root`: this repository).
    pub fn new(root: &Path) -> Result<Cli> {
        Self::open(root, root, false)
    }

    /// The CLI for the key session (sign, keys): OCTIPUS_REF of `ref_repo`,
    /// and the Node checkout's origin/main must contain it.
    pub fn pinned(repo: &Path, ref_repo: &Path) -> Result<Cli> {
        Self::open(repo, ref_repo, true)
    }

    fn open(repo: &Path, ref_repo: &Path, strict: bool) -> Result<Cli> {
        if std::env::var_os("OCTI_CLI").is_some() {
            if strict {
                bail!("OCTI_CLI is set: the key session runs only the pinned Octipus CLI. Unset it.");
            }
            bail!("OCTI_CLI is set: this repository runs only the pinned Octipus CLI ($OCTIPUS at OCTIPUS_REF, or $OCTIPUS_CLI). Unset OCTI_CLI.");
        }
        let r#ref = if strict {
            octipus_ref(ref_repo).map_err(|_| anyhow!("OCTIPUS_REF must name a full 40-hex commit"))?
        } else {
            octipus_ref(ref_repo)?
        };
        if let Some(bin) = std::env::var_os("OCTIPUS_CLI").filter(|v| !v.is_empty()) {
            let bin = std::path::absolute(bin)?;
            if !bin.is_file() {
                bail!("OCTIPUS_CLI={} is not a file", bin.display());
            }
            return Ok(Cli {
                exe: bin.clone(),
                pre: vec!["plugin".into()],
                r#ref,
                strict,
                binary: Some(bin),
            });
        }
        let dir = octipus_dir(repo);
        let d = dir.display();
        if !strict && !dir.join("scripts").join("plugin.ts").exists() {
            bail!("No Octipus checkout at {d} (scripts/plugin.ts is missing). Set OCTIPUS to a checkout of PatriceA/octipus at the commit in OCTIPUS_REF, with npm ci --ignore-scripts run in it, or OCTIPUS_CLI to an octipus binary.");
        }
        let tsx = dir.join("node_modules").join(".bin").join("tsx");
        if !strict && std::fs::symlink_metadata(&tsx).is_err() {
            bail!("{} is missing: run npm ci --ignore-scripts in {d} (never npx, which would fetch tsx from the registry)", tsx.display());
        }
        let Some(head) = git_in(&dir, &["rev-parse", "HEAD"]) else {
            if strict {
                bail!("{d} is not a git checkout of PatriceA/octipus (set OCTIPUS)");
            }
            bail!("{d} is not a git checkout of PatriceA/octipus");
        };
        if head != r#ref {
            if strict {
                bail!("{d} is at {head}, not OCTIPUS_REF {}", r#ref);
            }
            bail!("{d} is at {}, not OCTIPUS_REF {}: git -C {d} checkout {}", js_slice(&head, 12), js_slice(&r#ref, 12), r#ref);
        }
        let dirty = git_in(&dir, &["status", "--porcelain", "--untracked-files=all"]).unwrap_or_default();
        if !dirty.is_empty() {
            let shown = dirty.split('\n').take(10).collect::<Vec<_>>().join("\n");
            if strict {
                bail!("{d} is not clean:\n{shown}");
            }
            bail!("{d} has local changes; the CLI must be exactly OCTIPUS_REF:\n{shown}");
        }
        if strict {
            if git_in(&dir, &["merge-base", "--is-ancestor", &r#ref, "origin/main"]).is_none() {
                bail!("OCTIPUS_REF {} is not an ancestor of origin/main in {d} (git -C {d} fetch origin main)", r#ref);
            }
            if std::fs::symlink_metadata(&tsx).is_err() {
                bail!("{} is missing: npm ci --ignore-scripts in {d}", tsx.display());
            }
        }
        let pre = vec![
            "--tsconfig".into(),
            dir.join("tsconfig.json").display().to_string(),
            dir.join("scripts").join("plugin.ts").display().to_string(),
        ];
        Ok(Cli {
            exe: tsx,
            pre,
            r#ref,
            strict,
            binary: None,
        })
    }

    /// Run `octi plugin <cmd> <args…>`; `input` goes to its stdin (a
    /// passphrase for `--passphrase-file -`), otherwise stdin is closed.
    /// An exit code outside `ok_codes` is an error with the end of its output.
    pub fn run(&self, cmd: &str, args: &[&str], input: Option<&str>, ok_codes: &[i32]) -> Result<Out> {
        let shown = format!("octi plugin {cmd} {}", args.join(" ")).trim().to_string();
        let name = if self.strict { format!("octi plugin {cmd}") } else { shown.clone() };
        let mut c = Command::new(&self.exe);
        c.args(&self.pre)
            .arg(cmd)
            .args(args)
            .env_remove("NODE_OPTIONS")
            .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if !self.strict {
            if let Ok(cwd) = std::env::current_dir() {
                c.env("OCTI_USER_CWD", cwd);
            }
        }
        let mut child = c.spawn().map_err(|e| anyhow!("{name}: {e}"))?;
        if let Some(text) = input {
            let mut stdin = child.stdin.take().unwrap();
            let text = text.to_string();
            // A CLI that exits without reading its stdin is reported by its exit code.
            std::thread::spawn(move || drop(stdin.write_all(text.as_bytes())));
        }
        let pipe = |r: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut b = Vec::new();
                if let Some(mut r) = r {
                    let _ = r.read_to_end(&mut b);
                }
                String::from_utf8_lossy(&b).into_owned()
            })
        };
        let out_t = pipe(child.stdout.take().map(|x| Box::new(x) as Box<dyn Read + Send>));
        let err_t = pipe(child.stderr.take().map(|x| Box::new(x) as Box<dyn Read + Send>));
        let start = Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            if !self.strict && start.elapsed() > TIMEOUT {
                let _ = child.kill();
                break child.wait()?;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let stdout = out_t.join().unwrap_or_default();
        let stderr = err_t.join().unwrap_or_default();
        // Killed by a signal: Node reports a null code.
        let code = status.code();
        if !code.is_some_and(|c| ok_codes.contains(&c)) {
            let code_s = code.map_or("null".to_string(), |c| c.to_string());
            if self.strict {
                let text = if stderr.is_empty() { &stdout } else { &stderr };
                let lines: Vec<&str> = text.trim().split('\n').collect();
                bail!("{name} exited {code_s}: {}", lines[lines.len().saturating_sub(10)..].join("\n"));
            }
            let text = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
            let lines: Vec<&str> = text.split('\n').collect();
            let detail = lines[lines.len().saturating_sub(15)..].join("\n");
            bail!("{shown} exited {code_s}{}", if detail.is_empty() { String::new() } else { format!(":\n{detail}") });
        }
        Ok(Out {
            code: code.unwrap_or(-1),
            stdout,
            stderr,
        })
    }

    /// `run` with `--json` appended, stdout parsed.
    pub fn json(&self, cmd: &str, args: &[&str], ok_codes: &[i32]) -> Result<Value> {
        let mut a = args.to_vec();
        a.push("--json");
        let r = self.run(cmd, &a, None, ok_codes)?;
        serde_json::from_str(&r.stdout).map_err(|_| {
            if self.strict {
                anyhow!("octi plugin {cmd}: no JSON on stdout")
            } else {
                let shown = format!("octi plugin {cmd} {}", a.join(" "));
                let err = if r.stderr.is_empty() { String::new() } else { format!("\n{}", tail(&r.stderr, 2000)) };
                anyhow!("{}: expected JSON on stdout, got:\n{}{err}", shown.trim(), js_slice(&r.stdout, 2000))
            }
        })
    }

    pub fn validate(&self, dir: &Path) -> Result<Value> {
        self.json("validate", &[&abs(dir)], &[0, 1])
    }
    pub fn hash(&self, dir: &Path) -> Result<Value> {
        self.json("hash", &[&abs(dir)], &[0])
    }
    pub fn pack(&self, dir: &Path, out: &Path) -> Result<Value> {
        self.json("pack", &[&abs(dir), "--out", &abs(out)], &[0])
    }
    pub fn permissions(&self, dir: &Path) -> Result<Value> {
        self.json("permissions", &[&abs(dir)], &[0])
    }
    pub fn verify(&self, dir: &Path, public: &Path) -> Result<Value> {
        self.json("verify", &[&abs(dir), "--pub", &abs(public)], &[0, 1])
    }
    pub fn verify_index(&self, file: &Path, pubs: &[PathBuf]) -> Result<Value> {
        let pubs: Vec<String> = pubs.iter().map(|p| abs(p)).collect();
        let mut a = vec![abs(file)];
        for p in &pubs {
            a.push("--pub".into());
            a.push(p.clone());
        }
        self.json("verify-index", &a.iter().map(String::as_str).collect::<Vec<_>>(), &[0, 1])
    }
    /// `sign`, `sign-index`, `sign-keys` or `keygen` with the passphrase on stdin.
    pub fn with_passphrase(&self, cmd: &str, args: &[&str], passphrase: &str) -> Result<Out> {
        let mut a = args.to_vec();
        a.extend(["--passphrase-file", "-"]);
        self.run(cmd, &a, Some(passphrase), &[0])
    }

    /// The subcommands the CLI lists in its help.
    pub fn subcommands(&self) -> Result<BTreeSet<String>> {
        static CMD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\s+(?:octi|octipus) plugin ([a-z][a-z-]*)").unwrap());
        let out = self.run("help", &[], None, &[0])?;
        Ok(CMD.captures_iter(&out.stdout).map(|m| m[1].to_string()).collect())
    }

    /// The required subcommands the CLI does not have.
    pub fn missing_subcommands(&self) -> Result<Vec<&'static str>> {
        let have = self.subcommands()?;
        Ok(REQUIRED_SUBCOMMANDS.into_iter().filter(|c| !have.contains(*c)).collect())
    }
}

fn tail(s: &str, n: usize) -> &str {
    let units = crate::util::js_len(s);
    if units <= n {
        return s;
    }
    let mut skip = units - n;
    for (i, c) in s.char_indices() {
        if skip == 0 {
            return &s[i..];
        }
        skip = skip.saturating_sub(c.len_utf16());
    }
    ""
}

/// An absolute path as a string.
pub fn abs(p: &Path) -> String {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf()).display().to_string()
}
