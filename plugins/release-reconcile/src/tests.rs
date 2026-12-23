//! The rules against `tests/recorded.jsonl` (what release-reconcile 0.2.0
//! answered over real temporary Git repositories and synthetic tracker data),
//! and the tools against a fake host.

use std::cell::RefCell;
use std::collections::BTreeMap;

use super::*;
use crate::revert::{State, commits, effective_states};
use crate::text::{extract_keys, strings};

fn recorded() -> Vec<Value> {
    include_str!("../tests/recorded.jsonl")
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn of<'a>(calls: &'a [Value], name: &str) -> Vec<&'a Value> {
    let out: Vec<&Value> = calls.iter().filter(|c| c["fn"] == name).collect();
    assert!(!out.is_empty(), "{name} was recorded");
    out
}

#[test]
fn the_rules_answer_as_recorded() {
    let calls = recorded();
    let check = |c: &Value, out: Result<Value, String>| {
        // Compared as text: the order of fields and findings counts too.
        let (out, expected) = match out {
            Ok(v) => (v.to_string(), c["out"].to_string()),
            Err(e) => (e, shown(&c["error"])),
        };
        assert_eq!(out, expected, "{}", c["fn"]);
    };
    for c in &calls {
        let a = &c["args"];
        match c["fn"].as_str().unwrap() {
            "validateProfile" => check(c, validate_profile(a.get(0))),
            "validateRunSettings" => check(c, validate_run(&a[0], &a[1])),
            "buildCollectorRequest" => check(c, Ok(collector_request(&a[0], &a[1]))),
            "normaliseTickets" => check(c, Ok(normalise_tickets(&a[0], &a[1]))),
            "reconcile" => check(c, Ok(reconcile::reconcile(&a[0], &a[1], &a[2], &a[3]))),
            "extractKeys" => {
                check(
                    c,
                    Ok(json!(extract_keys(&strings(&a[0]), a[1].as_str().unwrap()))),
                );
            }
            "effectiveStates" => {
                let range = json!({ "commits": a[0] });
                let list = commits(Some(&range));
                let states = effective_states(&list);
                let out: Vec<_> = list
                    .iter()
                    .map(|c| {
                        let state = match states[c.sha] {
                            State::Active => "active",
                            State::Unknown => "unknown",
                            State::Reverted => "reverted",
                        };
                        json!([c.sha, state])
                    })
                    .collect();
                check(c, Ok(json!(out)));
            }
            // `text::tests::globs`: a pattern has no answer of its own.
            "globRegex" => {}
            other => panic!("unknown function {other}"),
        }
    }
}

const RUN: &str = "00000000-0000-4000-8000-000000000001";

/// Scope, method, path and body.
type Call = (String, String, String, Option<Value>);

/// The host API: a store, one collector run and the calls made.
#[derive(Default)]
struct Fake {
    store: RefCell<BTreeMap<String, Value>>,
    view: RefCell<Value>,
    calls: RefCell<Vec<Call>>,
    refuse_records: bool,
}

impl Fake {
    fn call(&self, tool: &str, args: Value) -> Answer {
        call(tool, &args, &|scope, method, path, body| {
            let of = |s: &str| s.to_owned();
            self.calls
                .borrow_mut()
                .push((of(scope), of(method), of(path), body.cloned()));
            self.answer(method, path, body)
        })
    }

    fn answer(&self, method: &str, path: &str, body: Option<&Value>) -> Answer {
        let status = |status: u16| {
            let mut e = refused(format!("refused {status}"));
            e.status = Some(status);
            e
        };
        let mut store = self.store.borrow_mut();
        if let Some(prefix) = path.strip_prefix("/store?prefix=") {
            let prefix = prefix.split('&').next().unwrap();
            let keys: Vec<_> = store
                .keys()
                .filter(|k| k.starts_with(prefix))
                .enumerate()
                .map(|(i, k)| json!({ "key": k, "updatedAt": format!("2026-01-0{}", i + 1) }))
                .collect();
            return Ok(json!({ "keys": keys, "truncated": false }));
        }
        if let Some(key) = path.strip_prefix("/store/") {
            return match method {
                "GET" => store.get(key).cloned().ok_or_else(|| status(404)),
                "PUT" if self.refuse_records && key.starts_with("runs/") => Err(status(409)),
                "PUT" => {
                    store.insert(key.to_owned(), body.unwrap().clone());
                    Ok(json!({ "version": 1 }))
                }
                _ => {
                    store.remove(key);
                    Ok(json!({ "deleted": true }))
                }
            };
        }
        match (method, path) {
            ("GET", "/collector/environments") => Ok(
                json!({ "environments": [{ "id": "env-1", "roots": ["/workspace"] }], "connections": ["tracker"] }),
            ),
            ("POST", "/collector/runs") => Ok(json!({ "id": RUN, "status": "running" })),
            ("DELETE", _) => Ok(json!({ "id": RUN, "status": "cancelled" })),
            _ if path == format!("/collector/runs/{RUN}") => Ok(self.view.borrow().clone()),
            _ => Ok(json!({ "path": path })),
        }
    }

    fn last(&self) -> Call {
        self.calls.borrow().last().unwrap().clone()
    }
}

/// A recorded audit: its profile, run settings, evidence and report.
fn audit() -> [Value; 4] {
    let calls = recorded();
    let c = of(&calls, "reconcile")[0];
    [&c["args"][0], &c["args"][1], &c["args"][2], &c["out"]].map(Value::clone)
}

