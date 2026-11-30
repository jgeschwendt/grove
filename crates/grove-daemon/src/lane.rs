//! Per-root lanes — the single-git-writer-per-root law (carried law 6), made
//! mechanical.
//!
//! `grove-ops` was written against this invariant and does not enforce it: its
//! global `flock` serializes the *manifest*, deliberately not git. Two concurrent
//! `git worktree add`s on one root race an index lock; a remove racing a reconcile
//! deletes a tree the reconcile is mid-clone into. So every git-writing op for a
//! root — reconcile, sync, fill, promote, remove, worktree ops, doctor's converge —
//! goes through that root's lane, and only one of them runs at a time.
//!
//! v1 got this from the BEAM: one `grove-ops` OS process per active root, its
//! mailbox the queue. Here a lane is a tokio task owning its three queues, and the work
//! itself runs on `spawn_blocking` — grove-ops is synchronous (it spawns git and
//! takes an `flock`), and running one of its calls on an async worker would park a
//! runtime thread for the length of a clone.
//!
//! ## Three priorities, no preemption
//!
//! - **Foreground** — a *mutation* a user is waiting on: a remove, a promote, a
//!   doctor converge. Bounded at [`FOREGROUND_DEPTH`]; an overflow is
//!   [`LaneError::Busy`] rather than unbounded memory, because a queue that deep
//!   means the lane is wedged and shedding is the honest answer.
//! - **Read** — the git reads a snapshot needs. Its own, much shallower queue
//!   ([`READ_DEPTH`]) for one reason: reads arrive from *polling*, mutations from a
//!   human. Sharing the foreground queue let a dashboard refreshing every 100 ms fill
//!   a cloning root's 256 slots in half a minute, after which `POST /api/roots/remove`
//!   on that root answered 503 `unavailable` — "this root is wedged" — because of
//!   traffic that wedged nothing. Shedding a read costs one `unavailable` row in one
//!   snapshot, and the next poll asks again.
//! - **Background** — the engine's level-triggered convergence: reconcile, sync,
//!   fill. Unbounded, because it is *coalesced desired state* — at most one
//!   outstanding per root, per kind — so it cannot grow, and a bound here could shed
//!   a foreground slot's worth of memory pressure onto work nobody is waiting for.
//!
//! They drain in that order — strictly for foreground, while reads yield to waiting
//! background after [`READ_DEPTH`] in a row, so a read stream refilling as fast as it
//! drains cannot starve convergence — and an in-flight op is **never preempted**: a
//! foreground op on a cloning root waits out that clone (a foreground op on *another*
//! root runs in parallel — that is the whole point of per-root lanes).
//!
//! A queued **read** whose caller has already given up is dropped at the head of the
//! lane rather than run — its answer would reach nobody. Reads only; a mutation runs
//! to completion however bored its caller got, because a git write half-applied
//! because someone closed a tab is exactly the damage grove refuses to do.
//!
//! ## Lazy spawn, race-free idle reap
//!
//! A lane appears on first use and reaps itself after [`Lanes::idle`] of nothing in
//! flight and every queue empty. The reap is the delicate part — v1's
//! undeclare→redeclare race — and it is closed by doing both halves under the
//! registry lock: [`Lanes::submit`] holds it while it looks up *and* enqueues, and
//! the reap holds it while it re-checks emptiness *and* unregisters. So a submit
//! either lands before the re-check (the lane sees a non-empty queue and lives) or
//! after the unregister (it finds no entry and spawns a fresh lane). There is no
//! interleaving in which a job is handed to a lane that has decided to die.
//!
//! ## Quiescence
//!
//! [`Lanes`] counts the jobs it has accepted and not yet finished, so a drain can ask
//! "is any git write still in flight?" ([`Lanes::quiesced`]). Without it a shutdown
//! returns while a `worktree add` is mid-write and the *process* then blocks
//! invisibly on runtime drop — a hang with no log line and no bound.

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use grove_ops::clock::Clock;
use grove_ops::telemetry::in_op;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::spawn_blocking;

use crate::wait;

/// The foreground backlog bound, carried from v1's `@max_queue`.
pub const FOREGROUND_DEPTH: usize = 256;

/// The read backlog bound, deliberately shallow.
///
/// See the module doc: reads come from polling, and a read backlog deeper than the
/// work in front of it is a dashboard queueing answers it will never look at.
pub const READ_DEPTH: usize = 16;

/// How long a lane sits idle before reaping itself. v1's `@idle_timeout`.
pub const DEFAULT_IDLE: Duration = Duration::from_secs(60);

