//! What the site (plugins.octipus.cc, a static Astro build) draws besides the
//! signed index, computed here so the site carries no copy of the store's
//! rules: "What it asks for" of every listed version, and the download counts
//! of an (unsigned, display-only) stats.json, validated.
//!
//!   store site-data --index <index.json> [--stats <stats.json>] --out <site-data.json>
//!   store site-data --records <records.json> --index <index.json> [--stats …] --out …
//!
//! It writes `{ "asksFor": { "<name>@<version>": [section…] }, "downloads": { "<name>": n } }`;
//! the site reads it from $MARKETPLACE_SITE_DATA. With --records
//! (`{ published, sources, revoked, generatedAt, expires }`) it first builds
//! the index from those records and writes it to --index (the site's tests).

use crate::args::{Args, Kind};
use crate::asks_for::asks_for;
use crate::index_v2::{build_index, serialize_index, BASE_URL};
use crate::js::{arr, tl};
use crate::safe_fs::read_regular_file;
use crate::stats::validate_stats;
use crate::util::{parse_json, pretty_nl, Result};
use serde_json::{json, Map, Value};
use std::path::Path;

/// The site data of `index`, with the downloads of `stats` (validated) when given.
pub fn site_data(index: &Value, stats: Option<&Value>) -> Result<Value> {
    let mut asks = Map::new();
    for e in arr(index.get("packages")) {
        let name = tl(e.get("name"));
        asks.insert(format!("{name}@{}", tl(e.get("version"))), Value::Array(asks_for(e.get("permissions"), Some(&name))));
    }
    let downloads = match stats {
        Some(s) => {
            validate_stats(s)?;
            s["downloads"].clone()
        }
        None => json!({}),
    };
    Ok(json!({ "asksFor": asks, "downloads": downloads }))
}

fn read_json(file: &str, max: u64) -> Result<Value> {
    let bytes = read_regular_file(&std::path::absolute(file)?, max)?;
    parse_json(&String::from_utf8_lossy(&bytes), file)
}

pub fn main(argv: &[String]) -> i32 {
    let run = || -> Result<()> {
        let a = Args::parse(
            argv,
            &[("index", Kind::Str, None), ("stats", Kind::Str, None), ("records", Kind::Str, None), ("out", Kind::Str, None)],
            false,
        )?;
        let (Some(index_file), Some(out)) = (a.get("index"), a.get("out")) else {
            anyhow::bail!("usage: store site-data [--records <records.json>] --index <index.json> [--stats <stats.json>] --out <site-data.json>");
        };
        let index = match a.get("records") {
            Some(r) => {
                let r = read_json(r, 64 * 1024 * 1024)?;
                let index = build_index(&r["published"], &r["sources"], &r["revoked"], r["generatedAt"].as_str().unwrap_or(""), r["expires"].as_str(), BASE_URL)?;
                std::fs::write(index_file, serialize_index(&index))?;
                index
            }
            None => read_json(index_file, 64 * 1024 * 1024)?,
        };
        let stats = a.get("stats").map(|s| read_json(s, 16 * 1024 * 1024)).transpose()?;
        std::fs::write(Path::new(out), pretty_nl(&site_data(&index, stats.as_ref())?))?;
        Ok(())
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("site-data: {e}");
            1
        }
    }
}
