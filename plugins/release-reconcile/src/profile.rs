//! Saved profiles (reusable per user and workspace), per-release run settings,
//! the collector request they produce, and the tracker/forge adapters that
//! turn collected responses into tickets and open merge requests. No I/O.

use serde_json::{Map, Value, json};

use crate::text::{cut, given, items, shown, strings, units, uri_component, version_label};

/// A profile or run setting that is refused, with the reason.
pub type Checked<T> = Result<T, String>;

const TRACKER_KINDS: [&str; 2] = ["jira-cloud", "jira-dc"];
const FORGE_KINDS: [&str; 1] = ["gitlab"];
/// Which branch of a repository an open merge request must target to count for a version.
const MR_TARGETS: [&str; 2] = ["release", "source"];
const MAX_REPOS: usize = 20;

fn fail<T>(message: impl Into<String>) -> Checked<T> {
    Err(message.into())
}

// ── Formats ────────────────────────────────────────────────────────────────

/// One alphanumeric, then up to `max - 1` alphanumerics or characters of `more`.
fn word(s: &str, more: &[u8], max: usize) -> bool {
    s.len() <= max
        && s.bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_alphanumeric() || (i > 0 && more.contains(&b)))
        && !s.is_empty()
}

pub fn is_key(s: &str) -> bool {
    word(s, b"_.-", 64)
}

fn is_ref(s: &str) -> bool {
    word(s, b"._/+-", 200)
        && !s.contains("..")
        && !s.contains("//")
        && !s.contains(".lock/")
        && !s.ends_with(".lock")
        && !s.ends_with(['.', '/'])
}

fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_connection(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_project(s: &str) -> bool {
    word(s, b"_", 20)
        && s.starts_with(|c: char| c.is_ascii_uppercase())
        && !s.contains(|c: char| c.is_ascii_lowercase())
}

fn is_version(s: &str) -> bool {
    word(s, b"._+-", 64)
}

fn is_field(s: &str) -> bool {
    word(s, b"_", 64) && s.starts_with(|c: char| c.is_ascii_alphabetic())
}

/// Path segments of letters, digits, `_`, `.` and `-`.
fn are_segments(s: &str) -> bool {
    s.split('/').all(|p| {
        !p.is_empty()
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    })
}

fn is_remote_path(s: &str) -> bool {
    s.strip_prefix('/')
        .and_then(|p| p.strip_suffix(".git"))
        .is_some_and(are_segments)
}

fn is_forge_project(s: &str) -> bool {
    are_segments(s) && s.split('/').count() <= 10
}

// ── Validation ─────────────────────────────────────────────────────────────

fn text(v: Option<&Value>, valid: impl Fn(&str) -> bool, what: &str) -> Checked<String> {
    match v.and_then(Value::as_str).filter(|s| valid(s)) {
        Some(s) => Ok(s.to_owned()),
        None => fail(format!("{what} is invalid")),
    }
}

/// A list of at most `max` entries; `None` and null are the empty list only when `optional`.
fn list<'a>(v: Option<&'a Value>, what: &str, max: usize, optional: bool) -> Checked<&'a [Value]> {
    match v {
        None | Some(Value::Null) if optional => Ok(&[]),
        Some(Value::Array(a)) if a.len() <= max => Ok(a),
        _ => fail(format!("{what} must be a list of at most {max}")),
    }
}

fn only<'a>(v: Option<&'a Value>, keys: &[&str], what: &str) -> Checked<&'a Map<String, Value>> {
    let Some(map) = v.and_then(Value::as_object) else {
        return fail(format!("{what} must be an object"));
    };
    match map.keys().find(|k| !keys.contains(&k.as_str())) {
        Some(k) => fail(format!("{what}.{k} is not a known field")),
        None => Ok(map),
    }
}

/// A whole number, also one written as `100.0`.
fn whole(v: &Value) -> Option<i64> {
    #[allow(clippy::cast_possible_truncation)]
    v.as_i64()
        .or_else(|| v.as_f64().filter(|n| n.fract() == 0.0).map(|n| n as i64))
}

fn within(v: Option<&Value>, default: i64, max: i64, what: &str) -> Checked<i64> {
    match v {
        None => Ok(default),
        Some(v) => match whole(v).filter(|n| (1..=max).contains(n)) {
            Some(n) => Ok(n),
            None => fail(format!("{what} is 1-{max}")),
        },
    }
}

