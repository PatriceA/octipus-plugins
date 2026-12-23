//! Publish the marketplace in three steps; only the middle one holds a key.
//!
//!   store publish build  [--index-from <file|url> | --no-previous-index] [--keys-from <file|url>]
//!                        [--previous-keys-from <file|url>] [--root-pub <file>…]
//!                        [--build-record <file> | --skip-ci-compare] [--confirm-bypass "<phrase>"]
//!                        [--resign-to <keyId>] [--index-expires-days <n>] [--out release/]
//!   store sign --plan release/release-plan.json --key <signing.key> --root-pub <root.pub> …
//!   store publish finish --plan release/release-plan.json [--stats stats.json] [--out dist/]
//!
//! build (no key; it runs this binary and the pinned CLI):
//!  1. The worktree is clean, on main, equal to origin/main; the commit's
//!     tree has no symbolic link or submodule; it is exported from git's
//!     objects into a temporary directory and read from there only.
//!  2. keys.json (the live one by default) verified with the root keys; the
//!     endorsed signing keys come from it, never from keys/.
//!  3. The last signed index (the live one by default) verified with an
//!     endorsed key, and published.json and revoked.json checked against it.
//!  4. The new versions: every check of `store check` that needs no network,
//!     packed unsigned and compared with CI's build record for this commit
//!     (a bypass needs a typed confirmation, recorded in the plan).
//!  5. Rebuild previously published tar streams from their commits and signatures.
//!     Preserve the original gzip bytes when needed to match the signed sha256.
//!  6. The index v2 template (each new tarball's sha256 and key id left null)
//!     and release-plan.json. The index expires generatedAt + 30 days
//!     (--index-expires-days, at most 45).
//!
//! sign: see `store sign`. finish (no key): verify what sign wrote, add the
//! records to published.json, and assemble dist/ with the site (built by
//! Astro under Node). Nothing here pushes or uploads.

