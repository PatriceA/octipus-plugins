//! Port of tests/check.test.mjs: the PR gate's data checks (`store check`)
//! on a throwaway repository: the base is `main`, each case a branch on top of it.
mod common;

use common::market::{cli, market, Market};
use common::*;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use store::cmd::check::{check_commits, Sources};
use store::records::serialize_signature;

static CASE: AtomicUsize = AtomicUsize::new(0);

fn m() -> std::sync::MutexGuard<'static, Market> {
    market("octipus-check-test")
}

fn sources(m: &Market) -> Sources {
    Sources {
        index_from: m.tmp.join("no-index.json").display().to_string(),
        keys_from: m.keys_file.display().to_string(),
        root_pubs: None,
    }
}

fn base(m: &Market) -> String {
    m.g(&["rev-parse", "main"])
}

/// A branch from `from` with `change` applied and committed; the check result against `from`.
fn check_at(m: &Market, from: &str, change: impl FnOnce(&Path)) -> Value {
    let n = CASE.fetch_add(1, Ordering::SeqCst) + 1;
    m.g(&["checkout", "-q", "-B", &format!("case-{n}"), from]);
    change(&m.repo);
    m.g(&["add", "-A"]);
    m.g(&["commit", "-q", "--allow-empty", "-m", "case"]);
    let r = check_commits(&m.repo, from, "HEAD", &[], false, &sources(m), &mut |_| {});
    m.g(&["checkout", "-q", "main"]);
    r.unwrap()
}

fn check(m: &Market, change: impl FnOnce(&Path)) -> Value {
    let b = base(m);
    check_at(m, &b, change)
}

fn edit(root: &Path, file: &str, f: impl FnOnce(String) -> String) {
    let p = root.join(file);
    let t = fs::read_to_string(&p).unwrap();
    fs::write(&p, f(t)).unwrap();
}

fn listing(root: &Path, over: Value) {
    edit(root, "plugins/reader/marketplace.json", |t| merge(&serde_json::from_str(&t).unwrap(), over).to_string());
}

fn errors(r: &Value, i: usize) -> String {
    r["plugins"][i]["errors"].as_array().unwrap().iter().map(|e| e.as_str().unwrap()).collect::<Vec<_>>().join("\n")
}

fn problems(r: &Value) -> String {
    r["problems"].as_array().unwrap().iter().map(|e| e.as_str().unwrap()).collect::<Vec<_>>().join("\n")
}

#[test]
fn a_new_plugin_passes_and_is_reported_as_new() {
    let m = m();
    let r = check(&m, |root| edit(root, "plugins/reader/README.md", |t| format!("{t}\nMore.\n")));
    assert_eq!(r["ok"], true, "{}", r["plugins"][0]["errors"]);
    assert_eq!(r["outside"], json!([]));
    assert_eq!(r["plugins"][0]["firstVersion"], true);
    assert_eq!(r["widened"], true);
}

// M1: a directory with only a legacy plugin.json; `octipus plugin validate` imported its index.mjs, which ran.
#[test]
fn m1_a_legacy_plugin_is_refused_before_validate_runs_any_of_its_code() {
    let m = m();
    let pwned = m.tmp.join("PWNED");
    let r = check(&m, |root| {
        fs::create_dir(root.join("plugins/evil")).unwrap();
        fs::write(
            root.join("plugins/evil/index.mjs"),
            format!(
                "import {{writeFileSync}} from \"node:fs\"; writeFileSync({}, \"ran at validate\\n\"); export default {{name:\"evil\",tools:{{}}}};",
                serde_json::to_string(&pwned.display().to_string()).unwrap()
            ),
        )
        .unwrap();
        fs::write(
            root.join("plugins/evil/plugin.json"),
            r#"{"name":"evil","version":"1.0.0","apiVersion":"1.0.0","main":"index.mjs","description":"x","tools":[]}"#,
        )
        .unwrap();
    });
    assert_eq!(r["ok"], false);
    assert_match!(errors(&r, 0), "legacy plugin");
    assert!(!pwned.exists(), "the plugin's code ran");
}

#[test]
fn c1_h1_a_symlink_anywhere_in_the_pull_request_fails_it() {
    let m = m();
    let r = check(&m, |root| {
        fs::create_dir_all(root.join("tests/fixtures/x")).unwrap();
        symlink("/etc/passwd", root.join("tests/fixtures/x/octipus-plugin.sig")).unwrap();
    });
    assert_eq!(r["ok"], false);
    assert_match!(problems(&r), r"octipus-plugin\.sig is a symbolic link");
    assert_eq!(r["outside"], json!(["tests/fixtures/x/octipus-plugin.sig"]));
    let r2 = check(&m, |root| {
        fs::remove_file(root.join("plugins/reader/README.md")).unwrap();
        symlink("/etc/hostname", root.join("plugins/reader/README.md")).unwrap();
    });
    assert_eq!(r2["ok"], false);
    assert_match!(errors(&r2, 0), r"README\.md is a symbolic link");
}

#[test]
fn h2_l5_listing_paths_invisible_characters_and_size_caps() {
    let m = m();
    let r = check(&m, |root| listing(root, json!({ "screenshots": ["../_headers"] })));
    assert_match!(errors(&r, 0), r"marketplace\.json");
    let r2 = check(&m, |root| listing(root, json!({ "title": "Reader\u{202E}" })));
    assert_match!(errors(&r2, 0), "bidi");
    let r3 = check(&m, |root| edit(root, "plugins/reader/README.md", |t| t + &"x".repeat(70 * 1024)));
    assert_match!(errors(&r3, 0), r"README\.md is \d+ bytes; at most 65536");
}

