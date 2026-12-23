//! Runtime "wasm" packages: a WebAssembly component (wasm32-wasip2) built
//! from Rust with Octipus's octipus-plugin-sdk, shipped next to its source.
//!
//! The reviewed source proves what is signed only if the shipped `.wasm` is
//! exactly what that source builds to, so the store rebuilds it before it
//! tests or packs a version: `octipus plugin build --check` of the pinned CLI
//! copies the package, builds it against the SDK pinned with the CLI and the
//! committed Cargo.lock, offline, in the OS sandbox (the submission's build
//! scripts run there, nowhere else), and compares the bytes. Byte-identical
//! builds need the author's compiler: the Rust release of the pinned
//! Octipus (`rust/rust-toolchain.toml` at OCTIPUS_REF), which CI installs.
//! The package is then packed as shipped (`pack --prebuilt`), never rebuilt
//! outside the sandbox.

use crate::octi::Cli;
use crate::repo::MANIFEST;
use crate::safe_fs::{read_file_under, read_text_under, SafeDir};
use crate::util::{parse_json, Result};
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Stdio};

/// What a wasm package carries besides its manifest, source and component: the crate manifest and its lockfile.
pub const SOURCE_FILES: [&str; 2] = ["Cargo.toml", "Cargo.lock"];

/// The manifest of the package in `dir` when its runtime is "wasm".
pub fn wasm_manifest(dir: &Path) -> Result<Option<Value>> {
    let Some(text) = read_text_under(dir, MANIFEST, 256 * 1024, true)? else {
        return Ok(None);
    };
    let m = parse_json(&text, MANIFEST)?;
    Ok((m.get("runtime").and_then(Value::as_str) == Some("wasm")).then_some(m))
}

/// Why the wasm package in `dir` cannot be rebuilt, read as data only (runs nothing).
pub fn layout_problems(dir: &Path, manifest: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut has = |rel: &str| match read_file_under(dir, rel, 64 * 1024 * 1024, true) {
        Ok(f) => f.is_some(),
        Err(e) => {
            out.push(e.to_string());
            true
        }
    };
    let missing: Vec<&str> = SOURCE_FILES.into_iter().filter(|f| !has(f)).collect();
    let entry = manifest.get("entry").and_then(Value::as_str).filter(|e| e.ends_with(".wasm"));
    let entry_missing = entry.is_some_and(|e| !has(e));
    for f in missing {
        out.push(format!(
            "runtime \"wasm\": {f} is missing; the store rebuilds the component from its source and lockfile (see plugins/_template-rust)"
        ));
    }
    match entry {
        None => out.push("runtime \"wasm\": entry must name the .wasm component".into()),
        Some(e) if entry_missing => out.push(format!("runtime \"wasm\": the component {e} is missing: build it with `octipus plugin build` and commit it")),
        Some(_) => {}
    }
    out
}

/// The Rust release of `rustc` on PATH, for the messages.
fn rustc_version() -> String {
    Command::new("rustc")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).split(' ').nth(1).map(str::to_string))
        .unwrap_or_else(|| "no rustc".into())
}

/// Rebuild the wasm package in `dir` in the sandbox and compare it with its
/// shipped component: the problems (empty when byte-identical).
pub fn rebuild_problems(cli: &Cli, dir: &Path, manifest: &Value, log: &mut dyn FnMut(&str)) -> Vec<String> {
    let layout = layout_problems(dir, manifest);
    if !layout.is_empty() {
        return layout;
    }
    let entry = manifest["entry"].as_str().unwrap_or_default();
    let target = match SafeDir::temp("octipus-wasm-target-") {
        Ok(t) => t,
        Err(e) => return vec![e.to_string()],
    };
    log("  rebuild the component (sandboxed, offline) and compare");
    let r = cli.build_check(dir, &target.root);
    target.remove();
    match r {
        Err(e) => vec![format!("rebuilding {entry}: {e}")],
        Ok(r) if r.get("ok").and_then(Value::as_bool) != Some(true) => {
            vec![format!("rebuilding {entry}: {}", r.get("error").and_then(Value::as_str).unwrap_or("failed"))]
        }
        Ok(r) if r.get("identical").and_then(Value::as_bool) != Some(true) => vec![format!(
            "{entry} is not what its source builds to (shipped {}, built {} with Rust {}): rebuild it with `octipus plugin build` (the Rust release of OCTIPUS_REF's rust/rust-toolchain.toml, the committed Cargo.lock) and commit it",
            r["shipped"].as_str().unwrap_or("?"),
            r["built"].as_str().unwrap_or("?"),
            rustc_version()
        )],
        Ok(r) => {
            log(&format!("    identical: {}", r["built"].as_str().unwrap_or("?")));
            Vec::new()
        }
    }
}
