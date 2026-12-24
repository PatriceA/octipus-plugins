//! Port of tests/store.e2e.test.mjs: the per-user store end to end. A plugin
//! that declares `store` (the memo fixture, `store: {}`) published through
//! build, sign and finish, and its index entry carrying `store` exactly as
//! `octipus plugin permissions --json` prints it ({ quotaBytes: 5242880 }, right
//! after `settings`).
mod common;

use common::market::{cli, cp_r, repo_root, Market};
use serde_json::{json, Value};
use std::fs;
use store::cmd::build::build;
use store::cmd::publish::{publish_build, publish_finish, BuildOpts, FinishOpts};
use store::cmd::sign::{sign, SignOpts};
use store::cmd::test_plugins::test_commits;
use store::permissions::{permissions_problems, PERMISSION_KEYS, STORE_DEFAULT_QUOTA_BYTES};
use store::records::validate_published;
use store::util::now_ms;

fn quiet() -> &'static mut dyn FnMut(&str) {
    Box::leak(Box::new(|_: &str| {}))
}

#[test]
fn a_plugin_with_a_per_user_store_publishes_and_the_index_carries_store_as_the_cli_prints_it() {
    let m = Market::new("octipus-store-e2e");
    cp_r(&repo_root().join("tests/fixtures/plugins/memo"), &m.repo.join("plugins/memo"));
    m.commit_all("Add the memo fixture (a per-user store)");

    m.serve_record(&build(&m.repo, &m.tmp.join("ci-build")).unwrap(), None);
    let mut bo = BuildOpts::new(m.repo.clone(), quiet());
    bo.out = Some(m.tmp.join("release"));
    bo.keys_from = m.keys_file.display().to_string();
    bo.gh = m.gh.display().to_string();
    bo.no_previous_index = true;
    let b = publish_build(bo).unwrap();
    let mut so = SignOpts::new(m.repo.clone(), b.plan_file.display().to_string(), quiet());
    so.key = Some(m.signing_key.display().to_string());
    so.root_pubs = vec![m.root_pub.display().to_string()];
    so.passphrase_file = Some(m.pass_file.display().to_string());
    so.yes = true;
    so.keys_from = m.keys_file.display().to_string();
    so.gh = m.gh.display().to_string();
    so.no_previous_index = true;
    sign(so).unwrap();
    let out = m.tmp.join("dist");
    let f = publish_finish(FinishOpts {
        root: m.repo.clone(),
        plan_file: Some(b.plan_file.display().to_string()),
        out: Some(out.clone()),
        root_pubs: None,
        stats: None,
        fetch: true,
        now: now_ms(),
        log: quiet(),
    })
    .unwrap();
    let mut names: Vec<&str> = f.new_versions.iter().map(|(n, _)| n.as_str()).collect();
    names.sort();
    assert_eq!(names, ["memo", "reader"]);

    let index: Value = serde_json::from_str(&fs::read_to_string(out.join("index.json")).unwrap()).unwrap();
    let pkg = |name: &str| index["packages"].as_array().unwrap().iter().find(|p| p["name"] == name).cloned().unwrap();
    let memo = pkg("memo");
    let cli = cli();
    let printed = cli.permissions(&m.repo.join("plugins/memo")).unwrap();
    // Byte for byte what the CLI prints: the host recomputes it and compares the whole object.
    assert_eq!(memo["permissions"].to_string(), printed.to_string());
    assert_eq!(memo["permissions"].as_object().unwrap().keys().collect::<Vec<_>>(), PERMISSION_KEYS);
    assert_eq!(memo["permissions"]["store"], json!({ "quotaBytes": STORE_DEFAULT_QUOTA_BYTES }));
    assert_eq!(memo["permissions"]["host"], json!(["store:read", "store:write"]));
    assert!(permissions_problems(&memo["permissions"]).is_empty());
    // A plugin without a store prints null.
    let reader = pkg("reader");
    assert_eq!(reader["permissions"]["store"], Value::Null);
    assert_eq!(reader["permissions"].to_string(), cli.permissions(&m.repo.join("plugins/reader")).unwrap().to_string());

    // The host side accepts the index, and published.json keeps the same object.
    assert_eq!(cli.verify_index(&out.join("index.json"), &[m.secrets.join("signing.pub")]).unwrap()["valid"], true);
    let published: Value = serde_json::from_str(&fs::read_to_string(m.repo.join("published.json")).unwrap()).unwrap();
    validate_published(&published).unwrap();
    assert_eq!(published["memo"]["1.0.0"]["permissions"].to_string(), printed.to_string());
}

/// The `test` job's smoke run: the server starts in the sandbox and offers
/// every tool its manifest declares, or the job fails.
#[test]
fn the_test_job_starts_a_plugins_server_and_fails_when_a_declared_tool_is_missing() {
    let m = Market::new("octipus-smoke");
    let run = |plugin: &str| {
        let mut lines = Vec::new();
        let t = test_commits(&m.repo, "HEAD", "HEAD", &[plugin.to_string()], &mut |l| lines.push(l.to_string())).unwrap();
        (t.failed, lines.join("\n"))
    };
    let (failed, log) = run("reader");
    assert!(failed.is_empty(), "{log}");
    assert_match!(log, "4 tools listed");

    let server = m.repo.join("plugins/reader/server.py");
    let good = fs::read_to_string(&server).unwrap();
    let one_short = good.replace(r#"manifest["tools"].items()]"#, r#"manifest["tools"].items() if n != "save_note"]"#);
    assert_ne!(one_short, good);
    fs::write(&server, one_short).unwrap();
    m.commit_all("Offer one tool fewer than declared");
    let (failed, log) = run("reader");
    assert_eq!(failed, ["reader"]);
    assert_match!(log, "tools/list does not offer the declared save_note");

    fs::write(&server, "raise SystemExit(3)\n").unwrap();
    m.commit_all("A server that does not start");
    let (failed, log) = run("reader");
    assert_eq!(failed, ["reader"]);
    assert_match!(log, r"the server exited \(code 3\) before answering");
}
