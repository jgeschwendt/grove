# grove-daemon

```stele
kind: component
purpose: >-
  The resident half: axum routes, boot state, the host, readiness and mutation guards, per-root
  lanes, the convergence engines, the manifest watcher, the event bus and log ring, the SSE read surface.
commands:
  test: mise exec -- cargo nextest run -p grove-daemon
invariants:
  - claim: "every git-writing op for a root runs on that root's lane — reconcile (the warm-slot promote included), sync, fill, remove, worktree ops and doctor's converge — with three tiers draining foreground before read before background (reads yielding to waiting background after READ_DEPTH in a row) and no preemption of an op already running"
    anchor: ※ per-root-lane
  - claim: "a clone permit is TRIED at the head of a root's lane and never waited for there: waiting dispatch-side would hold a permit against roots whose lanes are free, and waiting inside the lane job holds the lane, so a handful of stalled clones would shed every other root's snapshot reads as unavailable while health still says ready. Failing the try, the job returns the lane at once and the driver parks in the shared registry; a freed permit pokes exactly one parked driver, which re-dispatches into the same try"
    anchor: crates/grove-daemon/src/engine/permits.rs#ClonePermits
  - claim: "POST /api/roots/sync is ACCEPT-ONLY and takes no lane of its own: it answers {sync: accepted} once the root's engine has recorded the request, so a burst coalesces through the engine's single background slot, and completion is observed on root_sync_changed / the snapshot's syncing+sync_note rather than returned. Declaredness is read off the manifest first (404), and a declared root no engine is driving is 503 — acknowledging there would be a request nothing recorded and a root_sync_changed no client ever sees"
    anchor: crates/grove-daemon/src/routes.rs#sync
    enforced_by: crates/grove-daemon/tests/http_contract.rs
  - claim: "the readiness gate 503s every non-whitelisted /api route while draining or degraded; the whitelist is exactly /api/health, /api/daemon/shutdown and /api/roots/reconcile, so state stays observable, a stop request stays reachable, and a daemon degraded by an unreadable manifest can be nudged to read it again"
    anchor: ※ readiness-whitelist
    enforced_by: crates/grove-daemon/tests/http_contract.rs
  - claim: "the mutation guard allows a state-changing request only with NO Origin (every non-browser client) or an Origin whose host is in a FIXED loopback set — never the request's own Host, which is what makes it a DNS-rebinding defense"
    anchor: ※ mutation-guard
    enforced_by: crates/grove-daemon/tests/http_contract.rs
  - claim: "the daemon listens on ONE unix socket, <home>/run/grove.sock, and no TCP port: run/ is created 0700 and, when it already exists, must be a real directory owned by this user and closed to group and other or the daemon refuses to serve; an exclusive flock on run/grove.sock.lock, held for life, makes it the home's only daemon, so a second instance is refused and leaves the first's socket alone while the socket file a kill leaves behind is replaced at the next bind"
    anchor: ※ owner-only-socket
    enforced_by: crates/grove/tests/cli_e2e.rs
  - claim: "the status transition table is the one place a root's status changes: disk-ready always wins upward, a Derive preserves the driver-owned cloning/degraded transients, and a ReconcileError trusts disk plainly so no stale transient is stranded"
    anchor: crates/grove-daemon/src/engine/status.rs#next_status
  - claim: "the graceful drain is BOUNDED — open responses first, then lane work, on one budget under the CLI's stop grace — because an SSE response finishes only when its body is written and one peer that stopped reading would otherwise hold every stop open until SIGKILL"
    anchor: crates/grove-daemon/src/app.rs#DEFAULT_DRAIN
    enforced_by: crates/grove-daemon/tests/drain.rs
hazards:
  - claim: "a degrade is STICKY: mark_ready never clears it, a successful roots read clears only the degrade a failed one set, and anything else only a fresh process clears. A boot-time degrade must survive the ready signal, or `grove upgrade`'s health smoke would accept the release that broke it."
    anchor: ※ boot-degrade-sticky
  - claim: "the mutating API is UNAUTHENTICATED until served-mode auth lands; the owner-only socket, the readiness gate and this fixed loopback allowlist — checked against every request's Host and every mutation's Origin — are the whole of the compensating control, and any process running as this user can still connect to the socket and drive it"
    anchor: ※ unauthenticated-api
edges:
  depends: [crates/grove-api, crates/grove-ops]
```

<!-- @stele -->

## Anchors in this territory

- ※ boot-degrade-sticky → src/boot.rs:74
- ※ mutation-guard → src/guard.rs:103
- ※ owner-only-socket → src/app.rs:425
- ※ per-root-lane → src/lane.rs:193
- ※ push-only → src/engine/mod.rs:680
- ※ readiness-whitelist → src/guard.rs:24
- ※ status-is-a-cache → src/engine/status.rs:62
- ※ unauthenticated-api → src/guard.rs:38

<!-- @end -->
