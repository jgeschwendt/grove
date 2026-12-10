//! The app: shared state, the router, and the bound-but-not-yet-serving [`Daemon`].

use std::fmt;
use std::fs::{self, DirBuilder, File, TryLockError};
use std::future::IntoFuture as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::routing::{get, post};
use grove_ops::clock::Clock;
use rustix::process::geteuid;
use tokio::net::UnixListener;
use tokio::sync::{mpsc, watch};
use tokio::time::sleep;

use crate::boot::BootState;
use crate::config::Config;
use crate::engine::{ClonePermits, Deps, RootSet};
use crate::events::EventBus;
use crate::lane::Lanes;
use crate::logs::LogRing;
use crate::wait::until;
use crate::watcher::Watcher;
use crate::{Error, guard, routes, stream};

/// How long the shutdown route waits before draining, so the acknowledgement
/// reaches the client that asked for it. Carried from v1's 100 ms sleep.
pub const SHUTDOWN_GRACE: Duration = Duration::from_millis(100);

/// How long the whole drain has, measured from the moment the shutdown trigger
/// fires: first for open responses to finish, then for lane work to land.
///
/// **A bound, not a target.** `axum::serve`'s graceful shutdown waits for every
/// in-flight connection, and an SSE response finishes only when its body is written —
/// which never happens if the peer stopped reading (a suspended tab, a slept laptop,
/// a half-open TCP peer). Unbounded, one such connection holds `grove serve` open
/// forever, and `grove off` only ever recovers by escalating to SIGTERM, which kills
/// whatever git work was in flight. Bounded, the drain gives up on the connection and
/// then spends what is left of the budget letting the git writes land.
///
/// Sized under the CLI's own `STOP_GRACE` (10 s), so a graceful stop finishes inside
/// the window before `grove off` starts signalling.
pub const DEFAULT_DRAIN: Duration = Duration::from_secs(5);

/// Depth of the reconcile mailbox. One: a nudge is level-triggered — "converge,
/// soon" — so a second one arriving while the first is unread says nothing new. A
/// full mailbox is therefore success, not backpressure.
const NUDGE_DEPTH: usize = 1;

/// Everything a handler reads. Cheap to clone (a handful of `Arc`s and channel
/// handles); axum clones it per request.
#[derive(Clone)]
#[expect(
    clippy::exhaustive_structs,
    reason = "consumers read its fields and the shape is shared across crates"
)]
pub struct AppState {
    /// The lifecycle axis: booting, ready, degraded, stopping.
    pub boot: Arc<BootState>,
    /// The time source every deadline and uptime reads.
    pub clock: Arc<dyn Clock>,
    /// The configuration the daemon was bound with.
    pub config: Arc<Config>,
    /// The running engines — `None` until the engine room starts, which is why it is
    /// a `OnceLock` rather than a field: a test that claims the reconcile mailbox
    /// runs a daemon with no engines at all, and `POST /api/doctor` must answer
    /// there too (with no per-root statuses, since nothing is driving a root).
    pub engines: Arc<OnceLock<RootSet>>,
    /// The push channel: engines and the watcher publish, `GET /api/events` and the
    /// engine set subscribe.
    pub events: EventBus,
    /// Per-root serialization. Every git-writing route runs through it.
    pub lanes: Arc<Lanes>,
    /// The log tail `GET /api/events` streams and every snapshot carries. The daemon
    /// owns the ring; the *process* decides whether to feed it, by installing
    /// [`LogRing::layer`] on whatever subscriber it sets up (`grove serve` does).
    pub logs: Arc<LogRing>,
    /// The manifest watcher's trigger.
    pub reconcile: ReconcileNudge,
    /// The graceful-shutdown signal the shutdown route fires.
    pub shutdown: ShutdownTrigger,
}

