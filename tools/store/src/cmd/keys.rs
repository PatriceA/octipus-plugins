//! keys.json: which signing keys the marketplace's offline ROOT key endorses.
//!
//!   store keys sign   --root-pub <root.pub>… --key <root.key> (--previous <file|url> | --first)
//!                     [--passphrase-file <path>] [--out-dir release-keys/] [--expires-days <n>]
//!   store keys build  --root-pub <root.pub>… (--previous <file|url> | --first)
//!                     [--out keys.json] [--expires-days <n>]
//!   store keys verify --root-pub <root.pub>… <keys.json>
//!
//! Run the binary directly, never through npm. The only programs it starts
//! are git and the pinned Octipus CLI (as `store sign`).
//!
//! keys.json is built from keys/endorsements.json and the .pub files it names:
//!
//!   { "schema": 1, "version": <previous + 1>, "generatedAt": "…Z", "expires": "…Z",
//!     "signingKeys": [{ "keyId", "publicKey", "notAfter"? }],
//!     "revokedKeys": [{ "keyId", "reason" }] }
//!
//! and signed over `octipus-marketplace-keys/v1\nsha256:<hex of its exact
//! bytes>` into keys.json.sig by the pinned CLI's `octipus plugin sign-keys`.
//!
//! `sign`, in order, stopping at the first doubt:
//!  1. This repository clean, on main, equal to origin/main (fetched); the pinned CLI.
//!  2. The root public keys from --root-pub, outside the repository; the root
//!     key outside the repository, encrypted, readable by you only.
//!  3. The previous keys.json (the live one by default) verified with those
//!     root keys; the new one built after it: its version only goes up, its
//!     revocations only grow.
//!  4. What changes, shown; you type each added key id, then confirm.
//!  5. Signed by the pinned CLI, verified with your root keys.
//!
//! `expires` is generatedAt + 60 days by default (--expires-days, at most 90).

use crate::args::{Args, Kind};
use crate::cmd::sign::{check_private_key, read_root_pubs, refuse_npm};
use crate::js::tl;
use crate::octi::Cli;
use crate::records::ISO_Z;
use crate::safe_fs::write_new;
use crate::term::ask_line;
use crate::trust::{check_keys_doc, fingerprint, read_regular, read_source, safe_rel, verify_keys_json, KEYS_MAX_DAYS, LIVE_KEYS};
use crate::util::{iso, js_slice, jstr, now_ms, pretty_nl, safe_int, sorted_keys, stable, Result};
use anyhow::{anyhow, bail};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// How long a keys.json is valid by default (days); hosts accept at most KEYS_MAX_DAYS (90).
pub const KEYS_EXPIRES_DAYS: i64 = 60;

/// `--expires-days`: a whole number of days, 1 to KEYS_MAX_DAYS.
pub fn expires_days(value: Option<&str>) -> Result<i64> {
    let Some(v) = value else { return Ok(KEYS_EXPIRES_DAYS) };
    // Number(value): blank is 0, surrounding whitespace is allowed.
    let t = v.trim();
    let n = if t.is_empty() { Some(0.0) } else { t.parse::<f64>().ok().filter(|n| n.is_finite()) };
    match n {
        Some(n) if n.fract() == 0.0 && n >= 1.0 => check_days(n as i64),
        _ => bail!("--expires-days must be a whole number of days from 1 to {KEYS_MAX_DAYS}, not {}", jstr(v)),
    }
}

fn check_days(n: i64) -> Result<i64> {
    if n < 1 {
        bail!("--expires-days must be a whole number of days from 1 to {KEYS_MAX_DAYS}, not {n}");
    }
    if n > KEYS_MAX_DAYS {
        bail!("--expires-days {n} is over the {KEYS_MAX_DAYS} days hosts accept for keys.json");
    }
    Ok(n)
}

/// The PEM texts of keys/root/*.pub: only to refuse a root key as a signing key, never to verify anything.
fn repo_root_pems(repo: &Path) -> Result<Vec<String>> {
    let Ok(rd) = std::fs::read_dir(repo.join("keys").join("root")) else { return Ok(vec![]) };
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".pub"))
        .collect();
    names.sort();
    names
        .iter()
        .map(|n| Ok(String::from_utf8_lossy(&read_regular(&repo.join("keys").join("root").join(safe_rel(n, "path")?), 64 * 1024)?).into_owned()))
        .collect()
}