#[test]
fn an_audit_is_started_recorded_polled_and_reported() {
    let [profile, run, evidence, report] = audit();
    let fake = Fake::default();
    let id = profile["id"].clone();
    let saved = fake
        .call("profile_save", json!({ "profile": profile }))
        .unwrap();
    assert_eq!(saved, json!({ "saved": true, "id": id, "version": 1 }));
    assert_eq!(
        fake.call("profile_list", json!({})).unwrap()["profiles"][0]["repos"],
        2
    );
    let args = json!({ "profileId": id, "versions": run["versions"], "fetch": false });
    let started = fake.call("audit_start", args).unwrap();
    assert_eq!(started["runId"], RUN);
    let request = fake
        .calls
        .borrow()
        .iter()
        .find(|c| c.2 == "/collector/runs")
        .and_then(|c| c.3.clone())
        .unwrap();
    assert!(
        items(&request["repos"])
            .iter()
            .all(|r| r.get("fetch").is_none())
    );
    let (scope, _, _, body) = fake.last();
    assert_eq!(
        (scope.as_str(), &body.unwrap()["ifVersion"]),
        (WRITE, &json!(0))
    );

    let status = || fake.call("audit_status", json!({ "runId": RUN })).unwrap();
    *fake.view.borrow_mut() = json!({ "status": "running", "stage": "repository api", "startedAt": "t0", "finishedAt": null, "error": null });
    assert_eq!(
        status(),
        json!({ "runId": RUN, "status": "running", "stage": "repository api", "startedAt": "t0", "finishedAt": null, "versions": run["versions"], "profile": profile["name"] })
    );
    *fake.view.borrow_mut() = json!({ "status": "done", "evidence": evidence });
    assert_eq!(status()["report"], report);
    *fake.view.borrow_mut() = json!({ "status": "done", "withheld": { "protectionLevel": 3 } });
    assert!(shown(&status()["error"]).contains("protection level 3"));
    *fake.view.borrow_mut() = json!({ "status": "done", "evidence": null });
    assert!(shown(&status()["error"]).contains("without evidence"));
    *fake.view.borrow_mut() = json!({ "status": "interrupted" });
    assert!(shown(&status()["error"]).contains("start the audit again"));
    assert_eq!(
        fake.call("audit_list", json!({})).unwrap()["runs"][0]["runId"],
        RUN
    );
}

#[test]
fn a_run_whose_record_cannot_be_stored_is_cancelled() {
    let [profile, run, ..] = audit();
    let fake = Fake {
        refuse_records: true,
        ..Fake::default()
    };
    let id = profile["id"].clone();
    fake.call("profile_save", json!({ "profile": profile }))
        .unwrap();
    let args = json!({ "profileId": id, "versions": run["versions"] });
    let e = fake.call("audit_start", args).unwrap_err();
    assert!(e.message.contains("was cancelled"));
    let (scope, method, path, _) = fake.last();
    assert_eq!(
        (scope.as_str(), method.as_str(), path),
        (COLLECT, "DELETE", format!("/collector/runs/{RUN}"))
    );
}

#[test]
fn ids_are_checked_before_they_reach_a_path() {
    let fake = Fake::default();
    for id in [
        json!("../x"),
        json!(""),
        json!(null),
        json!("a/b"),
        json!(4),
    ] {
        for (tool, args) in [
            ("profile_get", json!({ "id": id })),
            ("profile_delete", json!({ "id": id })),
            ("audit_start", json!({ "profileId": id })),
            ("audit_status", json!({ "runId": id })),
            ("audit_cancel", json!({ "runId": id })),
        ] {
            assert!(
                fake.call(tool, args)
                    .unwrap_err()
                    .message
                    .ends_with("is invalid")
            );
        }
    }
    assert!(fake.calls.borrow().is_empty());
    let missing = fake
        .call("profile_get", json!({ "id": "none" }))
        .unwrap_err();
    assert_eq!(missing.message, "No saved profile none in this workspace");
}

#[test]
fn resources_are_browsed_within_one_environment_and_folder() {
    let fake = Fake::default();
    assert_eq!(fake.call("setup_check", json!({})).unwrap()["ok"], true);
    let all = fake.call("profile_resources", json!({})).unwrap();
    assert_eq!(all["connections"], json!(["tracker"]));
    let args = json!({ "environmentId": "env 1", "root": "/a&b", "repository": "x/y" });
    assert_eq!(
        fake.call("profile_resources", args).unwrap()["path"],
        "/collector/repositories?environmentId=env+1&root=%2Fa%26b&repository=x%2Fy"
    );
    for args in [
        json!({ "root": "/a" }),
        json!({ "environmentId": "e", "root": "/a", "repository": 1 }),
    ] {
        assert!(fake.call("profile_resources", args).is_err());
    }
}

#[test]
fn lists_exactly_the_declared_tools_and_refuses_without_a_grant() {
    let manifest: Value = serde_json::from_str(include_str!("../octipus-plugin.json")).unwrap();
    let tools = tools();
    let mut listed: Vec<_> = items(&tools).iter().map(|t| shown(&t["name"])).collect();
    let mut declared: Vec<_> = manifest["tools"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    listed.sort_unstable();
    declared.sort_unstable();
    assert_eq!(listed, declared);
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert!(
        manifest.get("network").is_none(),
        "everything goes through the host"
    );

    let e = handle("profile_list", &json!({}), None).unwrap_err();
    assert!(e.message.contains("no host API token"));
    let reader = Host {
        url: "http://h".into(),
        token: "t".into(),
        scopes: vec![COLLECT.into(), READ.into()],
    };
    let args = json!({ "profile": audit()[0] });
    let e = handle("profile_save", &args, Some(&reader)).unwrap_err();
    assert!(e.message.contains("may not use store:write"));
}