fn baseline(v: Option<&Value>, what: &str) -> Checked<Value> {
    let b = only(v, &["tag", "sha"], what)?;
    match (b.get("tag"), b.get("sha")) {
        (Some(tag), None) => Ok(json!({ "tag": text(Some(tag), is_ref, &format!("{what}.tag"))? })),
        (None, Some(sha)) => Ok(json!({ "sha": text(Some(sha), is_sha, &format!("{what}.sha"))? })),
        _ => fail(format!("{what} needs exactly one of tag or sha")),
    }
}

fn relative_folder(v: Option<&Value>, what: &str) -> Checked<String> {
    v.and_then(Value::as_str)
        .filter(|p| {
            units(p) <= 500 && !p.contains('\0') && p.split('/').all(|s| !s.is_empty() && s != "..")
        })
        .map(str::to_owned)
        .ok_or_else(|| format!("{what} must be a relative folder without .."))
}

fn repository(v: &Value, i: usize) -> Checked<Value> {
    let w = format!("repos[{i}]");
    let keys = [
        "key",
        "path",
        "product",
        "fetch",
        "forgeProject",
        "source",
        "release",
        "testing",
        "baseline",
    ];
    let r = only(Some(v), &keys, &w)?;
    let at = |field: &str| format!("{w}.{field}");
    let mut out = Map::new();
    let mut put = |k: &str, v: Value| out.insert(k.to_owned(), v);
    let fetch = match r.get("fetch") {
        Some(f) => Some(only(Some(f), &["connection", "remotePath"], &at("fetch"))?),
        None => None,
    };
    put("key", text(r.get("key"), is_key, &at("key"))?.into());
    put("path", relative_folder(r.get("path"), &at("path"))?.into());
    put(
        "product",
        text(r.get("product"), is_key, &at("product"))?.into(),
    );
    if let Some(f) = fetch {
        let connection = text(f.get("connection"), is_connection, &at("fetch.connection"))?;
        let remote = text(f.get("remotePath"), is_remote_path, &at("fetch.remotePath"))?;
        put(
            "fetch",
            json!({ "connection": connection, "remotePath": remote }),
        );
    }
    if let Some(p) = r.get("forgeProject") {
        put(
            "forgeProject",
            text(Some(p), is_forge_project, &at("forgeProject"))?.into(),
        );
    }
    put(
        "source",
        text(r.get("source"), is_ref, &at("source"))?.into(),
    );
    put(
        "release",
        text(r.get("release"), is_ref, &at("release"))?.into(),
    );
    if let Some(t) = r.get("testing") {
        put("testing", text(Some(t), is_ref, &at("testing"))?.into());
    }
    put("baseline", baseline(r.get("baseline"), &at("baseline"))?);
    Ok(Value::Object(out))
}

/// The distinct values of `field` over the repositories, in order.
fn distinct<'a>(repos: &'a [Value], field: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    for v in repos.iter().filter_map(|r| r[field].as_str()) {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

/// A forge as given, and its merge request targets.
type Forge<'a> = (&'a Map<String, Value>, Vec<&'a str>);

fn forge_settings(v: Option<&Value>) -> Checked<Option<Forge<'_>>> {
    let Some(v) = v else { return Ok(None) };
    let forge = only(Some(v), &["connection", "kind", "mrTargets"], "forge")?;
    if !one_of(forge.get("kind"), &FORGE_KINDS) {
        return fail(format!("forge.kind is one of {}", FORGE_KINDS.join(", ")));
    }
    let Some(targets) = forge.get("mrTargets") else {
        return Ok(Some((forge, vec!["release"])));
    };
    let given = list(Some(targets), "forge.mrTargets", MR_TARGETS.len(), false)?;
    let names = strings(targets);
    let repeated = names.len() == 2 && names[0] == names[1];
    if given.is_empty()
        || names.len() != given.len()
        || repeated
        || !names.iter().all(|t| MR_TARGETS.contains(t))
    {
        return fail(format!(
            "forge.mrTargets lists distinct branches of {}",
            MR_TARGETS.join(", ")
        ));
    }
    Ok(Some((forge, names)))
}

fn one_of(v: Option<&Value>, choices: &[&str]) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(|s| choices.contains(&s))
}

