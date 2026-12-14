//! Port of tests/keys.test.mjs. keys.json: built from keys/, signed by the
//! root key, verified with the root keys only; versions only go up,
//! revocations only grow (M5). Needs the pinned Octipus CLI (see common/market.rs).
mod common;

use anyhow::Result;
use base64::Engine;
use common::market::{market, store_bin, Market, PASS};
use common::*;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use store::cmd::keys::{build_keys_doc, diff_keys, expires_days, keys_session, sign_keys_doc, KeysOpts, KEYS_EXPIRES_DAYS};
use store::trust::{check_keys_doc, fingerprint, verify_keys_json};
use store::util::{now_ms, parse_iso};

fn m() -> std::sync::MutexGuard<'static, Market> {
    market("keys-test")
}

fn read(p: &Path) -> Vec<u8> {
    fs::read(p).unwrap()
}

fn sig_of(p: &Path) -> String {
    fs::read_to_string(format!("{}.sig", p.display())).unwrap()
}

fn key_id(m: &Market, name: &str) -> String {
    fingerprint(&fs::read_to_string(m.secrets.join(name)).unwrap()).unwrap().key_id
}

fn endorse(m: &Market, v: Value) {
    fs::write(m.repo.join("keys/endorsements.json"), v.to_string()).unwrap();
}

fn doc(m: &Market) -> Value {
    build_keys_doc(&m.repo, None, now_ms(), KEYS_EXPIRES_DAYS, &[]).unwrap()
}

#[test]
fn keys_json_verifies_with_the_root_key_only_over_its_exact_bytes() {
    let mut m = m();
    let bytes = read(&m.keys_file);
    let sig = sig_of(&m.keys_file);
    let root = [m.root_pem()];
    let v = verify_keys_json(&bytes, &sig, &root, now_ms()).unwrap();
    assert_eq!(v.doc["version"], 1);
    assert_eq!(v.endorsed.iter().map(|k| k["keyId"].clone()).collect::<Vec<_>>(), [json!(key_id(&m, "signing.pub"))]);
    assert_match!(err(verify_keys_json(&[bytes.as_slice(), b" "].concat(), &sig, &root, now_ms())), "does not verify");
    assert_match!(
        err(verify_keys_json(&bytes, &sig, &[fs::read_to_string(m.secrets.join("signing.pub")).unwrap()], now_ms())),
        "none of the root keys"
    );
    let mut d: Value = serde_json::from_slice(&bytes).unwrap();
    d["signingKeys"][0]["notAfter"] = json!("2020-01-01T00:00:00Z");
    let expired = m.tmp.join("expired.json");
    m.write_keys(&d, Some(&expired));
    assert!(verify_keys_json(&read(&expired), &sig_of(&expired), &root, now_ms()).unwrap().endorsed.is_empty());
}

// Review finding 7: Octipus requires `expires` on keys.json, at most 90 days after generatedAt.
#[test]
fn keys_json_expires_60_days_after_never_more_than_90() {
    let mut m = m();
    let now = parse_iso("2026-11-10T12:00:00Z").unwrap();
    let d = build_keys_doc(&m.repo, None, now, KEYS_EXPIRES_DAYS, &[]).unwrap();
    assert_eq!(
        d.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["schema", "version", "generatedAt", "expires", "signingKeys", "revokedKeys"]
    );
    assert_eq!(d["expires"], "2027-01-09T12:00:00Z");
    assert_eq!(build_keys_doc(&m.repo, None, now, 7, &[]).unwrap()["expires"], "2026-11-17T12:00:00Z");
    assert_eq!(build_keys_doc(&m.repo, None, now, 90, &[]).unwrap()["expires"], "2027-02-08T12:00:00Z");
    assert_match!(err(build_keys_doc(&m.repo, None, now, 91, &[])), "over the 90 days");
    assert_eq!(expires_days(None).unwrap(), 60);
    assert_eq!(expires_days(Some("30")).unwrap(), 30);
    for bad in ["0", "-1", "1.5", "x"] {
        assert_match!(err(expires_days(Some(bad))), "--expires-days");
    }
    assert_match!(err(expires_days(Some("91"))), "over the 90 days");
    let target = m.tmp.join("expiring.json");
    let file = m.write_keys(&d, Some(&target));
    let (bytes, sig, root) = (read(&file), sig_of(&file), [m.root_pem()]);
    assert_eq!(verify_keys_json(&bytes, &sig, &root, now).unwrap().doc["expires"], "2027-01-09T12:00:00Z");
    assert_match!(
        err(verify_keys_json(&bytes, &sig, &root, parse_iso("2027-01-09T12:00:00Z").unwrap())),
        "expired at 2027-01-09T12:00:00Z"
    );
    // The previous keys.json is read whatever its age (0), to chain the versions.
    assert_eq!(verify_keys_json(&bytes, &sig, &root, 0).unwrap().doc["version"], 1);
    assert_match!(err(check_keys_doc(&merge(&d, json!({ "expires": d["generatedAt"] })))), "after generatedAt");
    assert_match!(err(check_keys_doc(&merge(&d, json!({ "expires": "2027-05-09" })))), "expires is required");
    assert_match!(err(check_keys_doc(&merge(&d, json!({ "expires": "2027-02-08T12:00:01Z" })))), "more than 90 days");
    assert_match!(err(check_keys_doc(&without(&d, "expires"))), "exactly schema, version, generatedAt, expires");
    // --no-expires is gone.
    let r = run_keys(
        &[
            "build",
            "--first",
            "--no-expires",
            "--root-pub",
            &m.root_pub.display().to_string(),
            "--out",
            &m.tmp.join("nx.json").display().to_string(),
        ],
        &[],
    );
    assert_ne!(r.status.code(), Some(0));
    assert_match!(String::from_utf8_lossy(&r.stderr), "no-expires");
}

