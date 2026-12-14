//! "What it asks for" as the plain lines of the PR comment (scripts/lib/asks-for.mjs
//! `asksForLines`): each section's lead, the items of contributions and pages,
//! and the notes shown as warnings. The site keeps the JavaScript module for
//! the full sections; keep the strings in step with it.

use crate::js::{arr, jn, tl};
use crate::permissions::store_words;
use crate::util::{json, safe_int, truthy};
use serde_json::Value;

const EGRESS_SCOPES: [&str; 4] = ["web:read", "model:complete", "agent:run", "mail:send"];
const MODEL_CLI_TOOLS_APPROVAL: &str = "model:cli-tools";
const MODEL_CLI_TOOLS_WARNING: &str = "Its model calls may run on CLI agents with their own tools (shell, files) as the Octipus server user; only approve if its prompts never carry outside data.";

fn egress_read_warning(scopes: &[&str]) -> String {
    let out: Vec<&str> = scopes.iter().copied().filter(|s| EGRESS_SCOPES.contains(s)).collect();
    let reads: Vec<&str> = scopes.iter().copied().filter(|s| s.ends_with(":read") && *s != "web:read" && *s != "store:read").collect();
    if out.is_empty() || reads.is_empty() {
        return String::new();
    }
    format!(
        "Warning: with {} and {} together, this package can send what it reads anywhere. It is limited to data at protection level 1.",
        out.join(" and "),
        reads.join(", ")
    )
}

fn effect_of(p: &Value, tool: Option<&Value>, given: Option<&Value>) -> String {
    if truthy(given) {
        return tl(given);
    }
    let t = arr(p.get("tools")).iter().find(|x| x.is_object() && tool.is_some_and(|tool| x.get("name") == Some(tool)));
    match t.and_then(|t| t.get("effect")).filter(|e| !e.is_null()) {
        Some(e) => tl(Some(e)),
        None => "?".into(),
    }
}

fn roles(r: Option<&Value>) -> String {
    let list: Vec<String> = match r {
        Some(Value::Array(a)) => a.iter().map(|x| jn(Some(x))).collect(),
        r if truthy(r) => vec![tl(r)],
        _ => vec![],
    };
    if list.is_empty() {
        "every agent".into()
    } else {
        format!("agents of the roles {}", list.join(", "))
    }
}

fn join(v: Option<&Value>, sep: &str) -> String {
    arr(v).iter().map(|x| jn(Some(x))).collect::<Vec<_>>().join(sep)
}

