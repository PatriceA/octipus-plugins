//! CI's build on main: pack every plugin version that published.json does not
//! have yet and record its tarball's sha256 and its content hash.
//!
//!   store build [--out build/] [--record build-record.json] [--root <repo>]
//!
//! CI holds no key and signs nothing. The key holder's `store publish build`
//! packs the same tarballs from the same commit, the same way, and stops when
//! its hashes differ from this record. Both export the commit's tree from
//! git's objects and refuse a commit with a symbolic link or a submodule.

use crate::args::{Args, Kind};
use crate::git::{assert_tree_clean, export_tree, head_commit};
use crate::index_v2::tarball_name;
use crate::js::tl;
use crate::octi::Cli;
use crate::records::{name_problem, version_problem};
use crate::repo::{plugin_dirs, read_published, record, repo_root, write_exclusive, MANIFEST, PLUGINS_DIR};
use crate::safe_fs::{read_text_under, SafeDir};
use crate::util::{parse_json, pretty_nl, Result};
use anyhow::bail;
use serde_json::{json, Value};
use std::path::Path;

/// The commit's tree, exported into a new temporary SafeDir.
pub fn export_commit(root: &Path, commit: &str) -> Result<SafeDir> {
    assert_tree_clean(root, commit)?;
    let mut dir = SafeDir::temp("octipus-src-")?;
    if let Err(e) = export_tree(root, commit, &mut dir, "", "") {
        dir.remove();
        return Err(e);
    }
    Ok(dir)
}

/// A plugin version to pack.
pub struct Unpublished {
    pub dir: String,
    pub name: String,
    pub version: String,
}

/// The plugins of an exported tree whose manifest version is not in published.json.
pub fn unpublished_versions(src: &Path, published: &Value) -> Result<Vec<Unpublished>> {
    let mut out = Vec::new();
    for d in plugin_dirs(src, false)? {
        let Some(text) = read_text_under(src, &format!("{PLUGINS_DIR}/{d}/{MANIFEST}"), 256 * 1024, true)? else {
            continue;
        };
        let m = parse_json(&text, &format!("plugins/{d}/{MANIFEST}"))?;
        let problem = name_problem(m.get("name"))
            .or_else(|| version_problem(m.get("version")))
            .or_else(|| (m["name"].as_str() != Some(&d)).then(|| format!("plugins/{d} names \"{}\"", tl(m.get("name")))));
        if let Some(p) = problem {
            bail!("plugins/{d}: {p}");
        }
        let (name, version) = (m["name"].as_str().unwrap().to_string(), m["version"].as_str().unwrap().to_string());
        if record(published, &name, &version).is_none() {
            out.push(Unpublished { dir: d, name, version });
        }
    }
    Ok(out)
}

pub fn build(root: &Path, out_dir: &Path) -> Result<Value> {
    let commit = head_commit(root)?;
    let src = export_commit(root, &commit)?;
    let r = (|| {
        let published = read_published(&src.root)?;
        let out = SafeDir::create(out_dir)?;
        let cli = Cli::new(&repo_root())?;
        let mut packages = Vec::new();
        for p in unpublished_versions(&src.root, &published)? {
            let r = cli.pack(&src.root.join(PLUGINS_DIR).join(&p.dir), &out.root.join(tarball_name(&p.name, &p.version)))?;
            if r["name"].as_str() != Some(&p.name) || r["version"].as_str() != Some(&p.version) {
                bail!("pack of plugins/{} names {} {}, expected {} {}", p.dir, tl(r.get("name")), tl(r.get("version")), p.name, p.version);
            }
            let sha = tl(r.get("sha256"));
            packages.push(json!({ "name": r["name"], "version": r["version"], "sha256": sha.strip_prefix("sha256:").unwrap_or(&sha), "contentHash": r["contentHash"] }));
        }
        Ok(json!({ "schema": 1, "commit": commit, "packages": packages }))
    })();
    src.remove();
    r
}

pub fn main(argv: &[String]) -> i32 {
    let run = || -> Result<()> {
        let a = Args::parse(
            argv,
            &[("out", Kind::Str, Some("build")), ("record", Kind::Str, Some("build-record.json")), ("root", Kind::Str, None)],
            false,
        )?;
        let root = a.get("root").map(std::path::absolute).transpose()?.unwrap_or_else(repo_root);
        let rec = build(&root, &std::path::absolute(a.get("out").unwrap())?)?;
        write_exclusive(&std::path::absolute(a.get("record").unwrap())?, pretty_nl(&rec).as_bytes())?;
        let packages = rec["packages"].as_array().unwrap();
        if packages.is_empty() {
            println!("Nothing new to build at {}.", tl(rec.get("commit")));
        }
        for p in packages {
            println!("{} {}  sha256 {}  {}", tl(p.get("name")), tl(p.get("version")), tl(p.get("sha256")), tl(p.get("contentHash")));
        }
        Ok(())
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("build: {e}");
            1
        }
    }
}
