//! "What it asks for": a plugin's permissions in the words Octipus's own
//! admin page uses, so a listing on plugins.octipus.cc reads like the
//! confirmation an admin sees when enabling the plugin. Keep these strings in
//! step with that page; they are copied, not invented.
//!
//! [`asks_for`] gives the sections the site's plugin page draws (`store
//! site-data` writes them for it); [`asks_for_lines`] the plain lines of the
//! PR comment: each section's lead, the items of contributions and pages,
//! and the notes shown as warnings.

use crate::js::{arr, jn, tl};
use crate::permissions::{store_words, STORE_SCOPES};
use crate::util::{json, safe_int, truthy};
use serde_json::{json as j, Map, Value};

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

const EFFECT_READ: &str = "Reads only. Allowed by default; a user's rule can ask or deny.";
const EFFECT_WRITE: &str = "Changes data in the connected system. Asks by default.";
const EFFECT_EXTERNAL: &str = "An effect outside the organisation: a payment, a message to a person, a post. Always asks; a rule can deny it but never allow it, and an unattended run is refused.";
const HOST_TOKEN_WHEN: &str = "A call gets a short-lived token for them (at most 30 seconds, for that call only) only when a user starts it: a tool call of their own agent in their conversation, a slash command they type, or a button on the package's page. Schedules, events and context calls never get one. The token acts as that user, within their own data and permission rules. An upgrade asks for this approval again.";
const AGENT_RUN_NOTE: &str = "agent:run starts background agent runs as the user who asks (from a write tool only): the host's own agent of a role, with web search, the user's knowledge and documents (no shell, messages or mail), unattended (nothing is asked; an ASK is refused), for up to 20 minutes and plugins.hostAgentRunTokens tokens a run, counted in the user's daily plugin allowance and spend budgets. The package gets only the run's id and its final text.";
const DOCUMENTS_WRITE_NOTE: &str =
    "documents:write creates text documents in the user's Documents and updates the ones this package created, as that user, marked with the package and tool that made them.";
const MAIL_READ_NOTE: &str = "mail:read lists and reads the user's mail: the Mail module's mailboxes (each message at its own protection level) and the connected Gmail or Microsoft 365 inbox (counted as level 4: it carries no level). Messages above what the plugin may see stay hidden.";
const MAIL_DRAFT_NOTE: &str = "mail:draft saves drafts as the user, marked with the plugin that wrote them. It never sends: the user reviews and sends a draft from Octipus or their mail app. A plugin that only drafts keeps its full protection level. A draft in the connected Gmail or Microsoft 365 inbox is stored at Google or Microsoft, like everything in that inbox.";
const MAIL_SEND_NOTE: &str = "mail:send sends mail as the user to any address, from an external tool only (each call is asked about by the user's permission rules; a schedule or event never sends): one message per approved call, at most 20 an hour. What it sends leaves the house, so the plugin is limited to data at protection level 1.";
const CALENDAR_NOTE: &str = "The calendars connected in Settings → Integrations (Google, Microsoft 365), in the personal workspace only. Events carry no protection level of their own: they count as the level an admin sets (plugins.calendarProtectionLevel, default 3). calendar:write adds events and changes only the ones this plugin added.";
const DASHBOARD_NOTE: &str = "Octipus draws a dashboard itself: no code of the plugin runs in the browser. Each widget shows what one of the plugin's read tools returns, called as the user who opens it, with the arguments listed here and no access to the user's Octipus data; text is shown as text, and a link only to a public host the plugin declares.";
const STORE_NOTE: &str = "Octipus keeps this data for each user apart: the plugin only ever reaches the data of the user it acts for, never another user's. Each user can delete theirs in Settings → My plugin usage; uninstalling the plugin deletes everyone's.";

