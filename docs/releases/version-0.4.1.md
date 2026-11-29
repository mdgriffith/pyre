# Pyre 0.4.1

- Fix generated Rust and TypeScript startup helpers rejecting preserved databases initialized from matching finalized migrations. Helpers now use the standalone schema's required external identities rather than the broader project registry.
- Preserve fingerprint and provenance checks for real incompatibilities, including referenced identity, permission, and lifecycle changes. Existing finalized bundles do not need to change.
- Add generated-runtime and populated-database upgrade regression tests, plus a packaged CLI/runtime round trip enforced in PR CI.

Regenerate server helpers with 0.4.1 to pick up the fix.
