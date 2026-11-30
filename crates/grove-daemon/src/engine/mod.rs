//! The per-root engine: one driver task per declared root, owning that root's
//! status cache, its single background slot, and its pool hint.
//!
//! Files stay authoritative — `manifest.toml` is desired state, git on disk is
//! actual state. **Status is a cache and nothing else**: it is never persisted, and a
//! restarted daemon re-derives every root's status from disk (carried law 11,
//! reactivation = cold boot). What a *running* engine knows that disk cannot say is
//! the transient: `cloning` and `degraded` are facts about work in flight or a
//! failure just recorded, and only the process driving the root has them. That, and
//! nothing else, is why the engine is resident.
//!
//! ## The single background slot
//!
//! At most one of reconcile / sync / fill is in flight per root, chosen in that
//! priority order, and every condition is **level-triggered state** re-evaluated on
//! each completion:
//!
//! - a bg op in flight ⇒ the driver does nothing; the next op is picked when this
//!   one lands. That is what collapses a burst of manifest events into one run and
//!   makes a double-clone unrepresentable — not a lock, not a de-dupe cache.
//! - `reconcile_pending` (set at start and on every roots-changed) ⇒ dispatch
//!   `root.reconcile` **plus** the declared `pool.size`, folded into one lane job as
//!   v1 folded them, so the manifest read never queues separately behind the clone.
//! - `sync_pending` **and** `ready` ⇒ dispatch `root.sync`. Syncing an unrealized
//!   root is meaningless, so the flag simply waits for a later drive to find it
//!   ready.
//! - `ready` and the pool off its declared target ⇒ dispatch `pool.fill`, which
//!   adds a slot below target and reclaims one above it.
//!
//! Reconcile is re-dispatched on *every* manifest change even for a realized root:
//! the op is idempotent and worktrees may have changed out of band.
//!
//! ## No timers, anywhere
//!
//! Convergence is push-based (carried law 8). A failure degrades one root, logs, and
//! waits — the next event is the retry. There is no retry timer, no poll, no
//! periodic sweep in this file. The only deadlines in the daemon are the lane's idle
//! reap and the watcher's debounce, and both are budgets on an event, not a cadence.
//!
//! ## Nothing blocking runs in the driver
//!
//! Every grove-ops call leaves the driver as a task, runs on the root's lane, and
//! comes back as a message. The driver's own loop only ever awaits its mailbox, so
//! `status` keeps answering while a clone drags for minutes — v1's invariant "no
//! foreground ops call inside an engine callback", carried.

#![expect(
    clippy::pub_use,
    reason = "the engine's surface is flat: consumers name these as engine::X, and a lint attribute on a `use` is ignored"
)]

mod permits;
mod set;
mod status;

use std::cmp::Ordering::{Equal, Greater, Less};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use grove_api::events::{Event, TaskKind, TaskOutcome};
use grove_api::policy::{
    ErrorDisposition, RootDisposition, classify_error, classify_reconcile, is_fast_forward_note,
};
use grove_api::status::{RootStatus, SyncNote};
use grove_ops::clock::Clock;
use grove_ops::roots::{self, Applied, SyncReport};
use grove_ops::telemetry::failure;
use grove_ops::{pool, worktrees};
use tokio::sync::{mpsc, oneshot};

use crate::events::EventBus;
use crate::lane::{Lanes, Priority};

use permits::Poke;
pub use permits::{ClonePermit, ClonePermits};
pub use set::RootSet;
pub use status::{DiskStatus, Transition, disk_status, next_status};

/// How many reconciles may hold a clone at once, across every root.
///
/// v1 designed this and YAGNI'd it: a daemon booting a home with N declared roots
/// fanned out N concurrent clones, each a full network fetch.
///
/// A permit is **tried** at the head of the root's own lane and never waited for
/// there — see [`Driver::dispatch`] for both halves of that — and a driver whose try
/// failed waits in [`ClonePermits`]' registry, holding nothing, for a freed permit's
/// poke. Either way the root's status is honest while it waits: `cloning` is set when
/// the reconcile is dispatched, not when it reaches a permit.
pub const DEFAULT_CLONE_LIMIT: usize = 4;

