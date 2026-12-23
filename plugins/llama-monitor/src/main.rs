//! llama.cpp Monitor: read-only telemetry of llama.cpp engines through
//! admin-approved connections (runtime `wasm`). Credentials stay in Octipus.

mod engine;
mod metrics;
mod time;
mod transport;

use octipus_plugin_sdk::{Host, ToolError, require_host, serve};
use serde_json::{Value, json};

use metrics::given;

const SCOPE: &str = "connections:read";
const MAX_CHECKED: usize = 10;

fn connections(host: Option<&Host>) -> Result<Value, ToolError> {
    require_host(host)?.call(SCOPE, "GET", "/connections", None)
}

fn setup_check(host: Option<&Host>) -> Result<Value, ToolError> {
    let options = connections(host)?;
    check_connections(&options, |body| {
        require_host(host)?.call(SCOPE, "POST", "/connections/get", Some(body))
    })
}

fn check_connections(
    options: &Value,
    get: impl Fn(&Value) -> Result<Value, ToolError>,
) -> Result<Value, ToolError> {
    let list = options["connections"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let not_ready = |message: &str| Ok(json!({ "ok": false, "message": message }));
    if list.is_empty() {
        return not_ready("Select a connection and its read access in plugin setup.");
    }
    if list.len() > MAX_CHECKED {
        return not_ready(
            "More than ten connections are configured. Test smaller groups to keep readiness checks bounded.",
        );
    }
    let mut problems = Vec::new();
    for c in list {
        let id = c["id"].as_str().unwrap_or("connection");
        let approved = |p: &&str| {
            c["paths"]
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x == *p))
        };
        let Some(path) = ["/health", "/telemetry"].into_iter().find(approved) else {
            problems.push(format!("{id}: no health or telemetry read approved"));
            continue;
        };
        let answer = get(&json!({ "connection": c["id"], "path": path }))?;
        if !given(answer.get("ok")) {
            problems.push(format!("{id}: HTTP {}", answer["status"]));
        }
    }
    let message = if problems.is_empty() {
        "Approved engine and telemetry connections responded successfully.".to_owned()
    } else {
        problems.join("; ")
    };
    Ok(json!({ "ok": problems.is_empty(), "message": message }))
}

fn read_engine(args: &Value, host: Option<&Host>) -> Result<Value, ToolError> {
    let host = host.filter(|h| h.scopes.iter().any(|s| s == SCOPE));
    engine::read(args, |bodies| {
        host.map_or_else(
            || {
                let refused = "Approve connections:read for this plugin, then enable it.";
                bodies.iter().map(|_| Err(refused.to_owned())).collect()
            },
            |h| transport::read_all(h, bodies),
        )
    })
}

fn handle(tool: &str, args: &Value, host: Option<&Host>) -> Result<Value, ToolError> {
    match tool {
        "connection_options" => connections(host),
        "setup_check" => setup_check(host),
        "read_engine" => read_engine(args, host),
        "parse_snapshot" => metrics::normalize(args.get("snapshot"), args.get("previous")),
        "summarize_session" => metrics::summarize(args.get("samples")),
        _ => Err(ToolError::new("Unknown tool")),
    }
}

fn tools() -> Value {
    serde_json::from_str(include_str!("tools.json")).expect("tools.json is valid JSON")
}

fn main() {
    serve("llama-monitor", env!("CARGO_PKG_VERSION"), &tools(), handle);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_exactly_the_declared_tools() {
        let manifest: Value = serde_json::from_str(include_str!("../octipus-plugin.json")).unwrap();
        let tools = tools();
        let mut listed: Vec<_> = tools
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        let mut declared: Vec<_> = manifest["tools"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        listed.sort_unstable();
        declared.sort_unstable();
        assert_eq!(listed, declared);
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn a_call_without_the_approved_scope_says_what_to_do() {
        let args = json!({ "url": "https://engine.example.com", "connection": "engine_api" });
        let host = Host {
            url: "http://h".into(),
            token: "t".into(),
            scopes: vec!["store:read".into()],
        };
        for h in [None, Some(&host)] {
            let e = handle("read_engine", &args, h).unwrap_err();
            assert!(e.message.contains("Approve connections:read"));
            assert!(handle("connection_options", &json!({}), h).is_err());
        }
    }

    #[test]
    fn setup_check_reads_each_approved_connection_once() {
        let check = |options: Value| {
            check_connections(&options, |b| {
                Ok(json!({ "ok": b["connection"] == "a" && b["path"] == "/health", "status": 503 }))
            })
            .unwrap()
        };
        assert_eq!(check(json!({ "connections": [] }))["ok"], false);
        assert_eq!(
            check(json!({ "connections": vec![json!({ "id": "a" }); 11] }))["ok"],
            false
        );
        assert_eq!(
            check(json!({ "connections": [{ "id": "a", "paths": ["/telemetry", "/health"] }] }))["ok"],
            true
        );
        assert_eq!(
            check(
                json!({ "connections": [{ "id": "b", "paths": ["/telemetry"] }, { "id": "c", "paths": ["/props"] }] })
            ),
            json!({ "ok": false, "message": "b: HTTP 503; c: no health or telemetry read approved" })
        );
    }
}