fn scope_notes(scopes: &[&str]) -> Vec<Value> {
    let has = |s: &str| scopes.contains(&s);
    [
        (has("agent:run"), AGENT_RUN_NOTE),
        (has("documents:write"), DOCUMENTS_WRITE_NOTE),
        (has("mail:read"), MAIL_READ_NOTE),
        (has("mail:draft"), MAIL_DRAFT_NOTE),
        (has("mail:send"), MAIL_SEND_NOTE),
        (has("calendar:read") || has("calendar:write"), CALENDAR_NOTE),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .map(|(_, n)| j!(n))
    .collect()
}

fn section(id: &str, title: &str, lead: String, items: Vec<Value>, notes: Vec<Value>) -> Value {
    j!({ "id": id, "title": title, "lead": lead, "items": items, "notes": notes })
}

fn item(text: String) -> Value {
    j!({ "text": text })
}

fn code(c: &Value) -> Value {
    j!({ "code": c })
}

/// The sections of "What it asks for", each `{ id, title, lead, items: [{ text?, code?, tone? }], notes: [text | { text, tone }] }`.
/// `tone` is "warn" for what the admin page shows as a warning.
pub fn asks_for(perm: Option<&Value>, name: Option<&str>) -> Vec<Value> {
    let empty = Value::Object(Map::new());
    let p = perm.filter(|v| !v.is_null()).unwrap_or(&empty);
    let plugin_name = name.map(str::to_string).unwrap_or_else(|| jn(p.get("name")));
    let mut sections = Vec::new();

    let companions = arr(p.get("companions"));
    if !companions.is_empty() {
        let items = companions
            .iter()
            .map(|c| {
                let optional = if truthy(c.get("optional")) { "optional; " } else { "" };
                j!({ "code": c.get("id"), "text": format!("{} — {optional}{}", tl(c.get("title")), tl(c.get("runsOn"))) })
            })
            .collect();
        let note = "Not installed or started by Octipus. Review the bundle and guide; uninstalling the plugin leaves external services unchanged.";
        sections.push(section(
            "companions",
            "Companion services",
            "Included services installed manually on another machine".into(),
            items,
            vec![j!(note)],
        ));
    }

    let tools = arr(p.get("tools"));
    let lead = if tools.is_empty() {
        "none".into()
    } else {
        tools.iter().map(|t| format!("{} ({})", tl(t.get("name")), tl(t.get("effect")))).collect::<Vec<_>>().join(", ")
    };
    let items = tools
        .iter()
        .map(|t| {
            let effect = t.get("effect").and_then(Value::as_str).unwrap_or("");
            let text = match effect {
                "read" => EFFECT_READ,
                "write" => EFFECT_WRITE,
                "external" => EFFECT_EXTERNAL,
                _ => "an effect Octipus does not know; it is refused.",
            };
            let mut i = j!({ "code": t.get("name"), "text": format!("{}: {text}", tl(t.get("effect"))) });
            if effect == "external" {
                i["tone"] = j!("warn");
            }
            i
        })
        .collect();
    sections.push(section("tools", "Tools", format!("tools: {lead}"), items, vec![]));

    let network = arr(p.get("network"));
    let note = if network.is_empty() {
        "No network hosts: under the sandbox it has no network at all."
    } else {
        "The package reaches only these hosts, on 443 and 80 unless a port is given, through its own egress proxy; that is enforced under the sandbox."
    };
    let lead = if network.is_empty() { "none".into() } else { join(p.get("network"), ", ") };
    sections.push(section("network", "Network", format!("hosts: {lead}"), network.iter().map(code).collect(), vec![j!(note)]));

    let host_v = arr(p.get("host"));
    let host: Vec<&str> = host_v.iter().filter_map(Value::as_str).collect();
    if !host_v.is_empty() {
        let warning = egress_read_warning(&host);
        let mut notes = Vec::new();
        if !warning.is_empty() {
            notes.push(j!({ "text": warning, "tone": "warn" }));
        }
        notes.extend(scope_notes(&host));
        notes.push(j!(HOST_TOKEN_WHEN));
        sections.push(section(
            "host",
            "Host API",
            format!("host API: {}", join(p.get("host"), ", ")),
            host_v.iter().map(code).collect(),
            notes,
        ));
    }

    for (id, title) in [("secrets", "Secrets"), ("settings", "Settings")] {
        let names = arr(p.get(id));
        if !names.is_empty() {
            sections.push(section(id, title, format!("{id}: {}", join(p.get(id), ", ")), names.iter().map(code).collect(), vec![]));
        }
    }

    if let Some(q) = p.get("store").filter(|s| s.is_object()).and_then(|s| s.get("quotaBytes")).and_then(safe_int) {
        let scopes: Vec<&str> = host.iter().copied().filter(|s| STORE_SCOPES.contains(s)).collect();
        let scopes = if scopes.is_empty() { "no store scope".into() } else { scopes.join(", ") };
        sections.push(section(
            "store",
            "Store",
            store_words(q),
            vec![item(format!("store: up to {q} bytes per user ({scopes})"))],
            vec![j!(STORE_NOTE)],
        ));
    }

    let c = p.get("contributions").filter(|c| !c.is_null()).unwrap_or(&empty);
    let mut items = Vec::new();
    let input = |x: &Value, pre: &str| x.get("input").map(|i| format!("{pre}{}", json(i))).unwrap_or_default();
    for x in arr(c.get("commands")) {
        if !x.is_object() {
            items.push(item(format!("command /{}", tl(Some(x)))));
            continue;
        }
        let desc = if truthy(x.get("description")) { format!(": {}", tl(x.get("description"))) } else { String::new() };
        items.push(item(format!(
            "command /{} → {} ({}){}, run as the user who types it{desc}",
            tl(x.get("name")),
            tl(x.get("tool")),
            effect_of(p, x.get("tool"), x.get("effect")),
            input(x, " with ")
        )));
    }
    for x in arr(c.get("schedules")) {
        if !x.is_object() {
            items.push(item(format!("schedule {}", tl(Some(x)))));
            continue;
        }
        items.push(item(format!(
            "schedule {} {} (UTC) → {} ({}){}, run as the installing admin, unattended",
            tl(x.get("id")),
            tl(x.get("cron")),
            tl(x.get("tool")),
            effect_of(p, x.get("tool"), x.get("effect")),
            input(x, " with ")
        )));
    }
    for x in arr(c.get("events")) {
        if !x.is_object() {
            items.push(item(format!("on {}", tl(Some(x)))));
            continue;
        }
        items.push(item(format!(
            "on {} of every user → {} ({}), run as that user (ids only)",
            tl(x.get("on")),
            tl(x.get("tool")),
            effect_of(p, x.get("tool"), x.get("effect"))
        )));
    }
    if let Some(x) = c.get("context").filter(|x| x.is_object()) {
        let text = format!(
            "context: {} ({}) receives the message of every turn of every user — root agents and workers, {} — and its answer is put in front of the agent",
            tl(x.get("tool")),
            effect_of(p, x.get("tool"), x.get("effect")),
            roles(x.get("roles"))
        );
        items.push(j!({ "text": text, "tone": "warn" }));
    }
    if let Some(x) = c.get("prompt").filter(|x| x.is_object()) {
        let sha = if truthy(x.get("sha256")) { format!(" (sha256 {})", tl(x.get("sha256"))) } else { String::new() };
        items.push(item(format!(
            "prompt: {} is added to the system prompt of {}, for every user, fenced as third-party text{sha}",
            tl(x.get("file")),
            roles(x.get("roles"))
        )));
    }
    if !items.is_empty() {
        let lead = "What it adds besides tools; nothing of it is active until an admin approves it when enabling.";
        sections.push(section("contributions", "Contributions", lead.into(), items, vec![]));
    }

    let pages: Vec<&Value> = arr(p.get("pages")).iter().filter(|pg| pg.is_object()).collect();
    if !pages.is_empty() {
        let lead = pages
            .iter()
            .map(|pg| format!("{} (/plugins/{plugin_name}/{})", tl(pg.get("title")), tl(pg.get("path"))))
            .collect::<Vec<_>>()
            .join(", ");
        let mut items: Vec<Value> = pages
            .iter()
            .map(|pg| item(format!("Adds the page \"{}\": /{} → {}", tl(pg.get("title")), tl(pg.get("path")), tl(pg.get("entry")))))
            .collect();
        if let Some(ui) = p.get("ui").filter(|u| u.is_object()) {
            let sha = if truthy(ui.get("sha256")) { format!(", sha256 {}", tl(ui.get("sha256"))) } else { String::new() };
            items.push(item(format!("Serves its page files: {}/{sha}", tl(ui.get("dir")))));
        }
        let note = "Its pages are added to the sidebar while it is enabled, and run in a sandboxed frame that reaches the package only through the page bridge.";
        sections.push(section("pages", "Pages", format!("pages: {lead}"), items, vec![j!(note)]));
    }

    let dashboards: Vec<&Value> = arr(p.get("dashboards")).iter().filter(|d| d.is_object()).collect();
    if !dashboards.is_empty() {
        let lead = dashboards.iter().map(|d| jn(d.get("title"))).collect::<Vec<_>>().join(", ");
        let items = dashboards
            .iter()
            .map(|d| {
                let widgets = arr(d.get("widgets"))
                    .iter()
                    .map(|w| {
                        let input = w.get("input").map(|i| format!(" {}", json(i))).unwrap_or_default();
                        format!("{} ({}) ← {}{input}", tl(w.get("title")), tl(w.get("type")), tl(w.get("tool")))
                    })
                    .collect::<Vec<_>>()
                    .join("; ");
                item(format!("Adds the dashboard \"{}\": {widgets}", tl(d.get("title"))))
            })
            .collect();
        sections.push(section("dashboards", "Dashboards", format!("dashboards: {lead}"), items, vec![j!(DASHBOARD_NOTE)]));
    }

    if truthy(p.get("trustedInput")) {
        let t = &p["trustedInput"];
        let reason = if t.is_object() { t.get("reason") } else { p.get("trustedInputReason") };
        let reason = if truthy(reason) { format!(" (\"{}\")", tl(reason)) } else { String::new() };
        let lead = format!("It declares model.trustedInput{reason}, not approved: enabling leaves its model calls off CLI lanes.");
        let note = j!({ "text": format!("If an admin approves {MODEL_CLI_TOOLS_APPROVAL}: {MODEL_CLI_TOOLS_WARNING}"), "tone": "warn" });
        sections.push(section("trustedInput", "Model calls on CLI lanes", lead, vec![], vec![note]));
    }
    if let Some(n) = p.get("maxProtection").filter(|n| n.is_number()) {
        let lead = format!(
            "maxProtection {}: the highest protection level (1-4) of data it may see. A call from a conversation holding content above it is refused.",
            tl(Some(n))
        );
        sections.push(section("maxProtection", "Protection level", lead, vec![], vec![]));
    }
    sections
}

/// The summary as plain lines (for the PR comment).
pub fn asks_for_lines(perm: Option<&Value>, name: Option<&str>) -> Vec<String> {
    let mut lines = Vec::new();
    for s in asks_for(perm, name) {
        lines.push(jn(s.get("lead")));
        if matches!(s["id"].as_str(), Some("contributions" | "pages")) {
            lines.extend(arr(s.get("items")).iter().map(|i| format!("  {}", jn(i.get("text")))));
        }
        lines.extend(arr(s.get("notes")).iter().filter(|n| n.get("tone").and_then(Value::as_str) == Some("warn")).map(|n| jn(n.get("text"))));
    }
    lines
}
