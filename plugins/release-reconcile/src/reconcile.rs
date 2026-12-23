//! Deterministic release reconciliation: tracker tickets (with their target
//! versions) against repository evidence collected by the Octipus host
//! (`repos:collect`). Pure functions, no I/O: same profile + run settings +
//! evidence → same report. Absence is never asserted from incomplete evidence:
//! such verdicts become `unknown`.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use icu_collator::options::CollatorOptions;
use icu_collator::preferences::CollationNumericOrdering;
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use icu_locale_core::locale;
use regress::Regex;
use serde_json::{Map, Value, json};

use crate::profile::labels;
use crate::revert::{Commit, State, commits, effective_states};
use crate::text::{extract_keys, given, glob_matches, items, shown, strings};

static MERGE_BRANCH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("^Merge (?:branch|remote-tracking branch) '([^']+)'").expect("a valid pattern")
});

/// The first group of `re` in `text`.
fn group<'a>(re: &Regex, text: &'a str) -> Option<&'a str> {
    re.find(text)?.group(1).map(|r| &text[r])
}

/// How a person reads names in order; `numeric` puts ABC-9 before ABC-10.
fn collator(numeric: bool) -> CollatorBorrowed<'static> {
    let mut preferences = CollatorPreferences::from(locale!("en"));
    if numeric {
        preferences.numeric_ordering = Some(CollationNumericOrdering::True);
    }
    Collator::try_new(preferences, CollatorOptions::default()).expect("compiled collation data")
}

/// How the commits of one ticket in one repository reach the release, in the
/// order the report lists them.
#[derive(Clone, Copy)]
enum Slot {
    Delivered,
    Equivalent,
    SourceOnly,
    Unknown,
    Testing,
    Reverted,
    Reverts,
    Merges,
}

#[derive(Default)]
struct Work([Vec<Value>; 8]);

impl Work {
    fn has(&self, slot: Slot) -> bool {
        !self.0[slot as usize].is_empty()
    }

    fn delivers(&self) -> bool {
        self.has(Slot::Delivered) || self.has(Slot::Equivalent)
    }
}

/// Commits per ticket, then per repository, in the order they were found.
#[derive(Default)]
struct Tickets(Vec<(String, Vec<(String, Work)>)>);

impl Tickets {
    fn add(&mut self, key: &str, repo: &str, slot: Slot, commit: Value) {
        let at = self.0.iter().position(|(k, _)| k == key);
        let at = at.unwrap_or_else(|| {
            self.0.push((key.to_owned(), Vec::new()));
            self.0.len() - 1
        });
        let repos = &mut self.0[at].1;
        let at = repos.iter().position(|(r, _)| r == repo);
        let at = at.unwrap_or_else(|| {
            repos.push((repo.to_owned(), Work::default()));
            repos.len() - 1
        });
        repos[at].1.0[slot as usize].push(commit);
    }

    fn of(&self, key: &str) -> &[(String, Work)] {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map_or(&[], |(_, w)| w)
    }
}

fn work_in<'a>(work: &'a [(String, Work)], repo: &str) -> Option<&'a Work> {
    work.iter().find(|(r, _)| r == repo).map(|(_, w)| w)
}

/// `out` with the fields of `extra`.
fn with(mut out: Value, extra: Value) -> Value {
    if let (Some(o), Value::Object(e)) = (out.as_object_mut(), extra) {
        o.extend(e);
    }
    out
}

fn finding(kind: &str, severity: &str, message: String, extra: Value) -> Value {
    with(
        json!({ "kind": kind, "severity": severity, "message": message }),
        extra,
    )
}

/// The fields of `v` that it has.
fn picked(v: &Value, fields: &[&str]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|f| Some(((*f).to_owned(), v.get(*f)?.clone())))
        .collect()
}

/// How branch `a` relates to branch `b`, whichever way round it was collected.
struct Pair<'a> {
    a_in_b: bool,
    b_in_a: bool,
    only_in_a: &'a Value,
    only_in_b: &'a Value,
    cherry: &'a Value,
    raw: &'a Value,
}