/// What a background task brings back. `Crashed` is v1's `:DOWN` on a bg task: the
/// op produced no result at all, which is a different fact from an op that failed.
enum BgOutcome {
    Crashed,
    /// The reconcile never ran: no clone permit was free, and the lane was released
    /// rather than held while one came available. Re-armed and parked, not failed.
    Deferred,
    Fill(Result<usize, grove_ops::Error>),
    Reconcile(Result<Applied, grove_ops::Error>, Option<PoolRead>),
    Sync(Result<SyncReport, grove_ops::Error>),
}

/// Everything an engine needs from the daemon around it. One value, cloned per
/// engine — the fields are all handles.
#[derive(Clone)]
#[expect(
    clippy::exhaustive_structs,
    reason = "consumers build it with a struct literal"
)]
pub struct Deps {
    /// The clock every engine's deadlines and waits run on.
    pub clock: Arc<dyn Clock>,
    /// The clone bound and its waiter registry, shared across every root.
    pub clones: Arc<ClonePermits>,
    /// The bus every engine publishes its task and sync events on.
    pub events: EventBus,
    /// The grove home the declared roots live under.
    pub home: PathBuf,
    /// The per-root lanes every git-writing op runs on.
    pub lanes: Arc<Lanes>,
}

/// The driver's state. Owned by exactly one task, so none of it is behind a lock:
/// every read and write happens in the message loop below.
struct Driver {
    bg: Option<TaskKind>,
    deps: Deps,
    /// Why the last reconcile left this root `degraded`.
    ///
    /// Written by every path that *enters* `degraded` and read only while the status
    /// is still that, so a text can neither be missing under a fresh degrade nor
    /// outlive the one it describes — [`Driver::status_info`] is where the second
    /// half of that is enforced.
    error: Option<String>,
    /// A pool converge failed; wait for the next real event rather than
    /// re-dispatching into the same failure on a still-true level condition.
    fill_blocked: bool,
    /// A freed permit's wake-up, held only for the [`Driver::drive`] it triggered: a
    /// reconcile dispatched there carries it into its try, and anything else declines
    /// it on the spot so the next parked driver is woken instead.
    poke: Option<Poke>,
    /// The observed warm-slot count — **a hint, not truth**. The one cache in a
    /// files-authoritative system, and audited as such: `pool.fill` re-observes disk
    /// before mutating, so a stale hint costs at most one no-op fill, never an
    /// over-fill.
    pool: usize,
    reconcile_pending: bool,
    slug: Arc<str>,
    status: RootStatus,
    /// Set by [`Engine::stop`], read at the head of the lane by a queued reconcile.
    stopped: Arc<AtomicBool>,
    sync_note: Option<SyncNote>,
    sync_pending: bool,
    /// The declared warm-slot target, re-read by every reconcile task.
    target: usize,
    tx: mpsc::UnboundedSender<Msg>,
}

/// A handle on one root's engine. Cloning it addresses the same driver.
#[derive(Clone, Debug)]
pub struct Engine {
    slug: Arc<str>,
    stopped: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<Msg>,
}

/// Why an engine could not answer.
#[derive(Clone, Copy, Debug)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the one way an engine fails to answer; consumers match it whole"
)]
pub enum EngineError {
    /// The driver is gone — the root was undeclared, or the daemon is shutting down.
    NoEngine,
}

/// The driver's mailbox vocabulary.
enum Msg {
    BgDone(TaskKind, BgOutcome, Option<ClonePermit>),
    /// A clone permit came free and this driver was at the front of the registry:
    /// re-drive the reconcile that deferred, handing it the poke to consume.
    PermitFreed(Poke),
    /// The manifest changed (or was re-announced): re-derive, mark a reconcile.
    RootsChanged,
    Status(oneshot::Sender<StatusInfo>),
    Stop,
    /// Accept-only: set the flag, kick the driver, answer at once.
    Sync(oneshot::Sender<()>),
    SyncInfo(oneshot::Sender<SyncInfo>),
}