fn tracker_settings(tracker: &Map<String, Value>, version_format: &str) -> Checked<Value> {
    let done: Vec<&str> = list(
        tracker.get("doneStatuses"),
        "tracker.doneStatuses",
        20,
        true,
    )?
    .iter()
    .map(|s| {
        s.as_str()
            .filter(|s| units(s) <= 60)
            .ok_or("tracker.doneStatuses holds names")
    })
    .collect::<Result<_, _>>()?;
    let version_field = match tracker.get("versionField") {
        None => "fixVersions".to_owned(),
        v => text(v, is_field, "tracker.versionField")?,
    };
    let parent_carries = match tracker.get("parentCarriesVersion") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return fail("tracker.parentCarriesVersion is true or false"),
    };
    Ok(json!({
        "connection": text(tracker.get("connection"), is_connection, "tracker.connection")?,
        "kind": tracker["kind"],
        "versionFormat": version_format,
        "versionField": version_field,
        "doneStatuses": done,
        "parentCarriesVersion": parent_carries,
        "pageSize": within(tracker.get("pageSize"), 100, 100, "tracker.pageSize")?,
    }))
}

/// A profile as saved: validated, unknown fields refused, no defaults
/// invented beyond the documented ones.
pub fn validate_profile(input: Option<&Value>) -> Checked<Value> {
    let keys = [
        "id",
        "name",
        "environmentId",
        "workspaceRoot",
        "ticketProjects",
        "tracker",
        "forge",
        "manifestFiles",
        "mrPattern",
        "repos",
        "targetVersions",
    ];
    let p = only(input, &keys, "profile")?;
    let keys = [
        "connection",
        "kind",
        "versionFormat",
        "versionField",
        "doneStatuses",
        "parentCarriesVersion",
        "pageSize",
    ];
    let tracker = only(p.get("tracker"), &keys, "tracker")?;
    if !one_of(tracker.get("kind"), &TRACKER_KINDS) {
        return fail(format!(
            "tracker.kind is one of {}",
            TRACKER_KINDS.join(", ")
        ));
    }
    let version_format = tracker
        .get("versionFormat")
        .and_then(Value::as_str)
        .filter(|f| f.contains("{version}") && units(f) <= 100 && !f.contains(['"', '\\']))
        .ok_or("tracker.versionFormat must contain {version} (and may contain {product})")?;
    let forge = forge_settings(p.get("forge"))?;
    let root = p
        .get("workspaceRoot")
        .and_then(Value::as_str)
        .filter(|r| r.starts_with('/') && !r.split('/').any(|s| s == "..") && units(r) <= 500)
        .ok_or("workspaceRoot must be an absolute folder")?
        .trim_end_matches('/');
    if let Some(pattern) = p.get("mrPattern") {
        let Some(pattern) = pattern.as_str().filter(|s| units(s) <= 200) else {
            return fail("mrPattern is invalid");
        };
        if regress::Regex::new(pattern).is_err() {
            return fail("mrPattern is not a valid regular expression");
        }
    }
    let repos: Vec<Value> = list(p.get("repos"), "repos", MAX_REPOS, false)?
        .iter()
        .enumerate()
        .map(|(i, r)| repository(r, i))
        .collect::<Checked<_>>()?;
    if repos.is_empty() {
        return fail("repos needs at least one repository");
    }
    if distinct(&repos, "key").len() != repos.len() {
        return fail("repo keys repeat");
    }
    let id = text(p.get("id"), is_key, "id")?;
    let name = p
        .get("name")
        .and_then(Value::as_str)
        .filter(|n| !n.trim().is_empty() && units(n) <= 100)
        .ok_or("name is required (at most 100 characters)")?
        .trim();
    let environment = p
        .get("environmentId")
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty() && units(e) <= 100)
        .ok_or("environmentId is required")?;
    let projects: Vec<String> = list(p.get("ticketProjects"), "ticketProjects", 20, false)?
        .iter()
        .enumerate()
        .map(|(i, x)| text(Some(x), is_project, &format!("ticketProjects[{i}]")))
        .collect::<Checked<_>>()?;
    if projects.is_empty() {
        return fail("ticketProjects needs at least one project key");
    }

    let mut out = json!({
        "id": id,
        "name": name,
        "environmentId": environment,
        "workspaceRoot": if root.is_empty() { "/" } else { root },
        "ticketProjects": projects,
        "tracker": tracker_settings(tracker, version_format)?,
    });
    if let Some((forge, targets)) = forge {
        out["forge"] = json!({
            "connection": text(forge.get("connection"), is_connection, "forge.connection")?,
            "kind": forge["kind"],
            "mrTargets": targets,
        });
    }
    let globs = list(p.get("manifestFiles"), "manifestFiles", 30, true)?;
    if !globs
        .iter()
        .all(|g| g.as_str().is_some_and(|g| !g.is_empty() && units(g) <= 200))
    {
        return fail("manifestFiles holds globs");
    }
    out["manifestFiles"] = json!(globs);
    if let Some(pattern) = p.get("mrPattern") {
        out["mrPattern"] = pattern.clone();
    }
    let versions = match p.get("targetVersions") {
        Some(v) => Some(validate_versions(Some(v), &distinct(&repos, "product"))?),
        None => None,
    };
    out["repos"] = Value::Array(repos);
    if let Some(v) = versions {
        out["targetVersions"] = v;
    }
    Ok(out)
}

