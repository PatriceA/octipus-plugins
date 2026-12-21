//! OCTI_CLI is refused (keys.test.mjs, octi.mjs): its own test binary, as an
//! environment variable is process-wide.
mod common;

use common::market::{pinned_octipus, repo_root};
use common::*;
use store::octi::Cli;

#[test]
fn octi_cli_is_refused_by_the_cli_and_the_key_session() {
    pinned_octipus();
    let root = repo_root();
    std::env::set_var("OCTI_CLI", "octipus plugin");
    assert_match!(err(Cli::new(&root)), "OCTI_CLI is set");
    assert_match!(err(Cli::pinned(&root, &root)), "OCTI_CLI is set");
    std::env::remove_var("OCTI_CLI");
    Cli::new(&root).unwrap();
    Cli::pinned(&root, &root).unwrap();
}