fn pair<'a>(evidence: &'a Value, a: &str, b: &str) -> Option<Pair<'a>> {
    let find = |a: &str, b: &str| {
        items(&evidence["pairs"])
            .iter()
            .find(|p| p["a"] == a && p["b"] == b)
    };
    let fields = |p: &'a Value, names: [&str; 5]| {
        let [ab, ba, only_a, only_b, cherry] = names.map(|n| &p[n]);
        Pair {
            a_in_b: given(ab),
            b_in_a: given(ba),
            only_in_a: only_a,
            only_in_b: only_b,
            cherry,
            raw: p,
        }
    };
    find(a, b)
        .map(|p| fields(p, ["aInB", "bInA", "onlyInA", "onlyInB", "cherryAtoB"]))
        .or_else(|| {
            let p = find(b, a)?;
            Some(fields(
                p,
                ["bInA", "aInB", "onlyInB", "onlyInA", "cherryBtoA"],
            ))
        })
}

/// What one pass over the repositories collects.
struct Report<'a> {
    projects: Vec<&'a str>,
    mr_pattern: Option<Regex>,
    findings: Vec<Value>,
    work: Tickets,
}

impl Report<'_> {
    fn attribute(&mut self, repo: &str, c: &Commit, branch: &str, how: &str, slot: Slot) -> usize {
        let keys = extract_keys(&self.projects, &format!("{}\n{}", c.subject, c.body));
        let ambiguous = keys.len() > 1;
        if ambiguous {
            let short: String = c.sha.chars().take(12).collect();
            self.findings.push(finding(
                "ambiguous_attribution",
                "warn",
                format!("{repo}@{branch} {short} names {}", keys.join(", ")),
                json!({ "repo": repo, "sha": c.sha, "keys": keys }),
            ));
        }
        let mr = self
            .mr_pattern
            .as_ref()
            .and_then(|re| group(re, c.body).or_else(|| group(re, c.subject)));
        for key in &keys {
            let commit = json!({
                "repo": repo,
                "branch": branch,
                "sha": c.sha,
                "subject": c.subject,
                "committedAt": c.committed_at,
                "how": how,
                "mergedBranch": group(&MERGE_BRANCH, c.subject),
                "mr": mr,
                "ambiguous": ambiguous,
            });
            self.work.add(key, repo, slot, commit);
        }
        keys.len()
    }

    /// Branch-level checks: ancestry and effective tree are separate questions.
    fn compare_branches(&mut self, repo: &str, e: &Value, view: &mut Value, manifest: &[&str]) {
        for (a, b) in [("source", "release"), ("testing", "release")] {
            let Some(p) = pair(e, a, b) else {
                let known = |r: &str| given(&view["refs"][r]["sha"]);
                if known(a) && known(b) {
                    push(
                        view,
                        "checks",
                        json!({ "kind": "pair_unknown", "a": a, "b": b }),
                    );
                }
                continue;
            };
            let files = strings(&p.raw["changedFiles"]);
            let truncated = given(&p.raw["changedFilesTruncated"]);
            let same_tree = given(&p.raw["sameTree"]);
            let manifest_only = !same_tree
                && !truncated
                && !files.is_empty()
                && files
                    .iter()
                    .all(|f| manifest.iter().any(|g| glob_matches(g, f)));
            push(
                view,
                "checks",
                json!({
                    "kind": "branch_pair", "a": a, "b": b, "aInB": p.a_in_b, "bInA": p.b_in_a,
                    "onlyInA": p.only_in_a, "onlyInB": p.only_in_b, "sameTree": same_tree,
                    "changedFiles": files.len(), "changedFilesTruncated": truncated,
                    "manifestOnly": manifest_only,
                }),
            );
            let at = json!({ "repo": repo, "a": a, "b": b });
            if !p.a_in_b {
                let message = format!(
                    "{repo}: {b} does not contain {a} by ancestry ({} commits only in {a})",
                    p.only_in_a
                );
                self.findings
                    .push(finding("ancestry_gap", "warn", message, at.clone()));
            }
            let listed = |n: usize| {
                let files = &files[..files.len().min(n)];
                with(at.clone(), json!({ "files": files }))
            };
            if same_tree && !p.a_in_b {
                let message =
                    format!("{repo}: {a} and {b} have the same tree but different history");
                self.findings
                    .push(finding("same_tree_different_history", "info", message, at));
            } else if manifest_only {
                let message = format!("{repo}: {a} and {b} differ only in version/manifest files");
                let extra = listed(files.len());
                self.findings
                    .push(finding("manifest_only_difference", "info", message, extra));
            } else if !same_tree {
                let more = if truncated { "+" } else { "" };
                let message = format!(
                    "{repo}: {a} and {b} trees differ in {}{more} files",
                    files.len()
                );
                self.findings
                    .push(finding("tree_drift", "warn", message, listed(50)));
            }
        }
        for r in items(&e["ranges"]) {
            if !given(&r["baselineIsAncestor"]) {
                let name = shown(&r["ref"]);
                self.findings.push(finding(
                    "baseline_not_ancestor",
                    "warn",
                    format!("{repo}: the baseline is not an ancestor of {name}; its range includes unrelated history"),
                    json!({ "repo": repo, "ref": r["ref"] }),
                ));
            }
        }
    }

    /// Every commit since the baseline, by how it reaches the release.
    fn classify_commits(&mut self, repo: &str, e: &Value) {
        let range = |name: &str| commits(items(&e["ranges"]).iter().find(|g| g["ref"] == name));
        let (release, source, testing) = (range("release"), range("source"), range("testing"));
        let in_release: HashSet<&str> = release.iter().map(|c| c.sha).collect();
        let release_states = effective_states(&release);
        let source_states = effective_states(&source);
        let state = |states: &HashMap<&str, State>, c: &Commit| {
            states.get(c.sha).copied().unwrap_or(State::Unknown)
        };

        // The release: everything reachable since the baseline and still in effect is delivered.
        for c in &release {
            let (how, slot) = match (c.is_revert(), state(&release_states, c)) {
                (true, State::Active) => ("revert", Slot::Reverts),
                (true, State::Reverted) => ("revert_undone", Slot::Reverts),
                (true, State::Unknown) => ("revert_unresolved", Slot::Reverts),
                (false, State::Active) => ("ancestry", Slot::Delivered),
                (false, State::Reverted) => ("reverted", Slot::Reverted),
                (false, State::Unknown) => ("revert_unresolved", Slot::Unknown),
            };
            let keys = self.attribute(repo, c, "release", how, slot);
            if keys == 0 && c.parents.len() < 2 && !c.is_revert() {
                let short: String = c.sha.chars().take(12).collect();
                self.findings.push(finding(
                    "unticketed_commit",
                    "warn",
                    format!("{repo}@release {short} \"{}\" names no ticket", c.subject),
                    json!({ "repo": repo, "sha": c.sha }),
                ));
            }
        }

        // Cherry evidence does not say which release commit it matched, and it
        // matches any historical patch, one later reverted included. So any
        // undone release change leaves patch equivalence unresolved.
        let undone = release
            .iter()
            .any(|c| !c.is_revert() && state(&release_states, c) != State::Active);
        let sr = pair(e, "source", "release");
        let cherry: Option<HashMap<&str, bool>> =
            sr.filter(|p| !given(&p.raw["cherryTruncated"])).map(|p| {
                items(p.cherry)
                    .iter()
                    .filter_map(|x| Some((x["sha"].as_str()?, given(&x["equivalent"]))))
                    .collect()
            });
        // The source: how each commit not in the release relates to it.
        for c in source.iter().filter(|c| !in_release.contains(c.sha)) {
            let (how, slot) = match (state(&source_states, c), &cherry) {
                _ if c.is_revert() => ("revert_on_source", Slot::Reverts),
                (State::Reverted, _) => ("reverted_on_source", Slot::Reverted),
                (State::Unknown, _) => ("revert_unresolved", Slot::Unknown),
                // A merge on the source only carries metadata (branch, MR); its commits are classified themselves.
                _ if c.parents.len() > 1 => ("merge_on_source", Slot::Merges),
                (_, None) => ("unknown", Slot::Unknown),
                (_, Some(cherry)) => match cherry.get(c.sha) {
                    Some(true) if undone => ("equivalent_unresolved", Slot::Unknown),
                    Some(true) => ("equivalent", Slot::Equivalent),
                    Some(false) => ("source_only", Slot::SourceOnly),
                    None => ("ancestry", Slot::Delivered),
                },
            };
            self.attribute(repo, c, "source", how, slot);
        }
        for c in testing.iter().filter(|c| !in_release.contains(c.sha)) {
            self.attribute(repo, c, "testing", "testing_only", Slot::Testing);
        }
    }
}