/// What a reconcile learned about the root's warm pool while it held the lane: the
/// declared target, and what is actually on disk.
///
/// Both, not just the target: the observed count is the driver's convergence input
/// and a reconcile is where a slot gets *claimed* (a declared-but-missing worktree
/// promotes one), so reading only the target leaves the hint stale-high and starves
/// the refill that should follow.
#[derive(Clone, Copy, Debug)]
struct PoolRead {
    observed: usize,
    target: usize,
}

/// A root's cached status and, while it is `degraded`, the text of the failure that
/// put it there.
///
/// The two travel together because the second is only ever read beside the first:
/// `degraded` is the engine's word for "the last reconcile did not converge this
/// root", and it covers an unreachable remote and a deliberate refusal alike. Only
/// the text tells an operator which one they are looking at — and, for a refusal,
/// which command clears it.
///
/// Like the status itself, the text is a cache and nothing else (invariant
/// `status-is-a-cache`): a restarted daemon re-derives the status from disk and
/// re-earns the text on its next reconcile.
#[derive(Clone, Debug, Eq, PartialEq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "consumers build it with a struct literal"
)]
pub struct StatusInfo {
    /// Why the root is `degraded`, while it is.
    pub error: Option<String>,
    /// The root's cached status.
    pub status: RootStatus,
}

/// What the dashboard's sync surface reads: is one pending or running, and what did
/// the last one leave behind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "consumers build it with a struct literal"
)]
pub struct SyncInfo {
    /// What the last sync left behind, if it left a note.
    pub note: Option<SyncNote>,
    /// Whether a sync is pending or running.
    pub syncing: bool,
}

impl fmt::Debug for Deps {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Deps")
            .field("home", &self.home)
            .field("clones", &self.clones.available())
            .finish_non_exhaustive()
    }
}

impl Engine {
    async fn ask<T>(&self, msg: impl FnOnce(oneshot::Sender<T>) -> Msg) -> Result<T, EngineError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(msg(tx))
            .map_err(|_error| EngineError::NoEngine)?;
        rx.await.map_err(|_error| EngineError::NoEngine)
    }

    /// Tell the engine the declared set changed. Fire-and-forget: the engine
    /// re-derives and re-dispatches a reconcile on its own schedule.
    #[inline]
    pub fn roots_changed(&self) {
        // a stopped driver has nobody to tell
        self.tx.send(Msg::RootsChanged).unwrap_or_default();
    }

    /// The root this engine drives.
    #[inline]
    #[must_use]
    pub fn slug(&self) -> &str {
        &self.slug
    }

    /// Start a driver for `slug` and return its handle.
    ///
    /// The engine begins `unknown` with a reconcile pending and derives from disk in
    /// its first loop iteration — never inside `start`, so a caller starting a dozen
    /// engines is not serialized behind a dozen filesystem reads.
    #[expect(
        clippy::impl_trait_in_params,
        reason = "callers pass both &str and String"
    )]
    #[inline]
    #[must_use]
    pub fn start(deps: Deps, slug: impl Into<String>) -> Self {
        let slug: Arc<str> = Arc::from(slug.into());
        let (tx, rx) = mpsc::unbounded_channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let driver = Driver {
            bg: None,
            deps,
            error: None,
            fill_blocked: false,
            poke: None,
            pool: 0,
            reconcile_pending: true,
            slug: Arc::clone(&slug),
            status: RootStatus::Unknown,
            stopped: Arc::clone(&stopped),
            sync_note: None,
            sync_pending: false,
            target: 0,
            tx: tx.clone(),
        };
        drop(tokio::spawn(driver.run(rx)));
        Self { slug, stopped, tx }
    }

    /// This root's cached status.
    #[inline]
    pub async fn status(&self) -> Result<RootStatus, EngineError> {
        self.status_info().await.map(|info| info.status)
    }

    /// This root's cached status and, while it is `degraded`, why — the pair every
    /// view that renders a degraded root needs. See [`StatusInfo`].
    #[inline]
    pub async fn status_info(&self) -> Result<StatusInfo, EngineError> {
        self.ask(Msg::Status).await
    }

    /// Stop the driver.
    ///
    /// Explicit rather than "drop the last handle": a background task holds a sender
    /// so it can report its outcome, so an undeclared root would otherwise stay alive
    /// for the length of its in-flight clone. A reconcile still queued on the lane
    /// never begins — it neither takes a clone permit nor reaches `realize` — but
    /// grove-ops work already running cannot be cancelled: it runs to completion and
    /// reports to a mailbox nobody reads.
    #[inline]
    pub fn stop(&self) {
        // Stop first: a deferral that sees the flag must land behind it, or the dying
        // driver parks for a poke it never takes.
        self.tx.send(Msg::Stop).unwrap_or_default();
        self.stopped.store(true, Ordering::Release);
    }

    /// Request a sync. **Accept-only** (invariant `push-only`): this returns as soon
    /// as the request is recorded, never when the fetch finishes. Completion arrives
    /// as [`Event::RootSyncChanged`] on the bus, and a re-request while one is
    /// pending or in flight coalesces into it.
    ///
    /// Recorded is not scheduled: the driver dispatches a pending sync only from
    /// `ready`, so the completion broadcast follows the root reaching it. A
    /// `degraded` root — which the engine leaves only on a dispatched reconcile —
    /// holds the request, and `syncing`, until one arrives.
    #[inline]
    pub async fn sync(&self) -> Result<(), EngineError> {
        self.ask(Msg::Sync).await
    }

    /// Whether a sync is pending or running, and the last one's note.
    #[inline]
    pub async fn sync_info(&self) -> Result<SyncInfo, EngineError> {
        self.ask(Msg::SyncInfo).await
    }
}

