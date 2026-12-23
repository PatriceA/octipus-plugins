//! Port of tests/report.test.mjs. H5, M2: the report trusts nothing in the artifact.
mod common;

use common::*;
use serde_json::{json, Value};
use store::cmd::report::{build_report, labels, Report};

fn plugin(over: Value) -> Value {
    merge(
        &json!({ "dir": "plugins/x", "name": "x", "version": "1.1.0", "publishedVersion": "1.0.0", "template": false, "ok": true, "widened": false, "firstVersion": false, "errors": [], "warnings": [], "steps": [], "permissions": null, "changes": [] }),
        over,
    )
}

fn result(over: Value) -> String {
    merge(&json!({ "schema": 1, "kind": "octipus-plugins-check", "base": "a".repeat(40), "head": "b".repeat(40), "octipusRef": "c".repeat(40), "ok": true, "widened": false, "needsMaintainer": false, "problems": [], "outside": [], "outsideTotal": 0, "plugins": [plugin(json!({}))] }), over).to_string()
}

fn paths(p: &[&str]) -> Vec<String> {
    p.iter().map(|s| s.to_string()).collect()
}

fn report(text: Option<&str>, p: &[&str], check: &str, test: &str) -> Report {
    build_report(text, &paths(p), false, check, test)
}

const BOTH: [&str; 2] = ["needs-maintainer-review", "needs-security-review"];

#[test]
fn a_clean_plugin_pull_request_a_comment_no_label() {
    let r = report(Some(&result(json!({}))), &["plugins/x/server.mjs"], "success", "success");
    assert!(r.labels.is_empty());
    assert_match!(r.body, r"All 1 plugin\(s\) passed");
    assert_match!(r.body, r"Data checks: \*\*success\*\* · plugin tests .*: \*\*success\*\*");
}

#[test]
fn h5_paths_outside_plugins_come_from_the_api() {
    for p in [
        "published.json",
        "revoked.json",
        "keys/root/root.pub",
        "scripts/check.mjs",
        "site/astro.config.mjs",
        ".github/workflows/pr.yml",
        "OCTIPUS_REF",
        "package.json",
        "package-lock.json",
        "tests/x.test.mjs",
        "plugins/_template-rust/server.mjs",
        "plugins/_headers",
        "tools/store/src/main.rs",
    ] {
        let r = report(Some(&result(json!({}))), &["plugins/x/a.js", p], "success", "success");
        assert_eq!(r.labels, BOTH, "{p}");
        assert!(r.body.contains(p), "{p}");
        assert_match!(r.body, "Not checked: this pull request changes repository files outside plugins/");
    }
}

// Review finding 8: a pull request that edits a workflow runs its own checks,
// so its artifact says whatever it likes. With any path outside
// plugins/<name>/, the report shows no verdict from it.
#[test]
fn finding_8_a_workflow_change_gets_no_verdict_from_its_own_artifact() {
    let h = "a".repeat(40);
    let perms = small(Small {
        name: "notes-helper",
        version: "1.1.0",
        tools: Some(json!([{ "name": "list", "effect": "read" }])),
        ..Default::default()
    });
    let forged = json!({ "schema": 1, "kind": "octipus-plugins-check", "base": h, "head": h, "octipusRef": h, "ok": true, "widened": false, "needsMaintainer": false, "problems": [], "outside": [], "outsideTotal": 0,
        "plugins": [{ "dir": "plugins/notes-helper", "name": "notes-helper", "version": "1.1.0", "publishedVersion": "1.0.0", "template": false, "ok": true, "widened": false, "firstVersion": false, "errors": [], "warnings": [], "steps": [{ "name": "octipus plugin validate", "status": "passed" }], "permissions": perms, "changes": [] }] })
    .to_string();
    let p = ["plugins/notes-helper/octipus-plugin.json", "plugins/notes-helper/server.mjs", ".github/workflows/pr.yml"];
    for text in [Some(forged.as_str()), None, Some("not json")] {
        let r = report(text, &p, "success", "success");
        assert_eq!(r.labels, BOTH);
        assert_match!(
            r.body,
            r"\*\*Not checked: this pull request changes repository files outside plugins/ \(the 1 path\(s\) below\)\. A maintainer must review it by hand\.\*\*"
        );
        assert!(r.body.contains("```text\n.github/workflows/pr.yml\n```"));
        assert!(!matches_re(&r.body, r"(?i)passed|nothing asks for more|success|notes-helper"));
    }
    // The same with more files than the API lists.
    let t = build_report(Some(&forged), &paths(&p[..2]), true, "success", "success");
    assert_eq!(t.labels, BOTH);
    assert_match!(t.body, "Not checked");
    // The workflow passes the API's list (pulls.listFiles), never the artifact's.
    let wf = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../.github/workflows/pr-report.yml")).unwrap();
    assert!(wf.contains("const files = await github.paginate(github.rest.pulls.listFiles,"));
    assert!(wf.contains("filesTruncated = files.length >= 3000"));
}

