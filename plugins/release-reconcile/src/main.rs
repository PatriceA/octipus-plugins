//! Release reconciliation (runtime `wasm`).
//!
//! The plugin never reads files, runs commands or holds credentials. Profiles
//! and run records live in the per-user, per-workspace store (`store:read`,
//! `store:write`). Evidence is gathered by the Octipus host (`repos:collect`):
//! a background run of fixed Git reads in the user's execution environment and
//! paginated GETs through admin-approved connections. This server only builds
//! the typed request, keeps the run id, and turns the evidence into a
//! deterministic report ([`reconcile`]).

mod profile;
mod reconcile;
mod revert;
mod text;
mod time;

use octipus_plugin_sdk::{Host, ToolError, require_host, serve};
use serde_json::{Map, Value, json};

use profile::{collector_request, is_key, normalise_tickets, validate_profile, validate_run};
use text::{given, items, query_value, shown};

const COLLECT: &str = "repos:collect";
const READ: &str = "store:read";
const WRITE: &str = "store:write";

type Answer = Result<Value, ToolError>;

/// The host API: scope, method, path and body of one call.
type Api<'a> = &'a dyn Fn(&str, &str, &str, Option<&Value>) -> Answer;

fn refused(message: impl Into<String>) -> ToolError {
    ToolError::new(message)
}

/// A read whose absence is an answer: `None` for a 404.
fn found(answer: Answer) -> Result<Option<Value>, ToolError> {
    match answer {
        Err(e) if e.status == Some(404) => Ok(None),
        other => other.map(Some),
    }
}

/// A host refusal with its code, as `text (code)`.
fn with_code(e: ToolError) -> ToolError {
    match &e.code {
        Some(code) => ToolError {
            message: format!("{} ({code})", e.message),
            ..e
        },
        None => e,
    }
}

fn profile_id(v: &Value) -> Result<&str, ToolError> {
    v.as_str()
        .filter(|s| is_key(s))
        .ok_or_else(|| refused("Profile id is invalid"))
}

