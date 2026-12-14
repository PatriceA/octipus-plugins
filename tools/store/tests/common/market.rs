//! The pinned Octipus CLI and a throwaway marketplace for the integration
//! tests (ports of tests/octipus.mjs and tests/market.mjs).
//!
//! The CLI is a clean clone of $OCTIPUS_SOURCE / $OCTIPUS (default
//! ../octipus) at OCTIPUS_REF, whose node_modules links to the source
//! checkout's. The marketplace: a git repository with a bare origin, root,
//! signing and rogue keys (encrypted, made by the pinned CLI), keys/ laid out
//! as in the real repository, the reader fixture, a keys.json signed by the
//! root key, and a fake `gh` that serves CI's build record.

use super::{git, Tmp};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use store::cmd::keys::{build_keys_doc, sign_keys_doc, KEYS_EXPIRES_DAYS};
use store::octi::{octipus_ref, Cli};
use store::util::now_ms;

pub const PASS: &str = "correct horse battery staple\n";

/// This repository (the worktree root).
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

/// The `store` binary cargo built for these tests.
pub fn store_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_store"))
}

fn has_ref(dir: &Path, r: &str) -> bool {
    std::process::Command::new("git")
        .args(["-C"])
        .arg(dir)
        .args(["rev-parse", "--verify", "--quiet", r])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn clean_at(dir: &Path, r: &str) -> bool {
    dir.join(".git").exists()
        && std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == r)
        && std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .is_ok_and(|o| o.status.success() && o.stdout.is_empty())
}

/// Clone the pinned CLI once and point $OCTIPUS at it (before any test reads it).
pub fn pinned_octipus() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let root = repo_root();
        let r = octipus_ref(&root).unwrap();
        let src = std::env::var_os("OCTIPUS_SOURCE")
            .or_else(|| std::env::var_os("OCTIPUS"))
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("../octipus"));
        let src = std::path::absolute(src).unwrap();
        let dir = std::env::temp_dir().join(format!("octipus-plugins-test-cli-{}", &r[..16]));
        if !clean_at(&dir, &r) {
            let _ = fs::remove_dir_all(&dir);
            let tmp = PathBuf::from(format!("{}.tmp-{}", dir.display(), std::process::id()));
            let _ = fs::remove_dir_all(&tmp);
            let st = std::process::Command::new("git")
                .args(["clone", "--quiet", "--no-checkout", "--no-hardlinks"])
                .arg(&src)
                .arg(&tmp)
                .status()
                .unwrap();
            assert!(st.success(), "git clone {}", src.display());
            // origin/main: the pinned commit is on Octipus main, which the ancestry check of the key session reads.
            if let Some(main) = ["refs/remotes/origin/main", "refs/heads/main"].into_iter().find(|m| has_ref(&src, m)) {
                git(&tmp, &["fetch", "--quiet", &src.display().to_string(), &format!("+{main}:refs/remotes/origin/main")]);
            }
            git(&tmp, &["-c", "advice.detachedHead=false", "checkout", "--quiet", &r]);
            symlink(src.join("node_modules"), tmp.join("node_modules")).unwrap();
            fs::rename(&tmp, &dir).unwrap();
        }
        assert!(clean_at(&dir, &r), "the test CLI clone is not pinned");
        // Set once, before any test spawns the CLI.
        std::env::set_var("OCTIPUS", &dir);
        std::env::remove_var("OCTI_CLI");
        std::env::remove_var("OCTIPUS_CLI");
        dir
    })
}

/// The CLI of this repository's OCTIPUS_REF.
pub fn cli() -> Cli {
    pinned_octipus();
    Cli::new(&repo_root()).unwrap()
}

pub fn cp_r(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let t = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            cp_r(&e.path(), &t);
        } else {
            fs::copy(e.path(), &t).unwrap();
        }
    }
}

pub struct Market {
    pub tmp: Tmp,
    pub repo: PathBuf,
    pub origin: PathBuf,
    pub secrets: PathBuf,
    pub pass_file: PathBuf,
    pub keys_file: PathBuf,
    pub gh: PathBuf,
    pub gh_dir: PathBuf,
    pub root_pub: PathBuf,
    pub signing_key: PathBuf,
    pub rogue_key: PathBuf,
    signed: usize,
}