fn push(v: &mut Value, list: &str, item: Value) {
    if let Some(a) = v[list].as_array_mut() {
        a.push(item);
    }
}

/// The state of one repository as collected.
fn repository_view(repo: &Value, e: Option<&Value>) -> Value {
    let mut view = json!({ "key": repo["key"], "product": repo["product"], "complete": false, "refs": {}, "checks": [], "problems": [] });
    let Some(e) = e else {
        push(&mut view, "problems", "no evidence collected".into());
        return view;
    };
    view["complete"] = e["complete"].clone();
    view["problems"] = json!(items(&e["problems"]));
    if let Some(s) = e.get("shallow") {
        view["shallow"] = s.clone();
    }
    for r in std::iter::once(&e["baseline"])
        .chain(items(&e["refs"]))
        .filter(|r| given(r))
    {
        view["refs"][shown(&r["name"])] =
            Value::Object(picked(r, &["input", "sha", "status", "source", "at"]));
    }
    for f in items(&e["fetches"]).iter().filter(|f| !given(&f["ok"])) {
        let problem = format!("fetch {}: {}", shown(&f["ref"]), shown(&f["error"]));
        push(&mut view, "problems", problem.into());
    }
    view
}

/// Everything a ticket's verdicts are judged by.
struct Judge<'a> {
    profile: &'a Value,
    tracker: &'a Value,
    labels: &'a [(String, String)],
    projects: &'a [&'a str],
    repos: &'a [Value],
    work: &'a Tickets,
    tickets: HashMap<&'a str, &'a Value>,
    children: HashMap<&'a str, Vec<&'a str>>,
}

