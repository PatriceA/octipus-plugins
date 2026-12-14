//! Port of tests/release-batch.e2e.test.mjs: the batch review of a signing session.
mod common;

use common::market::{cp_r, Market};
use serde_json::Value;
use std::fs;
use store::cmd::build::build;
use store::cmd::publish::{publish_build, BuildOpts, Built};
use store::cmd::sign::{sign, SignOpts};

fn quiet() -> &'static mut dyn FnMut(&str) {
    Box::leak(Box::new(|_: &str| {}))
}

fn prepared(prefix: &str, two: bool) -> (Market, Built) {
    let m = Market::new(prefix);
    if two {
        let target = m.repo.join("plugins/second-reader");
        cp_r(&m.repo.join("plugins/reader"), &target);
        let p = target.join("octipus-plugin.json");
        let mut manifest: Value = serde_json::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        manifest["name"] = "second-reader".into();
        fs::write(&p, manifest.to_string()).unwrap();
        m.commit_all("Add second package");
    }
    m.serve_record(&build(&m.repo, &m.tmp.join("ci")).unwrap(), None);
    let mut bo = BuildOpts::new(m.repo.clone(), quiet());
    bo.out = Some(m.tmp.join("release"));
    bo.keys_from = m.keys_file.display().to_string();
    bo.gh = m.gh.display().to_string();
    bo.no_previous_index = true;
    let plan = publish_build(bo).unwrap();
    (m, plan)
}

fn opts<'a>(m: &Market, plan: &Built, confirm: &'a mut dyn FnMut(&Value) -> bool) -> SignOpts<'a> {
    let mut so = SignOpts::new(m.repo.clone(), plan.plan_file.display().to_string(), quiet());
    so.key = Some(m.signing_key.display().to_string());
    so.root_pubs = vec![m.root_pub.display().to_string()];
    so.passphrase_file = Some(m.pass_file.display().to_string());
    so.keys_from = m.keys_file.display().to_string();
    so.gh = m.gh.display().to_string();
    so.no_previous_index = true;
    so.batch = true;
    so.yes = false;
    so.confirm_batch = Some(confirm);
    so
}

#[test]
fn batch_review_can_cancel_without_signing_then_approve_packages_and_index_once_on_retry() {
    let (m, plan) = prepared("publisher-batch", false);
    let mut approvals = 0;
    let mut no = |_: &Value| {
        approvals += 1;
        false
    };
    let e = sign(opts(&m, &plan, &mut no)).err().expect("cancelled");
    assert!(format!("{e:#}").contains("cancelled"), "{e:#}");
    assert_eq!(approvals, 1);
    let dir = plan.plan_file.parent().unwrap();
    assert!(!dir.join("signed/index.json.sig").exists());
    let mut yes = |_: &Value| {
        approvals += 1;
        true
    };
    let mut so = opts(&m, &plan, &mut yes);
    so.retry = true;
    let result = sign(so).unwrap();
    assert_eq!(approvals, 2);
    assert_eq!(result.records.len(), 1);
    assert!(result.out.join("index.json.sig").exists());
}

#[test]
fn a_later_package_failing_validation_prevents_every_signature_and_the_batch_approval() {
    let (m, plan) = prepared("publisher-invalid-batch", true);
    let doc: Value = serde_json::from_str(&fs::read_to_string(&plan.plan_file).unwrap()).unwrap();
    assert_eq!(doc["packages"].as_array().unwrap().len(), 2);
    let dir = plan.plan_file.parent().unwrap();
    fs::write(dir.join(doc["packages"][1]["tarball"].as_str().unwrap()), "invalid bytes").unwrap();
    let mut asked = false;
    let mut ask = |_: &Value| {
        asked = true;
        true
    };
    let e = sign(opts(&m, &plan, &mut ask)).err().expect("refused");
    assert!(format!("{e:#}").contains("not the tarball"), "{e:#}");
    assert!(!asked);
    let dl = dir.join("signed/dl");
    assert_eq!(if dl.exists() { fs::read_dir(&dl).unwrap().count() } else { 0 }, 0);
}
