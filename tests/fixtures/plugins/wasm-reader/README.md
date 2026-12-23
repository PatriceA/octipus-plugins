# Reader (wasm)

The test fixture of a runtime `wasm` plugin: Octipus's Reader
(`rust/plugins/reader`) as its own crate. The tests build its component with
the pinned Rust CLI, submit it, rebuild it in the sandbox, sign, publish,
install and call its tools. Never published.

## Secrets

None.
