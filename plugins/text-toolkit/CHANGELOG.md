# Changelog

## 0.2.0

- Runs without Node.js: the server is now a WebAssembly component written in Rust.
- Needs Octipus 0.7.0 or newer.
- Word counts can differ by one where two scripts touch without a space (`3.14ภาษา`).

## 0.1.0 — 2026-11-13

- Add local text analysis and whitespace cleanup.
- Keep processing in memory with no network, storage or external account.