/// Validate reusable target defaults and immutable per-run choices alike.
fn validate_versions(input: Option<&Value>, products: &[&str]) -> Checked<Value> {
    let Some(input) = input.and_then(Value::as_object) else {
        return fail("versions must be an object");
    };
    let mut versions = Map::new();
    for (product, v) in input {
        if !products.contains(&product.as_str()) {
            return fail(format!(
                "versions.{product}: no repository of the profile has this product"
            ));
        }
        let v = text(Some(v), is_version, &format!("versions.{product}"))?;
        versions.insert(product.clone(), v.into());
    }
    if versions.is_empty() {
        return fail("versions needs a target version for at least one product");
    }
    Ok(Value::Object(versions))
}

/// Each run freezes its choices; a saved profile may supply reusable defaults.
pub fn validate_run(args: &Value, profile: &Value) -> Checked<Value> {
    let versions = args
        .get("versions")
        .filter(|v| !v.is_null())
        .or_else(|| profile.get("targetVersions"));
    let choice = |key: &str| args.get(key).is_none_or(given);
    Ok(json!({
        "profileId": profile["id"],
        "versions": validate_versions(versions, &distinct(items(&profile["repos"]), "product"))?,
        "includeTesting": choice("includeTesting"),
        "fetch": choice("fetch"),
        "maxCommits": within(args.get("maxCommits"), 2000, 5000, "maxCommits")?,
    }))
}

// ── The collector request ──────────────────────────────────────────────────

/// The product and target label of each version of a run.
pub fn labels(profile: &Value, run: &Value) -> Vec<(String, String)> {
    let format = profile["tracker"]["versionFormat"].as_str().unwrap_or("");
    let versions = run["versions"].as_object();
    versions
        .into_iter()
        .flatten()
        .map(|(p, v)| {
            (
                p.clone(),
                version_label(format, p, v.as_str().unwrap_or("")),
            )
        })
        .collect()
}

fn tracker_request(profile: &Value, id: &str, jql: &str, expand: Option<Value>) -> Value {
    let t = &profile["tracker"];
    let field = t["versionField"].as_str().unwrap_or("");
    let fields = format!("summary,status,parent,issuetype,{field}");
    // The host replaces `{keys}`: the placeholder must survive the encoding.
    let q = uri_component(jql).replace(&uri_component("{keys}"), "{keys}");
    let (path, pagination) = if t["kind"] == "jira-cloud" {
        (
            format!(
                "/rest/api/3/search/jql?jql={q}&fields={fields}&maxResults={}",
                t["pageSize"]
            ),
            json!({ "type": "token", "itemsPointer": "/issues", "tokenParam": "nextPageToken", "nextTokenPointer": "/nextPageToken", "lastPointer": "/isLast" }),
        )
    } else {
        (
            format!("/rest/api/2/search?jql={q}&fields={fields}"),
            json!({ "type": "offset", "itemsPointer": "/issues", "startParam": "startAt", "limitParam": "maxResults", "limit": t["pageSize"], "totalPointer": "/total" }),
        )
    };
    let mut out = json!({ "id": id, "connection": t["connection"], "maxPages": 50, "path": path, "pagination": pagination });
    if let Some(from) = expand {
        out["expand"] = json!({ "projects": profile["ticketProjects"], "batch": 50, "from": from });
    }
    out
}