/// A signing key of keys/endorsements.json, read.
pub struct Endorsed {
    pub file: String,
    pub key_id: String,
    pub public_key: String,
    pub not_after: Option<String>,
}

/// keys/endorsements.json, read strictly.
pub fn read_endorsements(repo: &Path) -> Result<(Vec<Endorsed>, Vec<Value>)> {
    let e: Value = serde_json::from_slice(&read_regular(&repo.join("keys").join("endorsements.json"), 64 * 1024)?)?;
    if !e.is_object() || sorted_keys(&e) != "revokedKeys,signingKeys" || !e["signingKeys"].is_array() || !e["revokedKeys"].is_array() {
        bail!("keys/endorsements.json must have exactly signingKeys and revokedKeys (lists)");
    }
    let mut signing = Vec::new();
    for k in e["signingKeys"].as_array().unwrap() {
        if !k.as_object().is_some_and(|o| o.keys().all(|x| x == "file" || x == "notAfter")) {
            bail!("keys/endorsements.json: a signing key is {{ file, notAfter? }}: {}", stable(Some(k)));
        }
        let file = match k["file"].as_str() {
            Some(f) => safe_rel(f, "keys/endorsements.json file")?,
            None => bail!("keys/endorsements.json file {} is not a safe relative path", jstr(&tl(k.get("file")))),
        };
        if !file.starts_with("signing/") || !file.ends_with(".pub") {
            bail!("keys/endorsements.json: {file} is not keys/signing/<name>.pub");
        }
        let public_key = String::from_utf8_lossy(&read_regular(&repo.join("keys").join(file), 64 * 1024)?).into_owned();
        let key_id = fingerprint(&public_key)?.key_id;
        let not_after = match k.get("notAfter") {
            None => None,
            Some(Value::String(n)) if ISO_Z.is_match(n) => Some(n.clone()),
            Some(_) => bail!("keys/endorsements.json: {file}: notAfter is an ISO time (…Z)"),
        };
        signing.push(Endorsed {
            file: format!("keys/{file}"),
            key_id,
            public_key,
            not_after,
        });
    }
    let revoked = e["revokedKeys"].as_array().unwrap().clone();
    if revoked.iter().any(|r| !r.is_object() && !r.is_array()) {
        bail!("keys/endorsements.json: a revoked key is {{ keyId, reason }}");
    }
    Ok((signing, revoked))
}

/// The keys.json document for keys/endorsements.json, after `previous` (a
/// verified keys.json document, or None for the first one). `roots`: root
/// public keys (PEM) that must not be endorsed as signing keys, besides keys/root/*.pub.
pub fn build_keys_doc(repo: &Path, previous: Option<&Value>, now: i64, expires_in_days: i64, roots: &[String]) -> Result<Value> {
    let (signing, revoked) = read_endorsements(repo)?;
    let signing_keys: Vec<Value> = signing
        .iter()
        .map(|k| {
            let mut m = Map::new();
            m.insert("keyId".into(), json!(k.key_id));
            m.insert("publicKey".into(), json!(k.public_key));
            if let Some(n) = &k.not_after {
                m.insert("notAfter".into(), json!(n));
            }
            Value::Object(m)
        })
        .collect();
    let mut root_ids = BTreeSet::new();
    for p in repo_root_pems(repo)?.iter().chain(roots) {
        root_ids.insert(fingerprint(p)?.key_id);
    }
    for k in &signing {
        if root_ids.contains(&k.key_id) {
            bail!("{} is a root key: a root key never signs packages", k.key_id);
        }
    }
    let prev_revoked: Vec<Value> = previous.and_then(|p| p["revokedKeys"].as_array()).cloned().unwrap_or_default();
    let mut revoked_keys = prev_revoked.clone();
    for r in &revoked {
        if !revoked_keys.iter().any(|q| q.get("keyId") == r.get("keyId")) {
            revoked_keys.push(json!({ "keyId": r.get("keyId"), "reason": r.get("reason") }));
        }
    }
    for r in &prev_revoked {
        if !revoked.iter().any(|q| q.get("keyId") == r.get("keyId")) {
            bail!("keys/endorsements.json drops the revocation of {}: a revocation is never undone", tl(r.get("keyId")));
        }
    }
    let days = check_days(expires_in_days)?;
    let version = match previous {
        Some(p) => safe_int(&p["version"]).ok_or_else(|| anyhow!("the previous keys.json has no version"))? + 1,
        None => 1,
    };
    let doc = json!({
        "schema": 1,
        "version": version,
        "generatedAt": iso(now),
        "expires": iso(now + days * 86_400_000),
        "signingKeys": signing_keys,
        "revokedKeys": revoked_keys,
    });
    check_keys_doc(&doc)?;
    if signing_keys.is_empty() {
        bail!("keys.json would endorse no signing key");
    }
    Ok(doc)
}