#[test]
fn versions_go_up_revocations_are_never_dropped() {
    let m = m();
    let v1 = doc(&m);
    let signing_id = v1["signingKeys"][0]["keyId"].as_str().unwrap().to_string();
    let lost = format!("ed25519:{}", "ab".repeat(32));
    endorse(&m, json!({ "signingKeys": [{ "file": "signing/signing.pub" }], "revokedKeys": [{ "keyId": lost, "reason": "lost" }] }));
    let v2 = build_keys_doc(&m.repo, Some(&v1), now_ms(), KEYS_EXPIRES_DAYS, &[]).unwrap();
    assert_eq!(v2["version"], 2);
    assert_eq!(v2["revokedKeys"].as_array().unwrap().len(), 1);
    endorse(&m, json!({ "signingKeys": [{ "file": "signing/signing.pub" }], "revokedKeys": [] }));
    assert_match!(err(build_keys_doc(&m.repo, Some(&v2), now_ms(), KEYS_EXPIRES_DAYS, &[])), "never undone");
    endorse(
        &m,
        json!({ "signingKeys": [{ "file": "signing/signing.pub" }], "revokedKeys": [{ "keyId": signing_id, "reason": "x" }] }),
    );
    assert_match!(err(build_keys_doc(&m.repo, None, now_ms(), KEYS_EXPIRES_DAYS, &[])), "both a signing key and revoked");
    endorse(&m, json!({ "signingKeys": [{ "file": "../root/root.pub" }], "revokedKeys": [] }));
    assert_match!(err(build_keys_doc(&m.repo, None, now_ms(), KEYS_EXPIRES_DAYS, &[])), "safe relative path");
    // Restore the committed file byte for byte.
    m.g(&["checkout", "--", "keys/endorsements.json"]);
}

#[test]
fn keys_json_is_signed_through_the_pinned_cli_never_with_a_key_inside_the_repository() {
    let m = m();
    let d = doc(&m);
    let root = [m.root_pem()];
    let key = m.secrets.join("root.key").display().to_string();
    let r = sign_keys_doc(&m.repo, &m.repo, &d, Some(&key), PASS, &m.tmp.join("k1"), &root, now_ms()).unwrap();
    assert_eq!(r.doc["version"], 1);
    let inside = m.repo.join("keys/root/root.pub").display().to_string();
    assert_match!(
        err(sign_keys_doc(&m.repo, &m.repo, &d, Some(&inside), PASS, &m.tmp.join("k2"), &root, now_ms())),
        "inside the repository"
    );
    // OCTI_CLI: tests/octi_cli_env.rs (an environment variable is process-wide).
}

#[test]
fn keys_sign_with_a_cli_that_has_sign_keys_the_wrong_root_does_not_verify() {
    let mut m = m();
    let d = doc(&m);
    let target = m.tmp.join("again.json");
    let file = m.write_keys(&d, Some(&target));
    let v = verify_keys_json(&read(&file), &sig_of(&file), &[m.root_pem()], now_ms()).unwrap();
    assert_eq!(v.doc["version"], d["version"]);
    assert_match!(
        err(verify_keys_json(&read(&file), &sig_of(&file), &[fs::read_to_string(m.secrets.join("rogue.pub")).unwrap()], now_ms())),
        "none of the root keys"
    );
}

