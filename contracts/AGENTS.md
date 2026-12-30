# contracts

`wire-vocab.json`: every status string, error code, event name and payload field name on the HTTP surface, generated from the producing Rust types. It detects drift on grove's side only: no consumer reads it.

## Invariants

- `wire-vocab.json` is a generated projection of the producing types (`grove-ops` for the operation vocabularies, `grove-api` for the HTTP ones), never hand-edited. The snapshot test (`crates/grove-api/tests/wire_vocab.rs`) fails on any drift, forcing a deliberate re-bless (`BLESS_WIRE=1 mise exec -- cargo test -p grove-api`) plus an update of each consuming side, which nothing here checks.