impl Driver {
    fn apply_reconcile(&mut self, applied: Result<Applied, grove_ops::Error>) -> TaskOutcome {
        match applied {
            Ok(applied) => {
                let (status, outcome) = match classify_reconcile(applied.status) {
                    RootDisposition::Ready => (RootStatus::Ready, TaskOutcome::Ok),
                    RootDisposition::Degraded => (RootStatus::Degraded, TaskOutcome::Failed),
                };
                if status != self.status {
                    tracing::info!(
                        slug = %self.slug, status = %status, outcome = ?applied.status,
                        "engine reconciled"
                    );
                }
                self.status = status;
                // Backed off another realizer's clone in flight: nothing this engine
                // watches fires when it ends, so its marker's lock is the event. A
                // detached thread, not a lane job or a blocking task — the wait spans
                // the whole clone and its passes, and neither the lane nor runtime
                // shutdown may.
                if applied.error.as_deref() == Some(roots::IN_FLIGHT) {
                    let (home, slug, tx) = (
                        self.deps.home.clone(),
                        Arc::clone(&self.slug),
                        self.tx.clone(),
                    );
                    drop(thread::spawn(move || {
                        if roots::await_clone(&home, &slug) {
                            tx.send(Msg::RootsChanged).unwrap_or_default();
                        }
                    }));
                }
                // The op's own sentence, verbatim: `realize` writes the remedy into
                // it (`grove doctor --fix` for a legacy root, which entries to move
                // for an occupied one), and anything this end composed instead would
                // be a second, worse rendering of a fact ops already phrased.
                self.error = applied.error;
                outcome
            }
            // A *terminal* fault will not heal on the next manifest event — a
            // would-clobber conflict or a malformed declaration is stuck until a
            // human edits the manifest, and that edit is itself the event that
            // re-drives us. So stop at `degraded`, where doctor can see it, instead
            // of re-deriving back to `cloning` and retrying forever.
            Err(error) if classify_error(&error) == ErrorDisposition::Terminal => {
                tracing::warn!(
                    slug = %self.slug, code = error.code(), error = %error,
                    "reconcile hit a terminal ops fault; degrading"
                );
                self.error = Some(error.to_string());
                self.status = RootStatus::Degraded;
                TaskOutcome::Failed
            }
            // Transient (`network`/`git`/`io`, or a root undeclared out from under
            // us): not a clone *failure*. The attempt is over, so trust disk plainly
            // rather than stranding the now-stale `cloning`, and wait for the next
            // event. A genuine clone failure arrives as `Applied{status: failed}`
            // above, not here.
            Err(error) => {
                tracing::warn!(
                    slug = %self.slug, error = %error,
                    "reconcile errored; re-deriving from disk"
                );
                self.status = next_status(
                    self.status,
                    Transition::ReconcileError(disk_status(&self.deps.home, &self.slug)),
                );
                TaskOutcome::Failed
            }
        }
    }

