//! One reading of an engine through admin-approved connections: fixed GET
//! paths only, no inference and no model changes.

use std::time::Instant;

use octipus_plugin_sdk::ToolError;
use serde_json::{Map, Value, json};
use url::Url;

use crate::metrics::given;
use crate::time;

/// Host telemetry older than this is withheld.
const STALE_MS: i64 = 30_000;
/// How far the collector's clock may run ahead.
const SKEW_MS: i64 = 5_000;

fn connection_name(v: Option<&Value>) -> Option<&str> {
    v?.as_str().filter(|s| {
        (1..=80).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

fn status(answer: &Value) -> String {
    format!("HTTP {}", answer.get("status").unwrap_or(&Value::Null))
}

/// `send` answers a list of `connections/get` bodies, in order.
pub fn read(
    args: &Value,
    send: impl Fn(&[Value]) -> Vec<Result<Value, String>>,
) -> Result<Value, ToolError> {
    let refuse = |message: &str| Err(ToolError::new(message));
    let Ok(url) = Url::parse(args.get("url").and_then(Value::as_str).unwrap_or("")) else {
        return refuse("Invalid URL");
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some_and(|p| !p.is_empty())
        || url.query().is_some_and(|q| !q.is_empty())
        || url.fragment().is_some_and(|f| !f.is_empty())
    {
        return refuse("Use a credential-free engine base URL.");
    }
    let Some(connection) = connection_name(args.get("connection")) else {
        return refuse("Select an approved connection name.");
    };
    let base = url.path().strip_suffix('/').unwrap_or(url.path());
    let probes = [
        ("health", "/health"),
        ("models", "/v1/models"),
        ("props", "/props"),
        ("metrics", "/metrics"),
    ];
    let bodies = probes.map(|(_, path)| {
        json!({
            "connection": connection,
            "path": format!("{base}{path}"),
            "expectedOrigin": url.origin().ascii_serialization(),
        })
    });

    let started = Instant::now();
    let mut warnings = Vec::new();
    let mut out = Map::new();
    let engine = args.get("engineId").and_then(Value::as_str).unwrap_or("");
    out.insert("engineId".to_owned(), json!(engine));
    let mut answered = false;
    for ((key, _), answer) in probes.into_iter().zip(send(&bodies)) {
        match answer {
            Ok(a) if given(a.get("ok")) => {
                answered = true;
                if let Some(body) = a.get("body") {
                    out.insert(key.to_owned(), body.clone());
                }
            }
            Ok(a) => {
                let hint = if key == "metrics" {
                    " (enable --metrics)"
                } else {
                    ""
                };
                warnings.push(format!("{key}: {}{hint}", status(&a)));
            }
            Err(e) => warnings.push(format!("{key}: {e}")),
        }
    }
    if !answered {
        return Err(ToolError::new(warnings.join("; ")));
    }

    let telemetry = args.get("telemetryConnection");
    if given(telemetry) {
        let Some(name) = connection_name(telemetry) else {
            return refuse("Invalid telemetry connection name.");
        };
        let answer = send(&[json!({ "connection": name, "path": "/telemetry" })]).pop();
        host_telemetry(answer, &mut out, &mut warnings);
    }
    out.insert("at".to_owned(), json!(time::iso(time::now())));
    let latency = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    out.insert("latencyMs".to_owned(), json!(latency));
    out.insert("warnings".to_owned(), json!(warnings));
    Ok(Value::Object(out))
}

fn host_telemetry(
    answer: Option<Result<Value, String>>,
    out: &mut Map<String, Value>,
    warnings: &mut Vec<String>,
) {
    let answer = match answer {
        Some(Ok(a)) => a,
        Some(Err(e)) => return warnings.push(format!("Host collector: {e}")),
        None => return warnings.push("Host collector: no answer".to_owned()),
    };
    let body = answer.get("body").unwrap_or(&Value::Null);
    let Some(host) = body
        .get("host")
        .filter(|h| given(answer.get("ok")) && given(Some(h)))
    else {
        return warnings.push(format!("Host collector: {}", status(&answer)));
    };
    let age = body
        .get("at")
        .and_then(Value::as_str)
        .and_then(time::parse)
        .map(|at| time::now() - at);
    if !age.is_some_and(|a| (-SKEW_MS..=STALE_MS).contains(&a)) {
        return warnings.push(
            "Host collector snapshot stale or clock skewed; host values withheld.".to_owned(),
        );
    }
    out.insert("host".to_owned(), host.clone());
    if let Some(scope) = body.get("scope") {
        out.insert("hostScope".to_owned(), scope.clone());
    }
    let said = body.get("warnings").and_then(Value::as_array);
    warnings.extend(
        said.into_iter()
            .flatten()
            .map(|w| w.as_str().map_or_else(|| w.to_string(), str::to_owned)),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn args(extra: &[(&str, &str)]) -> Value {
        let mut a =
            json!({ "url": "https://engine.example.com/base/", "connection": "engine_api" });
        for (k, v) in extra {
            a[*k] = json!(v);
        }
        a
    }

    fn each(
        f: impl Fn(&Value) -> Result<Value, String>,
    ) -> impl Fn(&[Value]) -> Vec<Result<Value, String>> {
        move |bodies| bodies.iter().map(&f).collect()
    }

    #[test]
    fn reads_fixed_paths_through_the_named_connection_and_says_partial_failures() {
        let seen = RefCell::new(Vec::new());
        let out = read(&args(&[("engineId", "e1")]), each(|b| {
            seen.borrow_mut().push(b.clone());
            Ok(if b["path"] == "/base/metrics" {
                json!({ "ok": false, "status": 501 })
            } else {
                json!({ "ok": true, "status": 200, "body": { "data": [{ "id": "Example model" }] } })
            })
        }))
        .unwrap();
        let paths = [
            "/base/health",
            "/base/v1/models",
            "/base/props",
            "/base/metrics",
        ];
        let expected = paths.map(|p| json!({ "connection": "engine_api", "path": p, "expectedOrigin": "https://engine.example.com" }));
        assert_eq!(*seen.borrow(), expected);
        assert_eq!(
            out["warnings"],
            json!(["metrics: HTTP 501 (enable --metrics)"])
        );
        assert_eq!(out["models"]["data"][0]["id"], "Example model");
        assert_eq!(out["engineId"], "e1");
        assert!(out.get("metrics").is_none());
    }

    #[test]
    fn all_probes_failed_is_an_error_never_a_snapshot() {
        let e = read(&args(&[]), each(|_| Err("Denied".into()))).unwrap_err();
        assert_eq!(
            e.message,
            "health: Denied; models: Denied; props: Denied; metrics: Denied"
        );
    }

    #[test]
    fn host_telemetry_is_used_while_fresh_only() {
        let run = |at: String| {
            read(&args(&[("telemetryConnection", "collector")]), each(move |b| {
                Ok(if b["connection"] == "collector" {
                    assert_eq!(b["path"], "/telemetry");
                    json!({ "ok": true, "body": { "at": at, "host": { "cpuPercent": 1 }, "scope": "Host", "warnings": ["w"] } })
                } else {
                    json!({ "ok": true, "body": {} })
                })
            }))
            .unwrap()
        };
        let fresh = run(time::iso(time::now()));
        assert_eq!(fresh["host"]["cpuPercent"], 1);
        assert_eq!(fresh["warnings"], json!(["w"]));
        for bad in ["2020-01-01T00:00:00Z", "2099-01-01T00:00:00Z", "?"] {
            let out = run(bad.to_owned());
            assert!(out.get("host").is_none());
            assert!(out["warnings"][0].as_str().unwrap().contains("stale"));
        }
    }

    #[test]
    fn refuses_credentials_other_schemes_and_bad_connection_names() {
        let never = |_: &[Value]| -> Vec<Result<Value, String>> { panic!("nothing is sent") };
        for url in [
            "",
            "file:///x",
            "http://user:secret@example.org",
            "http://a/?token=x",
            "http://a/#x",
        ] {
            assert!(
                read(&json!({ "url": url, "connection": "a" }), never).is_err(),
                "{url}"
            );
        }
        for connection in [json!(null), json!(""), json!("a b"), json!("x".repeat(81))] {
            let a = json!({ "url": "http://a", "connection": connection });
            assert!(read(&a, never).is_err());
        }
    }
}
