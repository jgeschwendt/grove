# grove

Cultivates git worktrees: `manifest.toml` declares desired state, git on disk is actual, grove converges them additively. One Rust workspace, one binary; `grove serve` is the daemon.

## Working here

- Run `mise run setup` first in every fresh clone or worktree: the pre-commit and pre-push hooks do not exist until its `hk install --mise` writes them.
- `mise run check` is the pre-PR gate, format and lint only; `mise run test` is the suite. What the gates and the test tiers cover: `docs/architecture.html#testing-and-gates`.
- An invariant or hazard lives in the `AGENTS.md` of the directory whose code holds it; change it in the commit that changes that code.

## Invariants

- **Files are authoritative.** `manifest.toml` is desired state, git on disk is actual state, and there is no database; every daemon-held status, pool count and log line is a cache.
- **One realizer, ever.** Declaration is universal, but realization belongs to a reachable daemon, and to the CLI only when none answers. A daemon that connects but does not answer is still a realizer, so the CLI declares and stops rather than racing it into a dual clone. (`grove::commands`)
- **Push-based convergence, no timers.** An engine picks its next background op on an event, and a failure waits for the next event, never a retry clock. The sanctioned exception is `grove on`'s health poll (`crates/grove/AGENTS.md`).
- **Reactivation is a cold boot.** Engine status is never persisted and is re-derived from disk, so the daemon may be killed and restarted with only the filesystem intact.