pub fn serialize_keys(doc: &Value) -> String {
    pretty_nl(doc)
}

/// What `next` changes against `previous` (None: the first keys.json).
pub struct KeysDiff {
    pub added: Vec<Value>,
    pub removed: Vec<Value>,
    /// (keyId, from, to)
    pub not_after: Vec<(String, Option<String>, Option<String>)>,
    pub revoked: Vec<Value>,
}

fn list(v: Option<&Value>, k: &str) -> Vec<Value> {
    v.and_then(|v| v[k].as_array()).cloned().unwrap_or_default()
}

pub fn diff_keys(previous: Option<&Value>, next: &Value) -> KeysDiff {
    let id = |k: &Value| tl(k.get("keyId"));
    let was: BTreeMap<String, Value> = list(previous, "signingKeys").into_iter().map(|k| (id(&k), k)).collect();
    let was_order = list(previous, "signingKeys");
    let now: BTreeSet<String> = list(Some(next), "signingKeys").iter().map(id).collect();
    let was_revoked: BTreeSet<String> = list(previous, "revokedKeys").iter().map(id).collect();
    let na = |k: &Value| k.get("notAfter").and_then(Value::as_str).map(String::from);
    KeysDiff {
        added: list(Some(next), "signingKeys").into_iter().filter(|k| !was.contains_key(&id(k))).collect(),
        removed: was_order.into_iter().filter(|k| !now.contains(&id(k))).collect(),
        not_after: list(Some(next), "signingKeys")
            .iter()
            .filter_map(|k| was.get(&id(k)).filter(|w| na(w) != na(k)).map(|w| (id(k), na(w), na(k))))
            .collect(),
        revoked: list(Some(next), "revokedKeys").into_iter().filter(|r| !was_revoked.contains(&id(r))).collect(),
    }
}

/// The diff as lines for the root key holder.
pub fn describe_keys_diff(previous: Option<&Value>, next: &Value, files: &BTreeMap<String, String>) -> Vec<String> {
    let d = diff_keys(previous, next);
    let where_ = |k: &Value| files.get(&tl(k.get("keyId"))).map(|f| format!(" ({f})")).unwrap_or_default();
    let mut out = vec![format!(
        "keys.json {} → v{}, expires {}",
        match previous {
            Some(p) => format!("v{} (the published one)", tl(p.get("version"))),
            None => "(none published yet)".into(),
        },
        tl(next.get("version")),
        tl(next.get("expires"))
    )];
    out.push(format!("Signing keys ADDED ({}):", d.added.len()));
    if d.added.is_empty() {
        out.push("  (none)".into());
    }
    for k in &d.added {
        let na = k
            .get("notAfter")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .map(|n| format!(", notAfter {n}"))
            .unwrap_or_default();
        out.push(format!("  + {}{}{na}", tl(k.get("keyId")), where_(k)));
    }
    out.push(format!("Signing keys REMOVED ({}):", d.removed.len()));
    if d.removed.is_empty() {
        out.push("  (none)".into());
    }
    out.extend(d.removed.iter().map(|k| format!("  - {}", tl(k.get("keyId")))));
    if !d.not_after.is_empty() {
        out.push("notAfter changed:".into());
        out.extend(
            d.not_after
                .iter()
                .map(|(k, f, t)| format!("  ~ {k}: {} → {}", f.as_deref().unwrap_or("none"), t.as_deref().unwrap_or("none"))),
        );
    }
    out.push(format!("Revocations ADDED ({}):", d.revoked.len()));
    if d.revoked.is_empty() {
        out.push("  (none)".into());
    }
    out.extend(d.revoked.iter().map(|r| format!("  ! {}: {}", tl(r.get("keyId")), tl(r.get("reason")))));
    out.push(format!(
        "Signing keys endorsed after this: {}",
        list(Some(next), "signingKeys").iter().map(|k| tl(k.get("keyId"))).collect::<Vec<_>>().join(", ")
    ));
    out
}

