# grove-api

The HTTP contract both ends compile against: the one envelope serializer, every route body, the typed vocabularies and the engine policy curations, snapshotted to `contracts/wire-vocab.json`. Re-bless a deliberate change with `BLESS_WIRE=1 mise exec -- cargo test -p grove-api`.

## Invariants

- The envelope is tagged on its `ok` boolean, never on which of `data`/`error` is present, and `error.data` survives the round trip typed; a body that disagrees with its own tag is a decode error. (`Envelope`)
- The terminal/transient partition over `grove_ops::Error` is a total match with no catch-all, so a new error category stops the build until it is classified. (`policy::classify_error`)
