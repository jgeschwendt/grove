//! The manifest watcher: discover and announce.
//!
//! One task, three inputs, one job. The inputs are the HTTP nudge
//! (`POST /api/roots/reconcile`, and the poke a root removal sends after itself), an
//! optional filesystem watch on `$GROVE_HOME/manifest.toml`, and one announcement at
//! boot. The job is `roots.adopt` — declare any undeclared on-disk bare, **never
//! clone** — then read the declared set and publish [`Event::RootsChanged`].
//!
//! **The nudge is the reliable path; fs-watch is opportunistic.** The CLI declares a
//! manifest change and then nudges, so convergence never depends on the watcher
//! *noticing* a write (a platform watcher arms asynchronously and can miss one made
//! just after boot). The filesystem watch adds coverage for what the CLI cannot tell
//! us about: a hand-edit, a git-synced manifest from another machine. It is
//! therefore off by default in [`Config::new`] — tests drive the reliable path — and
//! on in [`Config::from_env`].
//!
//! **Do not merge this with the engines.** Discover/announce and realize/own-status
//! are different duties on purpose: the watcher never clones, and an engine never
//! reads the manifest for anyone but itself.
//!
//! [`Config::new`]: crate::Config::new
//! [`Config::from_env`]: crate::Config::from_env

use std::fs;
use std::future::pending;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use grove_api::events::Event;
use grove_ops::clock::{Clock, Deadline};
use grove_ops::roots::{adopt, list};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, spawn_blocking};

use crate::boot::BootState;
use crate::events::EventBus;
use crate::wait;

/// How long a burst of triggers is collected before one adopt runs.
///
/// The manifest is published by an atomic temp+rename, which fires more than one
/// filesystem event per save, and a CLI that declares several roots nudges once per
/// root. Both collapse into a single pass here.
pub const DEBOUNCE: Duration = Duration::from_millis(150);

/// The basename the filesystem watch cares about. Everything else under the home —
/// the lock file, `code/`, `channel` — is noise.
const MANIFEST: &str = "manifest.toml";

/// A running watcher. Dropping the handle does not stop it; [`Watcher::shutdown`]
/// does, and so does dropping every [`crate::ReconcileNudge`] that feeds it.
#[derive(Debug)]
pub struct Watcher {
    handle: JoinHandle<()>,
    stop: mpsc::Sender<()>,
}

impl Watcher {
    /// Ask the watcher to stop, and wait for it.
    #[inline]
    pub async fn shutdown(self) {
        // either call fails only when the task is already gone, which is the goal
        self.stop.send(()).await.unwrap_or_default();
        self.handle.await.unwrap_or_default();
    }

    /// Start watching `home`, consuming `nudges` as one of its triggers.
    ///
    /// Creates `home` if it is not there — v1's `mkdir_p!` at init. A daemon pointed
    /// at a home nobody has used yet must still be able to watch for the manifest
    /// that is about to appear.
    #[inline]
    #[must_use]
    pub fn start(
        home: PathBuf,
        boot: Arc<BootState>,
        clock: Arc<dyn Clock>,
        events: EventBus,
        nudges: mpsc::Receiver<()>,
        fs_watch: bool,
    ) -> Self {
        if let Err(error) = fs::create_dir_all(&home) {
            tracing::warn!(home = %home.display(), error = %error, "could not create the grove home");
        }
        let (stop, stop_rx) = mpsc::channel(1);
        let handle = tokio::spawn(run(home, boot, clock, events, nudges, fs_watch, stop_rx));
        Self { handle, stop }
    }
}

/// The nudge mailbox, or nothing.
///
/// A closed `mpsc::Receiver` is **permanently ready**: `recv()` on it answers `None`
/// immediately and forever. Left as a live `select!` arm that is a permanently ready
/// branch with no yield point, which spins a core — and, on a current-thread runtime,
/// starves every other task including the one carrying the stop signal. Retiring the
/// receiver retires the branch: `None` here parks, which is what "this trigger is
/// gone" actually means.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the lazy mailbox arm of run's select!; only the tests call it a second time"
    )
)]
async fn next_nudge(nudges: &mut Option<mpsc::Receiver<()>>) -> Option<()> {
    match nudges.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => pending().await,
    }
}