/// A signed keys.json.
pub struct SignedKeys {
    pub file: PathBuf,
    pub doc: Value,
    pub root_key_id: String,
}

/// Write `doc` as keys.json into the new directory `out_dir` and sign it with
/// the root key through the pinned CLI (`octipus plugin sign-keys`); verify the
/// result with `roots`. No key is ever read here.
pub fn sign_keys_doc(repo: &Path, ref_repo: &Path, doc: &Value, key: Option<&str>, passphrase: &str, out_dir: &Path, roots: &[String], now: i64) -> Result<SignedKeys> {
    if roots.is_empty() {
        bail!("no root public key (--root-pub)");
    }
    let key_path = check_private_key(key, repo, "root.key")?;
    check_keys_doc(doc)?;
    let cli = Cli::pinned(repo, ref_repo)?;
    std::fs::create_dir(out_dir).map_err(|e| crate::util::node_err(&e, "mkdir", out_dir))?;
    let file = out_dir.join("keys.json");
    write_new(&file, serialize_keys(doc).as_bytes(), 0o644)?;
    let (f, k) = (file.display().to_string(), key_path.display().to_string());
    if let Err(e) = cli.with_passphrase("sign-keys", &[&f, "--key", &k], passphrase) {
        bail!("the pinned Octipus CLI did not sign keys.json (octipus plugin sign-keys): {e}");
    }
    let v = verify_keys_json(
        &read_regular(&file, 256 * 1024 * 1024)?,
        &String::from_utf8_lossy(&read_regular(&out_dir.join("keys.json.sig"), 4096)?),
        roots,
        now,
    )?;
    if stable(Some(&v.doc)) != stable(Some(doc)) {
        bail!("the signed keys.json is not the one built");
    }
    Ok(SignedKeys {
        file,
        doc: doc.clone(),
        root_key_id: v.root_key_id,
    })
}

fn git_in(dir: &Path, args: &[&str]) -> std::result::Result<String, String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Clean, on main, equal to origin/main (fetched first unless `fetch` is false). Returns HEAD.
pub fn check_clean_main(repo: &Path, fetch: bool) -> Result<String> {
    let g = |args: &[&str]| git_in(repo, args).map_err(|e| anyhow!("Command failed: git -C {} {}\n{e}", repo.display(), args.join(" ")));
    let dirty = g(&["status", "--porcelain", "--untracked-files=all"])?;
    if !dirty.is_empty() {
        bail!("{} is not clean:\n{}", repo.display(), dirty.split('\n').take(10).collect::<Vec<_>>().join("\n"));
    }
    let branch = g(&["rev-parse", "--abbrev-ref", "HEAD"])?;
    if branch != "main" {
        bail!("on branch {branch}: sign keys.json from main");
    }
    if fetch {
        if let Err(e) = git_in(repo, &["fetch", "--quiet", "origin", "main"]) {
            bail!("git fetch origin main failed: {e}");
        }
    }
    let head = g(&["rev-parse", "HEAD"])?;
    let Ok(upstream) = git_in(repo, &["rev-parse", "refs/remotes/origin/main"]) else {
        bail!("no origin/main to compare with")
    };
    if head != upstream {
        bail!(
            "main ({}) is not origin/main ({}): keys/ must be what was reviewed and merged",
            js_slice(&head, 12),
            js_slice(&upstream, 12)
        );
    }
    Ok(head)
}

