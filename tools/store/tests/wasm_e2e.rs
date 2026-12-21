//! A runtime "wasm" plugin (the Rust Reader fixture) end to end, against the
//! pinned Octipus CLI: submit → check (data only) → test job (rebuild in the
//! sandbox, byte for byte, then the shipped component's contract check) →
//! CI build → sign → finish (index) → install as a host does (sha256 against
//! the signed index, strict unpack, signature, rebuild still identical, tool
//! calls). A tampered component is refused by the test job and the CI build.
mod common;

use common::market::{cli, cp_r, repo_root, Market};
use common::*;
use serde_json::Value;
use std::fs;
use store::cmd::build::build;
use store::cmd::check::{check_commits, Sources};
use store::cmd::publish::{publish_build, publish_finish, BuildOpts, FinishOpts};
use store::cmd::sign::{sign, SignOpts};
use store::cmd::test_plugins::test_commits;
use store::trust::extract_tarball;
use store::util::{now_ms, sha256_hex};

fn quiet() -> &'static mut dyn FnMut(&str) {
    Box::leak(Box::new(|_: &str| {}))
}

#[test]
fn a_wasm_plugin_from_submission_to_the_signed_index() {
    let m = Market::new("octipus-wasm-e2e");
    let c = cli();
    let base = m.g(&["rev-parse", "HEAD"]);
    // The author: the fixture's source and its component, as the store's
    // reproducible build makes it, committed together.
    let dir = m.repo.join("plugins/wasm-reader");
    cp_r(&repo_root().join("tests/fixtures/plugins/wasm-reader"), &dir);
    fs::write(dir.join("reader.wasm"), b"not built yet").unwrap();
    let target = m.tmp.join("author-target");
    let r = c.build_check(&dir, &target).unwrap();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["identical"], false);
    fs::copy(target.join("wasm32-wasip2/release/reader.wasm"), dir.join("reader.wasm")).unwrap();
    let submitted = m.commit_all("Add wasm-reader (runtime wasm)");

    // check: data only; source, lockfile and component present.
    let src = Sources {
        index_from: m.tmp.join("no-index.json").display().to_string(),
        keys_from: m.keys_file.display().to_string(),
        root_pubs: None,
    };
    let r = check_commits(&m.repo, &base, &submitted, &[], false, &src, &mut |_| {}).unwrap();
    let p = r["plugins"].as_array().unwrap().iter().find(|p| p["name"] == "wasm-reader").unwrap();
    assert_eq!(p["errors"], serde_json::json!([]), "{p:#}");
    assert_eq!(p["permissions"]["runtime"], "wasm");
    assert!(p["steps"].as_array().unwrap().iter().any(|s| s["name"] == "wasm source"));
    assert_eq!(r["ok"], true, "{r:#}");

    // The test job: rebuilt in the sandbox, identical, contract-checked.
    let mut lines = Vec::new();
    let t = test_commits(&m.repo, &base, &submitted, &[], &mut |l| lines.push(l.to_string())).unwrap();
    assert!(t.failed.is_empty(), "{}", lines.join("\n"));
    assert_eq!(t.tested, ["wasm-reader"]);
    assert_match!(lines.join("\n"), "identical: sha256:[0-9a-f]{64}");

    // A tampered component: refused by the test job and by the CI build.
    let entry = dir.join("reader.wasm");
    let good = fs::read(&entry).unwrap();
    let mut bad = good.clone();
    *bad.last_mut().unwrap() ^= 1;
    fs::write(&entry, &bad).unwrap();
    let tampered = m.commit_all("Tamper with the component");
    let mut lines = Vec::new();
    let t = test_commits(&m.repo, &base, &tampered, &[], &mut |l| lines.push(l.to_string())).unwrap();
    assert_eq!(t.failed, ["wasm-reader"]);
    assert_match!(lines.join("\n"), r"reader\.wasm is not what its source builds to");
    assert_match!(err(build(&m.repo, &m.tmp.join("ci-tampered"))), r"reader\.wasm is not what its source builds to");
    m.g(&["reset", "-q", "--hard", &submitted]);
    m.g(&["push", "-q", "-f", "origin", "main"]);

    // CI's build packs the component as shipped, never rebuilt outside the sandbox.
    if !c.packs_prebuilt() {
        assert_match!(err(build(&m.repo, &m.tmp.join("ci-build"))), r"pack --prebuilt");
        eprintln!("SKIPPED: publish and install of the wasm package: the pinned CLI has no `octipus plugin pack --prebuilt`");
        return;
    }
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
    assert_eq!(names, ["reader", "wasm-reader"]);

    // The signed index lists it, with the permissions the CLI prints.
    let index: Value = serde_json::from_str(&fs::read_to_string(out.join("index.json")).unwrap()).unwrap();
    assert_eq!(c.verify_index(&out.join("index.json"), &[m.secrets.join("signing.pub")]).unwrap()["valid"], true);
    let e = index["packages"].as_array().unwrap().iter().find(|p| p["name"] == "wasm-reader").cloned().unwrap();
    assert_eq!(e["permissions"]["runtime"], "wasm");
    assert_eq!(e["permissions"].to_string(), c.permissions(&dir).unwrap().to_string());

    // Install: the tarball the index names, its sha256, the strict unpack, the signature.
    let tarball = out.join("dl/wasm-reader-1.0.0.tar.gz");
    assert_eq!(e["url"], "https://plugins.octipus.cc/dl/wasm-reader-1.0.0.tar.gz");
    let bytes = fs::read(&tarball).unwrap();
    assert_eq!(e["sha256"], sha256_hex(&bytes));
    let unpacked = m.tmp.join("installed");
    fs::create_dir(&unpacked).unwrap();
    let top = extract_tarball(&bytes, &unpacked).unwrap();
    let installed = unpacked.join(top);
    assert_eq!(fs::read(installed.join("reader.wasm")).unwrap(), good, "the shipped component, not a rebuild");
    let v = c.verify(&installed, &m.secrets.join("signing.pub")).unwrap();
    assert_eq!(v["valid"], true, "{v}");
    assert_eq!(v["contentHash"], e["contentHash"]);
    // The installed component is the reviewed one: the rebuild still matches.
    let again = c.build_check(&installed, &m.tmp.join("install-target")).unwrap();
    assert_eq!(again["identical"], true, "{again}");
    // Every tool of the installed component, under wasmtime against a fake host API.
    let t = c.test_prebuilt(&installed).unwrap();
    assert_eq!(t.code, 0, "{}\n{}", t.stdout, t.stderr);
    for tool in ["read_url", "reader_action", "save_note", "create_tasks"] {
        assert!(t.stdout.contains(tool), "{tool}: {}", t.stdout);
    }
}