#[expect(
    clippy::integer_division_remainder_used,
    reason = "tokio::select! expands to a remainder"
)]
#[expect(
    clippy::single_call_fn,
    reason = "the watcher task's entry point, handed to tokio::spawn"
)]
async fn run(
    home: PathBuf,
    boot: Arc<BootState>,
    clock: Arc<dyn Clock>,
    events: EventBus,
    nudges: mpsc::Receiver<()>,
    fs_watch: bool,
    mut stop: mpsc::Receiver<()>,
) {
    let mut nudges = Some(nudges);
    // `fs_guard` is held for the task's lifetime: dropping a `notify` watcher
    // unregisters it. It is also read once, as the "is there any trigger left?" test
    // below.
    let (fs_guard, mut fs_events) = if fs_watch {
        match watch_manifest(&home) {
            Ok((watcher, rx)) => (Some(watcher), rx),
            Err(error) => {
                // Not fatal, by design: the nudge path is the reliable one, and a
                // daemon that refused to start because a platform watcher was
                // unavailable would be trading a real capability for a redundant one.
                tracing::warn!(error = %error, "manifest watcher unavailable");
                (None, mpsc::unbounded_channel().1)
            }
        }
    } else {
        (None, mpsc::unbounded_channel().1)
    };

    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<()>();
    let mut armed: Option<Deadline> = None;
    let mut running = false;
    let mut pending = false;

    // One announcement at boot, so the engine set and any attached view learn the
    // declared world without waiting for the first change to it.
    let mut fire_now = true;

    loop {
        if fire_now {
            fire_now = false;
            armed = None;
            if running {
                pending = true;
            } else {
                running = true;
                spawn_adopt(
                    home.clone(),
                    Arc::clone(&boot),
                    events.clone(),
                    done_tx.clone(),
                );
            }
        }

        // Set when the nudge channel closes while a filesystem watch survives it;
        // applied after the `select!`, where the borrow the arm held is over.
        let mut retire_nudges = false;

        tokio::select! {
            biased;
            _ = stop.recv() => break,
            nudge = next_nudge(&mut nudges) => match nudge {
                // Every trigger arms the same debounce; one already armed absorbs it.
                Some(()) => { armed = armed.or_else(|| Some(clock.deadline(DEBOUNCE))); }
                // Nobody can nudge us any more. With no filesystem watch either
                // there is no trigger left, so the task is finished rather than
                // parked forever on a closed channel.
                None if fs_guard.is_none() => break,
                // With one, the fs watch is now the only trigger — so drop the dead
                // receiver rather than re-reading `None` from it forever.
                None => retire_nudges = true,
            },
            Some(()) = fs_events.recv() => { armed = armed.or_else(|| Some(clock.deadline(DEBOUNCE))); },
            Some(()) = done_rx.recv() => {
                running = false;
                // A trigger that arrived mid-run is honored exactly once, however
                // many arrived: the flag is level, not a counter.
                if pending {
                    pending = false;
                    fire_now = true;
                }
            },
            () = wait::until(armed.unwrap_or_else(|| clock.deadline(DEBOUNCE)), &*clock),
                if armed.is_some() => { fire_now = true; },
        }

        if retire_nudges {
            tracing::debug!(
                "the reconcile mailbox closed; the filesystem watch is the last trigger"
            );
            nudges = None;
        }
    }
}