    /// A background task returned nothing at all. v1's `:DOWN` handling, verbatim in
    /// consequence: a reconcile crash degrades **this root only**, a sync crash
    /// leaves a `failed` note, a fill crash is logged and forgotten.
    fn bg_crashed(&mut self, kind: TaskKind) -> TaskOutcome {
        match kind {
            TaskKind::Reconcile => {
                tracing::warn!(slug = %self.slug, "reconcile task crashed; degrading root");
                self.error = Some("the reconcile task crashed".into());
                self.status = RootStatus::Degraded;
            }
            TaskKind::Sync => {
                tracing::warn!(slug = %self.slug, "root sync task crashed");
                self.sync_note = Some(SyncNote::Failed);
                self.publish_sync_changed();
            }
            TaskKind::Fill => {
                self.fill_blocked = true;
                tracing::warn!(slug = %self.slug, "pool converge task crashed");
            }
        }
        TaskOutcome::Failed
    }

    /// A background op landed: free the slot, apply the outcome, re-drive.
    ///
    /// `permit` is a cloning reconcile's permit, held for exactly as long as this
    /// function runs. Dropping it here — after `task_finished` is published — is what
    /// makes the clone bound observable from the event stream: an unrealized root's
    /// started/finished pair brackets a held permit exactly.
    fn bg_done(&mut self, kind: TaskKind, outcome: BgOutcome, permit: Option<ClonePermit>) {
        self.bg = None;
        let result = match outcome {
            // A deferred reconcile never ran: nothing to report, nothing to publish.
            // It is re-armed and the driver parks for a poke. Parked here, with the
            // slot already free, rather than in the lane job: a poke sent before this
            // deferral landed would find `bg` occupied and be declined, and the driver
            // would wait for a wake-up already spent. A permit freed since the failed
            // try is not lost either — the park itself pokes for it.
            BgOutcome::Deferred => {
                self.deps.clones.park(&self.tx);
                self.reconcile_pending = true;
                self.status = next_status(
                    self.status,
                    Transition::Derive(disk_status(&self.deps.home, &self.slug)),
                );
                return;
            }
            BgOutcome::Reconcile(applied, read) => {
                // Applied first and separately, so a pool read that succeeded still
                // lands when the reconcile beside it errored.
                if let Some(read) = read {
                    self.target = read.target;
                    // Truth, not a decrement: a reconcile is where a declared
                    // worktree CLAIMS a slot, so the hint would otherwise sit
                    // stale-high and starve the refill that should follow.
                    self.pool = read.observed;
                }
                self.fill_blocked = false;
                self.apply_reconcile(applied)
            }
            BgOutcome::Sync(report) => {
                self.fill_blocked = false;
                self.sync_done(report)
            }
            BgOutcome::Fill(count) => self.fill_done(count),
            BgOutcome::Crashed => self.bg_crashed(kind),
        };
        self.publish(Event::TaskFinished {
            slug: self.slug.to_string(),
            kind,
            outcome: result,
        });
        drop(permit);
        self.drive();
    }

    /// Re-derive from disk. Never downgrades a transient the driver owns — see
    /// [`next_status`].
    fn derive(&mut self) {
        let status = next_status(
            self.status,
            Transition::Derive(disk_status(&self.deps.home, &self.slug)),
        );
        if status != self.status {
            tracing::info!(slug = %self.slug, from = %self.status, to = %status, "engine status");
        }
        self.status = status;
    }

