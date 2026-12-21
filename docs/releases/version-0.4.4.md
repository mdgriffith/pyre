# Pyre 0.4.4

- Fix infinite-size errors in generated Rust enums by boxing fields that close recursive cycles. Rust callers constructing these fields now need `Box::new(...)`. The JSON format is unchanged.
- Generate `Self_` for the Rust variant `Self` while preserving its `"Self"` JSON tag.