use crate::args::{Args, Kind};
use crate::cmd::build::export_commit;
use crate::cmd::sign::check_plan;
use crate::git::{assert_no_links, export_tree, git, head_commit, is_ancestor, ls_tree};
use crate::index_v2::{build_index, serialize_index, tarball_name, BASE_URL};
use crate::js::{arr, tl};
use crate::listing::{check_listing, listing_images, LISTING_FILE};
use crate::octi::{octipus_ref, Cli};
use crate::permissions::permissions_problems;
use crate::records::{anchor_problems, name_problem, validate_published, version_problem};
use crate::repo::{
    is_skipped, overwrite_regular, plugin_dirs, read_published, read_revoked, repo_root, serialize_published, with_published, ICON_BYTES, INDEX_BYTES, MANIFEST, PLUGINS_DIR, SCREENSHOT_BYTES,
    TARBALL_BYTES,
};
use crate::safe_fs::{read_file_under, read_regular_file, read_text_under, read_under, SafeDir, DEFAULT_MAX};
use crate::semver::{compare_semver, max_semver};
use crate::stats::{serialize_stats, validate_stats};
use crate::text::{CHANGELOG_BYTES, LISTING_BYTES, MANIFEST_BYTES, README_BYTES};
use crate::trust::{expires_problem, read_regular, read_source, safe_rel, verify_keys_json, INDEX_MAX_DAYS, LIVE_INDEX, LIVE_KEYS};
use crate::util::{iso, iso_ms, js_slice, now_ms, parse_iso, parse_json, pretty_nl, sha256_hex, sorted_keys, truthy, Result};
use anyhow::{anyhow, bail};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SIGNATURE_FILE: &str = "octipus-plugin.sig";
const RELEASE_MARKER: &str = ".octipus-plugins-release";
const DIST_MARKER: &str = ".octipus-plugins-dist";
pub const DEFAULT_GITHUB_REPO: &str = "PatriceA/octipus-plugins";
/// How long a signed index is valid by default (days); hosts accept at most INDEX_MAX_DAYS (45).
pub const INDEX_EXPIRES_DAYS: i64 = 30;
const DAY_MS: i64 = 86_400_000;
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// The root public keys in keys/root/ (PEM texts): build's default, a check
/// without a key. sign and keys never use them.
pub fn repo_root_pubs(repo: &Path) -> Result<Vec<String>> {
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

/// sha256 hex without a `sha256:` prefix, lower case.
pub fn hex(v: Option<&Value>) -> String {
    let t = match v {
        None | Some(Value::Null) => String::new(),
        other => tl(other),
    };
    t.strip_prefix("sha256:").unwrap_or(&t).to_lowercase()
}

/// The phrase that confirms a bypass of the CI compare.
pub fn bypass_phrase(commit: &str) -> String {
    format!("bypass the CI compare for {}", js_slice(commit, 12))
}

/// Clean, on main, equal to origin/main.
pub fn check_worktree(root: &Path, fetch: bool) -> Result<String> {
    let current = git(root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if current != "main" {
        bail!("on branch {current}: publish from main");
    }
    let dirty = git(root, &["status", "--porcelain", "--untracked-files=all"])?;
    if !dirty.is_empty() {
        bail!("the worktree is not clean:\n{dirty}\nCommit or stash it: what is published is exactly the committed main.");
    }
    if fetch {
        if let Err(e) = git(root, &["fetch", "--quiet", "origin", "main"]) {
            let m = e.to_string();
            bail!("git fetch origin main failed: {}", m.split_once('\n').map_or(m.as_str(), |(_, err)| err).trim());
        }
    }
    let head = head_commit(root)?;
    let Ok(upstream) = git(root, &["rev-parse", "origin/main"]) else {
        bail!("no origin/main to compare with")
    };
    if head != upstream {
        bail!(
            "main ({}) is not origin/main ({}): pull or push first, so what you sign is what CI built.",
            js_slice(&head, 12),
            js_slice(&upstream, 12)
        );
    }
    Ok(head)
}

/// Empty a directory an earlier run of this command wrote (its marker), or refuse; then create it new.
fn fresh_out(out: &Path, marker: &str, root: &Path) -> Result<SafeDir> {
    let abs = std::path::absolute(out)?;
    let root = std::path::absolute(root)?;
    let plugins = root.join(PLUGINS_DIR);
    if abs == root || abs.starts_with(&plugins) {
        bail!("--out {} cannot be the repository or inside plugins/", out.display());
    }
    if let Ok(st) = std::fs::symlink_metadata(&abs) {
        if st.file_type().is_symlink() {
            bail!("--out {} is a symbolic link", out.display());
        }
        let entries: Vec<String> = std::fs::read_dir(&abs)?.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        // Ours: written by publish (the marker), or by the site build (csp.txt) for dist/.
        if !entries.is_empty() && !entries.iter().any(|e| e == marker) && !(marker == DIST_MARKER && entries.iter().any(|e| e == "csp.txt")) {
            bail!("--out {} is not empty and was not written by publish: choose another directory or empty it yourself", out.display());
        }
        std::fs::remove_dir_all(&abs)?;
    }
    let mut dir = SafeDir::create(&abs)?;
    dir.write(marker, format!("Written by store publish (octipus-plugins) at {}.\n", iso_ms(now_ms())))?;
    Ok(dir)
}

fn ask_line(prompt: &str) -> Option<String> {
    if !std::io::stdin().is_terminal() {
        return None;
    }
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).ok()?;
    Some(line.trim_end_matches(['\n', '\r']).to_string())
}

/// The newest commit published.json names (the last publish), or None.
pub fn last_publish_commit(published: &Value) -> Option<String> {
    let mut best: Option<(String, String)> = None;
    for versions in published.as_object().into_iter().flat_map(|o| o.values()) {
        for r in versions.as_object().into_iter().flat_map(|o| o.values()) {
            let at = r.get("resignedAt").filter(|v| !v.is_null()).or(r.get("publishedAt")).map(|v| tl(Some(v))).unwrap_or_default();
            if best.as_ref().is_none_or(|(b, _)| at > *b) {
                best = Some((at, s(r, "commit").to_string()));
            }
        }
    }
    best.map(|(_, c)| c)
}

/// keys.json from `keys_from`, verified with `root_pubs`.
struct Keys {
    bytes: Vec<u8>,
    sig: Vec<u8>,
    doc: Value,
    root_key_id: String,
    endorsed: Vec<Value>,
}

fn load_keys(keys_from: &str, root_pubs: &[String], now: i64) -> Result<Keys> {
    let bytes = read_source(keys_from, 2 * 1024 * 1024)?;
    let sig = read_source(&format!("{keys_from}.sig"), 4096)?;
    let v = verify_keys_json(&bytes, &String::from_utf8_lossy(&sig), root_pubs, now)?;
    Ok(Keys {
        bytes,
        sig,
        doc: v.doc,
        root_key_id: v.root_key_id,
        endorsed: v.endorsed,
    })
}

/// CI's build record for `commit`: a successful `push` run of build.yml on main for exactly this commit.
fn ci_build_record(commit: &str, gh: &str, github_repo: &str, log: &mut dyn FnMut(&str)) -> Result<(Value, i64)> {
    if !Command::new(gh)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        bail!(
            "gh is not available to fetch CI's build-record.json for {}: install gh and log in, or (after checking the record yourself) pass --build-record <file> with the typed confirmation.",
            js_slice(commit, 12)
        );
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
    let runs = arr(Some(&runs));
    let run = runs
        .iter()
        .find(|r| s(r, "headSha") == commit && s(r, "event") == "push" && s(r, "headBranch") == "main" && s(r, "status") == "completed" && s(r, "conclusion") == "success");
    let Some(run) = run else {
        let seen = if runs.is_empty() {
            String::new()
        } else {
            format!(
                " ({})",
                runs.iter()
                    .map(|r| format!(
                        "{}/{}/{}/{}",
                        tl(r.get("event")),
                        tl(r.get("headBranch")),
                        tl(r.get("status")),
                        if truthy(r.get("conclusion")) { tl(r.get("conclusion")) } else { "…".into() }
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        bail!(
            "no successful build.yml push run on main for {} in {github_repo}{seen}: wait for CI, then run publish again.",
            js_slice(commit, 12)
        );
    };
    let id = tl(run.get("databaseId"));
    let dir = SafeDir::temp("octipus-build-record-")?;
    let r = (|| {
        let dl = Command::new(gh)
            .args(["run", "download", &id, "--repo", github_repo, "--name", "build-record", "--dir"])
            .arg(dir.root.join("x"))
            .stdin(Stdio::null())
            .output()?;
        if !dl.status.success() {
            bail!("gh run download {id} failed: {}", String::from_utf8_lossy(&dl.stderr).trim());
        }
        log(&format!("CI build record: run {id} (push to main, {})", js_slice(commit, 12)));
        let text = read_text_under(&dir.root, "x/build-record.json", 1024 * 1024, false)?.unwrap_or_default();
        Ok((parse_json(&text, "build-record.json")?, run["databaseId"].as_i64().unwrap_or(0)))
    })();
    dir.remove();
    r
}

/// The record to compare with, and how it was obtained (recorded in the plan).
fn load_build_record(file: Option<&str>, skip: bool, confirm_bypass: Option<&str>, commit: &str, gh: &str, github_repo: &str, now: i64, log: &mut dyn FnMut(&str)) -> Result<(Option<Value>, Value)> {
    if file.is_some() && skip {
        bail!("--build-record or --skip-ci-compare, not both");
    }
    if file.is_none() && !skip {
        let (record, run_id) = ci_build_record(commit, gh, github_repo, log)?;
        return Ok((Some(record), json!({ "mode": "ci-run", "runId": run_id, "repo": github_repo })));
    }
    let reason = if skip { "skip-ci-compare" } else { "local-build-record" };
    let bar = "!".repeat(78);
    log(&[
        String::new(),
        bar.clone(),
        if skip {
            "!!  --skip-ci-compare: the tarballs are NOT compared with what CI built.".into()
        } else {
            "!!  --build-record: the record is a local file, not fetched from CI's push run.".to_string()
        },
        "!!  A tampered checkout or record on this machine would be signed without notice.".into(),
        format!("!!  To go on, type: {}", bypass_phrase(commit)),
        bar,
        String::new(),
    ]
    .join("\n"));
    let typed = match confirm_bypass {
        Some(t) => Some(t.to_string()),
        None => ask_line("> "),
    };
    let Some(typed) = typed.filter(|t| t.trim() == bypass_phrase(commit)) else {
        bail!("the bypass was not confirmed (type exactly \"{}\")", bypass_phrase(commit))
    };
    let record = match file {
        Some(f) => Some(parse_json(&String::from_utf8_lossy(&read_regular_file(&std::path::absolute(f)?, 1024 * 1024)?), "build-record.json")?),
        None => None,
    };
    Ok((record, json!({ "mode": "bypass", "reason": reason, "confirmation": typed.trim(), "at": iso(now) })))
}

struct Plugin {
    dir: String,
    name: String,
    version: String,
    manifest: Value,
    listing: Value,
}

/// The listing, README and CHANGELOG of each plugin in the exported tree, checked.
fn read_sources(src: &Path) -> Result<(Value, Vec<Plugin>)> {
    let mut sources = Map::new();
    let mut plugins = Vec::new();
    for d in plugin_dirs(src, false)? {
        if is_skipped(&d) {
            continue;
        }
        let base = format!("{PLUGINS_DIR}/{d}");
        let Some(text) = read_text_under(src, &format!("{base}/{MANIFEST}"), MANIFEST_BYTES, true)? else {
            bail!("plugins/{d} has no {MANIFEST}: run store check")
        };
        let manifest = parse_json(&text, &format!("plugins/{d}/{MANIFEST}"))?;
        if let Some(p) = name_problem(manifest.get("name")).or_else(|| version_problem(manifest.get("version"))) {
            bail!("plugins/{d}: {p}");
        }
        let name = s(&manifest, "name").to_string();
        if name != d {
            bail!("plugins/{d} names \"{name}\" in its manifest: they must match (run store check)");
        }
        if read_file_under(src, &format!("{base}/plugin.json"), 1024 * 1024, true)?.is_some() {
            bail!("plugins/{d} has a legacy plugin.json");
        }
        let listing = parse_json(
            &read_text_under(src, &format!("{base}/{LISTING_FILE}"), LISTING_BYTES, false)?.unwrap_or_default(),
            &format!("plugins/{d}/{LISTING_FILE}"),
        )?;
        let lp = check_listing(&listing);
        if !lp.is_empty() {
            bail!("plugins/{d}/{LISTING_FILE}:\n{}", lp.iter().map(|x| format!("  - {x}")).collect::<Vec<_>>().join("\n"));
        }
        for (i, img) in listing_images(&listing).iter().enumerate() {
            read_under(src, &format!("{base}/{img}"), if i == 0 && truthy(listing.get("icon")) { ICON_BYTES } else { SCREENSHOT_BYTES })?;
        }
        let readme = read_text_under(src, &format!("{base}/README.md"), README_BYTES, false)?.unwrap_or_default();
        let changelog = read_text_under(src, &format!("{base}/CHANGELOG.md"), CHANGELOG_BYTES, false)?.unwrap_or_default();
        sources.insert(name.clone(), json!({ "listing": listing, "readme": readme, "changelog": changelog }));
        let version = s(&manifest, "version").to_string();
        plugins.push(Plugin {
            dir: d,
            name,
            version,
            manifest,
            listing,
        });
    }
    Ok((Value::Object(sources), plugins))
}

/// Rebuild a published version's signed tarball from its commit and recorded signature; its sha256 must be the anchored one.
fn rebuild_published(cli: &Cli, root: &Path, name: &str, version: &str, rec: &Value, work: &mut SafeDir, out_file: &Path) -> Result<()> {
    let prefix = format!("{PLUGINS_DIR}/{name}");
    let commit = s(rec, "commit");
    assert_no_links(&ls_tree(root, commit, &[&prefix])?, &format!("{prefix} at {}", js_slice(commit, 12)))?;
    let rel = format!("old/{name}-{version}");
    if export_tree(root, commit, work, &prefix, &rel)? == 0 {
        bail!("{name} {version}: {prefix} is empty at {}", js_slice(commit, 12));
    }
    if read_file_under(&work.root, &format!("{rel}/{SIGNATURE_FILE}"), 4096, true)?.is_some() {
        bail!("{name} {version}: {prefix} at {} has a committed signature", js_slice(commit, 12));
    }
    work.write(&format!("{rel}/{SIGNATURE_FILE}"), s(rec, "signatureFile"))?;
    let rebuilt = work.path(&format!("rebuilt-{name}-{version}.tar.gz"))?;
    let packed = cli.pack(&work.path(&rel)?, &rebuilt)?;
    if packed.get("contentHash") != rec.get("contentHash") {
        bail!("{name} {version}: rebuilt content hash differs from published record");
    }
    let bytes = read_regular_file(&rebuilt, TARBALL_BYTES)?;
    let expected = hex(rec.get("sha256"));
    let archive = published_archive(bytes, &expected, || {
        let url = format!("{BASE_URL}/dl/{}", tarball_name(name, version));
        eprintln!("{name} {version}: checking original gzip against signed digest and rebuilt tar");
        read_source(&url, TARBALL_BYTES)
    })?;
    crate::safe_fs::write_new(out_file, &archive, 0o644)
}

// The old and new compressors can encode an identical tar differently.
// Only fetch from the fixed store origin, never a URL supplied by a package.
fn published_archive(rebuilt: Vec<u8>, expected: &str, fetch: impl FnOnce() -> Result<Vec<u8>>) -> Result<Vec<u8>> {
    use flate2::read::MultiGzDecoder;
    use std::io::Read;

    if sha256_hex(&rebuilt) == expected {
        return Ok(rebuilt);
    }
    let original = fetch()?;
    if sha256_hex(&original) != expected {
        bail!("original download does not match published sha256 {expected}");
    }
    let mut local = MultiGzDecoder::new(rebuilt.as_slice());
    let mut live = MultiGzDecoder::new(original.as_slice());
    let mut a = [0; 8192];
    let mut b = [0; 8192];
    let mut total = 0;
    loop {
        let n = local.read(&mut a)?;
        total += n;
        if total > 260 * 1024 * 1024 {
            bail!("rebuilt tar exceeds size limit");
        }
        if n == 0 {
            if live.read(&mut b)? != 0 {
                bail!("published tar has extra bytes");
            }
            break;
        }
        live.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            bail!("rebuilt tar differs from published tar");
        }
    }
    Ok(original)
}

#[test]
fn preserve_only_identical_published_tar() {
    let gzip = |data: &[u8], time| {
        let mut gz = flate2::GzBuilder::new().mtime(time).write(Vec::new(), flate2::Compression::default());
        gz.write_all(data).unwrap();
        gz.finish().unwrap()
    };
    let original = gzip(b"tar", 1);
    let digest = sha256_hex(&original);
    assert_eq!(published_archive(original.clone(), &digest, || panic!()).unwrap(), original);
    assert_eq!(published_archive(gzip(b"tar", 2), &digest, || Ok(original.clone())).unwrap(), original);
    assert!(published_archive(gzip(b"tar", 2), &digest, || Ok(gzip(b"tar", 3))).is_err());
    for bad in [b"bad".as_slice(), b"ta", b"tars"] {
        assert!(published_archive(gzip(bad, 2), &digest, || Ok(original.clone())).is_err());
    }
}

/// Pack a published version again without its signature (a key rotation re-signs it).
fn rebuild_unsigned(cli: &Cli, root: &Path, name: &str, version: &str, rec: &Value, work: &mut SafeDir, out_file: &Path) -> Result<Value> {
    let prefix = format!("{PLUGINS_DIR}/{name}");
    let commit = s(rec, "commit");
    assert_no_links(&ls_tree(root, commit, &[&prefix])?, &format!("{prefix} at {}", js_slice(commit, 12)))?;
    let rel = format!("resign/{name}-{version}");
    export_tree(root, commit, work, &prefix, &rel)?;
    let packed = cli.pack(&work.path(&rel)?, out_file)?;
    if packed.get("contentHash") != rec.get("contentHash") {
        bail!(
            "{name} {version} rebuilt from {} hashes to {}, not the published {}",
            js_slice(commit, 12),
            tl(packed.get("contentHash")),
            tl(rec.get("contentHash"))
        );
    }
    Ok(packed)
}

/// The options of `store publish build`.
pub struct BuildOpts<'a> {
    pub root: PathBuf,
    pub out: Option<PathBuf>,
    pub index_from: String,
    pub keys_from: String,
    pub previous_keys_from: Option<String>,
    pub no_previous_index: bool,
    /// The root public keys (PEM); keys/root/*.pub when None.
    pub root_pubs: Option<Vec<String>>,
    pub build_record: Option<String>,
    pub skip_ci_compare: bool,
    pub confirm_bypass: Option<String>,
    pub gh: String,
    pub github_repo: String,
    pub resign_to: Option<String>,
    pub fetch: bool,
    pub base_url: String,
    pub now: i64,
    pub index_expires_days: i64,
    pub log: &'a mut dyn FnMut(&str),
}

impl<'a> BuildOpts<'a> {
    pub fn new(root: PathBuf, log: &'a mut dyn FnMut(&str)) -> Self {
        BuildOpts {
            root,
            out: None,
            index_from: LIVE_INDEX.into(),
            keys_from: LIVE_KEYS.into(),
            previous_keys_from: None,
            no_previous_index: false,
            root_pubs: None,
            build_record: None,
            skip_ci_compare: false,
            confirm_bypass: None,
            gh: "gh".into(),
            github_repo: DEFAULT_GITHUB_REPO.into(),
            resign_to: None,
            fetch: true,
            base_url: BASE_URL.into(),
            now: now_ms(),
            index_expires_days: INDEX_EXPIRES_DAYS,
            log,
        }
    }
}

/// What `publish build` wrote.
pub struct Built {
    pub commit: String,
    pub out: PathBuf,
    pub plan_file: PathBuf,
    pub plan: Value,
    pub warnings: Vec<String>,
}

pub fn publish_build(o: BuildOpts) -> Result<Built> {
    let BuildOpts {
        root,
        out,
        index_from,
        keys_from,
        previous_keys_from,
        no_previous_index,
        root_pubs,
        build_record,
        skip_ci_compare,
        confirm_bypass,
        gh,
        github_repo,
        resign_to,
        fetch,
        base_url,
        now,
        index_expires_days,
        log,
    } = o;
    let mut warnings: Vec<String> = Vec::new();
    if index_expires_days < 1 {
        bail!("--index-expires-days must be a whole number of days from 1 to {INDEX_MAX_DAYS}, not {index_expires_days}");
    }
    if index_expires_days > INDEX_MAX_DAYS {
        bail!("--index-expires-days {index_expires_days} is over the {INDEX_MAX_DAYS} days hosts accept for an index");
    }
    let index_expires = iso(now + index_expires_days * DAY_MS);
    let out = out.unwrap_or_else(|| root.join("release"));
    let root_pubs = match root_pubs {
        Some(r) => r,
        None => repo_root_pubs(&root)?,
    };

    // 0. The CLI.
    let cli = Cli::new(&repo_root())?;
    let missing = cli.missing_subcommands()?;
    if !missing.is_empty() {
        bail!(
            "the Octipus CLI has no {}: update the checkout ($OCTIPUS) to the commit in OCTIPUS_REF",
            missing.iter().map(|c| format!("`octipus plugin {c}`")).collect::<Vec<_>>().join(", ")
        );
    }

    // 1. Clean, main, up to date; the committed tree, links refused.
    let commit = check_worktree(&root, fetch)?;
    log(&format!("building a release from {}", js_slice(&commit, 12)));
    let src = export_commit(&root, &commit)?;
    let mut work = match SafeDir::temp("octipus-publish-") {
        Ok(w) => w,
        Err(e) => {
            src.remove();
            return Err(e);
        }
    };
    let r = (|| -> Result<Built> {
        let published = read_published(&src.root)?;
        let revoked = read_revoked(&src.root)?;
        for (name, version, rec) in crate::repo::records(&published) {
            let c = s(&rec, "commit");
            if !is_ancestor(&root, c, &commit) {
                bail!("published.json {name} {version}: commit {} is not an ancestor of {}", js_slice(c, 12), js_slice(&commit, 12));
            }
        }

        // 2. keys.json, with the root keys.
        if root_pubs.is_empty() {
            bail!("no root public key: keys/root/*.pub, or --root-pub");
        }
        let keys = load_keys(&keys_from, &root_pubs, now)?;
        if keys.endorsed.is_empty() {
            bail!("keys.json endorses no signing key");
        }
        let endorsed_ids: Vec<String> = keys.endorsed.iter().map(|k| s(k, "keyId").to_string()).collect();
        log(&format!(
            "keys.json v{} (root {}, expires {}); endorsed: {}",
            tl(keys.doc.get("version")),
            keys.root_key_id,
            tl(keys.doc.get("expires")),
            endorsed_ids.join(", ")
        ));
        if parse_iso(s(&keys.doc, "expires")).zip(parse_iso(&index_expires)).is_some_and(|(k, i)| k < i) {
            warnings.push(format!(
                "keys.json expires at {}, before this index ({index_expires}): hosts refuse the marketplace from then on. Sign and deploy a new keys.json first (store keys sign).",
                tl(keys.doc.get("expires"))
            ));
        }
        let mut pub_files = Vec::new();
        for (i, k) in keys.endorsed.iter().enumerate() {
            pub_files.push(work.write(&format!("endorsed-{i}.pub"), s(k, "publicKey"))?);
        }
        if let Some(rt) = &resign_to {
            if !endorsed_ids.contains(rt) {
                bail!("--resign-to {rt} is not endorsed by keys.json");
            }
        }

        // 3. The anchor.
        let mut prev_bytes: Option<(Vec<u8>, Vec<u8>)> = None;
        if no_previous_index {
            if published.as_object().is_some_and(|o| !o.is_empty()) || !arr(revoked.get("packages")).is_empty() || !arr(revoked.get("keys")).is_empty() {
                bail!("--no-previous-index, but published.json or revoked.json is not empty: only the first publish has no signed index");
            }
            log("no previous index: the first publish of the marketplace");
        } else {
            let bytes = read_source(&index_from, 2 * 1024 * 1024)?;
            let sig = read_source(&format!("{index_from}.sig"), 4096)?;
            let f = work.write("previous/index.json", &bytes)?;
            work.write("previous/index.json.sig", &sig)?;
            let mut verifiers = pub_files.clone();
            if let Some(pk) = &previous_keys_from {
                let old = load_keys(pk, &root_pubs, 0)?;
                if crate::util::safe_int(&old.doc["version"]) >= crate::util::safe_int(&keys.doc["version"]) {
                    bail!("--previous-keys-from must be an older keys.json");
                }
                for (i, k) in arr(old.doc.get("signingKeys")).iter().enumerate() {
                    verifiers.push(work.write(&format!("previous-{i}.pub"), s(k, "publicKey"))?);
                }
            }
            let v = cli.verify_index(&f, &verifiers)?;
            if !truthy(v.get("valid")) {
                bail!(
                    "the last signed index ({index_from}) does not verify with an endorsed key: {}",
                    v.get("error").filter(|e| !e.is_null()).map_or("invalid".into(), |e| tl(Some(e)))
                );
            }
            let prev = parse_json(&String::from_utf8_lossy(&bytes), "the last signed index")?;
            let problems = anchor_problems(&prev, &published, &revoked);
            if !problems.is_empty() {
                bail!(
                    "published.json and revoked.json do not match the last signed index:\n{}",
                    problems.iter().map(|p| format!("  - {p}")).collect::<Vec<_>>().join("\n")
                );
            }
            log(&format!("anchored to the last signed index ({} versions, {})", arr(prev.get("packages")).len(), tl(v.get("keyId"))));
            prev_bytes = Some((bytes, sig));
        }

        // 4. The sources and the new versions.
        let (sources, plugins) = read_sources(&src.root)?;
        let mut fresh = Vec::new();
        for p in &plugins {
            if published.get(&p.name).and_then(|v| v.get(&p.version)).is_some() {
                continue;
            }
            let latest = max_semver(published.get(&p.name).and_then(Value::as_object).into_iter().flat_map(|o| o.keys().map(String::as_str)))?;
            if let Some(l) = latest.filter(|l| compare_semver(&p.version, l).is_ok_and(|o| o != std::cmp::Ordering::Greater)) {
                bail!("{} {} is not greater than the published {l}", p.name, p.version);
            }
            fresh.push(p);
        }
        log(&if fresh.is_empty() {
            "no new versions".to_string()
        } else {
            format!("new: {}", fresh.iter().map(|p| format!("{} {}", p.name, p.version)).collect::<Vec<_>>().join(", "))
        });

        let mut out_ = fresh_out(&out, RELEASE_MARKER, &root)?;
        let (record, ci_compare) = if fresh.is_empty() {
            (None, json!({ "mode": "none-needed" }))
        } else {
            load_build_record(build_record.as_deref(), skip_ci_compare, confirm_bypass.as_deref(), &commit, &gh, &github_repo, now, log)?
        };
        if let Some(rec) = &record {
            if s(rec, "commit") != commit {
                bail!("the build record is for {}, not {}", js_slice(&tl(rec.get("commit")), 12), js_slice(&commit, 12));
            }
        }
        let mut planned: Vec<Value> = Vec::new();
        let mut pending: Vec<Value> = Vec::new();
        for p in &fresh {
            let dir = src.root.join(PLUGINS_DIR).join(&p.dir);
            if read_file_under(&src.root, &format!("{PLUGINS_DIR}/{}/{SIGNATURE_FILE}", p.dir), 4096, true)?.is_some() {
                bail!("plugins/{}/{SIGNATURE_FILE} is committed: a submission carries no signature; remove it", p.dir);
            }
            let v = cli.validate(&dir)?;
            if !truthy(v.get("ok")) {
                bail!(
                    "{} {} does not validate:\n{}",
                    p.name,
                    p.version,
                    arr(v.get("problems"))
                        .iter()
                        .map(|x| format!("  - {}", x.as_str().map_or_else(|| crate::util::json(x), String::from)))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
            }
            let permissions = cli.permissions(&dir)?;
            let pp = permissions_problems(&permissions);
            if !pp.is_empty() {
                bail!(
                    "{} {}: octipus plugin permissions is not in the shape an index carries:\n{}",
                    p.name,
                    p.version,
                    pp.iter().map(|x| format!("  - {x}")).collect::<Vec<_>>().join("\n")
                );
            }
            if s(&permissions, "runtime") == "in-process" {
                bail!("{} is runtime \"in-process\": the marketplace carries sandboxed packages only", p.name);
            }
            let rel = format!("unsigned/{}", tarball_name(&p.name, &p.version));
            out_.mkdir("unsigned")?;
            let unsigned = cli.pack(&dir, &out_.path(&rel)?)?;
            if s(&unsigned, "name") != p.name || s(&unsigned, "version") != p.version {
                bail!("pack of plugins/{} names {} {}", p.dir, tl(unsigned.get("name")), tl(unsigned.get("version")));
            }
            if read_regular_file(&out_.path(&rel)?, DEFAULT_MAX)?.len() as u64 > TARBALL_BYTES {
                bail!("{rel} is over {} MB, more than a remote install reads", TARBALL_BYTES / 1024 / 1024);
            }
            if let Some(rec) = &record {
                let Some(ci) = arr(rec.get("packages")).iter().find(|x| s(x, "name") == p.name && s(x, "version") == p.version) else {
                    bail!("CI's build record for {} has no {} {}", js_slice(&commit, 12), p.name, p.version);
                };
                if hex(ci.get("sha256")) != hex(unsigned.get("sha256")) || ci.get("contentHash") != unsigned.get("contentHash") {
                    bail!(
                        "{} {} differs from what CI built:\n  here: sha256 {}  {}\n  CI:   sha256 {}  {}\nDo not sign it. Find out which side changed.",
                        p.name,
                        p.version,
                        hex(unsigned.get("sha256")),
                        tl(unsigned.get("contentHash")),
                        hex(ci.get("sha256")),
                        tl(ci.get("contentHash"))
                    );
                }
                log(&format!("  {} {}: matches CI ({})", p.name, p.version, tl(unsigned.get("contentHash"))));
            }
            planned.push(json!({ "kind": "new", "name": p.name, "version": p.version, "contentHash": unsigned["contentHash"], "sha256": hex(unsigned.get("sha256")), "tarball": rel }));
            let null = Value::Null;
            pending.push(json!({
                "name": p.name,
                "version": p.version,
                "record": {
                    "contentHash": unsigned["contentHash"],
                    "permissions": permissions,
                    "publishedAt": iso(now),
                    "commit": commit,
                    "dir": p.dir,
                    "description": p.manifest["description"].as_str().unwrap_or(""),
                    "apiVersion": p.manifest.get("apiVersion").filter(|v| !v.is_null()).unwrap_or(&null),
                    "minOctipus": p.listing.get("minOctipus").filter(|v| !v.is_null()).unwrap_or(&null),
                    "listing": p.listing,
                },
            }));
        }

        // 5. Every version published before: re-signed (a key rotation) or rebuilt byte for byte.
        out_.mkdir("dl")?;
        let revoked_set: BTreeSet<String> = arr(revoked.get("packages")).iter().map(|r| format!("{}@{}", s(r, "name"), s(r, "version"))).collect();
        let mut resigned: Vec<(String, String)> = Vec::new();
        for (name, version, rec) in crate::repo::records(&published) {
            if let Some(rt) = resign_to.as_deref().filter(|rt| s(&rec, "keyId") != *rt && !revoked_set.contains(&format!("{name}@{version}"))) {
                out_.mkdir("unsigned")?;
                let rel = format!("unsigned/{}", tarball_name(&name, &version));
                let packed = rebuild_unsigned(&cli, &root, &name, &version, &rec, &mut work, &out_.path(&rel)?)?;
                planned.push(json!({ "kind": "resign", "name": name, "version": version, "contentHash": rec["contentHash"], "sha256": hex(packed.get("sha256")), "tarball": rel }));
                log(&format!("  {name} {version}: to be re-signed with {rt}"));
                resigned.push((name, version));
            } else {
                rebuild_published(&cli, &root, &name, &version, &rec, &mut work, &out_.path(&format!("dl/{}", tarball_name(&name, &version)))?)?;
            }
        }

        // 6. The index template: what sign fills in and signs.
        let mut next = published.clone();
        for p in &pending {
            let mut rec = p["record"].as_object().cloned().unwrap_or_default();
            rec.insert("sha256".into(), Value::Null);
            rec.insert("keyId".into(), Value::Null);
            next = with_published(&next, s(p, "name"), s(p, "version"), Value::Object(rec))?;
        }
        for (name, version) in &resigned {
            let mut rec = next[name][version].as_object().cloned().unwrap_or_default();
            rec.insert("sha256".into(), Value::Null);
            rec.insert("keyId".into(), Value::Null);
            next = with_published(&next, name, version, Value::Object(rec))?;
        }
        let index = build_index(&next, &sources, &revoked, &iso(now), Some(&index_expires), &base_url)?;
        let template = serialize_index(&index);
        // Each filled-in entry grows by its sha256 and key id.
        if template.len() as u64 + 200 * planned.len() as u64 > INDEX_BYTES {
            bail!("index.json would be over {INDEX_BYTES} bytes, more than a host reads: shorten READMEs or CHANGELOGs");
        }
        out_.write("index.template.json", &template)?;
        out_.write("keys/keys.json", &keys.bytes)?;
        out_.write("keys/keys.json.sig", &keys.sig)?;
        if let Some((b, sg)) = &prev_bytes {
            out_.write("previous/index.json", b)?;
            out_.write("previous/index.json.sig", sg)?;
        }
        out_.write("pending.json", pretty_nl(&json!({ "schema": 1, "commit": commit, "records": pending })))?;
        let last = last_publish_commit(&published);
        let plan = json!({
            "schema": 1,
            "kind": "octipus-plugins-release-plan",
            "commit": commit,
            "octipusRef": octipus_ref(&repo_root())?,
            "createdAt": iso(now),
            "lastPublishCommit": last,
            "previousIndex": prev_bytes.as_ref().map(|(b, _)| json!({ "sha256": sha256_hex(b) })),
            "keys": { "sha256": sha256_hex(&keys.bytes), "version": keys.doc["version"], "endorsedKeyIds": endorsed_ids },
            "resignTo": resign_to,
            "packages": planned,
            "index": { "template": "index.template.json", "sha256": sha256_hex(template.as_bytes()) },
            "revocations": { "packages": revoked["packages"], "keys": revoked["keys"] },
            "ciCompare": ci_compare,
        });
        check_plan(&plan)?;
        let plan_file = out_.write("release-plan.json", pretty_nl(&plan))?;

        let since = last.clone().unwrap_or_else(|| EMPTY_TREE.into());
        let stat = git(&root, &["diff", "--stat=160", &format!("{since}..{commit}"), "--", ".", ":(exclude,glob)plugins/[!_]*/**"])?;
        let mut lines = vec![String::new(), format!("Release plan: {}", plan_file.display())];
        lines.extend(
            arr(plan.get("packages"))
                .iter()
                .map(|p| format!("  {}: {} {}  {}", s(p, "kind"), s(p, "name"), s(p, "version"), s(p, "contentHash"))),
        );
        lines.push(format!("  the index expires at {index_expires}: publish again before then (hosts warn admins after 7 days)"));
        lines.extend(warnings.iter().map(|w| format!("  warning: {w}")));
        lines.push(String::new());
        lines.push(format!(
            "Changed outside plugins/<name>/ since {}:",
            if last.is_some() {
                format!("the last publish ({})", js_slice(&since, 12))
            } else {
                "the first commit".into()
            }
        ));
        lines.push(if stat.is_empty() { "  (nothing)".into() } else { stat });
        lines.push(String::new());
        lines.push("Next, in the key session:".into());
        lines.push(format!(
            "  store sign --plan {} --key <signing.key> --root-pub <your root.pub>{}",
            plan_file.display(),
            if no_previous_index { " --no-previous-index" } else { "" }
        ));
        log(&lines.join("\n"));
        Ok(Built {
            commit: commit.clone(),
            out: out_.root.clone(),
            plan_file,
            plan,
            warnings: warnings.clone(),
        })
    })();
    src.remove();
    work.remove();
    r
}

// Astro renames assets from the checkout's .astro directory. Stage on the
// same filesystem, then copy into dist, which may be on another device.
fn with_site_staging(build: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let stage = SafeDir::temp_in(&repo_root(), ".octipus-site-")?;
    let result = build(&stage.root.join("site"));
    stage.remove();
    result
}

#[test]
fn site_staging_is_local_and_cleaned_after_failure() {
    let mut path = PathBuf::new();
    let result = with_site_staging(|out| {
        path = out.parent().unwrap().to_owned();
        assert_eq!(path.parent(), Some(repo_root().as_path()));
        std::fs::create_dir(out)?;
        bail!("failed build")
    });
    assert_eq!(result.unwrap_err().to_string(), "failed build");
    assert!(!path.exists());
}

/// Build the site from `index_file` into `site_out` (Astro, static, under
/// Node), with the data this tool computes for it (`store site-data`).
fn build_site(index_file: &Path, site_out: &Path, log: &mut dyn FnMut(&str), stats_file: Option<&Path>) -> Result<()> {
    let repo = repo_root();
    let index: Value = serde_json::from_slice(&read_regular(index_file, 64 * 1024 * 1024)?)?;
    let stats = stats_file.map(|f| -> Result<Value> { Ok(serde_json::from_slice(&read_regular(f, 16 * 1024 * 1024)?)?) }).transpose()?;
    let data = crate::cmd::site_data::site_data(&index, stats.as_ref())?;
    let data_file = site_out.with_extension("site-data.json");
    std::fs::write(&data_file, pretty_nl(&data))?;
    let astro = repo.join("node_modules").join("astro").join("bin").join("astro.mjs");
    if !astro.exists() {
        bail!("Astro is not installed: run npm ci --ignore-scripts in octipus-plugins first");
    }
    log("building the site");
    let mut c = Command::new("node");
    c.arg(&astro)
        .args(["build", "--root"])
        .arg(repo.join("site"))
        .arg("--silent")
        .current_dir(&repo)
        .env("MARKETPLACE_INDEX", index_file)
        .env("MARKETPLACE_SITE_DATA", &data_file)
        .env("SITE_OUT", site_out)
        .env("ASTRO_TELEMETRY_DISABLED", "1")
        .env_remove("MARKETPLACE_STATS")
        .env_remove("NODE_OPTIONS");
    if let Some(f) = stats_file {
        c.env("MARKETPLACE_STATS", f);
    }
    let r = c.stdin(Stdio::null()).output().map_err(|e| anyhow!("node: {e}"));
    let _ = std::fs::remove_file(&data_file);
    let r = r?;
    if !r.status.success() {
        let text = format!("{}{}", String::from_utf8_lossy(&r.stdout), String::from_utf8_lossy(&r.stderr));
        let lines: Vec<&str> = text.trim().split('\n').collect();
        bail!("the site build failed:\n{}", lines[lines.len().saturating_sub(30)..].join("\n"));
    }
    Ok(())
}

const SIGNED_RECORD: &str = "keyId,kind,name,sha256,signatureFile,version";

/// The options of `store publish finish`.
pub struct FinishOpts<'a> {
    pub root: PathBuf,
    pub plan_file: Option<String>,
    pub out: Option<PathBuf>,
    pub root_pubs: Option<Vec<String>>,
    pub stats: Option<String>,
    pub fetch: bool,
    pub now: i64,
    pub log: &'a mut dyn FnMut(&str),
}

/// What `publish finish` assembled.
pub struct Finished {
    pub commit: String,
    pub out_dir: PathBuf,
    pub index: Value,
    pub published: Value,
    pub new_versions: Vec<(String, String)>,
}

pub fn publish_finish(o: FinishOpts) -> Result<Finished> {
    let FinishOpts {
        root,
        plan_file,
        out,
        root_pubs,
        stats,
        fetch,
        now,
        log,
    } = o;
    let Some(plan_file) = plan_file else { bail!("--plan <release/release-plan.json> is required") };
    let out = out.unwrap_or_else(|| root.join("dist"));
    let root_pubs = match root_pubs {
        Some(r) => r,
        None => repo_root_pubs(&root)?,
    };
    let commit = check_worktree(&root, fetch)?;
    let plan_path = std::path::absolute(&plan_file)?;
    let rel_dir = plan_path.parent().unwrap_or(Path::new("/")).to_path_buf();
    let plan = parse_json(&String::from_utf8_lossy(&read_regular_file(&plan_path, DEFAULT_MAX)?), "release-plan.json")?;
    check_plan(&plan)?;
    if s(&plan, "commit") != commit {
        bail!("the plan is for {}, HEAD is {}", js_slice(s(&plan, "commit"), 12), js_slice(&commit, 12));
    }
    let text = |rel: &str| -> Result<String> { Ok(read_text_under(&rel_dir, rel, DEFAULT_MAX, false)?.unwrap_or_default()) };
    let signed = parse_json(&text("signed/signed.json")?, "signed.json")?;
    if !signed.is_object() || signed["schema"] != 1 || signed["kind"] != "octipus-plugins-signed" || s(&signed, "commit") != commit || !signed["records"].is_array() {
        bail!("signed/signed.json is not for this plan");
    }
    let pending = parse_json(&text("pending.json")?, "pending.json")?;
    if pending["schema"] != 1 || s(&pending, "commit") != commit {
        bail!("pending.json is not for this plan");
    }

    let mut work = SafeDir::temp("octipus-finish-")?;
    let src = match export_commit(&root, &commit) {
        Ok(s) => s,
        Err(e) => {
            work.remove();
            return Err(e);
        }
    };
    let r = (|| -> Result<Finished> {
        let cli = Cli::new(&repo_root())?;
        // What sign wrote, verified again here.
        let keys_bytes = read_under(&rel_dir, "keys/keys.json", DEFAULT_MAX)?;
        let keys_sig = read_under(&rel_dir, "keys/keys.json.sig", 4096)?;
        if sha256_hex(&keys_bytes) != s(&plan["keys"], "sha256") {
            bail!("release/keys/keys.json is not the plan's");
        }
        let keys = verify_keys_json(&keys_bytes, &String::from_utf8_lossy(&keys_sig), &root_pubs, now)?;
        let mut pubs = Vec::new();
        for (i, k) in keys.endorsed.iter().enumerate() {
            pubs.push(work.write(&format!("k{i}.pub"), s(k, "publicKey"))?);
        }
        let index_bytes = read_under(&rel_dir, "signed/index.json", INDEX_BYTES)?;
        let index_sig = read_under(&rel_dir, "signed/index.json.sig", 4096)?;
        if sha256_hex(&index_bytes) != s(&signed, "indexSha256") {
            bail!("signed/index.json is not the one sign wrote");
        }
        let vf = work.write("index.json", &index_bytes)?;
        work.write("index.json.sig", &index_sig)?;
        let v = cli.verify_index(&vf, &pubs)?;
        if !truthy(v.get("valid")) {
            bail!(
                "signed/index.json does not verify with an endorsed key: {}",
                v.get("error").filter(|e| !e.is_null()).map_or("invalid".into(), |e| tl(Some(e)))
            );
        }
        let index = parse_json(&String::from_utf8_lossy(&index_bytes), "signed/index.json")?;
        if let Some(ep) = expires_problem(&index, INDEX_MAX_DAYS) {
            bail!("signed/index.json: {ep}");
        }
        if !parse_iso(s(&index, "expires")).is_some_and(|e| e > now) {
            bail!("signed/index.json expired at {}: hosts would refuse it; publish again (build, sign, finish)", tl(index.get("expires")));
        }

        // published.json with the signed records, which must equal the signed index.
        let published = read_published(&src.root)?;
        let revoked = read_revoked(&src.root)?;
        let mut next = published.clone();
        let records = arr(signed.get("records"));
        for r in records {
            if !r.is_object() || sorted_keys(r) != SIGNED_RECORD {
                bail!("signed.json: a record is {{ {SIGNED_RECORD} }}");
            }
            let (name, version) = (s(r, "name"), s(r, "version"));
            let Some(planned) = arr(plan.get("packages"))
                .iter()
                .find(|p| p["name"] == r["name"] && p["version"] == r["version"] && p["kind"] == r["kind"])
            else {
                bail!("signed.json: {} {} is not in the plan", tl(r.get("name")), tl(r.get("version")));
            };
            if r["kind"] == "new" {
                let Some(p) = arr(pending.get("records")).iter().find(|x| x["name"] == r["name"] && x["version"] == r["version"]) else {
                    bail!("pending.json has no {name} {version}")
                };
                let pr = &p["record"];
                if s(pr, "commit") != commit || pr.get("dir") != r.get("name") || pr.get("contentHash") != planned.get("contentHash") {
                    bail!("pending.json: {name} {version} is not for this plan");
                }
                let mut rec = Map::new();
                rec.insert("sha256".into(), r["sha256"].clone());
                for (k, v) in pr.as_object().into_iter().flatten() {
                    rec.insert(k.clone(), v.clone());
                }
                rec.insert("keyId".into(), r["keyId"].clone());
                rec.insert("signatureFile".into(), r["signatureFile"].clone());
                next = with_published(&next, name, version, Value::Object(rec))?;
            } else {
                let mut rec = next[name][version]
                    .as_object()
                    .cloned()
                    .ok_or_else(|| anyhow!("Cannot read properties of undefined (reading '{version}')"))?;
                rec.insert("sha256".into(), r["sha256"].clone());
                rec.insert("keyId".into(), r["keyId"].clone());
                rec.insert("signatureFile".into(), r["signatureFile"].clone());
                rec.insert("resignedAt".into(), json!(iso(now)));
                next = with_published(&next, name, version, Value::Object(rec))?;
            }
        }
        if records.len() != arr(plan.get("packages")).len() {
            bail!("signed.json does not sign every package of the plan");
        }
        validate_published(&next)?;
        let problems = anchor_problems(&index, &next, &revoked);
        if !problems.is_empty() {
            bail!(
                "the signed index and the new published.json disagree:\n{}",
                problems.iter().map(|p| format!("  - {p}")).collect::<Vec<_>>().join("\n")
            );
        }

        // dist/.
        let mut dist = fresh_out(&out, DIST_MARKER, &root)?;
        for e in arr(index.get("packages")) {
            let name = tarball_name(s(e, "name"), s(e, "version"));
            let from_signed = records.iter().any(|r| r["name"] == e["name"] && r["version"] == e["version"]);
            let bytes = read_under(&rel_dir, &format!("{}/{name}", if from_signed { "signed/dl" } else { "dl" }), TARBALL_BYTES)?;
            if sha256_hex(&bytes) != hex(e.get("sha256")) {
                bail!("dl/{name} does not match its index entry");
            }
            dist.write(&format!("dl/{name}"), &bytes)?;
        }
        dist.write("index.json", &index_bytes)?;
        dist.write("index.json.sig", &index_sig)?;
        dist.write("keys.json", &keys_bytes)?;
        dist.write("keys.json.sig", &keys_sig)?;
        for k in &keys.endorsed {
            let id = s(k, "keyId");
            let short = id.get(8..24).unwrap_or("");
            dist.write(&format!("keys/{short}.pub"), s(k, "publicKey"))?;
        }

        // The site, built into a directory of its own and copied (regular files only).
        let mut stats_file = None;
        if let Some(st) = &stats {
            let parsed = parse_json(&String::from_utf8_lossy(&read_regular_file(&std::path::absolute(st)?, 4 * 1024 * 1024)?), "stats.json")?;
            validate_stats(&parsed)?;
            let text = serialize_stats(&parsed);
            stats_file = Some(work.write("stats.json", &text)?);
            dist.write("stats.json", &text)?;
        }
        with_site_staging(|site_out| {
            build_site(&vf, site_out, log, stats_file.as_deref())?;
            dist.copy_tree(site_out, "", "")?;
            Ok(())
        })?;
        // The listing images, from the committed tree, at paths check_listing accepted.
        let (sources, _) = read_sources(&src.root)?;
        for (name, sv) in sources.as_object().into_iter().flatten() {
            if next.get(name).is_none() {
                continue;
            }
            let mut seen = BTreeSet::new();
            for img in listing_images(&sv["listing"]) {
                if seen.insert(img.clone()) {
                    dist.copy_file(&src.root, &format!("{PLUGINS_DIR}/{name}/{img}"), &format!("{name}/{img}"), SCREENSHOT_BYTES)?;
                }
            }
        }

        overwrite_regular(&root, "published.json", &serialize_published(&next))?;
        let names: Vec<String> = records.iter().map(|r| format!("{} {}", s(r, "name"), s(r, "version"))).collect();
        let d = dist.root.display();
        log(&[
            String::new(),
            format!("Published to {d}."),
            String::new(),
            "Next:".into(),
            format!("  1. Deploy {d}/ to plugins.octipus.cc as it is, e.g."),
            format!("       rsync -a --delete --filter 'P stats.json' {d}/ <server>:/var/www/plugins.octipus.cc/"),
            "     (serve _headers as the site's headers, or the nginx config in README.md).".into(),
            if names.is_empty() {
                "  2. published.json is unchanged: nothing to commit.".into()
            } else {
                format!("  2. Commit and push published.json: git commit -m \"Publish {}\" published.json", names.join(", "))
            },
            format!(
                "  3. The index expires at {} and keys.json at {}: hosts refuse them after that, and warn",
                tl(index.get("expires")),
                tl(keys.doc.get("expires"))
            ),
            "     admins once the index they hold is 7 days old. Publish again within a week, renew keys.json before it is 60 days old,".into(),
            "     and set yourself reminders: nothing here does.".into(),
        ]
        .join("\n"));
        let new_versions = records.iter().filter(|r| r["kind"] == "new").map(|r| (s(r, "name").to_string(), s(r, "version").to_string())).collect();
        Ok(Finished {
            commit: commit.clone(),
            out_dir: dist.root.clone(),
            index,
            published: next,
            new_versions,
        })
    })();
    work.remove();
    src.remove();
    r
}

pub fn main(argv: &[String]) -> i32 {
    let run = || -> Result<()> {
        let (cmd, rest) = argv.split_first().map(|(c, r)| (c.as_str(), r)).unwrap_or(("", &[]));
        let a = Args::parse(
            rest,
            &[
                ("out", Kind::Str, None),
                ("plan", Kind::Str, None),
                ("workspace", Kind::Str, None),
                ("index-from", Kind::Str, None),
                ("no-previous-index", Kind::Bool, None),
                ("keys-from", Kind::Str, None),
                ("previous-keys-from", Kind::Str, None),
                ("root-pub", Kind::Many, None),
                ("build-record", Kind::Str, None),
                ("stats", Kind::Str, None),
                ("skip-ci-compare", Kind::Bool, None),
                ("confirm-bypass", Kind::Str, None),
                ("resign-to", Kind::Str, None),
                ("github-repo", Kind::Str, None),
                ("no-fetch", Kind::Bool, None),
                ("base-url", Kind::Str, None),
                ("index-expires-days", Kind::Str, None),
            ],
            false,
        )?;
        let root = repo_root();
        let root_pubs = if a.flag("root-pub") {
            Some(
                a.many("root-pub")
                    .iter()
                    .map(|p| Ok(String::from_utf8_lossy(&read_regular_file(&std::path::absolute(p)?, 64 * 1024)?).into_owned()))
                    .collect::<Result<Vec<_>>>()?,
            )
        } else {
            None
        };
        let mut log = |m: &str| eprintln!("{m}");
        let out = a.get("out").map(std::path::absolute).transpose()?;
        match cmd {
            "build" => {
                let mut o = BuildOpts::new(root, &mut log);
                o.out = out;
                o.index_from = a.get("index-from").unwrap_or(LIVE_INDEX).into();
                o.no_previous_index = a.flag("no-previous-index");
                o.keys_from = a.get("keys-from").unwrap_or(LIVE_KEYS).into();
                o.previous_keys_from = a.get("previous-keys-from").map(String::from);
                o.root_pubs = root_pubs;
                o.build_record = a.get("build-record").map(String::from);
                o.skip_ci_compare = a.flag("skip-ci-compare");
                o.confirm_bypass = a.get("confirm-bypass").map(String::from);
                o.resign_to = a.get("resign-to").map(String::from);
                o.github_repo = a.get("github-repo").unwrap_or(DEFAULT_GITHUB_REPO).into();
                o.fetch = !a.flag("no-fetch");
                o.base_url = a.get("base-url").unwrap_or(BASE_URL).into();
                if let Some(d) = a.get("index-expires-days") {
                    let n = d.trim().parse::<f64>().ok().filter(|n| n.is_finite() && n.fract() == 0.0);
                    let Some(n) = n else {
                        bail!("--index-expires-days must be a whole number of days from 1 to {INDEX_MAX_DAYS}, not {}", crate::util::jstr(d))
                    };
                    o.index_expires_days = n as i64;
                }
                publish_build(o).map(|_| ())
            }
            "finish" => publish_finish(FinishOpts {
                root: a.get("workspace").map(std::path::absolute).transpose()?.unwrap_or(root),
                plan_file: a.get("plan").map(String::from),
                out,
                root_pubs,
                stats: a.get("stats").map(String::from),
                fetch: !a.flag("no-fetch"),
                now: now_ms(),
                log: &mut log,
            })
            .map(|_| ()),
            _ => bail!("store publish build … | finish --plan release/release-plan.json (signing is store sign)"),
        }
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("\npublish stopped: {e}");
            1
        }
    }
}