/// An unencrypted ed25519 PKCS#8 PEM (the shape `openssl genpkey` writes).
fn plain_key_pem() -> String {
    let mut der = hex_bytes("302e020100300506032b657004220420");
    der.extend([7u8; 32]);
    format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", base64::engine::general_purpose::STANDARD.encode(der))
}

fn hex_bytes(h: &str) -> Vec<u8> {
    (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap()).collect()
}

// Review finding 6: the root key session shows what changes against the
// published keys.json, has each added key id typed, takes the root keys
// only from outside the repository, and runs only from a clean main equal to
// origin/main, with the pinned CLI and an encrypted root key.
#[test]
fn finding_6_keys_sign_shows_the_diff_has_ids_typed_and_refuses_what_it_cannot_trust() {
    let m = m();
    let saved = m.g(&["rev-parse", "HEAD"]);
    let prev_file = m.keys_file.clone();
    let prev_doc: Value = serde_json::from_slice(&read(&prev_file)).unwrap();
    fs::copy(m.secrets.join("rogue.pub"), m.repo.join("keys/signing/second.pub")).unwrap();
    fs::write(m.repo.join("keys/endorsements.json"), serde_json::to_string_pretty(&json!({ "signingKeys": [{ "file": "signing/signing.pub" }, { "file": "signing/second.pub", "notAfter": "2027-12-31T00:00:00Z" }], "revokedKeys": [{ "keyId": format!("ed25519:{}", "ab".repeat(32)), "reason": "lost laptop" }] })).unwrap()).unwrap();
    m.commit_all("Endorse a second signing key");
    let added = key_id(&m, "rogue.pub");
    let mut n = 0;
    struct Ran {
        r: Result<store::cmd::keys::SignedKeys>,
        logs: String,
        prompts: Vec<String>,
    }
    let mut session = |root_pubs: Option<Vec<String>>, key: Option<String>, answers: Option<Vec<String>>| -> Ran {
        n += 1;
        let mut logs = vec![];
        let mut prompts = vec![];
        let mut answers = answers.unwrap_or_else(|| vec![added.clone(), "sign keys.json v2".into()]).into_iter();
        let mut ask = |q: &str| -> Result<String> {
            prompts.push(q.to_string());
            Ok(answers.next().unwrap_or_default())
        };
        let mut log = |x: &str| logs.push(x.to_string());
        let r = keys_session(KeysOpts {
            repo: m.repo.clone(),
            root_pubs: root_pubs.unwrap_or_else(|| vec![m.root_pub.display().to_string()]),
            key: Some(key.unwrap_or_else(|| m.secrets.join("root.key").display().to_string())),
            first: false,
            previous: Some(prev_file.display().to_string()),
            passphrase: Some(PASS.into()),
            out_dir: m.tmp.join(&format!("session-{n}")),
            expires_in_days: KEYS_EXPIRES_DAYS,
            ask: &mut ask,
            fetch: true,
            now: now_ms(),
            log: &mut log,
        });
        Ran { r, logs: logs.join("\n"), prompts }
    };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // The diff, against the published keys.json.
        let next = build_keys_doc(&m.repo, Some(&prev_doc), now_ms(), KEYS_EXPIRES_DAYS, &[]).unwrap();
        let d = diff_keys(Some(&prev_doc), &next);
        assert_eq!(d.added.iter().map(|k| k["keyId"].clone()).collect::<Vec<_>>(), [json!(added)]);
        assert!(d.removed.is_empty());
        assert_eq!(d.revoked.iter().map(|r| r["reason"].clone()).collect::<Vec<_>>(), [json!("lost laptop")]);

        // The root keys come from --root-pub, outside the repository; never keys/root/.
        assert_match!(err(session(Some(vec![]), None, None).r), "--root-pub <file> is required");
        assert_match!(
            err(session(Some(vec![m.repo.join("keys/root/root.pub").display().to_string()]), None, None).r),
            "--root-pub .* is inside the repository"
        );
        // Each added key id is typed (the last hex digit changed, never to itself).
        let mistyped = format!("{}{}", &added[..added.len() - 1], if added.ends_with('0') { '1' } else { '0' });
        assert_ne!(mistyped, added);
        let wrong = session(None, None, Some(vec![mistyped, "sign keys.json v2".into()]));
        assert_match!(err(wrong.r), "not confirmed: .* is not ed25519:");
        assert_match!(
            wrong.logs,
            &format!(r"Signing keys ADDED \(1\):\n  \+ {added} \(keys/signing/second\.pub\), notAfter 2027-12-31T00:00:00Z")
        );
        assert_match!(wrong.logs, r"Signing keys REMOVED \(0\)");
        assert_match!(wrong.logs, r"Revocations ADDED \(1\):\n  ! ed25519:(ab){32}: lost laptop");
        assert_match!(wrong.logs, r"keys\.json v1 \(the published one\) → v2");
        assert_match!(err(session(None, None, Some(vec![added.clone(), "yes".into()])).r), r"not confirmed: keys\.json is not signed");
        // An encrypted root key only.
        let plain = m.secrets.join("plain.key");
        fs::write(&plain, plain_key_pem()).unwrap();
        fs::set_permissions(&plain, fs::Permissions::from_mode(0o600)).unwrap();
        assert_match!(err(session(None, Some(plain.display().to_string()), None).r), "not an encrypted key");
        // A clean main at origin/main.
        fs::copy(m.secrets.join("signing.pub"), m.repo.join("keys/signing/third.pub")).unwrap();
        assert_match!(err(session(None, None, None).r), "is not clean");
        fs::remove_file(m.repo.join("keys/signing/third.pub")).unwrap();
        m.g(&["commit", "-q", "--allow-empty", "-m", "not pushed"]);
        assert_match!(err(session(None, None, None).r), "is not origin/main");
        m.g(&["reset", "-q", "--hard", "HEAD~1"]);
        assert_eq!(
            fs::read_dir(&m.tmp.0)
                .unwrap()
                .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("session-"))
                .count(),
            0,
            "nothing was signed"
        );

        // Typed and confirmed: signed, and it verifies with the root key.
        let ok = session(None, None, None);
        let r = ok.r.unwrap();
        assert_eq!(ok.prompts, ["Endorse keys/signing/second.pub? Type its key id: ", "Type \"sign keys.json v2\": "]);
        assert_eq!(r.doc["version"], 2);
        let v = verify_keys_json(&read(&r.file), &sig_of(&r.file), &[m.root_pem()], now_ms()).unwrap();
        let mut got: Vec<String> = v.endorsed.iter().map(|k| k["keyId"].as_str().unwrap().to_string()).collect();
        let mut want: Vec<String> = prev_doc["signingKeys"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["keyId"].as_str().unwrap().to_string())
            .chain([added.clone()])
            .collect();
        got.sort();
        want.sort();
        assert_eq!(got, want);
    }));
    m.g(&["reset", "-q", "--hard", &saved]);
    m.g(&["push", "-q", "-f", "origin", "main"]);
    if let Err(e) = outcome {
        std::panic::resume_unwind(e);
    }
}