/// Which queue an op joins.
///
/// They drain foreground first, then read, then background: everything in
/// [`Priority::Foreground`] runs before anything in [`Priority::Read`], which runs
/// before anything in [`Priority::Background`] — for at most [`READ_DEPTH`] reads in
/// a row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "consumers name every tier; a new tier is a breaking change they must see"
)]
pub enum Priority {
    /// Convergence work the engine drives; nobody is blocked on it.
    Background,
    /// A mutation someone is waiting on.
    Foreground,
    /// A git read someone is waiting on — a snapshot row. Sheds early, and is
    /// abandoned at the head of the lane if its caller has already gone.
    Read,
}

/// Why a lane could not deliver a result. Distinct from the op's *own* failure,
/// which travels inside the `T` the caller asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "callers match every variant to map it to a response"
)]
pub enum LaneError {
    /// The queue this op asked for is at its bound — [`FOREGROUND_DEPTH`] for a
    /// mutation, [`READ_DEPTH`] for a read. v1's `:ops_busy`.
    Busy,
    /// The op never produced a result — it panicked, or its lane went away with the
    /// runtime. The engine reads this as v1 read a crashed background task.
    Lost,
}

impl fmt::Display for LaneError {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match *self {
            Self::Busy => "ops busy: this root's work queue is full",
            Self::Lost => "the operation did not complete",
        })
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "description, cause, provide and type_id are deprecated or unstable; source defaults to none"
)]
impl Error for LaneError {}

/// The closure a caller handed in, type-erased so one lane can carry ops of every
/// return type without a channel per type.
type Work = Box<dyn FnOnce() + Send + 'static>;

/// A unit of lane work, plus its share of the in-flight count.
///
/// [`Lanes::submit`] takes the slot when it builds the job; the count is decremented
/// by `Drop` rather than by the lane, so a job that is shed at submission, dropped
/// with a retiring lane, or panics mid-op is accounted for exactly like one that
/// ran — a drain that could be wedged by an unlucky exit path would be worse than no
/// drain at all.
struct Job {
    inflight: Arc<watch::Sender<usize>>,
    work: Option<Work>,
}

