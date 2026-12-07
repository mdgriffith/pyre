# Pyre 0.4.3

- Update the Rust libSQL dependency and its related native crates to `0.10.0`.
- Update generated-project test fixtures to use the matching libSQL version.
- Fix the WASM immutable-field regression test to use a UUID primary key and typed query parameters, matching the synced-record identity requirements.