impl Market {
    pub fn new(prefix: &str) -> Market {
        let cli = cli();
        // Outside this repository (the key checks refuse files inside it).
        // A static is never dropped: removed at exit instead.
        let tmp = Tmp::new(&format!("{prefix}-"));
        remove_at_exit(&tmp.0);
        let repo = tmp.join("repo");
        let origin = tmp.join("origin.git");
        let secrets = tmp.join("secrets");
        fs::create_dir_all(&secrets).unwrap();
        let pass_file = secrets.join("passphrase");
        fs::write(&pass_file, PASS).unwrap();
        fs::set_permissions(&pass_file, fs::Permissions::from_mode(0o600)).unwrap();
        for k in ["root", "signing", "rogue"] {
            cli.with_passphrase("keygen", &[&secrets.join(k).display().to_string()], PASS).unwrap();
        }
        let o = std::process::Command::new("git").args(["init", "-q", "--bare", "-b", "main"]).arg(&origin).status().unwrap();
        assert!(o.success());
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        git(&repo, &["remote", "add", "origin", &origin.display().to_string()]);
        fs::create_dir_all(repo.join("keys/root")).unwrap();
        fs::create_dir_all(repo.join("keys/signing")).unwrap();
        fs::copy(secrets.join("root.pub"), repo.join("keys/root/root.pub")).unwrap();
        fs::copy(secrets.join("signing.pub"), repo.join("keys/signing/signing.pub")).unwrap();
        fs::write(
            repo.join("keys/endorsements.json"),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&json!({ "signingKeys": [{ "file": "signing/signing.pub" }], "revokedKeys": [] })).unwrap()
            ),
        )
        .unwrap();
        let root = repo_root();
        for f in ["revoked.json", "OCTIPUS_REF", ".gitignore"] {
            fs::copy(root.join(f), repo.join(f)).unwrap();
        }
        fs::write(repo.join("published.json"), "{}\n").unwrap();
        cp_r(&root.join("plugins/_template"), &repo.join("plugins/_template"));
        cp_r(&root.join("tests/fixtures/plugins/reader"), &repo.join("plugins/reader"));
        let gh_dir = tmp.join("gh");
        let mut m = Market {
            root_pub: secrets.join("root.pub"),
            signing_key: secrets.join("signing.key"),
            rogue_key: secrets.join("rogue.key"),
            keys_file: tmp.join("live/keys.json"),
            gh: gh_dir.join("gh"),
            gh_dir,
            tmp,
            repo,
            origin,
            secrets,
            pass_file,
            signed: 0,
        };
        m.commit_all("A marketplace with the reader fixture");

        // keys.json, signed by the root key through `octi plugin sign-keys` of the pinned CLI.
        fs::create_dir_all(m.tmp.join("live")).unwrap();
        let doc = build_keys_doc(&m.repo, None, now_ms(), KEYS_EXPIRES_DAYS, &[]).unwrap();
        let keys_file = m.keys_file.clone();
        m.write_keys(&doc, Some(&keys_file));

        // A fake gh: `run list` prints the runs, `run download` writes the record.
        fs::create_dir_all(&m.gh_dir).unwrap();
        let q = |p: PathBuf| serde_json::to_string(&p.display().to_string()).unwrap();
        fs::write(
            &m.gh,
            format!(
                "#!/bin/sh\necho \"$@\" >> {calls}\ncase \"$1 $2\" in\n  \"--version \") echo \"gh version test\"; exit 0;;\n  \"run list\") cat {runs}; exit 0;;\n  \"run download\") shift 2; while [ \"$#\" -gt 0 ]; do if [ \"$1\" = \"--dir\" ]; then mkdir -p \"$2\"; cp {rec} \"$2/build-record.json\"; fi; shift; done; exit 0;;\nesac\nexit 1\n",
                calls = q(m.gh_dir.join("calls")),
                runs = q(m.gh_dir.join("runs.json")),
                rec = q(m.gh_dir.join("build-record.json")),
            ),
        )
        .unwrap();
        fs::set_permissions(&m.gh, fs::Permissions::from_mode(0o755)).unwrap();
        m
    }

    pub fn g(&self, args: &[&str]) -> String {
        git(&self.repo, args)
    }

    pub fn commit_all(&self, msg: &str) -> String {
        self.g(&["add", "-A"]);
        self.g(&["commit", "-q", "-m", msg]);
        self.g(&["push", "-q", "origin", "main"]);
        self.g(&["rev-parse", "HEAD"])
    }

    pub fn root_pem(&self) -> String {
        fs::read_to_string(&self.root_pub).unwrap()
    }

    /// Sign `doc` as keys.json; returns the file (copied to `file` when given).
    pub fn write_keys(&mut self, doc: &Value, file: Option<&Path>) -> PathBuf {
        self.signed += 1;
        let out = self.tmp.join(&format!("live/signed-{}", self.signed));
        let key = self.secrets.join("root.key").display().to_string();
        let r = sign_keys_doc(&self.repo, &self.repo, doc, Some(&key), PASS, &out, &[self.root_pem()], now_ms()).unwrap();
        let Some(file) = file else { return r.file };
        fs::copy(&r.file, file).unwrap();
        fs::copy(format!("{}.sig", r.file.display()), format!("{}.sig", file.display())).unwrap();
        file.to_path_buf()
    }

    pub fn serve_record(&self, record: &Value, runs: Option<Value>) {
        fs::write(self.gh_dir.join("build-record.json"), record.to_string()).unwrap();
        let runs = runs.unwrap_or_else(|| json!([{ "databaseId": 7, "status": "completed", "conclusion": "success", "headSha": record["commit"], "event": "push", "headBranch": "main" }]));
        fs::write(self.gh_dir.join("runs.json"), runs.to_string()).unwrap();
        fs::write(self.gh_dir.join("calls"), "").unwrap();
    }

    pub fn gh_calls(&self) -> String {
        fs::read_to_string(self.gh_dir.join("calls")).unwrap_or_default()
    }
}

fn remove_at_exit(dir: &Path) {
    static DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    extern "C" fn cleanup() {
        for d in DIRS.lock().map(|d| d.clone()).unwrap_or_default() {
            let _ = fs::remove_dir_all(d);
        }
    }
    let mut dirs = DIRS.lock().unwrap();
    if dirs.is_empty() {
        // SAFETY: registers a plain function; it only removes directories.
        unsafe { libc::atexit(cleanup) };
    }
    dirs.push(dir.to_path_buf());
}

/// One market per test binary, used by one test at a time (as node:test runs a file's tests in order).
pub fn market(prefix: &str) -> MutexGuard<'static, Market> {
    static M: OnceLock<Mutex<Market>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(Market::new(prefix))).lock().unwrap_or_else(|e| e.into_inner())
}