impl Job {
    /// Run it, and release its slot — consuming `self`, so the two cannot separate.
    fn call(mut self) {
        if let Some(work) = self.work.take() {
            work();
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.inflight.send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// One lane's own state: its identity, its three queues, and what it reaps against.
struct Lane {
    background: mpsc::UnboundedReceiver<Job>,
    clock: Arc<dyn Clock>,
    foreground: mpsc::Receiver<Job>,
    idle: Duration,
    read: mpsc::Receiver<Job>,
    /// Reads in a row since background was last seen empty.
    reads: usize,
    registry: Registry,
    slug: String,
}

struct LaneEntry {
    background: mpsc::UnboundedSender<Job>,
    foreground: mpsc::Sender<Job>,
    read: mpsc::Sender<Job>,
}

/// The lane registry: one per daemon, shared by the routes and every engine.
// ※ per-root-lane
pub struct Lanes {
    clock: Arc<dyn Clock>,
    idle: Duration,
    /// Jobs accepted and not yet finished, across every lane. A `watch` rather than
    /// a counter so [`Lanes::quiesced`] can wait on it without polling.
    inflight: Arc<watch::Sender<usize>>,
    registry: Registry,
}

/// The live lanes, keyed by slug.
///
/// Held in its own `Arc` rather than inside [`Lanes`] so a running lane can
/// unregister itself without holding the registry's owner alive.
type Registry = Arc<Mutex<HashMap<String, LaneEntry>>>;

impl fmt::Debug for Lanes {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lanes")
            .field("idle", &self.idle)
            .field("inflight", &self.inflight())
            .finish_non_exhaustive()
    }
}

impl Lanes {
    /// How many lanes are alive — lazily spawned and idle-reaped, so this is the
    /// count of *recently active* roots, not declared ones.
    #[inline]
    #[must_use]
    pub fn active(&self) -> usize {
        self.lock().len()
    }

    /// The slugs with a live lane, sorted. What a drain names in its log line when it
    /// gives up waiting.
    #[inline]
    #[must_use]
    pub fn active_slugs(&self) -> Vec<String> {
        let mut slugs: Vec<String> = self.lock().keys().cloned().collect();
        slugs.sort();
        slugs
    }

    /// Jobs accepted and not yet finished, across every lane.
    #[inline]
    #[must_use]
    pub fn inflight(&self) -> usize {
        *self.inflight.borrow()
    }

    /// Whether `slug` currently has a lane.
    #[inline]
    #[must_use]
    pub fn is_active(&self, slug: &str) -> bool {
        self.lock().contains_key(slug)
    }

    /// A poisoned registry is not a reason to stop serving: the guarded value is a
    /// map of channel handles, so a panicking holder cannot have left it half-built,
    /// and refusing every subsequent op would turn one panic into a dead daemon.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, LaneEntry>> {
        self.registry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Lanes reaping after `idle`, timing off `clock`.
    #[inline]
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, idle: Duration) -> Self {
        Self {
            clock,
            idle,
            inflight: Arc::new(watch::channel(0).0),
            registry: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Resolve once no job is queued or running anywhere — immediately, if none is.
    ///
    /// The drain's half of carried law 11: a daemon may be killed at any time, but a
    /// *graceful* stop should let the `git worktree add` it started finish rather
    /// than return and leave the process blocking on runtime drop with nothing said.
    /// Callers bound it — see [`crate::Daemon::serve`].
    #[inline]
    pub async fn quiesced(&self) {
        // Never `Err`: that needs the sender dropped, and `&self` holds it.
        drop(self.inflight.subscribe().wait_for(|n| *n == 0).await);
    }

    /// Run `op` on `slug`'s lane and wait for its result.
    ///
    /// `op` is synchronous by design — it is a `grove-ops` call — and runs on a
    /// blocking thread, one at a time per root. The future may be dropped (a client
    /// disconnects, a `timeout` fires) without cancelling the op: a git mutation
    /// half-applied because its caller lost interest is exactly the class of damage
    /// grove refuses to do, so the work always runs to completion and only the
    /// result is discarded.
    ///
    /// [`Priority::Read`] is the one exception, and only because it earns it: a read
    /// writes nothing, so skipping one whose caller has gone is indistinguishable from
    /// running it and discarding the answer — except in the lane slot it hands back to
    /// work someone is still waiting on.
    #[inline]
    pub async fn run<T, F>(&self, slug: &str, priority: Priority, op: F) -> Result<T, LaneError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        // A read is the one op it is safe to skip once its caller has gone: it writes
        // nothing, so not running it is indistinguishable from running it and throwing
        // the answer away — except in the lane slot it hands back. Never for a
        // mutation (see the module doc).
        let abandonable = priority == Priority::Read;
        self.submit(
            slug,
            priority,
            Box::new(move || {
                if abandonable && tx.is_closed() {
                    return;
                }
                // a send fails only when the caller has gone, and the answer is then moot
                tx.send(op()).unwrap_or_default();
            }),
        )?;
        rx.await.or(Err(LaneError::Lost))
    }

    /// [`Lanes::run`] with `op` in a `grove-ops.<name>` span for `slug`, the span timing the
    /// op alone and not its wait in the lane and marked an error when `failed` reads the
    /// result as one; the span exists only when telemetry is on.
    #[inline]
    pub async fn run_as<T, F, G>(
        &self,
        name: &'static str,
        slug: &str,
        priority: Priority,
        op: F,
        failed: G,
    ) -> Result<T, LaneError>
    where
        F: FnOnce() -> T + Send + 'static,
        G: FnOnce(&T) -> Option<String> + Send + 'static,
        T: Send + 'static,
    {
        let owned = slug.to_owned();
        self.run(slug, priority, move || in_op(name, &owned, op, failed))
            .await
    }

    /// Enqueue one job, spawning the lane if this is its first use.
    ///
    /// The whole body runs under the registry lock — see the module doc: that is
    /// what makes the idle reap race-free. Nothing here blocks or awaits, so the
    /// lock is held for a map lookup and a channel push.
    fn submit(&self, slug: &str, priority: Priority, work: Work) -> Result<(), LaneError> {
        // the slot is taken here and released by the job's `Drop`
        let job = {
            self.inflight.send_modify(|n| *n = n.saturating_add(1));
            Job {
                inflight: Arc::clone(&self.inflight),
                work: Some(work),
            }
        };
        let mut lanes = self.lock();
        let entry = lanes.entry(slug.to_owned()).or_insert_with(|| {
            spawn(
                slug.to_owned(),
                Arc::clone(&self.registry),
                Arc::clone(&self.clock),
                self.idle,
            )
        });
        // A shed or refused job is dropped here, which is what releases the slot
        // taken above.
        let sent = match priority {
            Priority::Background => entry.background.send(job).or(Err(LaneError::Lost)),
            Priority::Foreground => entry.foreground.try_send(job).map_err(shed),
            Priority::Read => entry.read.try_send(job).map_err(shed),
        };
        drop(lanes);
        sent
    }
}

/// Retire this lane if it is still idle, under the registry lock.
///
/// Returns whether the lane unregistered and may exit. The emptiness re-check and
/// the unregister are one critical section with [`Lanes::submit`]'s lookup-and-
/// enqueue, which is what makes a re-ensure unable to address a dying lane.
#[expect(
    clippy::single_call_fn,
    reason = "the lane loop's lazy step, run only when the idle deadline fires"
)]
fn reap(lane: &Lane) -> bool {
    let mut lanes = lane.registry.lock().unwrap_or_else(PoisonError::into_inner);
    if !lane.foreground.is_empty() || !lane.read.is_empty() || !lane.background.is_empty() {
        return false;
    }
    drop(lanes.remove(&lane.slug));
    true
}

