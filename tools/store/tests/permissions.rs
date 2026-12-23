//! Port of scripts/lib/permissions.test.mjs.
mod common;

use common::*;
use serde_json::{json, Value};
use store::permissions::{assert_permissions, diff_permissions, format_store_bytes, network_warnings, permissions_problems, store_words, Diff, PERMISSION_KEYS};

fn h(c: &str) -> String {
    c.repeat(64)
}

fn companion() -> Value {
    json!({"id":"host-collector","title":"Host telemetry collector","description":"Optional read-only service providing CPU, RAM and AMD GPU metrics. Engine metrics work without it.","optional":true,"runsOn":"The Linux machine hosting the engine; use the physical host for physical RAM readings","platforms":["linux"],"requirements":["Python 3.9 or newer","systemd 247 or newer","Readable Linux procfs and AMD DRM sysfs for GPU readings"],"dataAccess":["CPU and RAM counters from /proc","AMD GPU counters from /sys","Optional process RSS and cgroup memory counters"],"privileges":"Administrator installs the service and provisions its credential. Runtime uses an unprivileged dynamic user with read-only system access.","installation":"manual","bundle":"collector/llama-monitor-collector.tar.gz","guide":"collector/README.md"})
}

/// The CLI's shape (octipus plugin permissions --json) at the pinned OCTIPUS_REF.
fn base() -> Value {
    json!({
        "name": "x", "version": "1.0.0", "apiVersion": "1.0.0", "runtime": "package",
        "host": ["notes:read"], "network": ["api.example.com"], "secrets": [], "settings": [], "store": null,
        "tools": [{ "name": "list", "effect": "read" }, { "name": "save", "effect": "write" }],
        "effects": { "read": 1, "write": 1, "external": 0 },
        "contributions": {
            "commands": [{ "name": "go", "tool": "list" }],
            "schedules": [{ "id": "daily", "cron": "0 7 * * *", "tool": "list", "input": { "n": 1 } }],
            "events": [{ "on": "note.created", "tool": "list" }],
            "prompt": { "file": "prompt.md", "sha256": h("a"), "roles": ["coder"] },
            "context": { "tool": "list", "roles": ["coder"] },
        },
        "pages": [{ "path": "a", "title": "A", "entry": "index.html" }],
        "ui": { "dir": "ui", "sha256": h("b") },
        "dashboards": [],
        "trustedInput": false, "maxProtection": 1,
    })
}

/// `base` with `over` merged (and contributions merged one level down).
fn with_p(over: Value) -> Value {
    let mut p = base();
    for (k, v) in over.as_object().unwrap() {
        p[k] = if k == "contributions" { merge(&p["contributions"], v.clone()) } else { v.clone() };
    }
    p
}

fn widening(d: &Diff) -> Vec<String> {
    d.changes.iter().filter(|c| c.widens).map(|c| c.text.clone()).collect()
}

fn texts(d: &Diff) -> Vec<String> {
    d.changes.iter().map(|c| format!("{} {}", if c.widens { '+' } else { '-' }, c.text)).collect()
}

fn diff(a: &Value, b: &Value) -> Diff {
    diff_permissions(Some(a), b)
}

fn problems(p: &Value) -> String {
    permissions_problems(p).join(",")
}

fn first_problem(p: &Value) -> String {
    permissions_problems(p).into_iter().next().unwrap_or_default()
}

#[test]
fn companion_metadata_passes_and_changes_require_review() {
    let p = merge(&base(), json!({ "companions": [companion()] }));
    assert_eq!(permissions_problems(&p), Vec::<String>::new());
    assert_eq!(diff(&base(), &p).changes[0].kind, "companions");
    assert!(diff(&base(), &p).widened);
    assert_match!(problems(&merge(&p, json!({ "companions": [merge(&companion(), json!({ "bundle": "../bad.tar.gz" }))] }))), "companions");
}

#[test]
fn the_cli_shape_passes_and_the_key_order_is_the_clis() {
    assert_eq!(permissions_problems(&base()), Vec::<String>::new());
    assert_eq!(base().as_object().unwrap().keys().collect::<Vec<_>>(), PERMISSION_KEYS);
    assert_eq!(assert_permissions(&base(), "x").unwrap(), &base());
}

