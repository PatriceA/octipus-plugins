//! The report: what the `Plugin checks report` workflow (workflow_run, with
//! the write token) posts on a pull request, for forks too. It trusts nothing
//! the checked pull request could have written:
//!   - the PR number, its changed files and the job outcomes come from
//!     GitHub's event and API (the workflow passes them in);
//!   - check-result.json, the `check` job's artifact, is read as data
//!     (regular file, at most 1 MB), validated strictly, and the comment is
//!     rendered here from it, every string escaped;
//!   - a pull request that changes anything outside plugins/<name>/ gets no
//!     verdict at all: "Not checked", both labels, decided from the API's file
//!     list before the artifact is read;
//!   - labels are only ever added, never removed: a maintainer removes them.
//!
//!   store report --paths <file: JSON list of the API's paths> [--result-dir <dir>]
//!                [--files-truncated] --check-job <conclusion> --test-job <conclusion>
//!
//! prints `{ body, labels, labelDefs, marker }` as JSON for the workflow.

use crate::args::{Args, Kind};
use crate::check_result::validate_check_result;
use crate::repo::outside_plugin_paths;
use crate::safe_fs::{read_regular_file, read_text_under};
use crate::summary::{fence, render_summary, Run, SUMMARY_MARKER};
use crate::util::Result;
use anyhow::anyhow;
use serde_json::{json, Value};
use std::path::Path;

pub const SECURITY: &str = "needs-security-review";
pub const MAINTAINER: &str = "needs-maintainer-review";

pub fn labels() -> Value {
    json!({
        "security": { "name": SECURITY, "color": "efa99b", "description": "New or wider plugin permissions, or repository changes; security review required before merging" },
        "maintainer": { "name": MAINTAINER, "color": "d93f0b", "description": "Repository changes or an unreadable check; maintainer review required before merging" },
    })
}

/// The artifact's check-result.json under `dir`, as text, or None.
pub fn read_result(dir: &Path) -> Option<String> {
    read_text_under(dir, "check-result.json", 1024 * 1024, false).ok().flatten()
}

pub struct Report {
    pub body: String,
    pub labels: Vec<String>,
}

pub fn build_report(result_text: Option<&str>, paths: &[String], files_truncated: bool, check_job: &str, test_job: &str) -> Report {
    let outside = outside_plugin_paths(paths);
    // Decided from the API's list alone, before the artifact is read.
    if !outside.is_empty() || files_truncated {
        return not_checked(&outside, files_truncated);
    }
    let mut result: Option<Value> = None;
    let mut invalid: Option<String> = None;
    match result_text {
        None => invalid = Some("the check job left no check-result.json".into()),
        Some(t) => match serde_json::from_str::<Value>(t) {
            Err(e) => invalid = Some(format!("not JSON ({e})")),
            Ok(v) => match validate_check_result(&v) {
                Ok(()) => result = Some(v),
                Err(e) => invalid = Some(e),
            },
        },
    }
    if let Some(r) = &result {
        let ok = r["ok"] == true;
        if !((check_job == "success" && ok) || (check_job == "failure" && !ok)) {
            invalid = Some(format!("the check job concluded {check_job}, but its result says {}", if ok { "ok" } else { "failed" }));
        }
    }
    if let Some(invalid) = invalid {
        let lines = [
            SUMMARY_MARKER.to_string(),
            "## Plugin checks".into(),
            String::new(),
            format!("Data checks: **{check_job}** · plugin tests and smoke run (sandboxed, no network): **{test_job}**"),
            String::new(),
            "**The check result could not be used, so nothing here is checked:** a maintainer reviews this pull request by hand.".into(),
            String::new(),
            fence(&invalid, 6000),
            String::new(),
        ];
        return Report {
            body: format!("{}\n", lines.join("\n")),
            labels: vec![MAINTAINER.into()],
        };
    }
    let mut r = result.unwrap();
    let labels = if r["widened"] == true { vec![SECURITY.to_string()] } else { vec![] };
    // Nothing is outside plugins/<name>/ (the API says so): the artifact's own outside list is not used.
    r["outside"] = json!([]);
    r["outsideTotal"] = json!(0);
    r["needsMaintainer"] = json!(false);
    let run = Run {
        check_job: Some(check_job.into()),
        test_job: Some(test_job.into()),
    };
    Report {
        body: render_summary(&r, &run),
        labels,
    }
}

/// The report for a pull request that changes files outside plugins/<name>/: no verdict, both labels.
pub fn not_checked(outside: &[String], files_truncated: bool) -> Report {
    let mut shown: Vec<String> = outside.iter().take(500).cloned().collect();
    if outside.len() > shown.len() {
        shown.push(format!("… and {} more", outside.len() - shown.len()));
    }
    if files_truncated {
        shown.push("(the pull request has more files than the API lists: review all of it)".into());
    }
    let lines = [
        SUMMARY_MARKER.to_string(),
        "## Plugin checks".into(),
        String::new(),
        format!(
            "**Not checked: this pull request changes repository files outside plugins/ (the {}{} path(s) below). A maintainer must review it by hand.**",
            outside.len(),
            if files_truncated { "+" } else { "" }
        ),
        String::new(),
        "Its checks ran with the workflows and scripts of this pull request itself, so their results are not shown here.".into(),
        String::new(),
        fence(&shown.join("\n"), 6000),
        String::new(),
    ];
    Report {
        body: format!("{}\n", lines.join("\n")),
        labels: vec![MAINTAINER.into(), SECURITY.into()],
    }
}

pub fn main(argv: &[String]) -> i32 {
    let run = || -> Result<()> {
        let a = Args::parse(
            argv,
            &[
                ("paths", Kind::Str, None),
                ("result-dir", Kind::Str, None),
                ("files-truncated", Kind::Bool, None),
                ("check-job", Kind::Str, Some("missing")),
                ("test-job", Kind::Str, Some("missing")),
            ],
            false,
        )?;
        let paths_file = a.get("paths").ok_or_else(|| anyhow!("--paths <file> is required"))?;
        let paths: Vec<String> = serde_json::from_slice(&read_regular_file(Path::new(paths_file), 16 * 1024 * 1024)?).map_err(|e| anyhow!("{paths_file}: {e}"))?;
        let text = a.get("result-dir").and_then(|d| read_result(Path::new(d)));
        let r = build_report(text.as_deref(), &paths, a.flag("files-truncated"), a.get("check-job").unwrap(), a.get("test-job").unwrap());
        println!("{}", json!({ "body": r.body, "labels": r.labels, "labelDefs": labels(), "marker": SUMMARY_MARKER }));
        Ok(())
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("report: {e}");
            1
        }
    }
}
