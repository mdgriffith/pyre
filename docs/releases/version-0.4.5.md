# Pyre 0.4.5

- Fix native and WASM fixtures so enums inside typed JSON retain the `_type` objects expected by Rust and Elm readers. Standalone enum columns still use strings. Existing rows need [reseeding or migration](../usage/seeding.md).