/// The summary as plain lines (for the PR comment).
pub fn asks_for_lines(perm: Option<&Value>, name: Option<&str>) -> Vec<String> {
    let empty = Value::Object(Default::default());
    let p = perm.filter(|v| !v.is_null()).unwrap_or(&empty);
    let plugin_name = name.map(str::to_string).unwrap_or_else(|| match p.get("name") {
        None | Some(Value::Null) => String::new(),
        v => tl(v),
    });
    let mut lines = Vec::new();

    if !arr(p.get("companions")).is_empty() {
        lines.push("Included services installed manually on another machine".to_string());
    }
    let tools = arr(p.get("tools"));
    lines.push(format!(
        "tools: {}",
        if tools.is_empty() {
            "none".into()
        } else {
            tools.iter().map(|t| format!("{} ({})", tl(t.get("name")), tl(t.get("effect")))).collect::<Vec<_>>().join(", ")
        }
    ));
    let network = p.get("network");
    lines.push(format!("hosts: {}", if arr(network).is_empty() { "none".into() } else { join(network, ", ") }));

    let host: Vec<&str> = arr(p.get("host")).iter().filter_map(Value::as_str).collect();
    if !arr(p.get("host")).is_empty() {
        lines.push(format!("host API: {}", join(p.get("host"), ", ")));
        let warning = egress_read_warning(&host);
        if !warning.is_empty() {
            lines.push(warning);
        }
    }
    for (id, what) in [("secrets", "secrets"), ("settings", "settings")] {
        if !arr(p.get(id)).is_empty() {
            lines.push(format!("{what}: {}", join(p.get(id), ", ")));
        }
    }
    if let Some(q) = p.get("store").filter(|s| s.is_object()).and_then(|s| s.get("quotaBytes")).and_then(safe_int) {
        lines.push(store_words(q));
    }

    let c = p.get("contributions").filter(|c| !c.is_null()).unwrap_or(&empty);
    let mut items = Vec::new();
    let input = |x: &Value, pre: &str| x.get("input").map(|i| format!("{pre}{}", json(i))).unwrap_or_default();
    for x in arr(c.get("commands")) {
        if !x.is_object() {
            items.push(format!("command /{}", tl(Some(x))));
            continue;
        }
        let desc = if truthy(x.get("description")) { format!(": {}", tl(x.get("description"))) } else { String::new() };
        items.push(format!(
            "command /{} → {} ({}){}, run as the user who types it{desc}",
            tl(x.get("name")),
            tl(x.get("tool")),
            effect_of(p, x.get("tool"), x.get("effect")),
            input(x, " with ")
        ));
    }
    for x in arr(c.get("schedules")) {
        if !x.is_object() {
            items.push(format!("schedule {}", tl(Some(x))));
            continue;
        }
        items.push(format!(
            "schedule {} {} (UTC) → {} ({}){}, run as the installing admin, unattended",
            tl(x.get("id")),
            tl(x.get("cron")),
            tl(x.get("tool")),
            effect_of(p, x.get("tool"), x.get("effect")),
            input(x, " with ")
        ));
    }
    for x in arr(c.get("events")) {
        if !x.is_object() {
            items.push(format!("on {}", tl(Some(x))));
            continue;
        }
        items.push(format!(
            "on {} of every user → {} ({}), run as that user (ids only)",
            tl(x.get("on")),
            tl(x.get("tool")),
            effect_of(p, x.get("tool"), x.get("effect"))
        ));
    }
    if let Some(x) = c.get("context").filter(|x| x.is_object()) {
        items.push(format!(
            "context: {} ({}) receives the message of every turn of every user — root agents and workers, {} — and its answer is put in front of the agent",
            tl(x.get("tool")),
            effect_of(p, x.get("tool"), x.get("effect")),
            roles(x.get("roles"))
        ));
    }
    if let Some(x) = c.get("prompt").filter(|x| x.is_object()) {
        let sha = if truthy(x.get("sha256")) { format!(" (sha256 {})", tl(x.get("sha256"))) } else { String::new() };
        items.push(format!(
            "prompt: {} is added to the system prompt of {}, for every user, fenced as third-party text{sha}",
            tl(x.get("file")),
            roles(x.get("roles"))
        ));
    }
    if !items.is_empty() {
        lines.push("What it adds besides tools; nothing of it is active until an admin approves it when enabling.".into());
        lines.extend(items.into_iter().map(|i| format!("  {i}")));
    }

    let pages: Vec<&Value> = arr(p.get("pages")).iter().filter(|pg| pg.is_object()).collect();
    if !pages.is_empty() {
        lines.push(format!(
            "pages: {}",
            pages
                .iter()
                .map(|pg| format!("{} (/plugins/{plugin_name}/{})", tl(pg.get("title")), tl(pg.get("path"))))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        for pg in &pages {
            lines.push(format!("  Adds the page \"{}\": /{} → {}", tl(pg.get("title")), tl(pg.get("path")), tl(pg.get("entry"))));
        }
        if let Some(ui) = p.get("ui").filter(|u| u.is_object()) {
            let sha = if truthy(ui.get("sha256")) { format!(", sha256 {}", tl(ui.get("sha256"))) } else { String::new() };
            lines.push(format!("  Serves its page files: {}/{sha}", tl(ui.get("dir"))));
        }
    }

    let dashboards: Vec<&Value> = arr(p.get("dashboards")).iter().filter(|d| d.is_object()).collect();
    if !dashboards.is_empty() {
        lines.push(format!("dashboards: {}", dashboards.iter().map(|d| jn(d.get("title"))).collect::<Vec<_>>().join(", ")));
    }

    if truthy(p.get("trustedInput")) {
        let t = &p["trustedInput"];
        let reason = if t.is_object() { t.get("reason") } else { p.get("trustedInputReason") };
        let reason = if truthy(reason) { format!(" (\"{}\")", tl(reason)) } else { String::new() };
        lines.push(format!("It declares model.trustedInput{reason}, not approved: enabling leaves its model calls off CLI lanes."));
        lines.push(format!("If an admin approves {MODEL_CLI_TOOLS_APPROVAL}: {MODEL_CLI_TOOLS_WARNING}"));
    }
    if let Some(n) = p.get("maxProtection").filter(|n| n.is_number()) {
        lines.push(format!(
            "maxProtection {}: the highest protection level (1-4) of data it may see. A call from a conversation holding content above it is refused.",
            tl(Some(n))
        ));
    }
    lines
}