impl<'a> Judge<'a> {
    fn parent_carries_version(&self) -> bool {
        given(&self.profile["tracker"]["parentCarriesVersion"])
    }

    fn tickets_complete(&self) -> bool {
        given(&self.tracker["ticketsComplete"])
    }

    /// The products whose target version a ticket or its parent carries.
    fn targets(&self, t: &'a Value) -> Vec<&'a str> {
        let mut versions = strings(&t["versions"]);
        if self.parent_carries_version()
            && let Some(parent) = t["parentKey"].as_str().and_then(|k| self.tickets.get(k))
        {
            versions.extend(strings(&parent["versions"]));
        }
        self.labels
            .iter()
            .filter(|(_, l)| versions.contains(&l.as_str()))
            .map(|(p, _)| p.as_str())
            .collect()
    }

    /// Why a found ticket's target versions are not fully known, or `None`.
    fn version_gap(&self, t: &Value) -> Option<&'static str> {
        if !t["versions"].is_array() {
            return Some("its version field is missing, malformed or contradictory");
        }
        if strings(&t["conflicts"]).contains(&"parentKey") {
            return Some("its parent link is contradictory");
        }
        let parent = t["parentKey"].as_str().filter(|k| !k.is_empty())?;
        if !self.parent_carries_version() {
            return None;
        }
        match self.tickets.get(parent).filter(|p| p["found"] == true) {
            None if self.tickets_complete() => Some("its parent was not returned by the tracker"),
            None => Some("the parent ticket query is incomplete"),
            Some(p) if p["versions"].is_array() => None,
            Some(_) => Some("its parent's version field is missing, malformed or contradictory"),
        }
    }

