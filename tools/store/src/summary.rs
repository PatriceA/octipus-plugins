//! The PR comment and step summary, rendered from check-result.json.
//!
//! Every string in a result can carry text from the pull request, so none is
//! written as Markdown: a line goes in an inline code span, several lines in a
//! fenced code block, each delimited by more backticks than the longest run
//! inside it, with control and bidi characters replaced.

use crate::asks_for::asks_for_lines;
use crate::js::{arr, tl};
use crate::util::{js_len, js_slice, s};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

pub const SUMMARY_MARKER: &str = "<!-- octipus-plugins:check-summary -->";

static UNSAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}\p{Co}\p{Zl}\p{Zp}]").unwrap());

fn clean(s: &str, keep_newlines: bool) -> String {
    let t = s.replace('\t', "  ").replace("\r\n", "\n");
    if keep_newlines {
        return t.split('\n').map(|l| UNSAFE.replace_all(l, "\u{FFFD}").into_owned()).collect::<Vec<_>>().join("\n");
    }
    UNSAFE.replace_all(&t.replace('\n', " "), "\u{FFFD}").into_owned()
}

fn longest_run(s: &str) -> usize {
    s.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// One line as an inline code span, whatever it contains.
pub fn code_span(s: &str, max: usize) -> String {
    let mut t = clean(s, false);
    if js_len(&t) > max {
        t = format!("{}…", js_slice(&t, max));
    }
    if t.is_empty() {
        return "` `".into();
    }
    let ticks = "`".repeat(longest_run(&t) + 1);
    let pad = if t.starts_with('`') || t.ends_with('`') || t.starts_with(' ') || t.ends_with(' ') {
        " "
    } else {
        ""
    };
    format!("{ticks}{pad}{t}{pad}{ticks}")
}

fn span(s: &str) -> String {
    code_span(s, 300)
}

/// Lines as a fenced code block, whatever they contain.
pub fn fence(text: &str, max: usize) -> String {
    let mut t = clean(text, true);
    if js_len(&t) > max {
        t = format!("{}\n… (cut: see the workflow log)", js_slice(&t, max));
    }
    let ticks = "`".repeat((longest_run(&t) + 1).max(3));
    format!("{ticks}text\n{t}\n{ticks}")
}

fn fenced(text: &str) -> String {
    fence(text, 6000)
}

fn list(items: &[Value]) -> String {
    items.iter().map(|i| format!("- {}", tl(Some(i)).replace('\n', "\n  "))).collect::<Vec<_>>().join("\n")
}

/// What the report knows from GitHub, not from the artifact.
#[derive(Default)]
pub struct Run {
    pub check_job: Option<String>,
    pub test_job: Option<String>,
}

pub fn render_summary(result: &Value, run: &Run) -> String {
    let mut lines: Vec<String> = vec![SUMMARY_MARKER.into(), "## Plugin checks".into(), String::new()];
    let plugins = arr(result.get("plugins"));
    fn some(o: &Option<String>) -> Option<&str> {
        o.as_deref().filter(|x| !x.is_empty())
    }
    if some(&run.check_job).is_some() || some(&run.test_job).is_some() {
        lines.push(format!(
            "Data checks: **{}** · plugin tests and smoke run (sandboxed, no network): **{}**",
            run.check_job.as_deref().unwrap_or("unknown"),
            run.test_job.as_deref().unwrap_or("unknown")
        ));
        lines.push(String::new());
    }
    let problems = arr(result.get("problems"));
    if !problems.is_empty() {
        lines.extend(["**This pull request cannot be merged as it is:**".into(), String::new(), fenced(&list(problems)), String::new()]);
    }
    let outside = arr(result.get("outside"));
    if !outside.is_empty() {
        let total = result.get("outsideTotal").filter(|v| !v.is_null()).map(|v| tl(Some(v))).unwrap_or_else(|| outside.len().to_string());
        lines.push(format!(
            "**Needs maintainer review:** it changes {total} path(s) outside `plugins/<name>/` (records, keys, scripts, site, workflows, OCTIPUS_REF, package files, tests or the template):"
        ));
        lines.extend([String::new(), fenced(&outside.iter().map(|o| tl(Some(o))).collect::<Vec<_>>().join("\n")), String::new()]);
    }
    let name_or_dir = |r: &Value| s(r.get("name")).or(s(r.get("dir"))).unwrap_or("").to_string();
    if plugins.is_empty() {
        lines.push(if outside.is_empty() { "Nothing changed." } else { "No plugin directory changed." }.into());
        lines.push(String::new());
    } else {
        let failed = plugins.iter().filter(|r| r["ok"] != true).count();
        let widened: Vec<&Value> = plugins.iter().filter(|r| r["widened"] == true).collect();
        lines.push(if failed > 0 {
            format!("**{failed} of {} plugin(s) failed.**", plugins.len())
        } else {
            format!("**All {} plugin(s) passed the data checks.**", plugins.len())
        });
        lines.push(String::new());
        lines.push(if widened.is_empty() {
            "Nothing asks for more than the published version.".into()
        } else {
            format!(
                "**Needs security review:** {} {} for something new or wider (a changed command, schedule, prompt, context or page counts when it asks for more).",
                widened.iter().map(|r| span(&name_or_dir(r))).collect::<Vec<_>>().join(", "),
                if widened.len() == 1 { "asks" } else { "ask" }
            )
        });
        lines.push(String::new());
    }
    for r in plugins {
        let title = match s(r.get("name")).filter(|n| !n.is_empty()) {
            Some(n) => format!("{n} {}", s(r.get("version")).unwrap_or("")).trim().to_string(),
            None => s(r.get("dir")).unwrap_or("").to_string(),
        };
        let ok = r["ok"] == true;
        let template = r["template"] == true;
        lines.push(format!("### {}: {}{}", span(&title), if ok { "passed" } else { "failed" }, if template { " (template)" } else { "" }));
        lines.push(String::new());
        let published = s(r.get("publishedVersion")).filter(|v| !v.is_empty());
        if let Some(v) = published {
            lines.extend([format!("Published: {}.", span(v)), String::new()]);
        } else if !template {
            lines.extend(["Not published yet.".into(), String::new()]);
        }
        let errors = arr(r.get("errors"));
        if !errors.is_empty() {
            lines.extend(["**Problems**".into(), String::new(), fenced(&list(errors)), String::new()]);
        }
        let warnings = arr(r.get("warnings"));
        if !warnings.is_empty() {
            lines.extend(["**Warnings**".into(), String::new(), fenced(&list(warnings)), String::new()]);
        }
        let steps = arr(r.get("steps"));
        if !steps.is_empty() {
            let text = steps.iter().map(|st| format!("{}: {}", tl(st.get("name")), tl(st.get("status")))).collect::<Vec<_>>().join("\n");
            lines.extend(["**Checks**".into(), String::new(), fenced(&text), String::new()]);
        }
        let perm = r.get("permissions").filter(|p| !p.is_null());
        if !template && perm.is_some() {
            let pv = span(s(r.get("publishedVersion")).unwrap_or("?"));
            let changes = arr(r.get("changes"));
            if r["firstVersion"] == true {
                let text = asks_for_lines(perm, s(r.get("name"))).join("\n");
                lines.extend(["**What it asks for** (a new plugin: all of it needs review)".into(), String::new(), fenced(&text), String::new()]);
            } else if !changes.is_empty() {
                let text = changes
                    .iter()
                    .map(|c| format!("{}: {}", if c["widens"] == true { "WIDER".into() } else { tl(c.get("change")) }, tl(c.get("text"))))
                    .collect::<Vec<_>>()
                    .join("\n");
                lines.extend([format!("**Permissions since {pv}**"), String::new(), fenced(&text), String::new()]);
            } else {
                lines.extend([format!("**Permissions:** unchanged since {pv}."), String::new()]);
            }
        }
    }
    let mut foot = Vec::new();
    if let Some(r) = s(result.get("octipusRef")).filter(|x| !x.is_empty()) {
        foot.push(format!("Octipus CLI at {}", span(js_slice(r, 12))));
    }
    if let Some(h) = s(result.get("head")).filter(|x| !x.is_empty()) {
        foot.push(format!("checked {}", span(js_slice(h, 12))));
    }
    if !foot.is_empty() {
        lines.extend([format!("<sub>{}</sub>", foot.join(" · ")), String::new()]);
    }
    let out = format!("{}\n", lines.join("\n"));
    if js_len(&out) > 60_000 {
        return format!("{SUMMARY_MARKER}\n## Plugin checks\n\nThe summary is too long for a comment; read it in the workflow run's summary.\n");
    }
    out
}