    /// Take the background slot and run `kind` on this root's lane.
    ///
    /// The slot is taken *here* — synchronously, before the task exists — which is
    /// what makes the coalescing airtight: a second trigger arriving one line later
    /// already sees `bg` occupied. The `task_started` event, by contrast, is
    /// published from inside the lane job once the work actually begins, so neither a
    /// reconcile queued behind its own root's lane nor one deferred for want of a
    /// clone permit is reported as running. The signal that a queued reconcile exists is
    /// the root's own `cloning` status, set below.
    ///
    /// ## Where a reconcile's clone permit is taken
    ///
    /// **Only when disk says the root is unrealized** — a realized root's reconcile
    /// cannot clone, so it runs without one. Every manifest event re-arms reconcile on
    /// every root and reconcile outranks sync and fill, so a ready root that needed a
    /// permit would have its syncs and fills starved behind other roots' clones.
    ///
    /// **Tried at the head of the root's own lane, and never waited for there.** Two
    /// failure modes have to be avoided at once, and only this ordering avoids both.
    ///
    /// Acquiring dispatch-side and *then* awaiting lane admission inverts the bound:
    /// a reconcile doing nothing at all — merely waiting out a foreground op on its
    /// own root — holds one of [`DEFAULT_CLONE_LIMIT`] permits against roots whose
    /// lanes are completely free. A whole-home doctor takes every root's foreground
    /// lane at once, so four such roots stalled home-wide convergence for the length
    /// of the pass.
    ///
    /// But *blocking* for a permit inside the lane job is worse, because the job
    /// holds the lane while it waits. Once the permits are all held by clones that
    /// have stalled — a peer that accepts the connection and then goes silent; a
    /// dropped VPN; a slept laptop's half-open socket — every other root's reconcile
    /// parks on the bound holding its own lane, and each of those roots' snapshot
    /// reads are shed as `unavailable`. The whole home then reports unavailable and
    /// converges nothing, while `/api/health` still says `ready`. Damage that was
    /// meant to be local to a busy root became the daemon's.
    ///
    /// So the job only *tries* for a permit and, failing, returns
    /// [`BgOutcome::Deferred`] immediately: the lane is released, reads answer again,
    /// and the reconcile is re-armed. [`Driver::bg_done`] then parks the driver in
    /// [`ClonePermits`]' registry, and a freed permit pokes exactly one parked driver,
    /// which re-dispatches into the same try carrying the poke. No timer, no permit
    /// held by anything that is not cloning, and no circling: a poke is a wake-up for
    /// one driver, not a permit handed down a queue of them.
    ///
    /// The permit travels back to the driver with the result, so it outlives
    /// `task_finished` (see [`Driver::bg_done`]). Releasing it when the lane job ends
    /// instead would let the *next* reconcile announce itself before the previous
    /// one's completion was published — the bound would still hold, but nothing
    /// watching the stream could prove it.
    fn dispatch(&mut self, kind: TaskKind) {
        self.bg = Some(kind);

        let (home, slug) = (self.deps.home.clone(), self.slug.to_string());
        let lanes = Arc::clone(&self.deps.lanes);
        let clones = Arc::clone(&self.deps.clones);
        // Only a reconcile can consume a poke. A sync or fill must not carry one into
        // its future, where a stalled fetch would sit on the wake-up meant for the next
        // parked root; left behind, it is declined when the PermitFreed handler ends.
        let poke = self.poke.take_if(|_| matches!(kind, TaskKind::Reconcile));
        let events = self.deps.events.clone();
        let target = self.target;
        let tx = self.tx.clone();
        let stopped = Arc::clone(&self.stopped);

        drop(tokio::spawn(async move {
            let outcome = match kind {
                TaskKind::Reconcile => {
                    let job = {
                        let (home, slug, events) = (home.clone(), slug.clone(), events.clone());
                        move || {
                            // A stopped engine's reconcile never begins: it returns as
                            // a deferral to a mailbox nobody reads, its poke declined.
                            if stopped.load(Ordering::Acquire) {
                                return None;
                            }
                            // Only a root disk says is unrealized can clone; read here,
                            // under the lane, so no op of this root's moves it after. A
                            // poke this try does not consume is declined before the
                            // reconcile, not after it.
                            let permit = match disk_status(&home, &slug) {
                                DiskStatus::Ready => {
                                    drop(poke);
                                    None
                                }
                                DiskStatus::Missing => Some(clones.take(poke)?),
                            };
                            started(&events, &slug, kind);
                            Some((
                                roots::reconcile_one(&home, &slug),
                                // Folded into the same lane job as v1 folded it: the
                                // declared target is a manifest read that would
                                // otherwise queue behind the very clone it follows.
                                pool_read(&home, &slug),
                                permit,
                            ))
                        }
                    };
                    match lanes
                        .run_as("reconcile", &slug, Priority::Background, job, |ran| {
                            failure(&ran.as_ref()?.0)
                        })
                        .await
                    {
                        Ok(Some((applied, read, permit))) => {
                            return finish(&tx, kind, BgOutcome::Reconcile(applied, read), permit);
                        }
                        // No permit was free. The lane is already released; the driver
                        // parks for a poke, then tries again. A job the lane never ran
                        // drops its poke with it, which declines it.
                        Ok(None) => BgOutcome::Deferred,
                        Err(_) => BgOutcome::Crashed,
                    }
                }
                TaskKind::Sync => {
                    let job = {
                        let (home, slug, events) = (home.clone(), slug.clone(), events.clone());
                        move || {
                            started(&events, &slug, kind);
                            roots::sync(&home, &slug)
                        }
                    };
                    lanes
                        .run_as("sync", &slug, Priority::Background, job, failure)
                        .await
                        .map_or(BgOutcome::Crashed, BgOutcome::Sync)
                }
                TaskKind::Fill => {
                    let job = {
                        let (home, slug, events) = (home.clone(), slug.clone(), events.clone());
                        // Re-observe disk before mutating: the count the driver holds
                        // is a hint, and a fill that is already at target must be a
                        // no-op rather than an over-fill (or an over-reclaim).
                        move || {
                            started(&events, &slug, kind);
                            let observed = worktrees::pool_count(&home, &slug)?;
                            match observed.cmp(&target) {
                                Less => pool::fill(&home, &slug),
                                Greater => pool::reclaim(&home, &slug),
                                Equal => Ok(observed),
                            }
                        }
                    };
                    lanes
                        .run_as("fill", &slug, Priority::Background, job, failure)
                        .await
                        .map_or(BgOutcome::Crashed, BgOutcome::Fill)
                }
            };
            finish(&tx, kind, outcome, None);
        }));
    }

