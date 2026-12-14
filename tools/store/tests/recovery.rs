//! Ports of tests/signing-recovery.test.mjs and scripts/release.test.mjs.
mod common;

use anyhow::{anyhow, Result};
use common::*;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use store::cmd::release::{artifact_hashes, is_publication_commit, run_release, validate_config, verify_artifacts, write_state, Operations};
use store::cmd::sign::{acquire_signing_lock, prepare_signing_output};
use store::util::sha256_hex;

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

fn quiet() -> impl FnMut(&str) {
    |_: &str| {}
}

#[test]
fn fresh_signing_creates_its_output_directory() {
    let t = Tmp::new("octipus-sign-recovery-test-");
    assert_eq!(prepare_signing_output(&t.0, false, &mut quiet()).unwrap(), t.join("signed"));
    assert_eq!(names(&t.join("signed")), ["dl"]);
}

#[test]
fn interrupted_signing_needs_explicit_retry_and_preserves_earlier_output() {
    let t = Tmp::new("octipus-sign-recovery-test-");
    let out = prepare_signing_output(&t.0, false, &mut quiet()).unwrap();
    fs::write(out.join("dl/partial.tar.gz"), "partial signed package").unwrap();
    assert_match!(err(prepare_signing_output(&t.0, false, &mut quiet())), "incomplete.*--retry");
    assert_eq!(fs::read_to_string(out.join("dl/partial.tar.gz")).unwrap(), "partial signed package");
    let mut logs = vec![];
    prepare_signing_output(&t.0, true, &mut |m: &str| logs.push(m.to_string())).unwrap();
    let archive = names(&t.0).into_iter().find(|p| p.starts_with("signing-recovery-")).unwrap();
    assert_eq!(fs::read_to_string(t.0.join(archive).join("signed/dl/partial.tar.gz")).unwrap(), "partial signed package");
    assert!(names(&out.join("dl")).is_empty());
    assert_match!(logs.join("\n"), "All verification and confirmations will run again");
    prepare_signing_output(&t.0, true, &mut quiet()).unwrap();
    assert_eq!(names(&t.0).iter().filter(|p| p.starts_with("signing-recovery-")).count(), 2);
}

#[test]
fn completed_signing_cannot_be_replaced_including_with_retry() {
    let t = Tmp::new("octipus-sign-recovery-test-");
    let out = prepare_signing_output(&t.0, false, &mut quiet()).unwrap();
    fs::write(out.join("signed.json"), "completed receipt").unwrap();
    for retry in [false, true] {
        assert_match!(err(prepare_signing_output(&t.0, retry, &mut quiet())), "already complete.*publish finish");
    }
    assert_eq!(fs::read_to_string(out.join("signed.json")).unwrap(), "completed receipt");
    assert_eq!(names(&t.0), ["signed"]);
}

#[test]
fn symlink_output_is_refused_and_never_followed_or_moved() {
    let t = Tmp::new("octipus-sign-recovery-test-");
    let other = Tmp::new("octipus-sign-recovery-test-");
    fs::write(other.join("keep"), "untouched").unwrap();
    symlink(&other.0, t.join("signed")).unwrap();
    assert_match!(err(prepare_signing_output(&t.0, true, &mut quiet())), "not a regular directory");
    assert_eq!(fs::read_to_string(other.join("keep")).unwrap(), "untouched");
    assert_eq!(names(&t.0), ["signed"]);
}

#[test]
fn a_live_signer_blocks_a_concurrent_retry_an_exited_signer_does_not() {
    let t = Tmp::new("octipus-sign-recovery-test-");
    // Another signer: a live process owning a marker, as acquire_signing_lock names it.
    let mut child = std::process::Command::new("sleep").arg("60").spawn().unwrap();
    let marker = t.join(&format!("signing-active-{}-abc123", child.id()));
    fs::create_dir(&marker).unwrap();
    let out = prepare_signing_output(&t.0, false, &mut quiet()).unwrap();
    fs::write(out.join("partial"), "keep").unwrap();
    assert_match!(err(acquire_signing_lock(&t.0, &mut quiet())), "Another signing process.*active");
    assert_eq!(fs::read_to_string(out.join("partial")).unwrap(), "keep");
    child.kill().unwrap();
    child.wait().unwrap();
    let mut logs = vec![];
    let lock = acquire_signing_lock(&t.0, &mut |m: &str| logs.push(m.to_string())).unwrap();
    assert_match!(logs.join("\n"), "Ignoring stale signing marker");
    assert!(marker.exists(), "the stale marker is preserved");
    assert_match!(err(acquire_signing_lock(&t.0, &mut quiet())), "Another signing process");
    prepare_signing_output(&t.0, true, &mut quiet()).unwrap();
    drop(lock);
    drop(acquire_signing_lock(&t.0, &mut quiet()).unwrap());
}

// ---- release ----

const PHASES: [&str; 6] = ["prepare", "sign", "finish", "deploy", "record", "verify"];