#[test]
fn old_shape_key_order_unsorted_lists_missing_hash_refused() {
    assert_match!(first_problem(&merge(&base(), json!({ "pages": 1 }))), "old shape");
    assert_match!(first_problem(&with_p(json!({ "contributions": { "prompt": false } }))), "old shape");
    assert_match!(first_problem(&moved_last(&base(), "ui")), "in that order");
    assert_match!(first_problem(&merge(&base(), json!({ "extra": 1 }))), "exactly");
    assert_match!(problems(&with_p(json!({ "host": ["z:read", "notes:read"] }))), "host");
    assert_match!(
        problems(&with_p(json!({ "tools": [{ "name": "save", "effect": "write" }, { "name": "list", "effect": "read" }] }))),
        "tools"
    );
    assert_match!(problems(&with_p(json!({ "effects": { "read": 2, "write": 1, "external": 0 } }))), "effects");
    assert_match!(problems(&with_p(json!({ "contributions": { "prompt": { "file": "prompt.md", "sha256": null } } }))), "prompt");
    assert_match!(
        problems(&with_p(json!({ "contributions": { "prompt": { "file": "prompt.md", "sha256": format!("sha256:{}", h("a")) } } }))),
        "prompt"
    );
    assert_match!(
        problems(&with_p(json!({ "contributions": { "prompt": { "roles": ["coder"], "file": "prompt.md", "sha256": h("a") } } }))),
        "contributions"
    );
    assert_match!(problems(&with_p(json!({ "contributions": { "context": { "tool": "list", "roles": ["b", "a"] } } }))), "contributions");
    // JS passes `input: undefined`, which JSON cannot carry; the extra key is what is refused.
    assert_match!(
        problems(&with_p(json!({ "contributions": { "schedules": [{ "id": "d", "cron": "* * * * *", "tool": "list", "extra": 1 }] } }))),
        "contributions"
    );
    assert_match!(problems(&with_p(json!({ "ui": null }))), "ui");
    assert_match!(problems(&with_p(json!({ "pages": [], "ui": { "dir": "ui", "sha256": h("b") } }))), "ui");
    assert_match!(problems(&with_p(json!({ "pages": [{ "path": "a", "title": "A\u{202E}", "entry": "index.html" }] }))), "pages");
    assert_match!(problems(&with_p(json!({ "maxProtection": 5 }))), "maxProtection");
    assert_match!(
        problems(&with_p(
            json!({ "tools": [{ "name": "list", "effect": "read" }, { "name": "list", "effect": "read" }], "effects": { "read": 2, "write": 0, "external": 0 } })
        )),
        "twice"
    );
    assert_match!(err(assert_permissions(&merge(&base(), json!({ "pages": 1 })), "x 1.0.0")), r"x 1\.0\.0: .*old shape");
}

#[test]
fn a_new_plugin_widens_and_lists_everything() {
    let d = diff_permissions(None, &base());
    assert!(d.widened);
    assert!(d.first_version);
    let t: Vec<String> = d.changes.iter().map(|c| c.text.clone()).collect();
    let prompt = format!("prompt prompt.md (roles coder), sha256 {}", h("a"));
    let files = format!("page files (ui/), sha256 {}", h("b"));
    for line in [
        "host API scope notes:read",
        "network host api.example.com",
        "tool save (write)",
        "command /go → list",
        r#"schedule daily (0 7 * * * UTC) → list with {"n":1}"#,
        "event note.created → list",
        &prompt,
        "context → list (roles coder)",
        r#"page a ("A") → index.html"#,
        &files,
        "maxProtection 1",
    ] {
        assert!(t.iter().any(|x| x == line), "{line}");
    }
}

#[test]
fn the_same_permissions_change_nothing() {
    let d = diff(&base(), &with_p(json!({ "version": "1.1.0" })));
    assert!(!d.widened);
    assert!(d.changes.is_empty());
}