/// Run one adopt+list+announce off the watcher's own task, and report the read to
/// `boot`: it is what lifts `booting`, and what degrades the daemon while the declared
/// roots cannot be read — the state in which no change to them can converge.
///
/// Off-task for the reason v1 put it off its mailbox: this touches the filesystem
/// and the manifest lock, and the nudge that triggers it must stay answerable in
/// microseconds. Failure-tolerant in both directions — an error logs and skips the
/// broadcast (announcing a set we could not read would be worse than silence), and a
/// panic still reports completion so a pending trigger is honored.
#[expect(
    clippy::single_call_fn,
    reason = "run's conditional step, kept apart for the rule its doc states"
)]
fn spawn_adopt(
    home: PathBuf,
    boot: Arc<BootState>,
    events: EventBus,
    done: mpsc::UnboundedSender<()>,
) {
    drop(tokio::spawn(async move {
        let work = spawn_blocking(move || {
            drop(adopt(&home)?);
            list(&home)
        })
        .await;
        let read = match work {
            Ok(Ok(roots)) => {
                let roots: Vec<String> = roots.into_iter().map(|root| root.slug).collect();
                tracing::info!(count = roots.len(), "roots adopted");
                events.publish(Event::RootsChanged { roots });
                Ok(())
            }
            Ok(Err(error)) => Err(format!("{error:#}")),
            Err(error) => Err(error.to_string()),
        };
        if let Some(error) = read.as_ref().err() {
            tracing::warn!(error = %error, "roots adopt failed");
        }
        boot.derived(read);
        // a send fails only when the watcher is gone, and nobody then awaits the pass
        done.send(()).unwrap_or_default();
    }));
}

/// Watch `home` for writes to its `manifest.toml`.
///
/// Non-recursive: the manifest is a direct child, and recursing would put every git
/// object write under `code/` through the filter. Matched on **basename**, as v1
/// matched it — a platform watcher reports the temp file and the rename under
/// several path spellings, and the one thing they agree on is the final name.
#[expect(
    clippy::single_call_fn,
    reason = "run's conditional step, kept apart for its doc"
)]
fn watch_manifest(
    home: &Path,
) -> notify::Result<(notify::RecommendedWatcher, mpsc::UnboundedReceiver<()>)> {
    use notify::{RecursiveMode, Watcher as _};

    let (tx, rx) = mpsc::unbounded_channel();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(event) = event else { return };
        if event
            .paths
            .iter()
            .any(|path| path.file_name().is_some_and(|name| name == MANIFEST))
        {
            // Unbounded and non-blocking: this runs on the platform watcher's own
            // thread, which must never be parked by our debounce.
            tx.send(()).unwrap_or_default();
        }
    })?;
    watcher.watch(home, RecursiveMode::NonRecursive)?;
    Ok((watcher, rx))
}

