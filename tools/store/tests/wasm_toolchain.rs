//! A rebuild uses the Rust release of the pinned Octipus, whatever the
//! machine's own choice is: its own test binary, as an environment variable
//! is process-wide.
mod common;

use common::market::{cli, repo_root};

#[test]
fn a_rebuild_ignores_the_machines_rust_release() {
    let c = cli();
    if c.binary.is_some() {
        eprintln!("SKIPPED: OCTIPUS_CLI names a binary, which pins no Rust release");
        return;
    }
    std::env::set_var("RUSTUP_TOOLCHAIN", "not-a-toolchain");
    let target = tempfile_dir();
    let r = c.build_check(&repo_root().join("plugins/text-toolkit"), &target);
    std::fs::remove_dir_all(&target).ok();
    let r = r.unwrap();
    assert_eq!(r["ok"], true, "{r:#}");
}

fn tempfile_dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("octipus-wasm-toolchain-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}