fn with_tools(tools: Value) -> Value {
    let count = |e: &str| tools.as_array().unwrap().iter().filter(|x| x["effect"] == e).count();
    let effects = json!({ "read": count("read"), "write": count("write"), "external": count("external") });
    with_p(json!({ "tools": tools, "effects": effects }))
}

#[test]
fn host_network_and_tools() {
    assert_eq!(widening(&diff(&base(), &with_p(json!({ "host": ["notes:read", "tasks:write"] })))), ["host API scope tasks:write"]);
    assert_eq!(
        widening(&diff(&base(), &with_p(json!({ "network": ["api.example.com", "evil.example"] })))),
        ["network host evil.example"]
    );
    assert_eq!(
        widening(&diff(&base(), &with_tools(json!([{ "name": "list", "effect": "external" }, { "name": "save", "effect": "write" }])))),
        ["tool list: read → external"]
    );
    // Review finding 11: write → read drops the per-call approval: a change that widens.
    let to_read = diff(&base(), &with_tools(json!([{ "name": "list", "effect": "read" }, { "name": "save", "effect": "read" }])));
    assert!(to_read.widened);
    assert_eq!(texts(&to_read), ["+ tool save: write → read (no per-call approval any more: it can run unattended)"]);
    let ext = with_p(json!({ "tools": [{ "name": "list", "effect": "read" }, { "name": "save", "effect": "external" }], "effects": { "read": 1, "write": 0, "external": 1 } }));
    assert!(!diff(&ext, &base()).widened, "external → write still asks every call");
    assert_eq!(diff(&ext, &base()).changes[0].change, "narrower");
    assert!(diff(&ext, &with_tools(json!([{ "name": "list", "effect": "read" }, { "name": "save", "effect": "read" }]))).widened);
    assert!(!diff(&base(), &with_p(json!({ "host": [], "network": [] }))).widened);
}

#[test]
fn commands_added_or_retargeted_widen_removed_does_not() {
    assert_eq!(
        texts(&diff(
            &base(),
            &with_p(json!({ "contributions": { "commands": [{ "name": "go", "tool": "list" }, { "name": "more", "tool": "save" }] } }))
        )),
        ["+ command /more → save"]
    );
    assert_eq!(
        texts(&diff(&base(), &with_p(json!({ "contributions": { "commands": [{ "name": "go", "tool": "save" }] } })))),
        ["+ command /go: list → save"]
    );
    assert_eq!(texts(&diff(&base(), &with_p(json!({ "contributions": { "commands": [] } })))), ["- command /go → list"]);
    assert!(diff(&base(), &with_p(json!({ "contributions": { "commands": [{ "name": "go2", "tool": "list" }] } }))).widened);
}