#[cfg(test)]
mod tests {
    use super::{DEBOUNCE, Watcher};
    use crate::boot::BootState;
    use crate::events::EventBus;
    use crate::logs::LogRing;
    use crate::wait::TICK;
    use grove_api::BootStatus;
    use grove_api::events::Event;
    use grove_ops::clock::{Clock, Deadline, TestClock};
    use grove_ops::manifest::add_root;
    use grove_ops::roots::manifest_path;
    use grove_ops::testfix;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::mpsc as std_mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime};
    use tempfile::TempDir;
    use tokio::runtime::Builder;
    use tokio::sync::{broadcast, mpsc, oneshot};
    use tokio::task::spawn_blocking;
    use tokio::time::{sleep, timeout};
    use tracing::subscriber::set_default;
    use tracing_subscriber::layer::SubscriberExt as _;

    /// A clock on which every deadline has already passed — a zero debounce — and
    /// which reports its first reading.
    struct Expired {
        clock: TestClock,
        read: Mutex<Option<oneshot::Sender<()>>>,
    }

    impl Clock for Expired {
        fn deadline(&self, _: Duration) -> Deadline {
            Deadline::at(self.now())
        }

        fn now(&self) -> Instant {
            let taken = self.read.lock().unwrap().take();
            if let Some(read) = taken {
                read.send(()).unwrap();
            }
            self.clock.now()
        }

        fn wall(&self) -> SystemTime {
            self.clock.wall()
        }
    }

    /// The watcher's inputs and its one output.
    struct Harness {
        boot: Arc<BootState>,
        clock: Arc<TestClock>,
        events: broadcast::Receiver<Event>,
        nudge: mpsc::Sender<()>,
        watcher: Option<Watcher>,
    }

    impl Harness {
        /// Wait for the next announcement, stepping the fake clock as we go.
        ///
        /// Stepping in a loop rather than once: the watcher arms its debounce when
        /// it *processes* a trigger, which may be after a single `advance` has
        /// already happened — leaving a deadline in a future the frozen clock never
        /// reaches. Real time has no such race. The outer bound is what keeps a
        /// wedged watcher a failing test rather than a hung suite.
        async fn announced(&mut self) -> Vec<String> {
            timeout(Duration::from_secs(10), async {
                loop {
                    self.clock.advance(DEBOUNCE);
                    let next = timeout(TICK, self.events.recv());
                    if let Ok(Ok(Event::RootsChanged { roots })) = next.await {
                        return roots;
                    }
                }
            })
            .await
            .expect("no announcement arrived")
        }

        fn start(home: PathBuf, fs_watch: bool) -> Self {
            let clock = Arc::new(TestClock::new());
            let bus = EventBus::new();
            let events = bus.subscribe();
            let (nudge, nudges) = mpsc::channel(1);
            let boot = Arc::new(BootState::new(&*clock));
            let watcher = Watcher::start(
                home,
                Arc::clone(&boot),
                Arc::<TestClock>::clone(&clock),
                bus,
                nudges,
                fs_watch,
            );
            Self {
                boot,
                clock,
                events,
                nudge,
                watcher: Some(watcher),
            }
        }

        async fn stop(mut self) {
            self.watcher.take().unwrap().shutdown().await;
        }
    }

    /// The boot announcement: a watcher over a home with a declared root publishes
    /// that set without anyone asking.
    #[tokio::test]
    async fn a_watcher_announces_the_declared_set_at_boot() {
        let tmp = TempDir::new().unwrap();
        let mut harness = Harness::start(testfix::home_with_root(&tmp), false);
        assert_eq!(harness.announced().await, vec![testfix::SLUG.to_owned()]);
        harness.stop().await;
    }

    /// Health follows the roots read: booting until the first one lands, degraded while
    /// the manifest will not parse, and ready again once a nudged read succeeds.
    #[tokio::test]
    async fn the_roots_read_lifts_booting_degrades_and_recovers() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        let manifest = manifest_path(&home);
        let good = fs::read_to_string(&manifest).unwrap();
        let mut harness = Harness::start(home, false);
        assert_eq!(harness.boot.status(), BootStatus::Booting);
        drop(harness.announced().await);
        assert_eq!(harness.boot.status(), BootStatus::Ready);

        fs::write(&manifest, "[roots\n").unwrap();
        harness.nudge.send(()).await.unwrap();
        let reason = timeout(Duration::from_secs(10), async {
            loop {
                harness.clock.advance(DEBOUNCE);
                sleep(TICK).await;
                if let BootStatus::Degraded { reason } = harness.boot.status() {
                    return reason;
                }
            }
        })
        .await
        .expect("a manifest that will not parse degrades the daemon");
        assert!(reason.starts_with("roots unreadable: "), "{reason}");

        fs::write(&manifest, good).unwrap();
        harness.nudge.send(()).await.unwrap();
        drop(harness.announced().await);
        assert_eq!(harness.boot.status(), BootStatus::Ready);
        harness.stop().await;
    }

    /// A home that does not exist yet is created, and announces an empty set rather
    /// than failing — the daemon may be pointed at a home whose manifest is about to
    /// be written.
    #[tokio::test]
    async fn a_missing_home_is_created_and_announces_nothing() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("brand-new");
        let mut harness = Harness::start(home.clone(), false);
        assert!(harness.announced().await.is_empty());
        assert!(home.is_dir(), "the home is created at init");
        harness.stop().await;
    }

    /// The debounce, on the fake clock: three nudges inside one window produce one
    /// announcement, and nothing fires until the clock actually passes it.
    #[tokio::test]
    async fn a_burst_of_nudges_debounces_into_one_announcement() {
        let tmp = TempDir::new().unwrap();
        let mut harness = Harness::start(testfix::home_with_root(&tmp), false);
        drop(harness.announced().await); // the boot announcement

        for _ in 0..3 {
            harness.nudge.send(()).await.unwrap();
        }
        // Time has not moved, so the debounce has not elapsed.
        sleep(TICK * 2).await;
        assert!(
            harness.events.try_recv().is_err(),
            "the debounce must hold until its budget elapses"
        );

        assert_eq!(harness.announced().await, vec![testfix::SLUG.to_owned()]);

        // …and exactly one: the burst coalesced rather than queueing three passes.
        sleep(TICK * 2).await;
        assert!(harness.events.try_recv().is_err(), "the burst coalesced");
        harness.stop().await;
    }

    /// A home that can be neither created nor watched is logged and survived: the
    /// failed boot adopt announces nothing (a set we could not read must not reach a
    /// consumer), and once the home is repaired with a root declared out of band —
    /// the offline `grove clone add` case — a nudge, the reliable path, announces it.
    #[tokio::test]
    async fn an_unusable_home_is_logged_and_a_nudge_re_reads_it_once_repaired() {
        let ring = Arc::new(LogRing::new(
            Arc::new(TestClock::new()),
            tracing::Level::INFO,
        ));
        let _logs = set_default(tracing_subscriber::registry().with(ring.layer()));
        let mut lines = ring.subscribe();
        let tmp = TempDir::new().unwrap();
        // A file where the home's parent belongs.
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, "").unwrap();
        let home = blocker.join("home");

        let mut harness = Harness::start(home.clone(), true);
        for message in [
            "could not create the grove home",
            "manifest watcher unavailable",
            "roots adopt failed",
        ] {
            assert_eq!(lines.recv().await.unwrap().message, message);
        }

        fs::remove_file(&blocker).unwrap();
        add_root(
            &manifest_path(&home),
            "o/later",
            "https://example.invalid/o/later.git",
        )
        .unwrap();
        harness.nudge.send(()).await.unwrap();
        assert_eq!(harness.announced().await, ["o/later"]);
        harness.stop().await;
    }

    /// A trigger that fires while an adopt is running is honored once that adopt
    /// lands: one more pass, with nothing further asking for it.
    #[test]
    fn a_trigger_during_an_adopt_runs_one_more_pass_after_it() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            // The runtime's one blocking thread is taken, so the boot adopt queues
            // behind it: the watcher is mid-run until this is released.
            let (unblock, blocked) = std_mpsc::channel::<()>();
            let occupant = spawn_blocking(move || blocked.recv());
            let (read, first_read) = oneshot::channel();
            let clock = Arc::new(Expired {
                clock: TestClock::new(),
                read: Mutex::new(Some(read)),
            });
            let tmp = TempDir::new().unwrap();
            let bus = EventBus::new();
            let mut events = bus.subscribe();
            // Queued before the watcher starts, so its first pass takes it — and, the
            // debounce being zero, fires it — while the boot adopt is still running.
            let (nudge, nudges) = mpsc::channel(1);
            nudge.send(()).await.unwrap();
            let watcher = Watcher::start(
                testfix::home_with_root(&tmp),
                Arc::new(BootState::new(&*clock)),
                clock,
                bus,
                nudges,
                false,
            );
            // On a current-thread runtime the watcher's first pass runs to its next
            // await before this task resumes.
            first_read.await.unwrap();

            unblock.send(()).unwrap();
            occupant.await.unwrap().unwrap();
            for pass in ["boot", "the trigger it held"] {
                let event = timeout(Duration::from_secs(10), events.recv()).await;
                assert_eq!(
                    event.expect(pass).unwrap(),
                    Event::RootsChanged {
                        roots: vec![testfix::SLUG.to_owned()]
                    }
                );
            }
            watcher.shutdown().await;
        });
    }

    /// A retired mailbox **parks**; it does not keep answering.
    ///
    /// The distinction is the whole fix. A closed `mpsc::Receiver` reports `None`
    /// immediately and forever, so a `select!` arm still holding one is a permanently
    /// ready branch — the loop re-polls it as fast as the scheduler allows, for as
    /// long as the watcher lives.
    #[tokio::test]
    async fn a_retired_nudge_mailbox_parks_instead_of_answering() {
        let (tx, rx) = mpsc::channel::<()>(1);
        drop(tx);
        let mut nudges = Some(rx);
        assert_eq!(
            super::next_nudge(&mut nudges).await,
            None,
            "a closed mailbox reports itself once"
        );

        nudges = None;
        assert!(
            timeout(Duration::from_millis(100), super::next_nudge(&mut nudges))
                .await
                .is_err(),
            "…and then parks: an arm that keeps answering is an arm the loop spins on"
        );
    }

    /// The spin itself, made observable — and in the shape production actually hits
    /// it. `axum::serve` consumes the router and every `ReconcileNudge` in it, so the
    /// nudge sender is dropped *before* `Watcher::shutdown` is called, with the
    /// filesystem watch armed (`Config::from_env` turns it on for every real daemon).
    ///
    /// Under a **paused** clock tokio auto-advances time only while the runtime is
    /// idle. So a watcher that parks lets an hour-long sleep resolve in microseconds,
    /// and one that spins never lets the runtime reach idle at all — the sleep then
    /// never returns, which is the busy-wait stated as an assertion rather than as a
    /// number of iterations. Judged from *outside* the runtime, since a starved
    /// runtime cannot fire the timeout that would judge it from within.
    ///
    /// (The spin is a burnt core, not a wedge: tokio's cooperative budget yields the
    /// task every 128 ready polls, so a `shutdown` racing it still lands. Measured at
    /// exactly 128 iterations per slice.)
    #[test]
    fn a_closed_nudge_channel_does_not_spin_the_watcher() {
        let (done, finished) = std_mpsc::channel();
        drop(thread::spawn(move || {
            let runtime = Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            runtime.block_on(async {
                let tmp = TempDir::new().unwrap();
                let home = tmp.path().join("home");
                fs::create_dir_all(&home).unwrap();
                let (nudge, nudges) = mpsc::channel(1);
                let watcher = Watcher::start(
                    home,
                    Arc::new(BootState::new(&TestClock::new())),
                    Arc::new(TestClock::new()),
                    EventBus::new(),
                    nudges,
                    true,
                );
                // What `axum::serve` returning does to the last nudge sender.
                drop(nudge);
                sleep(Duration::from_secs(3600)).await;
                watcher.shutdown().await;
            });
            done.send(()).unwrap_or_default();
        }));

        assert!(
            finished.recv_timeout(Duration::from_secs(10)).is_ok(),
            "the watcher never let its runtime go idle: a closed nudge mailbox left in \
             the `select!` is a permanently ready branch, and the loop burns a core on \
             it for as long as the daemon lives"
        );
    }

    /// The filesystem half, against a real watcher on a real file. `slow_` because a
    /// platform watcher arms asynchronously and the event budget is real seconds —
    /// exactly the reason the nudge, not this, is the reliable path.
    #[tokio::test]
    async fn slow_an_fs_write_to_the_manifest_announces() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        let clock = Arc::new(TestClock::new());
        let bus = EventBus::new();
        let mut events = bus.subscribe();
        let (_nudge, nudges) = mpsc::channel(1);
        let watcher = Watcher::start(
            home.clone(),
            Arc::new(BootState::new(&*clock)),
            Arc::<TestClock>::clone(&clock),
            bus,
            nudges,
            true,
        );

        // Drain the boot announcement.
        drop(
            timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap(),
        );
        // Let the platform watcher arm before the write it is supposed to see.
        sleep(Duration::from_millis(500)).await;

        add_root(
            &manifest_path(&home),
            "o/by-hand",
            "https://example.invalid/o/by-hand.git",
        )
        .unwrap();

        // The fs event arms the debounce; the fake clock releases it. Advance in a
        // loop, since we cannot know when the platform delivered the event.
        let announced = timeout(Duration::from_secs(20), async {
            loop {
                clock.advance(DEBOUNCE);
                if let Ok(Ok(Event::RootsChanged { roots })) =
                    timeout(Duration::from_millis(100), events.recv()).await
                    && !roots.is_empty()
                {
                    return roots;
                }
            }
        })
        .await
        .expect("a hand-edit reaches the watcher");

        assert_eq!(announced, vec!["o/by-hand".to_owned()]);
        watcher.shutdown().await;
    }
}