/// The distinct forge projects of a profile; the open-MR request of project `i` has id `mrs-<i>`.
fn forge_projects(profile: &Value) -> Vec<&str> {
    if profile.get("forge").is_some() {
        distinct(items(&profile["repos"]), "forgeProject")
    } else {
        Vec::new()
    }
}

fn repository_request(profile: &Value, run: &Value, r: &Value) -> Value {
    let fetch = r.get("fetch").filter(|_| run["fetch"] == true);
    let root = profile["workspaceRoot"].as_str().unwrap_or("");
    let folder = if root == "/" { "" } else { root };
    let mut out = json!({ "key": r["key"], "path": format!("{folder}/{}", shown(&r["path"])) });
    if let Some(f) = fetch {
        out["fetch"] = f.clone();
    }
    let baseline = &r["baseline"];
    out["baseline"] = match baseline.get("tag") {
        Some(tag) if fetch.is_some() => json!({ "name": "baseline", "tag": tag }),
        Some(tag) => {
            json!({ "name": "baseline", "localRef": format!("refs/tags/{}", shown(tag)) })
        }
        None => json!({ "name": "baseline", "sha": baseline["sha"] }),
    };
    let refs: Vec<Value> = ["source", "release", "testing"]
        .into_iter()
        .filter(|name| *name != "testing" || run["includeTesting"] == true)
        .filter_map(|name| Some((name, r.get(name)?)))
        .map(|(name, branch)| {
            if fetch.is_some() {
                json!({ "name": name, "branch": branch })
            } else {
                json!({ "name": name, "localRef": format!("refs/heads/{}", shown(branch)) })
            }
        })
        .collect();
    out["refs"] = json!(refs);
    out
}

