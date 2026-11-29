# Pyre 0.4.0

## Finalized migrations and schema lifecycle

- Immutable, hash-verified migration bundles include SQL, the target schema, and optional assertions.
- Draft, check, and finalize migrations, including replay against fixtures. Store catalogs on the filesystem or in the target database.
- Apply migrations atomically with receipts and recovery tools for uncertain outcomes.
- Audit live schemas, baseline existing databases, and explicitly promote databases to preserved policy.
- Mark records, columns, and union variants as `@deprecated` or `@retired`. Retirement preserves historical reads while preventing new writes.
- Generated server startup checks reject incompatible installed schemas, including metadata-only changes.

## Disposable databases and fixtures

- Explicit preserved and disposable database policies; unmarked databases default to preserved.
- Initialize, reset, and reseed disposable databases through the CLI, Rust, or TypeScript. Reset installs a fresh schema and sync epoch; reseed loads fixtures in a subsequent transaction.
- Rust, TypeScript/WASM, and `pyre db seed` share one atomic fixture engine.
- Generated namespace-bound fixture types support nested inserts, recursive typed-JSON validation, and normalized union values.

## Client-assigned IDs

- TypeScript exposes branded `Record.newId()` and explicit `Record.create(id, input)`.
- Acquire IDs before submission to create related records in one ordered, atomic batch.
- Elm retains automatic IDs, with optional typed `withId` overrides and an ID-acquisition broker.
- Chosen IDs remain consistent through optimistic prediction and authoritative reconciliation.

## Typed Elm editing

- Generated typed `Draft` and `Patch` records support explicit absent, null, and present write semantics.
- Headless create and edit forms provide validation and changed-fields-only patches.
- Recursive field kinds, typed union metadata, and whole-field codecs support generic widgets.
- Retired values remain readable without appearing as writable editor choices.

## Breaking changes

- Regenerate clients and server artifacts together.
- Replace TypeScript `Record.create(input)` with `Record.create(Record.newId(), input)` for UUID-backed records.
- Preserved databases now use finalized migrations instead of loose SQL migration folders. Use the new `migration create`, `check`, and `finalize` workflow.
- Direct push and automatic working-schema updates require explicitly disposable targets not bound to finalized history. Provision preserved databases separately; startup helpers check compatibility.
- Comparisons against opaque `Json`/`JSON` fields in query filters and permissions are rejected.