#[derive(Default)]
struct Ops {
    events: Vec<String>,
    reconcile: Option<fn(&str) -> Result<bool>>,
    fail: Option<(&'static str, &'static str)>,
}

impl Operations for Ops {
    fn verify_completed(&mut self, phase: &str, _: &mut Value) -> Result<()> {
        self.events.push(format!("verify:{phase}"));
        Ok(())
    }
    fn reconcile(&mut self, phase: &str, _: &mut Value) -> Result<bool> {
        match self.reconcile {
            Some(f) => {
                self.events.push(format!("inspect:{phase}"));
                f(phase)
            }
            None => Ok(false),
        }
    }
    fn run(&mut self, phase: &str, _: &mut Value) -> Result<()> {
        if let Some((p, msg)) = self.fail.filter(|(p, _)| *p == phase) {
            let _ = p;
            return Err(anyhow!(msg));
        }
        self.events.push(phase.into());
        Ok(())
    }
}

#[test]
fn lost_publication_response_is_reconciled_without_a_second_deployment() {
    let mut state = json!({ "completed": ["prepare", "sign", "finish"], "active": "deploy" });
    let mut ops = Ops {
        reconcile: Some(|p| Ok(p == "deploy")),
        ..Default::default()
    };
    run_release(&mut state, &mut ops, &mut |_| Ok(())).unwrap();
    assert_eq!(ops.events, ["verify:prepare", "verify:sign", "verify:finish", "inspect:deploy", "record", "verify"]);
    assert_eq!(state["completed"], json!(PHASES));
}

#[test]
fn failure_keeps_a_durable_stage_and_resumes_only_remaining_work() {
    let t = Tmp::new("release-recovery-");
    let path = t.join("release.json");
    let mut state = json!({ "completed": [], "active": null });
    let mut ops = Ops {
        fail: Some(("sign", "Wrong passphrase")),
        ..Default::default()
    };
    assert_match!(err(run_release(&mut state, &mut ops, &mut |s| write_state(&path, s))), "Wrong passphrase");
    let mut saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["completed"], json!(["prepare"]));
    assert_eq!(saved["active"], "sign");
    let mut again = Ops::default();
    run_release(&mut saved, &mut again, &mut |s| write_state(&path, s)).unwrap();
    let all: Vec<&String> = ops.events.iter().chain(&again.events).filter(|e| *e == "prepare").collect();
    assert_eq!(all.len(), 1);
    let done: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert!(done["finishedAt"].is_string());
}

#[test]
fn edited_release_output_is_refused_before_deployment() {
    let t = Tmp::new("release-artifacts-");
    fs::write(t.join("index.json"), "signed bytes").unwrap();
    let hashes = serde_json::to_value(artifact_hashes(&t.0).unwrap()).unwrap();
    verify_artifacts(&t.0, &hashes).unwrap();
    fs::write(t.join("index.json"), "changed").unwrap();
    assert_match!(err(verify_artifacts(&t.0, &hashes)), "changed");
}

#[test]
fn publisher_destination_cannot_inject_a_remote_shell_or_target_root() {
    let base = json!({ "schema": 1, "rootPub": "/private/root.pub", "key": "/private/signing.key" });
    let with = |host: &str, dir: &str| merge(&base, json!({ "deploy": { "host": host, "directory": dir, "publicUrl": "https://example.com" } }));
    assert!(validate_config(&with("host;bad", "/var/www/site")).is_err());
    assert!(validate_config(&with("host", "/")).is_err());
    assert!(validate_config(&with("host", "/var/www/../site")).is_err());
    validate_config(&with("user@host", "/var/www/site")).unwrap();
}

#[test]
fn an_unreachable_verification_target_cannot_turn_an_unknown_deployment_into_a_replay() {
    let mut state = json!({ "completed": ["prepare", "sign", "finish"], "active": "deploy" });
    let mut ops = Ops {
        reconcile: Some(|_| Err(anyhow!("Target unreachable"))),
        ..Default::default()
    };
    assert_match!(err(run_release(&mut state, &mut ops, &mut |_| Ok(()))), "Target unreachable");
    assert_eq!(state["active"], "deploy");
    assert_eq!(state["error"]["phase"], "deploy");
    assert!(!ops.events.iter().any(|e| e == "deploy"));
}

#[test]
fn an_unjournaled_publication_commit_needs_parent_single_path_and_exact_record() {
    let bytes = br#"{"released":true}"#;
    let state = json!({ "commit": "a".repeat(40), "publishedHash": sha256_hex(bytes) });
    let commit = "a".repeat(40);
    assert!(is_publication_commit(&state, &commit, "published.json", bytes));
    assert!(!is_publication_commit(&state, &"b".repeat(40), "published.json", bytes));
    assert!(!is_publication_commit(&state, &commit, "published.json\nother.js", bytes));
    assert!(!is_publication_commit(&state, &commit, "published.json", b"different"));
}
