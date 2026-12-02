# Pyre 0.4.2

- Fix relationship-only schema updates creating a physical `__relationship_change__` column. Disposable database updates now persist current schema metadata without relationship DDL, preserving application records and subsequent compatibility checks.
- Detect relationship target namespace changes and preserve the existing public diff API.
- Add Rust, CLI, and real TypeScript/WASM regression coverage for relationship updates, record preservation, rollback and retry, and finalized-schema enforcement. Validate the fix against Lore's Campaign template regression.

Existing disposable databases affected by the synthetic column can be repaired by rerunning `ensure_database` / `ensureDatabase` with the updated runtime and current schema; no database reset is required.
