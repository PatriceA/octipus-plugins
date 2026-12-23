# My plugin

What it does, in a sentence or two: who it is for and what it changes in
their day.

This is the Rust starting point (runtime `wasm`): a WebAssembly component
built with Octipus's `octipus-plugin-sdk` crate and run by Octipus under
wasmtime, with no file system beyond its package and data directory and no
network beyond the host API and the hosts it declares.

## Build and submit

1. Copy this directory to `plugins/<name>/`, rename `my-plugin` in
   `Cargo.toml` and `octipus-plugin.json` (name, entry) and write the tools.
2. Build with the Octipus checkout at `OCTIPUS_REF` next to this
   repository (`../octipus`, which `Cargo.toml` points the SDK at) and its
   Rust release (`rust/rust-toolchain.toml` there), with the wasm target:

   ```sh
   (cd ../octipus/rust && rustup target add wasm32-wasip2 && cargo build --release -p octipus --locked)
   ../octipus/rust/target/release/octipus plugin test plugins/<name>
   ../octipus/rust/target/release/octipus plugin build plugins/<name>
   ../octipus/rust/target/release/octipus plugin build --check plugins/<name>
   ```

   The last command is the store's own rebuild: it must print
   `"identical": true`.

3. Commit the source, `Cargo.lock` and the built `<name>.wasm` together.
   The store rebuilds the component from the source and the lockfile, in a
   sandbox without network, and refuses the pull request unless the result
   is byte-identical to the committed `.wasm`: reviewers read the source,
   and that check proves the signed component is what it builds to.

## Setup

What an admin does after enabling it: settings to fill in, accounts to
connect.

## Secrets

The secrets it needs (from the manifest's `secrets`), where to get each one
and the narrowest access it can have. "None" if it needs none.

## What it asks for

- **Tools:** `hello` (read): says hello.
- **Network:** none.
- **Host API:** none.

Say why each host, scope and `write` or `external` tool is needed.