/// The previous keys.json, verified with `roots` (whatever its age), or None with --first.
pub fn previous_keys(first: bool, previous: Option<&str>, roots: &[String]) -> Result<Option<Value>> {
    if first {
        if previous.is_some() {
            bail!("--first or --previous, not both");
        }
        return Ok(None);
    }
    let spec = previous.unwrap_or(LIVE_KEYS);
    let bytes = read_source(spec, 2 * 1024 * 1024)?;
    let sig = read_source(&format!("{spec}.sig"), 4096)?;
    Ok(Some(verify_keys_json(&bytes, &String::from_utf8_lossy(&sig), roots, 0)?.doc))
}

/// The options of a root key session (`store keys sign`).
pub struct KeysOpts<'a> {
    pub repo: PathBuf,
    pub root_pubs: Vec<String>,
    pub key: Option<String>,
    pub first: bool,
    pub previous: Option<String>,
    pub passphrase: Option<String>,
    pub out_dir: PathBuf,
    pub expires_in_days: i64,
    /// Reads a line the key holder types (the terminal by default).
    pub ask: &'a mut dyn FnMut(&str) -> Result<String>,
    pub fetch: bool,
    pub now: i64,
    pub log: &'a mut dyn FnMut(&str),
}

/// The root key session: see the comment at the top.
pub fn keys_session(o: KeysOpts) -> Result<SignedKeys> {
    let KeysOpts {
        repo,
        root_pubs,
        key,
        first,
        previous,
        passphrase,
        out_dir,
        expires_in_days,
        ask,
        fetch,
        now,
        log,
    } = o;
    // 1. The repository and the CLI.
    let head = check_clean_main(&repo, fetch)?;
    let cli = Cli::pinned(&repo, &repo)?;
    let where_ = match &cli.binary {
        Some(b) => format!("{} (OCTIPUS_CLI; not checked against OCTIPUS_REF {})", b.display(), cli.r#ref),
        None => format!("{} at {} (clean, on origin/main)", crate::octi::octipus_dir(&repo).display(), cli.r#ref),
    };
    log(&format!("Octipus CLI: {where_}; keys/ at {} (clean, origin/main)", js_slice(&head, 12)));
    // 2. The root keys you hold, and the root key.
    let roots = read_root_pubs(&root_pubs, &repo)?;
    log(&format!(
        "root keys (--root-pub): {}",
        roots.iter().map(|p| fingerprint(p).map(|f| f.key_id)).collect::<Result<Vec<_>>>()?.join(", ")
    ));
    check_private_key(key.as_deref(), &repo, "root.key")?;
    // 3. The previous keys.json, and the new one.
    let prev = previous_keys(first, previous.as_deref(), &roots)?;
    let doc = build_keys_doc(&repo, prev.as_ref(), now, expires_in_days, &roots)?;
    // 4. What changes, typed and confirmed.
    let files: BTreeMap<String, String> = read_endorsements(&repo)?.0.into_iter().map(|k| (k.key_id, k.file)).collect();
    let mut lines = vec![String::new()];
    lines.extend(describe_keys_diff(prev.as_ref(), &doc, &files));
    lines.push(String::new());
    log(&lines.join("\n"));
    for k in diff_keys(prev.as_ref(), &doc).added {
        let id = tl(k.get("keyId"));
        let a = ask(&format!("Endorse {}? Type its key id: ", files.get(&id).map_or("a new key", String::as_str)))?;
        let a = a.trim();
        if a != id {
            bail!(
                "not confirmed: {}; nothing is signed",
                if a.is_empty() { format!("{id} was not typed") } else { format!("{a} is not {id}") }
            );
        }
    }
    let phrase = format!("sign keys.json v{}", tl(doc.get("version")));
    if ask(&format!("Type \"{phrase}\": "))?.trim() != phrase {
        bail!("not confirmed: keys.json is not signed");
    }
    // 5. Signed and verified.
    let pass = match passphrase {
        Some(p) => p,
        None => ask_line("Passphrase for the root key: ", true)?,
    };
    sign_keys_doc(&repo, &repo, &doc, key.as_deref(), &pass, &out_dir, &roots, now)
}

pub fn main(argv: &[String]) -> i32 {
    let run = || -> Result<()> {
        refuse_npm()?;
        let a = Args::parse(
            argv,
            &[
                ("expires-days", Kind::Str, None),
                ("previous", Kind::Str, None),
                ("first", Kind::Bool, None),
                ("out", Kind::Str, None),
                ("out-dir", Kind::Str, None),
                ("key", Kind::Str, None),
                ("passphrase-file", Kind::Str, None),
                ("root-pub", Kind::Many, None),
            ],
            true,
        )?;
        let repo = crate::repo::repo_root();
        let cmd = a.positionals.first().map(String::as_str);
        let file = a.positionals.get(1);
        let expires_in_days = expires_days(a.get("expires-days"))?;
        let roots = read_root_pubs(&a.many("root-pub"), &repo)?;
        match cmd {
            Some("verify") => {
                let Some(file) = file else { bail!("verify <keys.json>") };
                let v = verify_keys_json(
                    &read_regular(&std::path::absolute(file)?, 256 * 1024 * 1024)?,
                    &String::from_utf8_lossy(&read_regular(&std::path::absolute(format!("{file}.sig"))?, 4096)?),
                    &roots,
                    now_ms(),
                )?;
                let ids = v.endorsed.iter().map(|k| tl(k.get("keyId"))).collect::<Vec<_>>().join(", ");
                println!(
                    "{file}: v{}, signed by root {}, expires {}; endorsed: {}",
                    tl(v.doc.get("version")),
                    v.root_key_id,
                    tl(v.doc.get("expires")),
                    if ids.is_empty() { "none" } else { &ids }
                );
            }
            Some("build") => {
                let prev = previous_keys(a.flag("first"), a.get("previous"), &roots)?;
                let doc = build_keys_doc(&repo, prev.as_ref(), now_ms(), expires_in_days, &roots)?;
                eprintln!("{}", describe_keys_diff(prev.as_ref(), &doc, &BTreeMap::new()).join("\n"));
                let out = a.get("out").unwrap_or("keys.json");
                write_new(&std::path::absolute(out)?, serialize_keys(&doc).as_bytes(), 0o644)?;
                println!("wrote {out} (v{}, unsigned)", tl(doc.get("version")));
            }
            Some("sign") => {
                if a.get("passphrase-file") == Some("-") {
                    bail!("--passphrase-file -: the confirmations need the terminal; give a file, or type the passphrase when asked");
                }
                let passphrase = a
                    .get("passphrase-file")
                    .map(|f| Ok::<_, anyhow::Error>(String::from_utf8_lossy(&read_regular(&std::path::absolute(f)?, 4096)?).into_owned()))
                    .transpose()?;
                let mut ask = |p: &str| ask_line(p, false);
                let mut log = |m: &str| eprintln!("{m}");
                let r = keys_session(KeysOpts {
                    repo: repo.clone(),
                    root_pubs: a.many("root-pub"),
                    key: a.get("key").map(String::from),
                    first: a.flag("first"),
                    previous: a.get("previous").map(String::from),
                    passphrase,
                    out_dir: std::path::absolute(a.get("out-dir").unwrap_or("release-keys"))?,
                    expires_in_days,
                    ask: &mut ask,
                    fetch: true,
                    now: now_ms(),
                    log: &mut log,
                })?;
                println!(
                    "signed {} (v{}) with root {}\nDeploy keys.json and keys.json.sig to plugins.octipus.cc/ before the next publish.",
                    r.file.display(),
                    tl(r.doc.get("version")),
                    r.root_key_id
                );
                println!(
                    "It expires at {}: hosts refuse it after that. Sign and deploy a new one before it is 60 days old; set yourself a reminder.",
                    tl(r.doc.get("expires"))
                );
            }
            _ => bail!("store keys sign | build | verify (see the comment at the top of tools/store/src/cmd/keys.rs)"),
        }
        Ok(())
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("keys: {e}");
            1
        }
    }
}
