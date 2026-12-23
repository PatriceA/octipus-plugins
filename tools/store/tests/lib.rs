//! Ports of scripts/lib/{semver,text,repo,git,safe-fs,stats}.test.mjs.
mod common;

use common::*;
use serde_json::json;
use std::cmp::Ordering;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::process::Command;
use store::git::{assert_tree_clean, export_tree, head_commit, show_file};
use store::repo::{changed_plugin_dirs, is_skipped, latest_published, with_published};
use store::safe_fs::{check_rel_path, is_safe_rel_path, read_file_under, walk_regular, SafeDir};
use store::semver::{compare_semver, is_semver, max_semver, sort_semver_desc};
use store::stats::{aggregate, download_of, validate_stats};
use store::text::{display_text_problem, display_text_warning};
use store::util::parse_iso;

#[test]
fn semver_orders_versions() {
    let c = |a, b| compare_semver(a, b).unwrap();
    assert_eq!(c("1.0.0", "1.0.0"), Ordering::Equal);
    assert_eq!(c("1.0.1", "1.0.0"), Ordering::Greater);
    assert_eq!(c("1.10.0", "1.9.0"), Ordering::Greater);
    assert_eq!(c("2.0.0", "10.0.0"), Ordering::Less);
    assert_eq!(c("1.0.0-rc.1", "1.0.0"), Ordering::Less);
    assert_eq!(c("1.0.0-alpha", "1.0.0-alpha.1"), Ordering::Less);
    assert_eq!(c("1.0.0-alpha.beta", "1.0.0-beta"), Ordering::Less);
    assert_eq!(c("1.0.0-beta.11", "1.0.0-beta.2"), Ordering::Greater);
    assert_eq!(c("1.0.0-1", "1.0.0-alpha"), Ordering::Less);
    assert_eq!(c("1.0.0+build.1", "1.0.0"), Ordering::Equal);
}

#[test]
fn semver_refuses_what_is_not_semver() {
    assert!(!is_semver("1.0"));
    assert!(!is_semver("01.0.0"));
    assert!(!is_semver("v1.0.0"));
    assert!(compare_semver("1", "1.0.0").is_err());
}

#[test]
fn semver_max_and_sort() {
    assert_eq!(max_semver([]).unwrap(), None);
    assert_eq!(max_semver(["1.2.0", "1.10.0", "1.9.9"]).unwrap().as_deref(), Some("1.10.0"));
    let v: Vec<String> = ["0.1.0", "1.0.0-rc.1", "1.0.0", "0.9.0"].map(String::from).to_vec();
    assert_eq!(sort_semver_desc(&v), ["1.0.0", "1.0.0-rc.1", "0.9.0", "0.1.0"]);
}

#[test]
fn text_l5_bidi_invisible_and_odd_spaces_refused_lookalike_mix_warned() {
    assert_eq!(display_text_problem(Some("Weekly review")), None);
    assert_eq!(display_text_problem(Some("Café für Ärzte — 日本語")), None);
    assert_eq!(display_text_problem(Some("Привет мир")), None, "one script alone is fine");
    for s in [
        "abc\u{202E}gnp",
        "a\u{200B}b",
        "a\u{2066}b",
        "x\u{FEFF}",
        "a\u{00A0}b",
        "a\u{3000}b",
        "tab\there",
        "line\u{2028}sep",
        "Hangul\u{3164}filler",
        "\u{E0041}tag",
    ] {
        assert!(display_text_problem(Some(s)).is_some(), "{s:?}");
    }
    assert_eq!(display_text_problem(Some("P\u{0430}ypal")), None);
    assert_match!(display_text_warning(Some("P\u{0430}ypal")).unwrap(), "mixes Latin");
    assert_eq!(display_text_warning(Some("Привет world")), None);
}

#[test]
fn repo_changed_plugins_from_changed_paths() {
    let d = changed_plugin_dirs(&[
        "README.md",
        "plugins/a/server.mjs",
        "plugins/a/ui/x.js",
        "plugins/_template-rust/README.md",
        "plugins/b/marketplace.json",
        "plugins",
    ]);
    assert_eq!(d, ["_template-rust", "a", "b"]);
}

#[test]
fn repo_skipped_directories() {
    assert!(is_skipped("_template"));
    assert!(is_skipped(".hidden"));
    assert!(!is_skipped("reader"));
}