/// `store keys …`, without npm's variables unless given.
fn run_keys(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut c = Command::new(store_bin());
    c.arg("keys").args(args).env_remove("npm_lifecycle_event").env_remove("npm_execpath");
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().unwrap()
}

#[test]
fn finding_6_keys_refuses_npm_and_never_defaults_the_root_keys() {
    let m = m();
    let kf = m.keys_file.display().to_string();
    let rp = m.root_pub.display().to_string();
    let stderr = |o: Output| String::from_utf8_lossy(&o.stderr).into_owned();
    assert_match!(stderr(run_keys(&["verify", &kf], &[])), "--root-pub <file> is required");
    let pkg = common::market::repo_root().join("package.json").display().to_string();
    assert_match!(stderr(run_keys(&["verify", &kf, "--root-pub", &pkg], &[])), "inside the repository");
    let ok = run_keys(&["verify", &kf, "--root-pub", &rp], &[]);
    assert_match!(String::from_utf8_lossy(&ok.stdout), "v1, signed by root ed25519:");
    assert_match!(stderr(run_keys(&["verify", &kf, "--root-pub", &rp], &[("npm_lifecycle_event", "keys")])), "not through npm");
    let key = m.secrets.join("root.key").display().to_string();
    assert_match!(
        stderr(run_keys(&["sign", "--first", "--root-pub", &rp, "--key", &key, "--passphrase-file", "-"], &[])),
        "the confirmations need the terminal"
    );
    let pkg: Value = serde_json::from_str(&fs::read_to_string(common::market::repo_root().join("package.json")).unwrap()).unwrap();
    assert!(pkg["scripts"].get("keys").is_none(), "no npm script for keys");
}