    /// Pick the next background op, or leave the slot alone.
    // ※ push-only
    fn drive(&mut self) {
        if self.bg.is_some() {
            return;
        }
        if self.reconcile_pending {
            self.reconcile_pending = false;
            self.status = next_status(self.status, Transition::ReconcileDispatched);
            self.dispatch(TaskKind::Reconcile);
            return;
        }
        if self.sync_pending && self.status == RootStatus::Ready {
            self.sync_pending = false;
            self.dispatch(TaskKind::Sync);
            return;
        }
        // Both directions: below target, add a slot; above it — a lowered or deleted
        // `pool.size` — give one back. One-way convergence left a root that dropped
        // from 2 to 0 holding both checkouts forever, with doctor reporting `2/0` and
        // no command that could fix it.
        //
        // `fill_blocked` is the failure latch law 8 requires. Without it a fill that
        // keeps failing re-dispatches the instant it lands — the level condition is
        // still true — and the root spins on git at full speed, forever. The latch
        // clears on the next real event (a manifest change, or a reconcile/sync that
        // moved the root), which is exactly "the next event is the retry".
        if self.status == RootStatus::Ready && self.pool != self.target && !self.fill_blocked {
            self.dispatch(TaskKind::Fill);
        }
    }

    fn fill_done(&mut self, count: Result<usize, grove_ops::Error>) -> TaskOutcome {
        match count {
            Ok(pool) => {
                self.pool = pool;
                tracing::info!(slug = %self.slug, pool, target = self.target, "pool converged");
                TaskOutcome::Ok
            }
            Err(error) => {
                // Latch, or the still-true level condition re-dispatches this the
                // instant it lands and the root spins on git forever.
                self.fill_blocked = true;
                tracing::warn!(
                    slug = %self.slug, error = %error,
                    "pool converge failed; waiting for the next event"
                );
                TaskOutcome::Failed
            }
        }
    }

    fn publish(&self, event: Event) {
        self.deps.events.publish(event);
    }

