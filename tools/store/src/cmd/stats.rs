//! Download counts for plugins.octipus.cc/stats.json, from nginx access logs.
//!
//!   store stats [--out stats.json] <access.log>… (plain or .gz)
//!
//! It counts `GET /dl/<name>-<version>.tar.gz` answered 200, per plugin, and
//! writes `{ generatedAt, downloads: { "<name>": n } }`: counts only, never an
//! address, a user agent or a time. Run it on the web server or the deploy
//! machine, never in the key session; stats.json is unsigned and display only.

use crate::args::{Args, Kind};
use crate::safe_fs::read_regular_file;
use crate::stats::{aggregate, serialize_stats, validate_stats};
use crate::util::{now_ms, Result};
use anyhow::{anyhow, bail};
use serde_json::Value;
use std::io::Read;

pub fn stats_from_files(files: &[String], now: i64) -> Result<Value> {
    let mut texts = Vec::new();
    for f in files {
        let buf = read_regular_file(&std::path::absolute(f)?, 2 * 1024 * 1024 * 1024)?;
        let buf = if f.ends_with(".gz") {
            let mut out = Vec::new();
            flate2::read::MultiGzDecoder::new(&buf[..])
                .take(4 * 1024 * 1024 * 1024)
                .read_to_end(&mut out)
                .map_err(|e| anyhow!("{f}: {e}"))?;
            out
        } else {
            buf
        };
        texts.push(String::from_utf8_lossy(&buf).into_owned());
    }
    let s = aggregate(&texts, now);
    validate_stats(&s)?;
    Ok(s)
}

pub fn main(argv: &[String]) -> i32 {
    let run = || -> Result<()> {
        let a = Args::parse(argv, &[("out", Kind::Str, Some("stats.json"))], true)?;
        if a.positionals.is_empty() {
            bail!("store stats [--out stats.json] <access.log>…");
        }
        let stats = stats_from_files(&a.positionals, now_ms())?;
        let out = a.get("out").unwrap();
        std::fs::write(std::path::absolute(out)?, serialize_stats(&stats))?;
        let d = stats["downloads"].as_object().unwrap();
        let total: u64 = d.values().filter_map(Value::as_u64).sum();
        println!("wrote {out}: {total} downloads of {} plugin(s)", d.len());
        Ok(())
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("stats: {e}");
            1
        }
    }
}