#[test]
fn schedules_tool_or_cron_widens_input_alone_does_not() {
    let s = |x: Value| with_p(json!({ "contributions": { "schedules": [merge(&base()["contributions"]["schedules"][0], x)] } }));
    assert_eq!(texts(&diff(&base(), &s(json!({ "tool": "save" })))), ["+ schedule daily: tool list → save"]);
    assert_eq!(texts(&diff(&base(), &s(json!({ "cron": "* * * * *" })))), ["+ schedule daily: cron 0 7 * * * → * * * * * (UTC)"]);
    let input = diff(&base(), &s(json!({ "input": { "n": 2 } })));
    assert!(!input.widened);
    assert_eq!(texts(&input), [r#"- schedule daily: input {"n":1} → {"n":2}"#]);
    let no_input = without(&base()["contributions"]["schedules"][0], "input");
    assert_eq!(
        texts(&diff(&base(), &with_p(json!({ "contributions": { "schedules": [no_input] } })))),
        [r#"- schedule daily: input {"n":1} → null"#]
    );
    assert_eq!(
        texts(&diff(&base(), &with_p(json!({ "contributions": { "schedules": [] } })))),
        ["- schedule daily (0 7 * * * UTC) → list"]
    );
    assert!(
        diff(
            &base(),
            &with_p(json!({ "contributions": { "schedules": [base()["contributions"]["schedules"][0], { "id": "e", "cron": "0 0 * * *", "tool": "list" }] } }))
        )
        .widened
    );
}

#[test]
fn events_added_widens_removed_does_not() {
    assert_eq!(
        texts(&diff(
            &base(),
            &with_p(json!({ "contributions": { "events": [{ "on": "note.created", "tool": "list" }, { "on": "note.created", "tool": "save" }] } }))
        )),
        ["+ event note.created → save"]
    );
    assert_eq!(texts(&diff(&base(), &with_p(json!({ "contributions": { "events": [] } })))), ["- event note.created → list"]);
}

#[test]
fn prompt_file_or_text_widens_roles_only_when_reaching_more() {
    let pr = |x: Value| with_p(json!({ "contributions": { "prompt": x } }));
    assert_eq!(
        texts(&diff(&base(), &pr(json!({ "file": "prompt.md", "sha256": h("c"), "roles": ["coder"] })))),
        ["+ prompt text (prompt.md)"]
    );
    assert_eq!(
        texts(&diff(&base(), &pr(json!({ "file": "other.md", "sha256": h("a"), "roles": ["coder"] })))),
        ["+ prompt text (other.md)"]
    );
    assert_eq!(texts(&diff(&base(), &pr(json!({ "file": "prompt.md", "sha256": h("a") })))), ["+ prompt roles coder → every role"]);
    assert_eq!(
        texts(&diff(&base(), &pr(json!({ "file": "prompt.md", "sha256": h("a"), "roles": ["coder", "writer"] })))),
        ["+ prompt roles coder → roles coder, writer"]
    );
    assert_eq!(
        texts(&diff(&pr(json!({ "file": "prompt.md", "sha256": h("a"), "roles": ["coder", "writer"] })), &base())),
        ["- prompt roles coder, writer → roles coder"]
    );
    assert_eq!(texts(&diff(&pr(json!({ "file": "prompt.md", "sha256": h("a") })), &base())), ["- prompt every role → roles coder"]);
    assert_eq!(texts(&diff(&base(), &pr(Value::Null))), ["- prompt prompt.md"]);
    assert_eq!(texts(&diff(&pr(Value::Null), &base())), ["+ prompt prompt.md (roles coder)"]);
}

#[test]
fn context_tool_widens_roles_only_when_reaching_more() {
    let cx = |x: Value| with_p(json!({ "contributions": { "context": x } }));
    assert_eq!(texts(&diff(&base(), &cx(json!({ "tool": "save", "roles": ["coder"] })))), ["+ context tool list → save"]);
    assert_eq!(texts(&diff(&base(), &cx(json!({ "tool": "list" })))), ["+ context roles coder → every role"]);
    assert_eq!(texts(&diff(&cx(json!({ "tool": "list" })), &base())), ["- context every role → roles coder"]);
    assert_eq!(texts(&diff(&base(), &cx(Value::Null))), ["- context → list"]);
    assert_eq!(texts(&diff(&cx(Value::Null), &base())), ["+ context → list (roles coder)"]);
}

#[test]
fn pages_added_or_changed_widen_removed_does_not() {
    assert_eq!(
        texts(&diff(&base(), &with_p(json!({ "pages": [{ "path": "a", "title": "B", "entry": "index.html" }] })))),
        [r#"+ page a: "A" index.html → "B" index.html"#]
    );
    assert_eq!(
        texts(&diff(&base(), &with_p(json!({ "pages": [{ "path": "a", "title": "A", "entry": "other.html" }] })))),
        [r#"+ page a: "A" index.html → "A" other.html"#]
    );
    assert_eq!(
        texts(&diff(&base(), &with_p(json!({ "pages": [base()["pages"][0], { "path": "b", "title": "B", "entry": "b.html" }] })))),
        [r#"+ page b ("B")"#]
    );
    assert_eq!(texts(&diff(&base(), &with_p(json!({ "ui": { "dir": "ui", "sha256": h("d") } })))), ["+ page files (ui/)"]);
    assert_eq!(texts(&diff(&base(), &with_p(json!({ "pages": [], "ui": null })))), [r#"- page a ("A")"#]);
    assert!(diff(&with_p(json!({ "pages": [], "ui": null })), &base()).widened);
}

#[test]
fn trusted_input_runtime_and_max_protection() {
    assert!(diff(&base(), &with_p(json!({ "trustedInput": true }))).widened);
    assert!(!diff(&with_p(json!({ "trustedInput": true })), &base()).widened);
    assert!(diff(&base(), &with_p(json!({ "runtime": "in-process" }))).widened);
    // package ↔ wasm: both sandboxed, neither widens.
    assert!(!diff(&base(), &with_p(json!({ "runtime": "wasm" }))).widened);
    assert!(!diff(&with_p(json!({ "runtime": "wasm" })), &base()).widened);
    assert!(diff(&with_p(json!({ "runtime": "wasm" })), &with_p(json!({ "runtime": "in-process" }))).widened);
    assert!(permissions_problems(&with_p(json!({ "runtime": "wasm" }))).is_empty());
    assert_eq!(permissions_problems(&with_p(json!({ "runtime": "native" }))), ["permissions.runtime"]);
    assert!(diff(&base(), &with_p(json!({ "maxProtection": 3 }))).widened);
    assert!(!diff(&with_p(json!({ "maxProtection": 3 })), &base()).widened);
    assert!(!diff(&base(), &with_p(json!({ "apiVersion": "1.1.0" }))).widened);
}

#[test]
fn secrets_and_settings_required_sorted_diffed() {
    for k in ["secrets", "settings"] {
        assert_match!(first_problem(&without(&base(), k)), "exactly");
    }
    assert_match!(first_problem(&moved_last(&moved_last(&base(), "secrets"), "settings")), "in that order");
    let with_s = |secrets: Option<Value>, settings: Option<Value>| {
        let mut p = base();
        if let Some(s) = secrets {
            p["secrets"] = s;
        }
        if let Some(s) = settings {
            p["settings"] = s;
        }
        p
    };
    assert_eq!(permissions_problems(&with_s(Some(json!(["A"])), None)), Vec::<String>::new());
    assert_match!(problems(&with_s(Some(json!(["B", "A"])), None)), "secrets");
    assert_match!(problems(&with_s(Some(json!(["A", "A"])), None)), "twice");
    assert_match!(problems(&with_s(None, Some(json!([1])))), "settings");
    assert_match!(problems(&merge(&base(), json!({ "secrets": null }))), "secrets");
    assert_match!(first_problem(&merge(&base(), json!({ "secretz": [] }))), "exactly");

    let d = diff(&base(), &with_s(Some(json!(["API_TOKEN"])), Some(json!(["base_url"]))));
    assert_eq!(texts(&d), ["+ secret API_TOKEN", "- setting base_url"]);
    assert!(d.widened);
    let setting_only = diff(&with_s(Some(json!(["API_TOKEN"])), None), &with_s(Some(json!(["API_TOKEN"])), Some(json!(["limit"]))));
    assert!(!setting_only.widened);
    assert_eq!(texts(&setting_only), ["- setting limit"]);
    assert_eq!(texts(&diff(&with_s(Some(json!(["A"])), Some(json!(["b"]))), &base())), ["- secret A", "- setting b"]);
    let t: Vec<String> = diff_permissions(None, &with_s(Some(json!(["API_TOKEN"])), Some(json!(["limit"]))))
        .changes
        .into_iter()
        .map(|c| c.text)
        .collect();
    assert!(t.iter().any(|x| x == "secret API_TOKEN") && t.iter().any(|x| x == "setting limit"));
    // A listing from before them (an index entry from an older CLI) diffs as none.
    let older = without(&without(&without(&base(), "secrets"), "settings"), "store");
    assert!(diff(&older, &base()).changes.is_empty());
    assert_eq!(texts(&diff(&older, &with_s(Some(json!(["A"])), None))), ["+ secret A"]);
}

const MB: i64 = 1024 * 1024;

fn stored(store: Value, host: &[&str]) -> Value {
    let mut p = with_p(json!({ "host": host }));
    p["store"] = store;
    p
}

const STORE_HOST: [&str; 3] = ["notes:read", "store:read", "store:write"];

#[test]
fn store_required_right_after_settings_within_bounds() {
    let five = stored(json!({ "quotaBytes": 5 * MB }), &STORE_HOST);
    assert_eq!(five.as_object().unwrap().keys().collect::<Vec<_>>(), PERMISSION_KEYS);
    assert_eq!(permissions_problems(&five), Vec::<String>::new());
    assert_eq!(permissions_problems(&base()), Vec::<String>::new());
    assert_match!(first_problem(&without(&base(), "store")), "exactly");
    for q in [1024, 20 * MB] {
        assert_eq!(permissions_problems(&stored(json!({ "quotaBytes": q }), &STORE_HOST)), Vec::<String>::new(), "{q}");
    }
    for q in [json!(1023), json!(20 * MB + 1), json!(1024.5), json!("5242880"), Value::Null, json!(-1)] {
        assert_match!(problems(&stored(json!({ "quotaBytes": q }), &STORE_HOST)), r"permissions\.store");
    }
    // JS also tries `undefined`, which JSON cannot carry.
    for s in [json!({}), json!({ "quotaBytes": 5 * MB, "extra": 1 }), json!([]), json!(true), json!(5 * MB)] {
        assert_match!(problems(&stored(s, &STORE_HOST)), r"permissions\.store");
    }
    assert_match!(first_problem(&moved_last(&five, "store")), "in that order");
    assert_match!(problems(&stored(json!({ "quotaBytes": 5 * MB }), &["notes:read"])), "without the host scope");
    assert_match!(problems(&stored(Value::Null, &["store:read"])), "store is null");
    assert_eq!(permissions_problems(&stored(json!({ "quotaBytes": MB }), &["store:read"])), Vec::<String>::new());
}

#[test]
fn store_diff_and_words_are_octipuss() {
    let st = |q: Option<i64>| stored(q.map_or(Value::Null, |q| json!({ "quotaBytes": q })), &STORE_HOST);
    let no_store = with_p(json!({ "host": STORE_HOST }));
    assert_eq!(format_store_bytes(5 * MB), "5 MB");
    assert_eq!(format_store_bytes(5 * MB / 2), "2.5 MB");
    assert_eq!(format_store_bytes(512 * 1024), "512 KB");
    assert_eq!(format_store_bytes(100), "100 bytes");
    assert_eq!(store_words(5 * MB), "Keeps up to 5 MB of its own data per user");

    let store = |d: Diff| -> Vec<(String, String, bool)> { d.changes.into_iter().filter(|c| c.kind == "store").map(|c| (c.change, c.text, c.widens)).collect() };
    let e = |change: &str, text: &str, widens: bool| vec![(change.to_string(), text.to_string(), widens)];
    assert_eq!(store(diff(&no_store, &st(Some(5 * MB)))), e("added", "store (5 MB per user)", true));
    let older = without(&no_store, "store");
    assert_eq!(store(diff(&older, &st(Some(5 * MB)))), e("added", "store (5 MB per user)", true));
    assert!(store(diff(&st(None), &older)).is_empty());
    let wider = diff(&st(Some(5 * MB)), &st(Some(10 * MB)));
    assert!(wider.widened);
    assert_eq!(store(wider), e("wider", "store quota 5 MB → 10 MB per user", true));
    let narrower = diff(&st(Some(10 * MB)), &st(Some(5 * MB)));
    assert!(!narrower.widened);
    assert_eq!(store(narrower), e("narrower", "store quota 10 MB → 5 MB per user", false));
    let removed = diff(&st(Some(5 * MB)), &st(None));
    assert!(!removed.widened);
    assert_eq!(store(removed), e("removed", "store (5 MB per user)", false));
    assert!(diff(&st(Some(5 * MB)), &st(Some(5 * MB))).changes.is_empty());
    assert!(diff_permissions(None, &st(Some(5 * MB))).changes.iter().any(|c| c.text == "store (5 MB per user)"));
    assert!(!diff_permissions(None, &st(None)).changes.iter().any(|c| c.text.starts_with("store")));
}

#[test]
fn a_commands_input_is_a_change_not_a_widening() {
    let cmd = |x: Value| with_p(json!({ "contributions": { "commands": [merge(&json!({ "name": "go", "tool": "list" }), x)] } }));
    assert_eq!(permissions_problems(&cmd(json!({ "input": { "q": 1 } }))), Vec::<String>::new());
    assert_match!(problems(&cmd(json!({ "input": "x" }))), "commands");
    let d = diff(&cmd(json!({ "input": { "q": 1 } })), &cmd(json!({ "input": { "q": 2 } })));
    assert!(!d.widened);
    assert_eq!(texts(&d), [r#"- command /go: input {"q":1} → {"q":2}"#]);
    assert_eq!(texts(&diff(&base(), &cmd(json!({ "input": { "q": 1 } })))), [r#"- command /go: input null → {"q":1}"#]);
}

#[test]
fn a_wildcard_host_on_a_public_suffix_is_warned_about() {
    let w = |network: Value| network_warnings(&with_p(json!({ "network": network })));
    assert_eq!(w(json!(["*.github.io"])).len(), 1);
    assert_eq!(w(json!(["*.co.uk"])).len(), 1);
    assert_eq!(w(json!(["*.example.com:8443"])).len(), 1);
    assert_eq!(w(json!(["*"])).len(), 1);
    assert!(w(json!(["api.example.com", "*.api.example.com", "x.github.io"])).is_empty());
    assert_match!(w(json!(["*.github.io"]))[0], "public suffix");
}

#[test]
fn dashboards_shape_form_and_diff() {
    let dash = |widgets: Value, id: &str| json!({ "id": id, "title": "Money", "widgets": widgets });
    let w = |over: Value| merge(&json!({ "id": "open", "type": "stat", "title": "Open", "tool": "list" }), over);
    let with_d = |d: Value| with_p(json!({ "dashboards": d }));
    assert_eq!(
        permissions_problems(&with_d(json!([dash(
            json!([w(json!({ "input": { "status": "open" } })), w(json!({ "id": "b", "type": "table" }))]),
            "main"
        )]))),
        Vec::<String>::new()
    );
    assert_match!(problems(&with_d(json!([dash(json!([w(json!({ "type": "html" }))]), "main")]))), "dashboards");
    assert_match!(problems(&with_d(json!([dash(json!([]), "main")]))), "dashboards");
    assert_match!(problems(&with_d(json!([dash(json!([w(json!({ "input": { "q": "a\u{202E}b" } }))]), "main")]))), "dashboards");
    assert_match!(problems(&with_d(json!([dash(json!([w(json!({ "refreshSeconds": 60 }))]), "main")]))), "dashboards");
    assert_match!(problems(&with_d(json!([dash(json!([w(json!({}))]), "zeta"), dash(json!([w(json!({}))]), "alpha")]))), "exact form");
    assert_match!(problems(&with_d(json!([dash(json!([w(json!({})), w(json!({}))]), "main")]))), "twice");
    assert_match!(first_problem(&without(&base(), "dashboards")), "exactly");

    let second = w(json!({ "id": "b", "tool": "save", "type": "table" }));
    let one = with_d(json!([dash(json!([w(json!({})), second]), "main")]));
    assert_eq!(texts(&diff(&base(), &one)), [r#"+ dashboard main ("Money"): list, save"#]);
    assert!(diff(&one, &with_d(json!([dash(json!([w(json!({ "input": { "all": true } })), second]), "main")]))).widened);
    assert!(!diff(&one, &with_d(json!([dash(json!([w(json!({ "title": "Open now" })), second]), "main")]))).widened);
    assert!(!diff(&one, &base()).widened);
    let first: Vec<String> = diff_permissions(None, &one).changes.into_iter().map(|c| c.text).collect();
    assert!(first.iter().any(|t| t.starts_with(r#"dashboard main ("Money"): open (stat) ← list"#)), "{}", first.join("\n"));
}
