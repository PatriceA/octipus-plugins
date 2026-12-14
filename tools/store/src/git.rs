//! The few git operations the store needs.
//!
//! A tree is exported from git's objects (`git ls-tree` + `git cat-file
//! --batch`), never with `git archive`/`tar` or from a checkout: no
//! .gitattributes filter or export rule applies, and only regular files
//! (modes 100644 and 100755) are written, each through a SafeDir. A symbolic
//! link (mode 120000) or a submodule (mode 160000) anywhere in the tree stops
//! everything (C1, H1).

use crate::safe_fs::{rel, SafeDir};
use crate::util::{jstr, Result};
use anyhow::{anyhow, bail};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub fn is_hex40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Run git in `root`; its stdout, trimmed. A failure carries git's stderr.
pub fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").args(args).current_dir(root).stdin(Stdio::null()).output().map_err(|e| anyhow!("git: {e}"))?;
    if !out.status.success() {
        bail!("Command failed: git {}\n{}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The raw stdout of a git command (not trimmed).
pub fn git_raw(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git").args(args).current_dir(root).stdin(Stdio::null()).output().map_err(|e| anyhow!("git: {e}"))?;
    if !out.status.success() {
        bail!("Command failed: git {}\n{}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

pub fn head_commit(root: &Path) -> Result<String> {
    git(root, &["rev-parse", "HEAD"])
}

/// A full commit id, checked.
pub fn check_commit<'a>(sha: &'a str, what: &str) -> Result<&'a str> {
    if !is_hex40(sha) {
        bail!("{what}: {} is not a 40-hex commit id", jstr(sha));
    }
    Ok(sha)
}

/// Whether `ancestor` is an ancestor of (or equal to) `commit`.
pub fn is_ancestor(root: &Path, ancestor: &str, commit: &str) -> bool {
    Command::new("git")
        .args(["merge-base", "--is-ancestor", ancestor, commit])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[derive(Clone, Debug)]
pub struct TreeEntry {
    pub mode: String,
    pub kind: String,
    pub sha: String,
    pub path: String,
}

/// The entries of `commit`'s tree, recursively (`git ls-tree -r -z --full-tree`).
pub fn ls_tree_raw(root: &Path, commit: &str, paths: &[&str]) -> Result<Vec<TreeEntry>> {
    let mut args = vec!["ls-tree", "-r", "-z", "--full-tree", commit];
    if !paths.is_empty() {
        args.push("--");
        args.extend_from_slice(paths);
    }
    let out = git_raw(root, &args)?;
    let text = String::from_utf8_lossy(&out);
    let mut entries = Vec::new();
    for rec in text.split('\0') {
        if rec.is_empty() {
            continue;
        }
        let tab = rec.find('\t').ok_or_else(|| anyhow!("git ls-tree: {rec}"))?;
        let mut head = rec[..tab].split(' ');
        let (mode, kind, sha) = (head.next().unwrap_or(""), head.next().unwrap_or(""), head.next().unwrap_or(""));
        entries.push(TreeEntry {
            mode: mode.into(),
            kind: kind.into(),
            sha: sha.into(),
            path: rec[tab + 1..].into(),
        });
    }
    Ok(entries)
}

/// `lsTree` with the commit and paths checked.
pub fn ls_tree(root: &Path, commit: &str, paths: &[&str]) -> Result<Vec<TreeEntry>> {
    check_commit(commit, "commit")?;
    for p in paths {
        rel(p)?;
    }
    ls_tree_raw(root, commit, paths)
}

/// Refuse links (120000), submodules (160000) and any mode but a regular file's; refuse unsafe paths.
pub fn assert_no_links(entries: &[TreeEntry], where_: &str) -> Result<()> {
    let mut bad = Vec::new();
    for e in entries {
        if e.mode == "120000" {
            bad.push(format!("{} is a symbolic link", e.path));
        } else if e.mode == "160000" || e.kind == "commit" {
            bad.push(format!("{} is a submodule", e.path));
        } else if e.mode != "100644" && e.mode != "100755" {
            bad.push(format!("{} has mode {}", e.path, e.mode));
        } else if let Err(err) = rel(&e.path) {
            bad.push(err.to_string());
        }
    }
    if !bad.is_empty() {
        bail!(
            "{where_} has what this repository never accepts (no symbolic links, no submodules):\n{}",
            bad.iter().map(|b| format!("  - {b}")).collect::<Vec<_>>().join("\n")
        );
    }
    Ok(())
}

/// Refuse a commit whose whole tree has a link or a submodule anywhere.
pub fn assert_tree_clean(root: &Path, commit: &str) -> Result<()> {
    assert_no_links(&ls_tree(root, commit, &[])?, &format!("commit {}", &commit[..12.min(commit.len())]))
}

/// The bytes of each blob, in order (`git cat-file --batch`).
pub fn cat_blobs(root: &Path, shas: &[&str]) -> Result<Vec<Vec<u8>>> {
    if shas.is_empty() {
        return Ok(vec![]);
    }
    for s in shas {
        if !(40..=64).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            bail!("not a blob id: {s}");
        }
    }
    let mut child = Command::new("git")
        .args(["cat-file", "--batch"])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let input = format!("{}\n", shas.join("\n"));
    let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("git cat-file: no stdin"))?;
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let out = child.wait_with_output()?;
    let _ = writer.join();
    if !out.status.success() {
        bail!("git cat-file failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let buf = out.stdout;
    let mut blobs = Vec::new();
    let mut off = 0;
    for sha in shas {
        let nl = buf[off..].iter().position(|&b| b == b'\n').map(|i| off + i).ok_or_else(|| anyhow!("git cat-file: truncated"))?;
        let head = String::from_utf8_lossy(&buf[off..nl]).to_string();
        let parts: Vec<&str> = head.split(' ').collect();
        if parts.first() != Some(sha) || parts.get(1) != Some(&"blob") {
            bail!("git cat-file: expected blob {sha}, got {}", parts.join(" "));
        }
        let size: usize = parts.get(2).and_then(|x| x.parse().ok()).ok_or_else(|| anyhow!("git cat-file: bad size"))?;
        blobs.push(buf.get(nl + 1..nl + 1 + size).ok_or_else(|| anyhow!("git cat-file: truncated"))?.to_vec());
        off = nl + 1 + size + 1;
    }
    Ok(blobs)
}

/// The file at `path` in `commit`, or None when the commit has none.
pub fn show_file(root: &Path, commit: &str, path: &str) -> Result<Option<String>> {
    check_commit(commit, "commit")?;
    rel(path)?;
    let entries: Vec<TreeEntry> = ls_tree(root, commit, &[path])?.into_iter().filter(|e| e.path == path).collect();
    if entries.is_empty() {
        return Ok(None);
    }
    assert_no_links(&entries, &format!("{path} at {}", &commit[..12]))?;
    let b = cat_blobs(root, &[&entries[0].sha])?;
    Ok(Some(String::from_utf8_lossy(&b[0]).into_owned()))
}

/// Write the regular files of `commit` under `prefix` (a directory in the
/// tree, or '' for all of it) into `dir` at `dest_rel`, with the prefix
/// stripped. Refuses the whole export on any link, submodule or unsafe path
/// in that part of the tree. Returns the number of files.
pub fn export_tree(root: &Path, commit: &str, dir: &mut SafeDir, prefix: &str, dest_rel: &str) -> Result<usize> {
    if !prefix.is_empty() {
        rel(prefix)?;
    }
    let pfx = format!("{prefix}/");
    let entries: Vec<TreeEntry> = ls_tree(root, commit, if prefix.is_empty() { &[] } else { std::slice::from_ref(&prefix) })?
        .into_iter()
        .filter(|e| prefix.is_empty() || e.path.starts_with(&pfx))
        .collect();
    assert_no_links(&entries, &format!("{} at {}", if prefix.is_empty() { "the tree" } else { prefix }, &commit[..12.min(commit.len())]))?;
    let shas: Vec<&str> = entries.iter().map(|e| e.sha.as_str()).collect();
    let blobs = cat_blobs(root, &shas)?;
    dir.mkdir(dest_rel)?;
    for (e, b) in entries.iter().zip(blobs) {
        let r = if prefix.is_empty() { e.path.as_str() } else { &e.path[prefix.len() + 1..] };
        let target = if dest_rel.is_empty() { r.to_string() } else { format!("{dest_rel}/{r}") };
        dir.write_mode(&target, &b, if e.mode == "100755" { 0o755 } else { 0o644 })?;
    }
    Ok(entries.len())
}

/// Paths changed between `base` and `head` (`git diff --name-only base...head`), renames split into both sides.
pub fn changed_paths(root: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    let out = git_raw(root, &["diff", "--name-only", "--no-renames", "-z", &format!("{base}...{head}")])?;
    Ok(String::from_utf8_lossy(&out).split('\0').filter(|s| !s.is_empty()).map(String::from).collect())
}
