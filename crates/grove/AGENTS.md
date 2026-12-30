# grove

The CLI and the single shipped binary: the clap tree, the single-realizer gate, the API client, process custody (`on`/`off`/`reboot`), `setup`/`upgrade` on hotswap, and `grove serve`, the daemon in-process.

## Invariants

- Only a connection-level failure means "no daemon". A timeout or any other post-connect error is a daemon that exists and is slow, and must never trigger in-process realization. (`ApiClient::reachable`)
- A daemon whose `GET /api/health` names a different home than the client was pointed at is not this home's realizer and reads as offline. The socket sits under the home; the identity on the wire is the cross-check that keeps a client scoped to one home from delegating a destructive op to a daemon that would execute it against its own. (`ApiClient::serves_another_home`)
- A busy daemon refuses rather than guesses, at exit 4, wherever there is no declare-only half to fall back on: a remove, since deleting in-process races the realizer and undeclaring alone leaves the bare for `adopt` to resurrect; `grove sync`, a git write on the root and not a declaration at all; and `grove doctor`, which needs a synchronous answer and would race the realizer if it converged in-process. (`commands`)
- `grove on` polls `GET /api/health` in a loop until ready, the sanctioned exception to the push-only rule: a one-shot CLI has no channel for the daemon it spawned to push readiness back. (`ServerControl::await_ready`)
- Exit codes 1/3/4/5/6/7 are a published contract, and the `grove_ops::Error` to `CliError` map is what makes the offline codes reachable. An error envelope from the server is exit 1 carrying its code, its message and `error.data`'s detail, since two of the codes (`doctor_failed`, `remove_failed`) say nothing else; from `grove ok` alone it is exit 6, code and message only. (`error.rs`)
- SIGTERM, SIGINT and SIGHUP run the shutdown route's drain and exit 0 with an exit line, inside the server agent's `ExitTimeOut`. A daemon launchd owns is stopped by bootout and swapped by a reload from its plist (bootout, then bootstrap), never by a `kickstart -k`, which keeps a managed launch constraint, nor by a drain raced against `KeepAlive`'s respawn. (`serve`, `ServerControl`; `tests/cli_e2e.rs`)
- `grove setup` writes, loads and reloads only the server agent, never the upgrade agent: that one is `hotswap::ensure`'s alone, and setup runs inside the swap it started, where a bootout would kill that swap. (`setup`; `tests/setup_e2e.rs`)

## Hazards

- `grove apply` is **ungated, not safe**: it is the only realizing command that never probes `GET /api/health`, so with a daemon up it reconciles every root off any lane while that root's engine may be inside the same call, racing git's locks. The gated path to the same convergence is `grove clone add` or `POST /api/roots/reconcile`.
