//! The octipus-plugins store tooling: one binary, `store`, with the
//! subcommands check, build, test-plugins, report, stats, keys, sign, publish
//! and release (see README.md and CONTRIBUTING.md).

// The conditions read as the JavaScript they port (`!x.is_some_and(…)` for
// `!(x > …)`), and a few session functions take their options one by one.
#![allow(clippy::nonminimal_bool, clippy::too_many_arguments)]

pub mod args;
pub mod asks_for;
pub mod check_result;
pub mod cmd;
pub mod git;
pub mod index_v2;
pub mod js;
pub mod listing;
pub mod octi;
pub mod permissions;
pub mod records;
pub mod repo;
pub mod safe_fs;
pub mod semver;
pub mod smoke;
pub mod stats;
pub mod summary;
pub mod term;
pub mod text;
pub mod trust;
pub mod util;
pub mod wasm;