impl AppState {
    /// Fresh state over `config`, and the reconcile mailbox's receiving end.
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the one non-test caller is `Daemon::bind_with_logs`; tests build state directly"
        )
    )]
    pub(crate) fn new(
        config: Config,
        clock: Arc<dyn Clock>,
        logs: Arc<LogRing>,
    ) -> (Self, mpsc::Receiver<()>) {
        let (tx, rx) = mpsc::channel(NUDGE_DEPTH);
        let state = Self {
            boot: Arc::new(BootState::new(&*clock)),
            lanes: Arc::new(Lanes::new(Arc::clone(&clock), config.lane_idle)),
            clock,
            config: Arc::new(config),
            events: EventBus::new(),
            logs,
            engines: Arc::new(OnceLock::new()),
            reconcile: ReconcileNudge { tx },
            shutdown: ShutdownTrigger::new(),
        };
        (state, rx)
    }
}

impl fmt::Debug for AppState {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppState")
            .field("boot", &self.boot)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// A handle onto the reconcile mailbox — what `POST /api/roots/reconcile` pokes and
/// the manifest watcher consumes.
///
/// The route's contract is deliberately narrow: it acknowledges that convergence was
/// *scheduled*, never that it finished, so what sits on the other end of this
/// channel can change without the wire changing. A caller that claims the receiver
/// with [`Daemon::take_nudges`] gets the raw seam and no engine room.
#[derive(Clone, Debug)]
pub struct ReconcileNudge {
    tx: mpsc::Sender<()>,
}

impl ReconcileNudge {
    /// Ask for a reconcile pass. Never blocks and never fails the request: a full
    /// mailbox means one is already pending, which is the same answer.
    #[inline]
    pub fn poke(&self) {
        match self.tx.try_send(()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
            Err(mpsc::error::TrySendError::Closed(())) => {
                tracing::warn!("reconcile mailbox closed; the nudge reaches nobody");
            }
        }
    }
}

/// The graceful-shutdown signal, shared between the shutdown route and the accept loop.
///
/// A `watch` rather than a `Notify`: it is level-triggered, so a fire that lands
/// before the accept loop starts waiting is still observed.
#[derive(Clone, Debug)]
pub struct ShutdownTrigger {
    tx: watch::Sender<bool>,
}

impl ShutdownTrigger {
    /// Stop accepting now.
    ///
    /// `send_modify`, not `send`: `send` fails — and leaves the value untouched —
    /// when no receiver exists yet, which is exactly the case where the fire has to
    /// stick (the shutdown route can answer before the accept loop subscribes).
    #[inline]
    pub fn fire(&self) {
        self.tx.send_modify(|fired| *fired = true);
    }

    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the one non-test caller is `AppState::new`; tests build a trigger directly"
        )
    )]
    fn new() -> Self {
        Self {
            tx: watch::channel(false).0,
        }
    }

    /// Fire after `grace`, off the request's own task so the acknowledgement is
    /// written first.
    #[inline]
    pub fn schedule(&self, grace: Duration) {
        let trigger = self.clone();
        drop(tokio::spawn(async move {
            sleep(grace).await;
            trigger.fire();
        }));
    }

    /// Resolve once [`fire`](Self::fire) has been called (immediately, if it
    /// already has).
    #[inline]
    pub async fn wait(&self) {
        let mut rx = self.tx.subscribe();
        if *rx.borrow_and_update() {
            return;
        }
        rx.changed().await.unwrap_or_default();
    }
}

/// A daemon holding its listener, before it serves.
///
/// Binding and serving are separate so a caller can reach the state — and claim the
/// reconcile mailbox — before anything is served. Readiness comes from the watcher's
/// first roots read; a caller that claims the mailbox drives it instead, serving a
/// deliberately `booting` or `degraded` daemon to exercise the gate.
#[derive(Debug)]
pub struct Daemon {
    listener: UnixListener,
    /// The single-instance lock: an exclusive `flock` on `<socket>.lock`, held for the
    /// daemon's life and released by the kernel when the process dies.
    lock: File,
    nudges: Option<mpsc::Receiver<()>>,
    state: AppState,
}