#[test]
fn repo_published_json_updates() {
    let p = with_published(&json!({}), "b", "1.0.0", json!({ "sha256": "1" })).unwrap();
    let q = with_published(&with_published(&p, "a", "0.1.0", json!({ "sha256": "2" })).unwrap(), "b", "1.10.0", json!({ "sha256": "3" })).unwrap();
    let r = with_published(&q, "b", "1.2.0", json!({ "sha256": "4" })).unwrap();
    assert_eq!(r.as_object().unwrap().keys().collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(r["b"].as_object().unwrap().keys().collect::<Vec<_>>(), ["1.0.0", "1.2.0", "1.10.0"]);
    assert_eq!(latest_published(&r, "b").unwrap().as_deref(), Some("1.10.0"));
    assert_eq!(latest_published(&r, "c").unwrap(), None);
    assert_eq!(p, json!({ "b": { "1.0.0": { "sha256": "1" } } }), "not mutated");
}

// C1, H1: a link or a submodule anywhere in a commit stops everything.
#[test]
fn git_exports_regular_files_and_refuses_links_and_submodules() {
    let tmp = Tmp::new("git-test-");
    let repo = tmp.join("repo");
    fs::create_dir_all(repo.join("plugins/a")).unwrap();
    git_init(&repo);
    fs::write(repo.join("plugins/a/x.txt"), "x").unwrap();
    fs::write(repo.join("plugins/a/run.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(repo.join("plugins/a/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(repo.join(".gitattributes"), "* text eol=crlf\nplugins/a/x.txt export-ignore\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "one"]);
    let clean = head_commit(&repo).unwrap();

    // No .gitattributes filter or export rule applies.
    let mut out = SafeDir::temp("git-export-").unwrap();
    export_tree(&repo, &clean, &mut out, "plugins/a", "p").unwrap();
    assert_eq!(fs::read_to_string(out.path("p/x.txt").unwrap()).unwrap(), "x");
    assert!(fs::symlink_metadata(out.path("p/run.sh").unwrap()).unwrap().permissions().mode() & 0o100 != 0);
    assert_eq!(show_file(&repo, &clean, "plugins/a/x.txt").unwrap().as_deref(), Some("x"));
    out.remove();

    assert_tree_clean(&repo, &clean).unwrap();
    symlink("/etc/passwd", repo.join("tests-link")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "link"]);
    let linked = head_commit(&repo).unwrap();
    assert_match!(err(assert_tree_clean(&repo, &linked)), "tests-link is a symbolic link");
    symlink("/etc/passwd", repo.join("plugins/a/README.md")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "link in plugin"]);
    let mut out = SafeDir::temp("git-export-").unwrap();
    assert_match!(err(export_tree(&repo, &head_commit(&repo).unwrap(), &mut out, "plugins/a", "")), r"README\.md is a symbolic link");
    out.remove();
    git(&repo, &["rm", "-q", "tests-link", "plugins/a/README.md"]);
    git(&repo, &["commit", "-q", "-m", "unlink"]);
    git(&repo, &["update-index", "--add", "--cacheinfo", &format!("160000,{clean},vendor/sub")]);
    git(&repo, &["commit", "-q", "-m", "submodule"]);
    assert_match!(err(assert_tree_clean(&repo, &head_commit(&repo).unwrap())), "vendor/sub is a submodule");
}

#[test]
fn safe_fs_metadata_paths() {
    for ok in ["a", "a/b.png", "screenshots/one.png", "a..b"] {
        assert_eq!(check_rel_path(ok, "path").unwrap(), ok);
    }
    for bad in ["", "..", "../_headers", "a/../b", "/etc/passwd", "C:/x", "a\\b", "a\0b", "a\nb", "a//b", "./a", "a/", "a/."] {
        assert!(!is_safe_rel_path(bad), "{bad:?}");
    }
}

#[test]
fn safe_fs_reads_refuse_links_and_non_regular_files() {
    let tmp = Tmp::new("safe-fs-test-");
    let root = tmp.join("r");
    fs::create_dir_all(root.join("d")).unwrap();
    fs::write(tmp.join("secret"), "gho_SECRET").unwrap();
    fs::write(root.join("d/ok.txt"), "fine").unwrap();
    symlink(tmp.join("secret"), root.join("README.md")).unwrap();
    symlink(&tmp.0, root.join("up")).unwrap();
    assert!(Command::new("mkfifo").arg(root.join("fifo")).status().unwrap().success());
    assert_eq!(read_file_under(&root, "d/ok.txt", 1 << 20, false).unwrap().unwrap(), b"fine");
    assert_match!(err(read_file_under(&root, "README.md", 1 << 20, false)), "symbolic link");
    assert_match!(err(read_file_under(&root, "up/secret", 1 << 20, false)), "symbolic link");
    assert_match!(err(read_file_under(&root, "fifo", 1 << 20, false)), "not a regular file");
    assert_match!(err(read_file_under(&root, "../secret", 1 << 20, false)), r"\.\.");
    assert_match!(err(read_file_under(&root, "d/ok.txt", 2, false)), "at most 2");
    assert_eq!(read_file_under(&root, "missing", 1 << 20, true).unwrap(), None);
    assert_match!(err(walk_regular(&root)), "symbolic link|not a regular file");
}

#[test]
fn safe_fs_writes_only_into_own_directories() {
    let tmp = Tmp::new("safe-fs-test-");
    let mut out = SafeDir::temp("safe-fs-out-").unwrap();
    out.write("a/b.txt", "x").unwrap();
    assert_match!(err(out.write("a/b.txt", "y")), "EEXIST");
    // A link planted where a file is to be written.
    let victim = tmp.join("victim");
    fs::write(&victim, "original").unwrap();
    symlink(&victim, out.path("a/link").unwrap()).unwrap();
    assert!(out.write("a/link", "pwned").is_err());
    assert_eq!(fs::read_to_string(&victim).unwrap(), "original");
    // A directory someone else made is never adopted.
    fs::create_dir(out.path("theirs").unwrap()).unwrap();
    assert_match!(err(out.write("theirs/x", "y")), "not created by this run");
    symlink(&tmp.0, out.path("linkdir").unwrap()).unwrap();
    assert!(out.write("linkdir/x", "y").is_err());
    assert_match!(err(SafeDir::create(&out.root)), "EEXIST");
    // copy_tree copies regular files only.
    let src = tmp.join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("sub/f"), "f").unwrap();
    assert_eq!(out.copy_tree(&src, "", "copy").unwrap(), 1);
    symlink(&victim, src.join("sub/l")).unwrap();
    assert_match!(err(out.copy_tree(&src, "", "copy2")), "symbolic link");
    out.remove();
}

fn log_line(req: &str, status: u16) -> String {
    format!("203.0.113.7 - - [10/Nov/2026:12:00:00 +0000] \"{req}\" {status} 12345 \"-\" \"curl/8.5\"")
}

#[test]
fn stats_counts_downloads_per_plugin_and_keeps_nothing_else() {
    let log = [
        log_line("GET /dl/reader-1.0.0.tar.gz HTTP/1.1", 200),
        log_line("GET /dl/reader-1.1.0-rc.1.tar.gz HTTP/2.0", 200),
        log_line("GET /dl/foo-bar-2-0.1.0.tar.gz HTTP/1.1", 200),
        log_line("GET /dl/reader-1.0.0.tar.gz HTTP/1.1", 404),
        log_line("HEAD /dl/reader-1.0.0.tar.gz HTTP/1.1", 200),
        log_line("GET /dl/reader-1.0.0.tar.gz?x=1 HTTP/1.1", 200),
        log_line("GET /dl/../etc-1.0.0.tar.gz HTTP/1.1", 200),
        log_line("GET /index.json HTTP/1.1", 200),
        "garbage".into(),
    ]
    .join("\n");
    let s = aggregate(&[log, log_line("GET /dl/reader-1.0.0.tar.gz HTTP/1.1", 200)], parse_iso("2026-11-10T12:00:00Z").unwrap());
    assert_eq!(s, json!({ "generatedAt": "2026-11-10T12:00:00Z", "downloads": { "foo-bar-2": 1, "reader": 3 } }));
    assert_eq!(download_of(&log_line("GET /dl/Reader-1.0.0.tar.gz HTTP/1.1", 200)), None);
    let text = s.to_string();
    assert!(!text.contains("203.0.113.7") && !text.contains("curl"));
    validate_stats(&s).unwrap();
}

#[test]
fn stats_json_is_validated_strictly() {
    assert_match!(err(validate_stats(&json!({ "generatedAt": "2026-11-10T12:00:00Z", "downloads": { "reader": -1 } }))), "count");
    assert_match!(err(validate_stats(&json!({ "generatedAt": "2026-11-10T12:00:00Z", "downloads": { "../x": 1 } }))), "plugin name");
    assert_match!(err(validate_stats(&json!({ "generatedAt": "now", "downloads": {} }))), "ISO");
    assert_match!(err(validate_stats(&json!({ "generatedAt": "2026-11-10T12:00:00Z", "downloads": {}, "ip": [] }))), "exactly");
}
