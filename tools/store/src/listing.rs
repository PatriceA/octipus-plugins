//! marketplace.json: the schema check and the licence check.

use crate::js::arr;
use crate::safe_fs::is_safe_rel_path;
use crate::text::{display_text_problem, display_text_warning};
use crate::util::{s, truthy};
use jsonschema::error::{TypeKind, ValidationErrorKind};
use serde_json::Value;
use std::sync::LazyLock;

pub const LISTING_FILE: &str = "marketplace.json";

/// schema/marketplace.schema.json, compiled into the binary.
pub static LISTING_SCHEMA: LazyLock<Value> = LazyLock::new(|| serde_json::from_str(include_str!("../../../schema/marketplace.schema.json")).expect("schema/marketplace.schema.json is JSON"));

static VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| jsonschema::draft202012::new(&LISTING_SCHEMA).expect("schema/marketplace.schema.json compiles"));

/// The categories of the schema.
pub fn categories() -> Vec<String> {
    arr(LISTING_SCHEMA.pointer("/properties/category/enum")).iter().filter_map(|v| v.as_str().map(String::from)).collect()
}

/// Open source licences a listing may name without a reviewer's note (SPDX ids).
pub const KNOWN_LICENSES: [&str; 23] = [
    "0BSD",
    "AGPL-3.0-only",
    "AGPL-3.0-or-later",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "BSL-1.0",
    "CC0-1.0",
    "EPL-2.0",
    "GPL-2.0-only",
    "GPL-2.0-or-later",
    "GPL-3.0-only",
    "GPL-3.0-or-later",
    "ISC",
    "LGPL-2.1-only",
    "LGPL-2.1-or-later",
    "LGPL-3.0-only",
    "LGPL-3.0-or-later",
    "MIT",
    "MIT-0",
    "MPL-2.0",
    "Unlicense",
    "Zlib",
];
const LICENSE_EXCEPTIONS: [&str; 2] = ["Classpath-exception-2.0", "LLVM-exception"];

/// An error in ajv's words, as the JavaScript check described them.
fn describe(e: &jsonschema::ValidationError) -> Vec<String> {
    let path = e.instance_path().to_string();
    let where_ = if path.is_empty() { "marketplace.json".to_string() } else { path[1..].replace('/', ".") };
    if let ValidationErrorKind::AdditionalProperties { unexpected } = e.kind() {
        return unexpected.iter().map(|u| format!("{where_}: unknown field \"{u}\"")).collect();
    }
    vec![match e.kind() {
        ValidationErrorKind::Required { property } => format!("{where_}: missing \"{}\"", property.as_str().unwrap_or_default()),
        ValidationErrorKind::Enum { options } => format!(
            "{where_}: must be one of {}",
            arr(Some(options))
                .iter()
                .map(|o| o.as_str().map(String::from).unwrap_or_else(|| o.to_string()))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ValidationErrorKind::MaxLength { limit } => format!("{where_}: at most {limit} characters"),
        ValidationErrorKind::MinLength { limit } => format!("{where_}: at least {limit} characters"),
        ValidationErrorKind::MaxItems { limit } => format!("{where_}: at most {limit} items"),
        ValidationErrorKind::Pattern { pattern } => format!("{where_}: must match pattern \"{pattern}\""),
        ValidationErrorKind::Type { kind: TypeKind::Single(t) } => format!("{where_}: must be {t}"),
        ValidationErrorKind::Type { kind: TypeKind::Multiple(ts) } => format!("{where_}: must be {}", ts.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(",")),
        ValidationErrorKind::UniqueItems => format!("{where_}: must NOT have duplicate items"),
        _ => format!("{where_}: {e}"),
    }]
}

/// The image files a listing names (icon first).
pub fn listing_images(listing: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if truthy(listing.get("icon")) {
        out.push(crate::js::tl(listing.get("icon")));
    }
    out.extend(arr(listing.get("screenshots")).iter().map(|x| crate::js::tl(Some(x))));
    out
}

fn shown_texts(listing: &Value) -> [(&'static str, Option<&str>); 3] {
    [
        ("title", s(listing.get("title"))),
        ("summary", s(listing.get("summary"))),
        ("author.name", s(listing.get("author").and_then(|a| a.get("name")))),
    ]
}

/// Problems with a parsed marketplace.json (empty when it fits): the schema,
/// then what a schema cannot say (H2, L5): every image path safe, and no
/// invisible, bidi or lookalike-mixing character in the title, summary or author name.
pub fn check_listing(listing: &Value) -> Vec<String> {
    let errors: Vec<String> = VALIDATOR.iter_errors(listing).flat_map(|e| describe(&e)).collect();
    if !errors.is_empty() {
        return errors;
    }
    let mut problems = Vec::new();
    for img in listing_images(listing) {
        if !is_safe_rel_path(&img) {
            problems.push(format!("{}: an image is a path inside the plugin directory", crate::util::jstr(&img)));
        }
    }
    for (where_, text) in shown_texts(listing) {
        if let Some(p) = display_text_problem(text) {
            problems.push(format!("{where_}: {p}"));
        }
    }
    problems
}

/// Licence ids in an SPDX expression that are not on the known list (warnings, not errors).
pub fn unknown_licenses(expr: Option<&str>) -> Vec<String> {
    let Some(expr) = expr else { return vec![] };
    expr.replace(['(', ')'], " ")
        .split_whitespace()
        .filter(|t| !["AND", "OR", "WITH"].contains(t))
        .filter(|id| !KNOWN_LICENSES.contains(id) && !LICENSE_EXCEPTIONS.contains(id))
        .map(String::from)
        .collect()
}

/// Guidance for the reviewer about a listing that passed check_listing (warnings, not errors).
pub fn listing_warnings(listing: &Value) -> Vec<String> {
    shown_texts(listing)
        .into_iter()
        .filter_map(|(where_, text)| display_text_warning(text).map(|w| format!("{where_}: {w}")))
        .collect()
}