    fn publish_sync_changed(&self) {
        self.publish(Event::RootSyncChanged {
            slug: self.slug.to_string(),
        });
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Msg>) {
        // Derive before the first drive, exactly as v1 derived in `handle_continue`
        // rather than `init`: the engine is addressable the moment `start` returns,
        // and the disk read happens on this task.
        self.derive();
        self.drive();

        while let Some(msg) = rx.recv().await {
            match msg {
                Msg::RootsChanged => {
                    self.derive();
                    self.fill_blocked = false;
                    self.reconcile_pending = true;
                    self.drive();
                }
                Msg::Status(reply) => {
                    reply.send(self.status_info()).unwrap_or_default();
                }
                Msg::SyncInfo(reply) => {
                    reply
                        .send(SyncInfo {
                            note: self.sync_note,
                            syncing: self.sync_pending || self.bg == Some(TaskKind::Sync),
                        })
                        .unwrap_or_default();
                }
                Msg::Sync(reply) => {
                    self.sync_pending = true;
                    self.drive();
                    // Broadcast on *accept*, so every attached view shows the
                    // in-flight state immediately — not only the client that asked.
                    self.publish_sync_changed();
                    reply.send(()).unwrap_or_default();
                }
                Msg::PermitFreed(poke) => {
                    self.poke = Some(poke);
                    self.drive();
                    self.poke = None;
                }
                Msg::BgDone(kind, outcome, permit) => self.bg_done(kind, outcome, permit),
                Msg::Stop => break,
            }
        }
        tracing::debug!(slug = %self.slug, status = %self.status, "engine stopped");
    }

    /// The status, and the failure text only while the status is still the one that
    /// text describes.
    ///
    /// Masked here rather than cleared on the way out of `degraded` because the ways
    /// out are many — a derive from disk, a dispatched reconcile, an applied one —
    /// and each would have to remember. The ways *in* are three, each of which sets
    /// the text, so this one read is where the pairing is total.
    fn status_info(&self) -> StatusInfo {
        StatusInfo {
            // Whole here: a failed clone's sentence quotes its URL, token and
            // all, and both serving paths scrub it on the way out (`crate::reply`).
            error: self
                .error
                .clone()
                .filter(|_| self.status == RootStatus::Degraded),
            status: self.status,
        }
    }

    fn sync_done(&mut self, report: Result<SyncReport, grove_ops::Error>) -> TaskOutcome {
        let outcome = match report {
            Ok(report) => {
                // Pruned slots leave the hint stale-high, which would starve the
                // refill guard; decrement by what the op reported.
                self.pool = self.pool.saturating_sub(report.stale_slots_pruned);
                self.sync_note = SyncNote::of(report.trunk);
                debug_assert_eq!(
                    self.sync_note.is_some(),
                    is_fast_forward_note(report.trunk),
                    "the note and the shared curation must agree"
                );
                tracing::info!(
                    slug = %self.slug, pruned = report.stale_slots_pruned,
                    "root synced"
                );
                TaskOutcome::Ok
            }
            Err(error) => {
                tracing::warn!(slug = %self.slug, error = %error, "root sync failed");
                self.sync_note = Some(SyncNote::Failed);
                TaskOutcome::Failed
            }
        };
        self.publish_sync_changed();
        outcome
    }
}

/// Hand the outcome — and a reconcile's clone permit — back to the driver.
fn finish(
    tx: &mpsc::UnboundedSender<Msg>,
    kind: TaskKind,
    outcome: BgOutcome,
    permit: Option<ClonePermit>,
) {
    tx.send(Msg::BgDone(kind, outcome, permit))
        .unwrap_or_default();
}

/// The root's warm-pool facts, read inside the reconcile's lane job: what the
/// manifest declares and what is on disk. `None` if either read failed — the driver
/// then keeps the values it had rather than converging on a guess.
#[expect(
    clippy::single_call_fn,
    reason = "a lazy step of the reconcile's lane job, short-circuiting its second read"
)]
fn pool_read(home: &Path, slug: &str) -> Option<PoolRead> {
    let target = usize::try_from(pool::size(home, slug).ok()?).ok()?;
    Some(PoolRead {
        observed: worktrees::pool_count(home, slug).ok()?,
        target,
    })
}

/// Announce that a background op is now running, from inside its own lane job — so
/// `task_started` means "this root's lane is running it", not "it is queued
/// somewhere".
fn started(events: &EventBus, slug: &str, kind: TaskKind) {
    events.publish(Event::TaskStarted {
        slug: slug.to_owned(),
        kind,
    });
}