/// The lane itself: drain foreground, then read, then background, one op at a time —
/// except that waiting background goes ahead of the next read after [`READ_DEPTH`]
/// reads in a row; when all three are empty, wait for work or for the idle deadline.
#[expect(
    clippy::integer_division_remainder_used,
    reason = "tokio::select! expands to a remainder"
)]
#[expect(
    clippy::single_call_fn,
    reason = "the lane task's entry point, handed to tokio::spawn"
)]
async fn run_lane(mut lane: Lane) {
    loop {
        // Anything already queued runs before we consider waiting, in priority order.
        // `try_recv` rather than a `select!` because `select!` over several ready
        // branches is only *biased* toward the first — this is the exact order.
        // Reads yield to waiting background after `READ_DEPTH` in a row: one full read
        // backlog is the longest a fresh read could wait anyway, and it is what keeps
        // a read stream refilling as fast as it drains from starving convergence.
        if lane.background.is_empty() {
            lane.reads = 0;
        }
        let queued = lane
            .foreground
            .try_recv()
            .ok()
            .or_else(|| {
                (lane.reads < READ_DEPTH)
                    .then(|| {
                        lane.read
                            .try_recv()
                            .ok()
                            .inspect(|_| lane.reads = lane.reads.saturating_add(1))
                    })
                    .flatten()
            })
            .or_else(|| {
                lane.reads = 0;
                lane.background.try_recv().ok()
            });

        let job = if let Some(job) = queued {
            job
        } else {
            let deadline = lane.clock.deadline(lane.idle);
            // No `None` arms: every sender lives in this lane's registry entry, which
            // only `reap` removes — and a reaped lane has already left this loop.
            tokio::select! {
                biased;
                Some(job) = lane.foreground.recv() => job,
                Some(job) = lane.read.recv() => job,
                Some(job) = lane.background.recv() => job,
                () = wait::until(deadline, &*lane.clock) => {
                    if reap(&lane) {
                        break;
                    }
                    continue;
                }
            }
        };

        // One op at a time, on a blocking thread. A panic inside grove-ops drops the
        // caller's oneshot — which reads as `LaneError::Lost` — and the lane keeps
        // serving: one bad op must not take the root's serialization with it.
        if let Err(error) = spawn_blocking(move || job.call()).await {
            tracing::warn!(slug = %lane.slug, error = %error, "a lane op did not complete");
        }
    }
    tracing::debug!(slug = %lane.slug, "lane reaped");
}

/// How a bounded queue's rejection reads to the caller.
///
/// Consuming, not borrowing: the rejected [`Job`] travels back inside the error, and
/// dropping it here is what returns the in-flight slot [`Lanes::submit`] took on the
/// way in. A shed that leaked its slot would leave every later drain convinced work
/// was still outstanding.
fn shed(error: mpsc::error::TrySendError<Job>) -> LaneError {
    match error {
        mpsc::error::TrySendError::Full(_job) => LaneError::Busy,
        mpsc::error::TrySendError::Closed(_job) => LaneError::Lost,
    }
}