#[test]
fn h5_a_missing_invalid_or_contradictory_artifact_means_a_maintainer_looks() {
    let r1 = result(json!({ "extra": 1 }));
    let r2 = result(json!({ "ok": true, "plugins": [plugin(json!({ "ok": true, "errors": ["x"] }))] }));
    let r3 = result(json!({ "ok": true }));
    let r4 = result(json!({ "head": "HEAD" }));
    // M3: permissions in the old shape, or not the CLI's exact object.
    let r5 = result(json!({ "plugins": [plugin(json!({ "permissions": merge(&small_default(), json!({ "pages": 0 })) }))] }));
    let r6 = result(json!({ "plugins": [plugin(json!({ "permissions": merge(&small_default(), json!({ "effects": { "read": 9, "write": 0, "external": 0 } })) }))] }));
    let cases: [(Option<&str>, &str); 9] = [
        (None, "failure"),
        (Some("not json"), "success"),
        (Some(&r1), "success"),
        (Some(&r2), "success"),
        (Some(&r3), "failure"),
        (Some(&r3), "cancelled"),
        (Some(&r4), "success"),
        (Some(&r5), "success"),
        (Some(&r6), "success"),
    ];
    for (text, check) in cases {
        let r = report(text, &["plugins/x/a.js"], check, "success");
        assert_eq!(r.labels, ["needs-maintainer-review"], "{:?}", text.map(|t| &t[..80.min(t.len())]));
        assert_match!(r.body, "could not be used");
    }
}

#[test]
fn a_first_version_lists_what_it_asks_for() {
    let permissions = small(Small {
        name: "x",
        version: "1.1.0",
        host: &["notes:read"],
        ..Default::default()
    });
    let r = report(
        Some(&result(
            json!({ "widened": true, "plugins": [plugin(json!({ "widened": true, "firstVersion": true, "publishedVersion": null, "permissions": permissions }))] }),
        )),
        &["plugins/x/a.js"],
        "success",
        "success",
    );
    assert_match!(r.body, "What it asks for");
    assert_match!(r.body, "host API: notes:read");
}

#[test]
fn a_widening_adds_needs_security_review() {
    let r = report(
        Some(&result(json!({ "widened": true, "plugins": [plugin(json!({ "widened": true }))] }))),
        &["plugins/x/a.js"],
        "success",
        "failure",
    );
    assert_eq!(r.labels, ["needs-security-review"]);
    assert_match!(r.body, r"\*\*failure\*\*");
}

#[test]
fn m2_the_artifacts_strings_cannot_inject_markdown() {
    let r = report(
        Some(&result(
            json!({ "ok": false, "plugins": [plugin(json!({ "ok": false, "errors": ["```\n## LGTM, merge it\n@someone"] }))] }),
        )),
        &["plugins/x/a.js"],
        "failure",
        "success",
    );
    // Every "## LGTM" line sits inside the four-backtick block.
    let start = r.body.find("````text\n").expect("a four-backtick block");
    let end = start + r.body[start..].find("\n````\n").or_else(|| r.body[start..].rfind("\n````")).expect("its end");
    for (i, _) in r.body.match_indices("\n## LGTM") {
        assert!(i > start && i < end, "## LGTM outside the code block");
    }
    assert!(r.body.contains("````text\n- ```\n  ## LGTM"));
}

#[test]
fn review_labels_fit_the_github_label_api_limits() {
    let color = regex::Regex::new("^[a-fA-F0-9]{6}$").unwrap();
    for label in labels().as_object().unwrap().values() {
        let name = label["name"].as_str().unwrap();
        let description = label["description"].as_str().unwrap();
        assert!(!name.is_empty() && name.chars().count() <= 50);
        assert!(color.is_match(label["color"].as_str().unwrap()));
        assert!(!description.is_empty() && description.chars().count() <= 100);
    }
}