impl Daemon {
    /// Bind [`Config::socket`] (see [`listen`]) and assemble the state.
    ///
    /// The lanes and the event bus exist from here, but **no engine room does**:
    /// starting the watcher would start reading the manifest, which a caller that only
    /// wanted a bound listener never asked for. [`serve`](Self::serve) starts it.
    #[inline]
    pub async fn bind(config: Config, clock: Arc<dyn Clock>) -> Result<Self, Error> {
        let logs = Arc::new(LogRing::new(Arc::clone(&clock), config.log_level));
        Self::bind_with_logs(config, clock, logs).await
    }

    /// Bind onto a log ring the caller already holds.
    ///
    /// The process installs its `tracing` subscriber before it has a daemon — a
    /// subscriber set late captures nothing said early, boot included — so the ring
    /// has to exist before the bind that would otherwise create it. `grove serve`
    /// builds one, layers it onto its subscriber, and hands it here.
    #[expect(
        clippy::unused_async,
        reason = "tokio's `UnixListener::bind` registers with the runtime's reactor and panics outside one; async keeps that in the signature"
    )]
    #[inline]
    pub async fn bind_with_logs(
        config: Config,
        clock: Arc<dyn Clock>,
        logs: Arc<LogRing>,
    ) -> Result<Self, Error> {
        let (listener, lock) = listen(&config.socket())?;
        let (state, rx) = AppState::new(config, clock, logs);
        Ok(Self {
            state,
            listener,
            lock,
            nudges: Some(rx),
        })
    }

    /// Serve until the shutdown trigger fires, then drain — **under a deadline**.
    ///
    /// The drain has two phases and one budget ([`Config::drain_budget`], armed off
    /// the clock seam when the trigger fires):
    ///
    /// 1. **Responses.** `axum::serve` waits for every in-flight connection. When the
    ///    budget expires first, the remaining connections are dropped and the fact is
    ///    logged rather than holding the process open (see [`DEFAULT_DRAIN`]).
    /// 2. **Lane work.** The accept loop stopping says nothing about the `git clone` a
    ///    lane is mid-way through. Returning here without waiting hands the problem to
    ///    runtime drop, which blocks until every started blocking task finishes — with
    ///    no bound, no log line, and nothing an operator can see. So whatever is left
    ///    of the budget is spent on [`Lanes::quiesced`], and what does not land is
    ///    reported by slug.
    ///
    /// Neither phase makes the daemon killable-only-when-idle: carried law 11 stands,
    /// and an abandoned clone is re-derived from disk on the next boot.
    ///
    /// [`Lanes::quiesced`]: crate::lane::Lanes::quiesced
    #[expect(
        clippy::integer_division_remainder_used,
        reason = "tracing's field macros expand to a `%` this code never writes"
    )]
    #[inline]
    pub async fn serve(mut self) -> Result<(), Error> {
        let watcher = self
            .nudges
            .take()
            .map(|nudges| self.start_engine_room(nudges));

        let shutdown = self.state.shutdown.clone();
        let engines = Arc::clone(&self.state.engines);
        let lanes = Arc::clone(&self.state.lanes);
        let clock = Arc::clone(&self.state.clock);
        let budget = self.state.config.drain_budget;
        let socket = self.state.config.socket();

        // The budget starts at the *trigger*, not at `serve`: it bounds the drain,
        // never the serving.
        let expired = {
            let (shutdown, clock) = (shutdown.clone(), Arc::clone(&clock));
            async move {
                shutdown.wait().await;
                until(clock.deadline(budget), &*clock).await;
            }
        };
        tokio::pin!(expired);

        let result = {
            let serving = axum::serve(self.listener, router(self.state))
                .with_graceful_shutdown(async move { shutdown.wait().await })
                .into_future();
            tokio::pin!(serving);
            tokio::select! {
                biased;
                result = &mut serving => Some(result),
                () = &mut expired => None,
            }
            // `serving` is dropped here, and the connections we gave up on with it.
        };
        if result.is_none() {
            tracing::warn!(
                reason = "drain budget expired",
                "abandoning responses that would not finish writing"
            );
        }

        // Stop driving before returning: an engine that outlives the HTTP surface is
        // a git writer nobody can observe or stop.
        if let Some(engines) = engines.get() {
            engines.shutdown();
        }
        if let Some(watcher) = watcher {
            watcher.shutdown().await;
        }

        // Phase two, on what is left of the same budget. An already-expired budget
        // skips it — the deadline future has resolved and must not be polled again.
        let drained = if result.is_some() {
            tokio::select! {
                biased;
                () = lanes.quiesced() => true,
                () = &mut expired => false,
            }
        } else {
            lanes.inflight() == 0
        };
        if !drained {
            tracing::warn!(
                count = lanes.inflight(),
                slug = ?lanes.active_slugs(),
                reason = "drain budget expired",
                "returning with git work still in flight"
            );
        }

        // Unlinked under the lock, so the next instance never finds this one's socket;
        // a kill skips this, and the next bind replaces what it left.
        fs::remove_file(socket).unwrap_or_default();
        drop(self.lock);
        result.unwrap_or(Ok(()))?;
        Ok(())
    }

    /// Start the engine room: the manifest watcher and the engine set. The watcher's
    /// first roots read is what moves health off `booting`.
    ///
    /// Order matters. The set subscribes to the bus before the watcher can publish
    /// its boot announcement, so the announcement is not lost to a subscriber that
    /// was not there yet — belt to the braces of the set's own cold-boot read.
    fn start_engine_room(&self, nudges: mpsc::Receiver<()>) -> Watcher {
        let deps = Deps {
            home: self.state.config.home.clone(),
            lanes: Arc::clone(&self.state.lanes),
            events: self.state.events.clone(),
            clock: Arc::clone(&self.state.clock),
            clones: Arc::new(ClonePermits::new(self.state.config.clone_limit)),
        };
        let set = RootSet::start(deps);
        // infallible: `bind` just built this `OnceLock` and nothing else can reach
        // it before `serve`
        self.state.engines.set(set).unwrap_or_default();
        Watcher::start(
            self.state.config.home.clone(),
            Arc::clone(&self.state.boot),
            Arc::clone(&self.state.clock),
            self.state.events.clone(),
            nudges,
            self.state.config.fs_watch,
        )
    }

    /// The shared state: mark ready, mark degraded, trigger a shutdown.
    #[inline]
    #[must_use]
    pub const fn state(&self) -> &AppState {
        &self.state
    }

    /// Claim the reconcile mailbox, and with it the engine room.
    ///
    /// The watcher is the mailbox's ordinary consumer, so taking it means "I am
    /// driving convergence, not you": [`serve`](Self::serve) then starts no watcher
    /// and no engines, and the caller reads raw nudges. That is how the HTTP
    /// contract suite exercises the routes against a daemon with no moving parts
    /// behind them.
    #[inline]
    pub const fn take_nudges(&mut self) -> Option<mpsc::Receiver<()>> {
        self.nudges.take()
    }
}