    fn repos_of(&self, product: &str) -> Vec<&'a Value> {
        items(&self.profile["repos"])
            .iter()
            .filter(|r| r["product"] == product)
            .collect()
    }

    /// The open MRs that name a ticket: only those in the forge project of one
    /// of the product's repositories and into a configured target branch.
    fn open_mrs(&self, key: &str, product: &str) -> Vec<&'a Value> {
        let targets = match &self.profile["forge"]["mrTargets"] {
            Value::Null => vec!["release"],
            t => strings(t),
        };
        let repos = self.repos_of(product);
        items(&self.tracker["openMrs"])
            .iter()
            .filter(|mr| {
                repos.iter().any(|r| {
                    given(&r["forgeProject"])
                        && r["forgeProject"] == mr["project"]
                        && targets.iter().any(|t| r[*t] == mr["targetBranch"])
                })
            })
            .filter(|mr| {
                let text = format!("{}\n{}", shown(&mr["title"]), shown(&mr["sourceBranch"]));
                extract_keys(self.projects, &text).iter().any(|k| k == key)
            })
            .map(|mr| &mr["ref"])
            .collect()
    }

    fn open_mrs_known(&self, product: &str) -> bool {
        self.repos_of(product).iter().all(|r| {
            r["forgeProject"]
                .as_str()
                .is_none_or(|p| self.tracker["openMrProjects"][p] == true)
        })
    }

    fn repo_complete(&self, repo: &Value) -> bool {
        self.repos
            .iter()
            .any(|v| v["key"] == repo["key"] && v["complete"] == true)
    }

    /// Version assigned, implementation absent from the release target: why, for one product.
    fn missing_from_release(&self, key: &str, product: &str) -> Option<Value> {
        let repos = self.repos_of(product);
        let delivers = |ticket: &str| {
            let work = self.work.of(ticket);
            repos
                .iter()
                .any(|r| work_in(work, &shown(&r["key"])).is_some_and(Work::delivers))
        };
        let children = self.children.get(key).map_or(&[][..], Vec::as_slice);
        if delivers(key)
            || (self.parent_carries_version() && children.iter().any(|child| delivers(child)))
        {
            return None;
        }
        let work = self.work.of(key);
        let any = |slot| {
            repos
                .iter()
                .any(|r| work_in(work, &shown(&r["key"])).is_some_and(|w| w.has(slot)))
        };
        let verdict = |kind: &str| json!({ "kind": kind, "product": product });
        let unknown = |why: &str| json!({ "kind": "unknown", "product": product, "reason": why });
        let mrs = self.open_mrs(key, product);
        Some(
            if !repos.iter().all(|r| self.repo_complete(r)) || any(Slot::Unknown) {
                unknown("repository evidence incomplete")
            } else if any(Slot::SourceOnly) {
                verdict("version_source_only")
            } else if any(Slot::Reverted) {
                verdict("version_reverted")
            } else if any(Slot::Testing) {
                verdict("version_testing_only")
            } else if !mrs.is_empty() {
                json!({ "kind": "version_open_mr", "product": product, "mrs": mrs })
            } else if self.profile.get("forge").is_some() && !self.open_mrs_known(product) {
                unknown("open merge requests incomplete")
            } else {
                verdict("version_without_code")
            },
        )
    }

    /// The report's entry of a ticket; `None` when nothing concerns it.
    fn ticket(&self, t: &'a Value) -> Option<Value> {
        let key = t["key"].as_str().unwrap_or("");
        let found = t["found"] == true;
        let work = self.work.of(key);
        let targets = self.targets(t);
        let gap = if found { self.version_gap(t) } else { None };
        let repos = items(&self.profile["repos"]);
        let in_repo = |r: &Value| work_in(work, r["key"].as_str().unwrap_or(""));
        let delivered: Vec<&Value> = repos
            .iter()
            .filter(|r| in_repo(r).is_some_and(Work::delivers))
            .collect();
        let delivered_keys: Vec<&Value> = delivered.iter().map(|r| &r["key"]).collect();

        let mut verdicts: Vec<Value> = targets
            .iter()
            .filter_map(|product| self.missing_from_release(key, product))
            .collect();
        // Merged code without the version.
        let mut products: Vec<&str> = Vec::new();
        for product in delivered.iter().filter_map(|r| r["product"].as_str()) {
            if !products.contains(&product) {
                products.push(product);
            }
        }
        for product in products.into_iter().filter(|p| !targets.contains(p)) {
            let Some((_, expected)) = self.labels.iter().find(|(p, _)| p == product) else {
                continue;
            };
            let reason = match (found, self.tickets_complete()) {
                (true, _) => gap,
                (false, true) => Some("ticket not found in the tracker"),
                (false, false) => Some("tracker results incomplete"),
            };
            verdicts.push(match reason {
                Some(why) => json!({ "kind": "unknown", "product": product, "reason": why }),
                None => json!({ "kind": "delivered_without_version", "product": product, "expected": expected }),
            });
        }
        // Partial multi-repo delivery: delivered in one repo, only on source in another.
        let missing: Vec<&Value> = repos
            .iter()
            .filter(|r| in_repo(r).is_some_and(|w| !w.delivers() && w.has(Slot::SourceOnly)))
            .map(|r| &r["key"])
            .collect();
        if !delivered.is_empty() {
            if !missing.is_empty() {
                verdicts.push(json!({ "kind": "partial_delivery", "delivered": delivered_keys, "missing": missing }));
            }
            if !delivered
                .iter()
                .any(|r| in_repo(r).is_some_and(|w| w.has(Slot::Delivered)))
            {
                verdicts.push(
                    json!({ "kind": "delivered_by_equivalent_patch", "repos": delivered_keys }),
                );
            }
        }
        if work.iter().any(|(_, w)| w.has(Slot::Reverted))
            && !verdicts.iter().any(|v| v["kind"] == "version_reverted")
        {
            let kind = if delivered.is_empty() {
                "reverted"
            } else {
                "partially_reverted"
            };
            verdicts.push(json!({ "kind": kind }));
        }
        let done = items(&self.profile["tracker"]["doneStatuses"]);
        let status = &t["status"];
        if !delivered.is_empty()
            && found
            && !status.is_null()
            && !done.is_empty()
            && !done.contains(status)
        {
            verdicts.push(json!({ "kind": "status_not_done", "status": status }));
        }
        let reaching = [Slot::Delivered, Slot::Equivalent, Slot::SourceOnly];
        if work
            .iter()
            .flat_map(|(_, w)| reaching.map(|s| &w.0[s as usize]))
            .flatten()
            .any(|c| c["ambiguous"] == true)
        {
            verdicts.push(json!({ "kind": "ambiguous_attribution" }));
        }
        if let Some(why) = gap
            && verdicts.is_empty()
        {
            verdicts.push(json!({ "kind": "unknown", "reason": why }));
        }
        let evidence: Vec<&Value> = work.iter().flat_map(|(_, w)| &w.0).flatten().collect();
        if targets.is_empty() && delivered.is_empty() && evidence.is_empty() && verdicts.is_empty()
        {
            return None;
        }
        Some(json!({
            "key": key,
            "found": found,
            "summary": t["summary"],
            "status": status,
            "versions": t["versions"],
            "parentKey": t["parentKey"],
            "subtask": t["subtask"],
            "targets": targets,
            "delivered": delivered_keys,
            "verdicts": verdicts,
            "evidence": evidence,
        }))
    }
}