fn run_id(v: &Value) -> Result<&str, ToolError> {
    v.as_str()
        .filter(|s| s.len() == 36 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .ok_or_else(|| refused("runId is invalid"))
}

fn load_profile(api: Api, id: &Value) -> Answer {
    let id = profile_id(id)?;
    let entry = found(api(READ, "GET", &format!("/store/profiles/{id}"), None))?
        .ok_or_else(|| refused(format!("No saved profile {id} in this workspace")))?;
    validate_profile(entry.get("value")).map_err(refused)
}

fn profile_list(api: Api) -> Answer {
    let list = api(READ, "GET", "/store?prefix=profiles/&limit=200", None)?;
    let mut profiles = Vec::new();
    for k in items(&list["keys"]) {
        let path = format!("/store/{}", shown(&k["key"]));
        if let Some(e) = found(api(READ, "GET", &path, None))? {
            let p = &e["value"];
            profiles.push(json!({ "id": p["id"], "name": p["name"], "repos": items(&p["repos"]).len(), "updatedAt": k["updatedAt"] }));
        }
    }
    Ok(json!({ "profiles": profiles, "truncated": list["truncated"] }))
}

fn profile_save(api: Api, args: &Value) -> Answer {
    let profile = validate_profile(args.get("profile")).map_err(refused)?;
    let path = format!("/store/profiles/{}", shown(&profile["id"]));
    let saved = api(WRITE, "PUT", &path, Some(&json!({ "value": profile })))?;
    Ok(json!({ "saved": true, "id": profile["id"], "version": saved["version"] }))
}

fn profile_delete(api: Api, args: &Value) -> Answer {
    let id = profile_id(&args["id"])?;
    api(WRITE, "DELETE", &format!("/store/profiles/{id}"), None)?;
    Ok(json!({ "deleted": true, "id": id }))
}

fn setup_check(api: Api) -> Answer {
    let options = api(COLLECT, "GET", "/collector/environments", None)?;
    let ready =
        !items(&options["environments"]).is_empty() && !items(&options["connections"]).is_empty();
    let message = if ready {
        "Collector access is configured. Save a profile to compare its repositories and tracker."
    } else {
        "Choose approved folders and connections in plugin setup."
    };
    Ok(json!({ "ok": ready, "message": message }))
}

fn profile_resources(api: Api, args: &Value) -> Answer {
    let (environment, root, repository) = (
        &args["environmentId"],
        &args["root"],
        args.get("repository"),
    );
    if !given(environment) && !given(root) {
        return api(COLLECT, "GET", "/collector/environments", None);
    }
    let (Some(environment), Some(root), true) = (
        environment.as_str(),
        root.as_str(),
        repository.is_none_or(Value::is_string),
    ) else {
        return Err(refused("Choose an environment and folder."));
    };
    let mut path = format!(
        "/collector/repositories?environmentId={}&root={}",
        query_value(environment),
        query_value(root)
    );
    if let Some(r) = repository.and_then(Value::as_str).filter(|r| !r.is_empty()) {
        path.push_str(&format!("&repository={}", query_value(r)));
    }
    api(COLLECT, "GET", &path, None)
}

fn audit_start(api: Api, args: &Value) -> Answer {
    let profile = load_profile(api, &args["profileId"])?;
    let run = validate_run(args, &profile).map_err(refused)?;
    let request = collector_request(&profile, &run);
    let started = api(COLLECT, "POST", "/collector/runs", Some(&request))?;
    let id = shown(&started["id"]);
    // The profile as it was at the start: a report never mixes two versions of it.
    let record = json!({
        "value": { "runId": id, "profile": profile, "run": run, "startedAt": time::now_iso() },
        "ifVersion": 0,
    });
    if let Err(e) = api(WRITE, "PUT", &format!("/store/runs/{id}"), Some(&record)) {
        if let Err(c) = api(COLLECT, "DELETE", &format!("/collector/runs/{id}"), None) {
            eprintln!("release-reconcile: cancelling {id} failed: {}", c.message);
        }
        return Err(refused(format!(
            "The audit was not recorded and was cancelled: {}",
            e.message
        )));
    }
    Ok(json!({ "runId": id, "status": started["status"], "versions": run["versions"] }))
}

fn audit_status(api: Api, args: &Value) -> Answer {
    let id = run_id(&args["runId"])?;
    let entry = found(api(READ, "GET", &format!("/store/runs/{id}"), None))?
        .ok_or_else(|| refused("No audit with this id in this workspace"))?;
    let (profile, run) = (&entry["value"]["profile"], &entry["value"]["run"]);
    let view = api(COLLECT, "GET", &format!("/collector/runs/{id}"), None)?;
    let mut out: Map<String, Value> = Map::new();
    out.insert("runId".to_owned(), id.into());
    for field in ["status", "stage", "startedAt", "finishedAt"] {
        if let Some(v) = view.get(field) {
            out.insert(field.to_owned(), v.clone());
        }
    }
    out.insert("versions".to_owned(), run["versions"].clone());
    out.insert("profile".to_owned(), profile["name"].clone());
    let mut error = given(&view["error"]).then(|| view["error"].clone());
    if view["status"] == "interrupted" && error.is_none() {
        error = Some("Octipus restarted while collecting; start the audit again.".into());
    }
    if view["status"] == "done" {
        let evidence = &view["evidence"];
        if given(&view["withheld"]) {
            let level = &view["withheld"]["protectionLevel"];
            error = Some(format!("The evidence is classified above what this plugin may show (protection level {level}); an admin sets collector_protection_level.").into());
        } else if given(evidence) {
            let tracker = normalise_tickets(profile, evidence);
            let report = reconcile::reconcile(profile, run, evidence, &tracker);
            out.insert("report".to_owned(), report);
        } else {
            error = Some("The collector finished without evidence".into());
        }
    }
    if let Some(e) = error {
        out.insert("error".to_owned(), e);
    }
    Ok(Value::Object(out))
}

fn audit_list(api: Api) -> Answer {
    let list = api(READ, "GET", "/store?prefix=runs/&limit=200", None)?;
    let mut keys: Vec<&Value> = items(&list["keys"]).iter().collect();
    // Newest first: ISO instants sort as text.
    keys.sort_by(|a, b| b["updatedAt"].as_str().cmp(&a["updatedAt"].as_str()));
    let runs: Vec<Value> = keys
        .into_iter()
        .map(|k| {
            let key = shown(&k["key"]);
            json!({ "runId": key.strip_prefix("runs/").unwrap_or(&key), "updatedAt": k["updatedAt"] })
        })
        .collect();
    Ok(json!({ "runs": runs, "truncated": list["truncated"] }))
}

fn call(tool: &str, args: &Value, api: Api) -> Answer {
    match tool {
        "profile_list" => profile_list(api),
        "profile_get" => Ok(json!({ "profile": load_profile(api, &args["id"])? })),
        "profile_save" => profile_save(api, args),
        "profile_delete" => profile_delete(api, args),
        "setup_check" => setup_check(api),
        "profile_resources" => profile_resources(api, args),
        "collector_options" => api(COLLECT, "GET", "/collector/environments", None),
        "audit_start" => audit_start(api, args),
        "audit_status" => audit_status(api, args),
        "audit_list" => audit_list(api),
        "audit_cancel" => {
            let path = format!("/collector/runs/{}", run_id(&args["runId"])?);
            api(COLLECT, "DELETE", &path, None)
        }
        _ => Err(refused(format!("Unknown tool {tool}"))),
    }
}

fn handle(tool: &str, args: &Value, host: Option<&Host>) -> Answer {
    call(tool, args, &|scope, method, path, body| {
        require_host(host)?
            .call(scope, method, path, body)
            .map_err(with_code)
    })
}

fn tools() -> Value {
    serde_json::from_str(include_str!("tools.json")).expect("tools.json is valid JSON")
}

fn main() {
    serve(
        "release-reconcile",
        env!("CARGO_PKG_VERSION"),
        &tools(),
        handle,
    );
}

#[cfg(test)]
mod tests;