/// Open the daemon's one listener: a unix socket in a directory only its owner can
/// enter, under a lock that makes this process the home's only daemon.
///
/// `run/` is created `0700` and then checked rather than trusted — a directory that
/// was already there must be a real one, this user's, closed to everyone else, or the
/// daemon refuses to serve an unauthenticated API from it. The lock is taken before
/// the socket is touched: holding it proves no daemon is listening, so whatever
/// socket file is there was left by a kill and is replaced, while a second instance
/// fails the lock and leaves the first one's socket alone.
// ※ owner-only-socket
#[expect(
    clippy::single_call_fn,
    reason = "`Daemon::bind_with_logs`'s listener, kept apart as the whole transport posture"
)]
fn listen(socket: &Path) -> Result<(UnixListener, File), Error> {
    let run = socket.parent().unwrap_or(socket);
    fs::create_dir_all(run.parent().unwrap_or(run))?;
    DirBuilder::new()
        .mode(0o700)
        .create(run)
        .or_else(|error| {
            let meta = fs::symlink_metadata(run)?;
            // no group or other bit: the low six bits of the mode are clear
            let ours = meta.is_dir()
                && meta.uid() == geteuid().as_raw()
                && meta.mode().trailing_zeros() >= 6;
            if ours { Ok(()) } else { Err(error) }
        })
        .map_err(|error| {
            Error::Bind(format!(
                "{} must be a directory only its owner, this user, can enter (mode 0700): {error}",
                run.display()
            ))
        })?;
    let lock = File::create(socket.with_extension("sock.lock"))?;
    lock.try_lock().map_err(|error| refused(error, socket))?;
    fs::remove_file(socket).unwrap_or_default();
    Ok((UnixListener::bind(socket)?, lock))
}