/// The collector request (`POST /collector/runs`) for a profile and run.
pub fn collector_request(profile: &Value, run: &Value) -> Value {
    let projects = strings(&profile["ticketProjects"]).join(", ");
    let labels: Vec<String> = labels(profile, run).into_iter().map(|(_, l)| l).collect();
    let quoted: Vec<String> = labels
        .iter()
        .map(|l| format!("\"{}\"", l.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    let field = match profile["tracker"]["versionField"].as_str() {
        Some("fixVersions") | None => "fixVersion",
        Some(f) => f,
    };
    let versions = format!(
        "project in ({projects}) AND {field} in ({}) ORDER BY key",
        quoted.join(", ")
    );
    let keys = "key in ({keys}) ORDER BY key";
    let mut http = vec![
        tracker_request(profile, "versions", &versions, None),
        tracker_request(
            profile,
            "committed",
            keys,
            Some(json!({ "source": "commits" })),
        ),
        tracker_request(
            profile,
            "parents",
            keys,
            Some(json!({ "source": "http", "id": "committed", "pointer": "/fields/parent/key" })),
        ),
    ];
    for (i, project) in forge_projects(profile).into_iter().enumerate() {
        http.push(json!({
            "id": format!("mrs-{i}"),
            "connection": profile["forge"]["connection"],
            "maxPages": 20,
            "path": format!("/api/v4/projects/{}/merge_requests?state=opened&scope=all", uri_component(project)),
            "pagination": { "type": "page", "itemsPointer": "", "pageParam": "page", "perPageParam": "per_page", "perPage": 100 },
        }));
    }
    let title = format!("{}: {}", shown(&profile["name"]), labels.join(", "));
    let repos: Vec<Value> = items(&profile["repos"])
        .iter()
        .map(|r| repository_request(profile, run, r))
        .collect();
    json!({
        "environmentId": profile["environmentId"],
        "title": cut(&title, 200),
        "maxCommits": run["maxCommits"],
        "repos": repos,
        "http": http,
    })
}

// ── Tracker and forge answers ──────────────────────────────────────────────

const REQUESTS: [&str; 3] = ["versions", "committed", "parents"];
const FIELDS: [&str; 5] = ["summary", "status", "versions", "parentKey", "subtask"];

/// One tracker snapshot of an issue, in the order of [`FIELDS`]; `None` =
/// absent or malformed, i.e. unknown (never an empty value).
fn read_issue(version_field: &str, issue: &Value) -> [Option<Value>; 5] {
    let f = &issue["fields"];
    let name = |v: &Value| v["name"].as_str().map(Value::from);
    let versions = f[version_field]
        .as_array()
        .and_then(|a| a.iter().map(name).collect::<Option<Vec<_>>>());
    // No parent field (or null) is "no parent"; a parent without a key is malformed.
    let parent = match &f["parent"] {
        Value::Null => Some(Value::Null),
        p => p["key"].as_str().map(Value::from),
    };
    [
        f["summary"].as_str().map(Value::from),
        name(&f["status"]),
        versions.map(Value::Array),
        parent,
        f["issuetype"]["subtask"].as_bool().map(Value::Bool),
    ]
}

/// Equal; lists of versions in any order.
fn same(a: &Value, b: &Value) -> bool {
    let sorted = |v: &Value| {
        let mut s: Vec<String> = strings(v).into_iter().map(str::to_owned).collect();
        s.sort_unstable();
        s
    };
    if a.is_array() && b.is_array() {
        sorted(a) == sorted(b)
    } else {
        a == b
    }
}

struct Merged {
    key: String,
    fields: [Option<Value>; 5],
    conflicts: Vec<&'static str>,
}

/// What the tracker and forge answered, as [`crate::reconcile::reconcile`] reads it.
///
/// Snapshots of one ticket are merged field by field: an unknown field never
/// replaces a known one, and two different known values make the field unknown
/// and listed in `conflicts`. Unknown fields are null; `versions: null` is not
/// "no versions".
pub fn normalise_tickets(profile: &Value, evidence: &Value) -> Value {
    let http = items(&evidence["http"]);
    let request = |id: &str| http.iter().find(|h| h["id"] == id).unwrap_or(&Value::Null);
    let version_field = profile["tracker"]["versionField"].as_str().unwrap_or("");
    let mut tickets: Vec<Merged> = Vec::new();
    for issue in REQUESTS.iter().flat_map(|id| items(&request(id)["items"])) {
        let Some(key) = issue["key"].as_str() else {
            continue;
        };
        let at = tickets
            .iter()
            .position(|t| t.key == key)
            .unwrap_or_else(|| {
                tickets.push(Merged {
                    key: key.to_owned(),
                    fields: Default::default(),
                    conflicts: Vec::new(),
                });
                tickets.len() - 1
            });
        let t = &mut tickets[at];
        for (i, snap) in read_issue(version_field, issue).into_iter().enumerate() {
            if t.conflicts.contains(&FIELDS[i]) || snap.is_none() {
                continue;
            }
            match (&t.fields[i], &snap) {
                (None, _) => t.fields[i] = snap,
                (Some(a), Some(b)) if !same(a, b) => {
                    t.fields[i] = None;
                    t.conflicts.push(FIELDS[i]);
                }
                _ => {}
            }
        }
    }
    let tickets: Vec<Value> = tickets
        .into_iter()
        .map(|t| {
            let mut out: Map<String, Value> = FIELDS
                .iter()
                .zip(t.fields)
                .map(|(f, v)| ((*f).to_owned(), v.unwrap_or_default()))
                .collect();
            let subtask = out["subtask"] == true;
            out.insert("subtask".to_owned(), subtask.into());
            out.insert("key".to_owned(), t.key.into());
            out.insert("conflicts".to_owned(), json!(t.conflicts));
            Value::Object(out)
        })
        .collect();

    // Each open-MR request belongs to one forge project (`mrs-<i>`): its MRs keep that project.
    let mut open_mrs = Vec::new();
    let mut open_mr_projects = Map::new();
    for (i, project) in forge_projects(profile).into_iter().enumerate() {
        let h = request(&format!("mrs-{i}"));
        open_mr_projects.insert(project.to_owned(), (h["complete"] == true).into());
        for m in items(&h["items"]).iter().filter(|m| m["iid"].is_number()) {
            let said = |k: &str| match &m[k] {
                Value::Null => String::new(),
                v => shown(v),
            };
            open_mrs.push(json!({
                "project": project,
                "ref": m["references"]["full"].as_str().map_or_else(|| format!("{project}!{}", m["iid"]), str::to_owned),
                "title": said("title"),
                "sourceBranch": said("source_branch"),
                "targetBranch": said("target_branch"),
                "url": m["web_url"].as_str(),
            }));
        }
    }
    let complete = REQUESTS.iter().all(|id| request(id)["complete"] == true);
    let open_mrs_complete = open_mr_projects.values().all(|c| *c == true);
    json!({
        "tickets": tickets,
        "ticketsComplete": complete,
        "openMrs": open_mrs,
        "openMrProjects": open_mr_projects,
        "openMrsComplete": open_mrs_complete,
    })
}