#[test]
fn l6_l7_names_and_versions() {
    let m = m();
    let r = check(&m, |root| {
        edit(root, "plugins/reader/octipus-plugin.json", |t| t.replace(r#""version": "1.0.0""#, r#""version": "1.0.0+x""#))
    });
    assert_match!(errors(&r, 0), "build metadata");
}

#[test]
fn h4_m4_append_only_records_and_no_record_the_signed_index_lacks() {
    let m = m();
    let r = check(&m, |root| {
        fs::write(
            root.join("revoked.json"),
            json!({ "packages": [{ "name": "reader", "version": "1.0.0", "reason": "x" }], "keys": [] }).to_string(),
        )
        .unwrap()
    });
    assert_eq!(r["ok"], true, "{}", problems(&r));
    assert_eq!(r["outside"], json!(["revoked.json"]));
    assert_eq!(r["needsMaintainer"], true);
    // A record a pull request adds: checked against the live signed index, which is not there here.
    let r2 = check(&m, |root| {
        fs::write(root.join("published.json"), json!({ "reader": { "1.0.0": { "sha256": "cd".repeat(32) } } }).to_string()).unwrap()
    });
    assert_eq!(r2["ok"], false);
    assert_match!(problems(&r2), r"published\.json");
}

#[test]
fn h5_every_path_outside_plugins_is_listed() {
    let m = m();
    let r = check(&m, |root| {
        fs::write(root.join("OCTIPUS_REF"), format!("{}\n", "0".repeat(40))).unwrap();
        fs::create_dir(root.join("scripts")).unwrap();
        fs::write(root.join("scripts/check.mjs"), "").unwrap();
        fs::write(root.join("plugins/_template-rust/README.md"), "x").unwrap();
    });
    let mut outside: Vec<String> = serde_json::from_value(r["outside"].clone()).unwrap();
    outside.sort();
    assert_eq!(outside, ["OCTIPUS_REF", "plugins/_template-rust/README.md", "scripts/check.mjs"]);
    assert_eq!(r["needsMaintainer"], true);
}

#[test]
fn a_template_can_be_removed_a_plugin_cannot() {
    let m = m();
    let r = check(&m, |root| fs::remove_dir_all(root.join("plugins/_template-rust")).unwrap());
    assert_eq!(r["ok"], true, "{}", problems(&r));
    assert_eq!(r["needsMaintainer"], true);
    let r = check(&m, |root| fs::remove_dir_all(root.join("plugins/reader")).unwrap());
    assert_eq!(r["ok"], false);
    assert_match!(problems(&r), "plugins/reader was removed");
}

// M3: the diff reads what each contribution and page is bound to (the CLI's
// permissions): a change that asks for nothing new is not a widening, and a
// change of the page files is.
#[test]
fn m3_against_a_published_version_only_what_asks_for_more_widens() {
    let m = m();
    let b = base(&m);
    m.g(&["checkout", "-q", "-B", "published-base", &b]);
    let cli = cli();
    let dir = m.repo.join("plugins/reader");
    let key_id = format!("ed25519:{}", "ab".repeat(32));
    let record = json!({
        "sha256": "cd".repeat(32), "contentHash": cli.hash(&dir).unwrap()["contentHash"], "permissions": cli.permissions(&dir).unwrap(),
        "publishedAt": "2026-11-01T00:00:00Z", "keyId": key_id, "signatureFile": serialize_signature(&json!("ed25519"), &json!(key_id), &json!(format!("{}==", "A".repeat(86)))),
        "commit": b, "dir": "reader", "description": "Reads.", "apiVersion": "1.0.0", "minOctipus": null,
        "listing": serde_json::from_str::<Value>(&fs::read_to_string(dir.join("marketplace.json")).unwrap()).unwrap(),
    });
    fs::write(
        m.repo.join("published.json"),
        format!("{}\n", serde_json::to_string_pretty(&json!({ "reader": { "1.0.0": record } })).unwrap()),
    )
    .unwrap();
    m.g(&["add", "-A"]);
    m.g(&["commit", "-q", "-m", "reader 1.0.0 published"]);
    let pub_base = m.g(&["rev-parse", "HEAD"]);
    m.g(&["checkout", "-q", "main"]);
    let bump = |root: &Path| edit(root, "plugins/reader/octipus-plugin.json", |t| t.replace(r#""version": "1.0.0""#, r#""version": "1.0.1""#));
    let reader = |r: Value| r["plugins"].as_array().unwrap().iter().find(|p| p["name"] == "reader").cloned().unwrap();
    let same = reader(check_at(&m, &pub_base, |root| {
        bump(root);
        edit(root, "plugins/reader/README.md", |t| format!("{t}\nMore.\n"));
    }));
    assert_eq!(same["publishedVersion"], "1.0.0");
    assert_eq!(same["widened"], false, "{}", same["changes"]);
    assert_eq!(same["changes"], json!([]));
    let ui = reader(check_at(&m, &pub_base, |root| {
        bump(root);
        edit(root, "plugins/reader/ui/app.js", |t| format!("{t}\n// changed\n"));
    }));
    assert_eq!(ui["widened"], true);
    assert_eq!(ui["changes"], json!([{ "change": "changed", "text": "page files (ui/)", "widens": true }]));
    let page = reader(check_at(&m, &pub_base, |root| {
        bump(root);
        edit(root, "plugins/reader/octipus-plugin.json", |t| {
            t.replace(r#""title": "Reader", "icon""#, r#""title": "Read it", "icon""#)
        });
    }));
    assert_eq!(
        page["changes"],
        json!([{ "change": "changed", "text": r#"page read: "Reader" index.html → "Read it" index.html"#, "widens": true }])
    );
}