/// A verdict as a finding.
fn verdict_finding(ticket: &Value, v: &Value) -> Value {
    let kind = shown(&v["kind"]);
    let severity = match kind.as_str() {
        "version_without_code"
        | "version_source_only"
        | "version_open_mr"
        | "version_reverted"
        | "version_testing_only"
        | "delivered_without_version"
        | "partial_delivery" => "error",
        "unknown"
        | "status_not_done"
        | "ambiguous_attribution"
        | "partially_reverted"
        | "reverted" => "warn",
        _ => "info",
    };
    let product = v["product"]
        .as_str()
        .map_or_else(String::new, |p| format!(" ({p})"));
    let reason = v["reason"]
        .as_str()
        .map_or_else(String::new, |r| format!(": {r}"));
    let message = format!(
        "{}: {}{product}{reason}",
        shown(&ticket["key"]),
        kind.replace('_', " ")
    );
    let extra = with(json!({ "ticket": ticket["key"] }), v.clone());
    finding(&kind, severity, message, extra)
}

fn sort_findings(findings: &mut [Value]) {
    let names = collator(false);
    let order = |f: &Value| match f["severity"].as_str() {
        Some("error") => 0,
        Some("warn") => 1,
        _ => 2,
    };
    let by = |a: &Value, b: &Value, k: &str| -> Ordering {
        names.compare(
            a[k].as_str().unwrap_or_default(),
            b[k].as_str().unwrap_or_default(),
        )
    };
    findings.sort_by(|a, b| {
        order(a)
            .cmp(&order(b))
            .then_with(|| by(a, b, "kind"))
            .then_with(|| by(a, b, "message"))
    });
}