/// Start a lane task and return the handles that address it.
#[expect(
    clippy::single_call_fn,
    reason = "the lazy step of the registry's entry insert, run only on a lane's first use"
)]
fn spawn(slug: String, registry: Registry, clock: Arc<dyn Clock>, idle: Duration) -> LaneEntry {
    let (fg_tx, fg_rx) = mpsc::channel(FOREGROUND_DEPTH);
    let (read_tx, read_rx) = mpsc::channel(READ_DEPTH);
    let (bg_tx, bg_rx) = mpsc::unbounded_channel();
    drop(tokio::spawn(run_lane(Lane {
        background: bg_rx,
        clock,
        foreground: fg_rx,
        idle,
        read: read_rx,
        reads: 0,
        registry,
        slug,
    })));
    LaneEntry {
        background: bg_tx,
        foreground: fg_tx,
        read: read_tx,
    }
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_IDLE, FOREGROUND_DEPTH, LaneError, Lanes, Priority, READ_DEPTH};
    use crate::wait::TICK;
    use grove_ops::clock::{SystemClock, TestClock};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::runtime::Builder;
    use tokio::sync::oneshot;
    use tokio::task::{JoinHandle, yield_now};
    use tokio::time::{sleep, timeout};

    fn lanes() -> Arc<Lanes> {
        Arc::new(Lanes::new(Arc::new(SystemClock), DEFAULT_IDLE))
    }

    /// Park `o/r`'s lane on a `priority` op until the returned sender fires. Resolves
    /// once the op is *running*, so whatever is submitted next queues behind it.
    async fn hold(
        lanes: &Arc<Lanes>,
        priority: Priority,
    ) -> (oneshot::Sender<()>, JoinHandle<Result<(), LaneError>>) {
        let (release, held) = oneshot::channel::<()>();
        let (started, running) = oneshot::channel();
        let lanes = Arc::clone(lanes);
        let holder = tokio::spawn(async move {
            lanes
                .run("o/r", priority, move || {
                    started.send(()).unwrap();
                    held.blocking_recv().unwrap_or_default();
                })
                .await
        });
        running.await.unwrap();
        (release, holder)
    }

    /// Yield until `n` jobs are accepted and unfinished — the spawned submissions
    /// have landed in their queues.
    async fn accepted(lanes: &Lanes, n: usize) {
        while lanes.inflight() < n {
            yield_now().await;
        }
    }

    /// A named op answers like an unnamed one; its span exists only under telemetry.
    #[tokio::test]
    async fn a_named_op_runs_on_the_lane() {
        assert_eq!(
            lanes()
                .run_as("sync", "o/a", Priority::Background, || 7, |_| None)
                .await,
            Ok(7)
        );
    }

    /// A lane appears on first use and answers, one per root.
    #[tokio::test]
    async fn a_lane_spawns_lazily_and_runs_the_op() {
        let lanes = lanes();
        assert_eq!(lanes.active(), 0);
        for slug in ["o/b", "o/a"] {
            assert_eq!(
                lanes.run(slug, Priority::Foreground, || 41 + 1).await,
                Ok(42)
            );
        }
        assert!(lanes.is_active("o/a"));
        assert_eq!(lanes.active(), 2, "one root, one lane");
        assert_eq!(lanes.active_slugs(), ["o/a", "o/b"], "named in order");
    }

    /// The invariant itself: two ops on one root never overlap, and they run in the
    /// order they were submitted. The first op parks until the test releases it, so
    /// an implementation that ran them concurrently would see two live at once.
    #[tokio::test]
    async fn two_ops_on_one_root_run_strictly_in_order() {
        let lanes = lanes();
        let live = Arc::new(AtomicUsize::new(0));
        let (release, held) = oneshot::channel::<()>();

        let order = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();
        for (n, gate) in [(0, Some(held)), (1, None)] {
            let (lane, live, order) = (Arc::clone(&lanes), Arc::clone(&live), Arc::clone(&order));
            handles.push(tokio::spawn(async move {
                lane.run("o/r", Priority::Foreground, move || {
                    assert_eq!(live.fetch_add(1, Ordering::SeqCst), 0, "the ops overlapped");
                    // The first op blocks its lane until released — on a
                    // blocking thread, which is where lane ops run.
                    if let Some(gate) = gate {
                        gate.blocking_recv().unwrap_or_default();
                    }
                    order.lock().unwrap().push(n);
                    assert_eq!(live.fetch_sub(1, Ordering::SeqCst), 1, "the ops overlapped");
                })
                .await
                .unwrap();
            }));
            // Submission order is the queue order, so the two spawns are sequenced.
            accepted(&lanes, n + 1).await;
        }

        release.send(()).unwrap();
        for handle in handles {
            handle.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![0, 1], "out of order");
    }

    /// …and the other half of the law: two roots are not serialized against each
    /// other. The second op only completes because the first is still parked.
    #[tokio::test]
    async fn ops_on_two_roots_interleave() {
        let lanes = lanes();
        let (release, holder) = hold(&lanes, Priority::Foreground).await;

        let other = timeout(
            Duration::from_secs(5),
            lanes.run("o/two", Priority::Foreground, || "done"),
        )
        .await
        .expect("a second root is not blocked by the first")
        .unwrap();

        assert_eq!(other, "done");
        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
    }

    /// Foreground drains ahead of background — but never by preempting the op
    /// already running. The lane is held by a background op; the foreground and
    /// background jobs queued behind it come out foreground-first, and neither runs
    /// before the held op is released.
    #[tokio::test]
    async fn foreground_drains_first_without_preempting() {
        let lanes = lanes();
        let order = Arc::new(Mutex::new(Vec::new()));
        let released = Arc::new(AtomicBool::new(false));
        let (release, holder) = hold(&lanes, Priority::Background).await;

        // Queue background *first*, then foreground: the order they come out in is
        // the priority's doing, not arrival order.
        let mut queued = Vec::new();
        for (priority, label) in [(Priority::Background, "bg"), (Priority::Foreground, "fg")] {
            let (lane, order, released) = (
                Arc::clone(&lanes),
                Arc::clone(&order),
                Arc::clone(&released),
            );
            queued.push(tokio::spawn(async move {
                lane.run("o/r", priority, move || {
                    order
                        .lock()
                        .unwrap()
                        .push((label, released.load(Ordering::SeqCst)));
                })
                .await
            }));
            accepted(&lanes, queued.len() + 1).await;
        }

        released.store(true, Ordering::SeqCst);
        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        for handle in queued {
            handle.await.unwrap().unwrap();
        }
        assert_eq!(
            *order.lock().unwrap(),
            vec![("fg", true), ("bg", true)],
            "both waited out the in-flight op, then foreground ran before background"
        );
    }

    /// The foreground bound sheds rather than growing: one op holds the lane, the
    /// queue fills to its depth, and the next submission is `Busy`.
    #[tokio::test]
    async fn a_full_foreground_queue_answers_busy() {
        let lanes = lanes();
        let (release, holder) = hold(&lanes, Priority::Foreground).await;

        let mut queued = Vec::new();
        for _ in 0..FOREGROUND_DEPTH {
            let lanes = Arc::clone(&lanes);
            queued.push(tokio::spawn(async move {
                lanes.run("o/r", Priority::Foreground, || ()).await
            }));
        }
        accepted(&lanes, 1 + FOREGROUND_DEPTH).await;

        assert_eq!(
            lanes.run("o/r", Priority::Foreground, || ()).await,
            Err(LaneError::Busy),
            "the {FOREGROUND_DEPTH}-deep foreground queue must shed, not grow"
        );
        // Background is unbounded — coalesced desired state cannot pile up, and a
        // shed there would drop convergence nobody is waiting to retry.
        let background = {
            let lanes = Arc::clone(&lanes);
            tokio::spawn(async move { lanes.run("o/r", Priority::Background, || ()).await })
        };
        accepted(&lanes, 2 + FOREGROUND_DEPTH).await;

        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        for handle in queued {
            handle.await.unwrap().unwrap();
        }
        background.await.unwrap().unwrap();
    }

    /// A panicking op costs its caller a result — never the lane. The next op on the
    /// same root still runs.
    #[tokio::test]
    async fn a_panicking_op_loses_its_result_and_leaves_the_lane_serving() {
        let lanes = lanes();
        assert_eq!(
            lanes
                .run("o/r", Priority::Foreground, || panic!("grove-ops exploded"))
                .await,
            Err(LaneError::Lost)
        );
        assert_eq!(
            lanes.run("o/r", Priority::Foreground, || "alive").await,
            Ok("alive")
        );
    }

    /// A lane that went away with its runtime answers `Lost` on every tier rather
    /// than queueing work nothing will ever run.
    #[test]
    fn a_lane_gone_with_its_runtime_answers_lost() {
        let lanes = lanes();
        let runtime = || Builder::new_current_thread().enable_all().build().unwrap();
        runtime()
            .block_on(lanes.run("o/r", Priority::Foreground, || ()))
            .unwrap();
        let after = runtime();
        for priority in [Priority::Foreground, Priority::Read, Priority::Background] {
            let lost = after.block_on(lanes.run("o/r", priority, || ()));
            assert_eq!(lost, Err(LaneError::Lost), "{priority:?}");
        }
        assert_eq!(
            LaneError::Lost.to_string(),
            "the operation did not complete"
        );
        assert_eq!(lanes.inflight(), 0, "a refused job holds no slot");
    }

    /// The idle reap, on the fake clock: a lane that has done its work goes away
    /// once the idle budget passes, and the *next* op brings a fresh one back.
    #[tokio::test]
    async fn an_idle_lane_reaps_itself_and_respawns_on_demand() {
        let clock = Arc::new(TestClock::new());
        let lanes = Lanes::new(Arc::<TestClock>::clone(&clock), Duration::from_secs(1));
        lanes.run("o/r", Priority::Foreground, || ()).await.unwrap();
        assert!(lanes.is_active("o/r"));

        // Step the fake clock until the lane retires. Advancing in a loop, rather
        // than once, because the lane arms its idle deadline when it *observes* an
        // empty queue — which may be after a single `advance` has already happened,
        // leaving a deadline in a future the clock never reaches. The reap is observed
        // rather than awaited: nothing in the public surface signals "a lane exited",
        // and a channel for a test to watch would be a production seam that exists
        // only for the test.
        for _ in 0..200 {
            if !lanes.is_active("o/r") {
                break;
            }
            clock.advance(Duration::from_secs(1));
            sleep(TICK).await;
        }

        assert_eq!(lanes.active(), 0, "the idle lane retired");
        lanes.run("o/r", Priority::Foreground, || ()).await.unwrap();
        assert!(lanes.is_active("o/r"), "and a later op brings one back");
    }

    /// The race the reap exists to survive (v1's undeclare→redeclare): a submission
    /// arriving as the idle deadline fires is served, never handed to a lane that
    /// has decided to exit. Both halves take the registry lock, so the two orders
    /// are the only ones — and this hammers the window from both sides.
    ///
    /// **A real clock and a zero idle budget**, not a hand-wound one. `wait::until`
    /// only re-reads an injected clock every [`crate::wait::TICK`] (50 ms real), so a
    /// `TestClock` version of this test loses the race by ~50 ms *every* iteration:
    /// the submit always wins, the reap never fires, and the test passes against an
    /// implementation with no registry locking at all. With `idle` at zero the lane
    /// decides to die the instant its queues drain, which is the window itself —
    /// measured at 0/50 iterations entered under the fake clock, and hit thousands of
    /// times here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_submission_racing_the_reap_is_still_served() {
        const TASKS: usize = 16;
        const OPS: usize = 400;
        let slugs = ["o/a", "o/b", "o/c", "o/d"];

        let lanes = Arc::new(Lanes::new(Arc::new(SystemClock), Duration::ZERO));
        let mut hammers = Vec::new();
        for task in 0..TASKS {
            let lanes = Arc::clone(&lanes);
            hammers.push(tokio::spawn(async move {
                for op in 0..OPS {
                    let slug = slugs[(task + op).rem_euclid(slugs.len())];
                    // Both bounded tiers and the unbounded one, so the reap's
                    // emptiness re-check is raced on every queue it consults.
                    let priority = match op.rem_euclid(3) {
                        0 => Priority::Foreground,
                        1 => Priority::Read,
                        _ => Priority::Background,
                    };
                    assert_eq!(
                        lanes.run(slug, priority, move || op).await,
                        Ok(op),
                        "{slug} lost an op to the reap"
                    );
                }
            }));
        }
        for hammer in hammers {
            hammer.await.unwrap();
        }

        assert_eq!(lanes.inflight(), 0, "every op was accounted for");
        // Nothing is left submitting, so every lane retires: with a zero idle budget
        // the last one goes as soon as it observes its own empty queues.
        for _ in 0..200 {
            if lanes.active() == 0 {
                return;
            }
            sleep(TICK).await;
        }
        panic!("a lane outlived its work: {:?}", lanes.active_slugs());
    }

    /// Reads shed at their own shallow depth, and **a mutation still gets in**. This
    /// is the whole point of the third tier: a polling dashboard filling a cloning
    /// root's queue must not make `POST /api/roots/remove` answer "this root is
    /// wedged".
    #[tokio::test]
    async fn a_read_flood_sheds_without_taking_the_mutation_queue() {
        let lanes = lanes();
        let (release, holder) = hold(&lanes, Priority::Foreground).await;

        // Far more reads than the read tier can hold — the polling UI.
        let mut reads = Vec::new();
        for _ in 0..READ_DEPTH * 8 {
            let lanes = Arc::clone(&lanes);
            reads.push(tokio::spawn(async move {
                lanes.run("o/r", Priority::Read, || ()).await
            }));
        }
        accepted(&lanes, 1 + READ_DEPTH).await;

        assert_eq!(
            lanes.run("o/r", Priority::Read, || ()).await,
            Err(LaneError::Busy),
            "the read tier sheds at its own depth"
        );
        // …and the mutation is admitted, not shed, however many reads arrived.
        let mutation = {
            let lanes = Arc::clone(&lanes);
            tokio::spawn(async move { lanes.run("o/r", Priority::Foreground, || "removed").await })
        };
        accepted(&lanes, 2 + READ_DEPTH).await;

        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        assert_eq!(mutation.await.unwrap(), Ok("removed"));
        for read in reads {
            // A shed read is `Busy`, a served one is `Ok` — neither may be `Lost`.
            assert_ne!(read.await.unwrap(), Err(LaneError::Lost));
        }
    }

    /// Reads that refill as fast as they finish — polling, several SSE clients, lag
    /// resyncs — do not starve background work: once [`READ_DEPTH`] reads in a row
    /// have run past a waiting background job, it goes next. Each read enqueues its
    /// successor synchronously while it runs, so the read queue is never empty when
    /// the lane picks.
    #[tokio::test]
    async fn a_refilling_read_chain_cannot_starve_background() {
        fn chain(lanes: &Arc<Lanes>, left: usize, log: Arc<Mutex<Vec<&'static str>>>) {
            let next = Arc::clone(lanes);
            lanes
                .submit(
                    "o/r",
                    Priority::Read,
                    Box::new(move || {
                        log.lock().unwrap().push("read");
                        if left > 0 {
                            chain(&next, left - 1, log);
                        }
                    }),
                )
                .unwrap();
        }
        let lanes = lanes();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (release, holder) = hold(&lanes, Priority::Foreground).await;
        let background = {
            let (lanes, log) = (Arc::clone(&lanes), Arc::clone(&log));
            tokio::spawn(async move {
                lanes
                    .run("o/r", Priority::Background, move || {
                        log.lock().unwrap().push("bg");
                    })
                    .await
            })
        };
        accepted(&lanes, 2).await;
        chain(&lanes, 200, Arc::clone(&log));

        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        background.await.unwrap().unwrap();
        lanes.quiesced().await;
        let log = log.lock().unwrap().clone();
        assert_eq!(log.len(), 202);
        assert_eq!(
            log.iter().position(|&entry| entry == "bg"),
            Some(READ_DEPTH),
            "background waited out more than {READ_DEPTH} reads"
        );
    }

    /// An op whose caller gave up while it was queued: a read is dropped at the head
    /// of the lane, since its answer would reach nobody; a mutation still runs, since
    /// a git write half-applied because a client disconnected is the damage grove
    /// refuses to do.
    #[tokio::test]
    async fn an_abandoned_op_runs_only_if_it_is_a_mutation() {
        for (priority, runs) in [(Priority::Read, 0), (Priority::Foreground, 1)] {
            let lanes = lanes();
            let ran = Arc::new(AtomicUsize::new(0));
            let (release, holder) = hold(&lanes, Priority::Foreground).await;

            // Submitted by the first poll, then given up on — exactly as
            // `wait::within` does at the snapshot budget.
            let counted = Arc::clone(&ran);
            let op = lanes.run("o/r", priority, move || {
                counted.fetch_add(1, Ordering::SeqCst)
            });
            assert!(
                timeout(Duration::ZERO, op).await.is_err(),
                "the caller gave up"
            );

            release.send(()).unwrap();
            holder.await.unwrap().unwrap();
            // A later op proves the lane drained past the abandoned one.
            lanes.run("o/r", Priority::Read, || ()).await.unwrap();
            assert_eq!(ran.load(Ordering::SeqCst), runs, "{priority:?}");
        }
    }

    /// Quiescence is what a bounded drain waits on: it is immediate when nothing is
    /// in flight, and it does not resolve while a job is still running.
    #[tokio::test]
    async fn quiescence_reports_work_still_in_flight() {
        let lanes = lanes();
        timeout(Duration::from_secs(5), lanes.quiesced())
            .await
            .expect("an idle registry is already quiescent");

        let (release, holder) = hold(&lanes, Priority::Background).await;
        assert_eq!(lanes.inflight(), 1);
        assert!(
            timeout(Duration::from_millis(100), lanes.quiesced())
                .await
                .is_err(),
            "a drain must not call a running git write finished"
        );

        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        timeout(Duration::from_secs(5), lanes.quiesced())
            .await
            .expect("the job landed");
        assert_eq!(lanes.inflight(), 0);
    }

    /// A shed job releases the slot it took on the way in — otherwise a busy minute
    /// would leave the drain permanently convinced work was outstanding.
    #[tokio::test]
    async fn a_shed_job_is_not_counted_as_in_flight() {
        let lanes = lanes();
        let (release, holder) = hold(&lanes, Priority::Read).await;

        let mut queued = Vec::new();
        for _ in 0..READ_DEPTH {
            let lanes = Arc::clone(&lanes);
            queued.push(tokio::spawn(async move {
                lanes.run("o/r", Priority::Read, || ()).await
            }));
        }
        accepted(&lanes, 1 + READ_DEPTH).await;
        assert_eq!(
            lanes.run("o/r", Priority::Read, || ()).await,
            Err(LaneError::Busy)
        );
        assert_eq!(
            lanes.inflight(),
            1 + READ_DEPTH,
            "the shed job took no lasting slot"
        );

        release.send(()).unwrap();
        holder.await.unwrap().unwrap();
        for handle in queued {
            handle.await.unwrap().unwrap();
        }
        timeout(Duration::from_secs(5), lanes.quiesced())
            .await
            .expect("everything accepted eventually landed");
    }
}