/// A failed try at the home's lock: only a lock another process holds is another grove
/// server; any other failure is an io error, reported as itself.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "`listen`'s lock refusal; the unit test reaches the io arm no lock call can"
    )
)]
fn refused(error: TryLockError, socket: &Path) -> Error {
    match error {
        TryLockError::WouldBlock => Error::Bind(format!(
            "another grove server is serving {}",
            socket.display()
        )),
        TryLockError::Error(error) => Error::Io(error),
    }
}

/// The whole HTTP surface: ten routes, the three guards, and the fallbacks that
/// keep even a 404 inside the envelope.
///
/// Layer order is load-bearing. `Router::layer` wraps outermost-last, so the host
/// guard runs **first** — a rebound page learns nothing, not even that the daemon is
/// draining — then readiness, matching v1's `:api` pipeline (`ReadinessPlug` then
/// `MutationGuard`): a draining server answers 503 rather than spending a
/// cross-origin verdict on a request it will not serve either way.
#[inline]
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(routes::health))
        .route("/api/daemon/version", get(routes::version))
        .route("/api/daemon/shutdown", post(routes::shutdown))
        .route("/api/roots/reconcile", post(routes::reconcile))
        .route("/api/roots/sync", post(routes::sync))
        .route("/api/roots/remove", post(routes::remove_root))
        .route("/api/worktrees/remove", post(routes::remove_worktree))
        .route("/api/doctor", post(routes::doctor))
        // the read surface: both answer the same shape; the stream keeps answering
        .route("/api/roots", get(stream::roots))
        .route("/api/events", get(stream::events))
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::method_not_allowed)
        .layer(from_fn(guard::mutation))
        .layer(from_fn_with_state(state.clone(), guard::readiness))
        .layer(from_fn(guard::host))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::{Daemon, ShutdownTrigger, refused};
    use crate::Error;
    use crate::config::Config;
    use grove_ops::clock::SystemClock;
    use std::fs::{self, TryLockError};
    use std::io;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::time::timeout;

    /// A config over a home nothing else can be looking at.
    ///
    /// Per-test `TempDir` even though `bind` deliberately never touches the home:
    /// that is a property of `bind` today, not a contract, and a fixed `/tmp` path is
    /// a collision — and, on a shared machine, a plantable symlink — waiting for the
    /// first phase that pre-reads the manifest at bind time.
    fn config(home: &TempDir) -> Config {
        Config::new(home.path())
    }

    /// A fire that lands before anything waits is still observed — the race a
    /// `Notify` would lose.
    #[tokio::test]
    async fn a_shutdown_fired_before_the_wait_is_still_observed() {
        let trigger = ShutdownTrigger::new();
        trigger.fire();
        timeout(Duration::from_secs(1), trigger.wait())
            .await
            .expect("an already-fired trigger resolves immediately");
    }

    #[tokio::test]
    async fn a_scheduled_shutdown_fires_after_its_grace() {
        let trigger = ShutdownTrigger::new();
        trigger.schedule(Duration::from_millis(10));
        timeout(Duration::from_secs(1), trigger.wait())
            .await
            .expect("the scheduled fire arrives");
    }

    /// Only a held lock reads as another server; any other lock failure keeps its own
    /// cause, never blamed on a daemon that is not there.
    #[test]
    fn only_a_held_lock_is_another_server() {
        let socket = Path::new("/h/run/grove.sock");
        let held = refused(TryLockError::WouldBlock, socket);
        assert!(
            matches!(&held, Error::Bind(text) if text == "another grove server is serving /h/run/grove.sock"),
            "{held}"
        );
        let other = refused(TryLockError::Error(io::Error::other("no locks")), socket);
        assert!(matches!(other, Error::Io(_)), "{other}");
        assert_eq!(other.to_string(), "bind: no locks");
    }

    /// The transport posture in one test: `run/` is created owner-only, a second
    /// instance is refused while the first lives and leaves its socket connectable,
    /// and a socket file a killed daemon left behind is replaced by the next bind.
    #[tokio::test]
    async fn the_socket_is_owner_only_single_instance_and_recovers_when_stale() {
        let home = TempDir::new().unwrap();
        let socket = config(&home).socket();
        let bind = || Daemon::bind(config(&home), Arc::new(SystemClock));

        let first = bind().await.unwrap();
        let run = fs::metadata(socket.parent().unwrap()).unwrap();
        assert_eq!(run.permissions().mode() & 0o777, 0o700);
        let Err(second) = bind().await else {
            panic!("a second instance must be refused")
        };
        assert!(
            second.to_string().contains("another grove server"),
            "{second}"
        );
        drop(UnixStream::connect(&socket).expect("the first instance still listens"));

        // a kill: the listener dies with the process, its socket file stays behind
        drop(first);
        assert!(socket.exists() && UnixStream::connect(&socket).is_err());
        let third = bind().await.unwrap();
        drop(UnixStream::connect(&socket).expect("the stale socket was replaced"));

        // a drained daemon takes its socket with it
        third.state().shutdown.fire();
        third.serve().await.unwrap();
        assert!(!socket.exists());
    }

    /// A `run/` anyone else can enter is refused, not repaired: the daemon will not
    /// serve an unauthenticated API from a directory it cannot vouch for.
    #[tokio::test]
    async fn binding_refuses_a_run_dir_open_to_others() {
        let home = TempDir::new().unwrap();
        let run = home.path().join("run");
        fs::create_dir_all(&run).unwrap();
        fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
        let Err(err) = Daemon::bind(config(&home), Arc::new(SystemClock)).await else {
            panic!("an open run dir must be refused")
        };
        assert!(err.to_string().contains("mode 0700"), "{err}");
        // …and one that is already closed is taken as it is.
        fs::set_permissions(&run, fs::Permissions::from_mode(0o700)).unwrap();
        drop(
            Daemon::bind(config(&home), Arc::new(SystemClock))
                .await
                .unwrap(),
        );
    }

    /// The mailbox is the seam, so its coalescing is pinned: a nudge lands, a second
    /// one over an unread first is silently the same answer, and both are readable
    /// by whoever claims the receiver.
    #[tokio::test]
    async fn the_reconcile_seam_coalesces_and_delivers() {
        let home = TempDir::new().unwrap();
        let mut daemon = Daemon::bind(config(&home), Arc::new(SystemClock))
            .await
            .unwrap();
        let mut nudges = daemon.take_nudges().expect("the mailbox is unclaimed");

        daemon.state().reconcile.poke();
        daemon.state().reconcile.poke();

        assert!(nudges.try_recv().is_ok(), "the nudge arrives");
        assert!(
            nudges.try_recv().is_err(),
            "two pokes over one unread nudge coalesce"
        );
        assert!(
            daemon.take_nudges().is_none(),
            "the mailbox is claimed once"
        );
    }
}