/// The report of a validated profile and run over the collector's evidence
/// and the tracker's answers ([`crate::profile::normalise_tickets`]).
pub fn reconcile(profile: &Value, run: &Value, evidence: &Value, tracker: &Value) -> Value {
    let labels = labels(profile, run);
    let projects = strings(&profile["ticketProjects"]);
    let mut report = Report {
        projects: projects.clone(),
        mr_pattern: profile["mrPattern"]
            .as_str()
            .and_then(|p| Regex::new(p).ok()),
        findings: Vec::new(),
        work: Tickets::default(),
    };
    let manifest = strings(&profile["manifestFiles"]);
    let mut repos = Vec::new();
    for repo in items(&profile["repos"]) {
        let e = items(&evidence["repos"])
            .iter()
            .find(|r| r["key"] == repo["key"]);
        let mut view = repository_view(repo, e);
        if let Some(e) = e {
            let key = repo["key"].as_str().unwrap_or("");
            report.compare_branches(key, e, &mut view, &manifest);
            report.classify_commits(key, e);
        }
        repos.push(view);
    }

    // Tickets: those the tracker returned, and every key in the evidence.
    let mut all: Vec<Value> = items(&tracker["tickets"])
        .iter()
        .map(|t| with(t.clone(), json!({ "found": true })))
        .collect();
    let returned: HashSet<String> = all.iter().map(|t| shown(&t["key"])).collect();
    for (key, _) in report.work.0.iter().filter(|(k, _)| !returned.contains(k)) {
        all.push(json!({ "key": key, "found": false, "summary": null, "status": null, "versions": [], "parentKey": null, "subtask": false }));
    }
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for t in &all {
        if let (Some(parent), Some(key)) = (t["parentKey"].as_str(), t["key"].as_str()) {
            children.entry(parent).or_default().push(key);
        }
    }
    let judge = Judge {
        profile,
        tracker,
        labels: &labels,
        projects: &projects,
        repos: &repos,
        work: &report.work,
        tickets: all
            .iter()
            .filter_map(|t| Some((t["key"].as_str()?, t)))
            .collect(),
        children,
    };
    let numeric = collator(true);
    let mut sorted: Vec<&Value> = all.iter().collect();
    sorted.sort_by(|a, b| {
        numeric.compare(
            a["key"].as_str().unwrap_or_default(),
            b["key"].as_str().unwrap_or_default(),
        )
    });
    let tickets: Vec<Value> = sorted.into_iter().filter_map(|t| judge.ticket(t)).collect();

    let mut findings = report.findings;
    for t in &tickets {
        findings.extend(items(&t["verdicts"]).iter().map(|v| verdict_finding(t, v)));
    }
    sort_findings(&mut findings);
    let mut counts: Map<String, Value> = Map::new();
    for f in &findings {
        let n = counts.entry(shown(&f["kind"])).or_insert_with(|| 0.into());
        *n = json!(n.as_u64().unwrap_or(0) + 1);
    }
    let has_forge = profile.get("forge").is_some();
    let collected = given(&evidence["complete"]);
    let answered = given(&tracker["ticketsComplete"]);
    let mrs = given(&tracker["openMrsComplete"]);
    let labels: Map<String, Value> = labels.into_iter().map(|(p, l)| (p, l.into())).collect();
    let mut out = json!({
        "complete": collected && answered && (!has_forge || mrs),
        "completeness": { "repositories": collected, "tracker": answered, "openMergeRequests": has_forge.then_some(mrs) },
    });
    if let Some(at) = evidence.get("finishedAt") {
        out["collectedAt"] = at.clone();
    }
    out["environmentId"] = evidence["environmentId"].clone();
    out["versions"] = Value::Object(labels);
    out["counts"] = Value::Object(counts);
    out["findings"] = Value::Array(findings);
    out["repos"] = Value::Array(repos);
    out["tickets"] = Value::Array(tickets);
    out
}
