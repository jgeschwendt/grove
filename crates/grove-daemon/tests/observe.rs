//! The observable surface, over a real socket: `GET /api/events`, `GET /api/roots`,
//! and doctor's plumbing checks.
//!
//! What these pin that the unit tests cannot is the **wire**: that a frame arrives as
//! `event: <tag>` + `data: <json>` on a live HTTP connection, that a mutation through
//! the ordinary routes is observable on a stream a client opened beforehand, and that
//! the snapshot decodes into the `grove-api` types — the same bytes a UI decodes by
//! hand into its own structs.
//!
//! Each test binds `127.0.0.1:0` and takes its own `TempDir` home.

#![cfg(test)]

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use grove_api::routes::{DoctorData, RootView, Snapshot};
use grove_api::{Envelope, LogLevel, LogLine, RootStatus};
use grove_daemon::{AppState, Config, Daemon, Priority, stream};
use grove_ops::clock::{Clock, SystemClock, TestClock};
use grove_ops::doctor::{CheckKind, CheckStatus};
use grove_ops::{layout, manifest, roots, testfix};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::{net, time};

use crate::common::commit_ahead;

const BUDGET: Duration = Duration::from_secs(30);

struct Harness {
    addr: SocketAddr,
    client: reqwest::Client,
    home: PathBuf,
    state: AppState,
}

impl Harness {
    async fn get<T: DeserializeOwned>(&self, path: &str) -> T {
        let response = self.client.get(self.url(path)).send().await.unwrap();
        assert!(
            response.status().is_success(),
            "{path}: {}",
            response.status()
        );
        match response.json::<Envelope<T>>().await.unwrap() {
            Envelope::Ok(data) => data,
            Envelope::Err(error) => panic!("{path} answered an error envelope: {error}"),
        }
    }

    async fn post(&self, path: &str, body: &Value) -> Value {
        let response = self
            .client
            .post(self.url(path))
            .json(body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "{path} answered {status}: {text}");
        serde_json::from_str(&text).unwrap()
    }

    /// A ready daemon over `home` **with its engine room running** — the reconcile
    /// mailbox is left unclaimed, which is what tells `serve` to start the watcher and
    /// the engines. The shutdown route is disarmed unless a test asks for it.
    async fn start(home: &Path, shutdown: bool) -> Self {
        Self::start_with(home, shutdown, Arc::new(SystemClock), true).await
    }

    /// The same, on a clock the caller drives — how a 30-second budget is exercised
    /// without a 30-second test — and with the engine room only when `room` asks: without
    /// it, no watcher announces the boot roots onto a stream a test is reading.
    async fn start_with(home: &Path, shutdown: bool, clock: Arc<dyn Clock>, room: bool) -> Self {
        let config = Config::new(home, SocketAddr::from(([127, 0, 0, 1], 0)))
            .unwrap()
            .with_shutdown_enabled(shutdown);
        let mut daemon = Daemon::bind(config, clock).await.unwrap();
        if !room {
            drop(daemon.take_nudges());
        }
        let addr = daemon.local_addr().unwrap();
        let state = daemon.state().clone();
        state.boot.mark_ready();
        drop(tokio::spawn(async move { daemon.serve().await }));
        Self {
            addr,
            state,
            // No proxy: an `HTTP_PROXY` in the environment must not sit between a
            // test and its own loopback server.
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            home: home.to_path_buf(),
        }
    }

    /// Open `GET /api/events` and read it as SSE.
    async fn stream(&self) -> Frames {
        let response = self
            .client
            .get(self.url("/api/events"))
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_success(),
            "the event stream opens: {}",
            response.status()
        );
        assert_eq!(
            response.headers().get("content-type").unwrap(),
            "text/event-stream",
            "the route must announce itself as a stream or no browser will read it"
        );
        Frames {
            buffer: String::new(),
            response,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

/// An SSE reader: enough of the format to assert on it — `event:`/`data:` pairs and
/// the comment lines a heartbeat writes.
///
/// Reads the body chunk by chunk rather than as a `Stream`: the response never ends,
/// so `bytes()` would wait forever, and `chunk()` needs no extra machinery to say
/// "whatever has arrived so far".
struct Frames {
    buffer: String,
    response: reqwest::Response,
}

#[derive(Debug)]
struct Frame {
    data: Value,
    event: String,
}

impl Frames {
    /// The same, keeping everything read along the way — for an assertion about a
    /// *sequence* of frames rather than a single one, where the frames in between are
    /// the thing under test and [`until`](Self::until) would discard them.
    async fn collect_until(&mut self, what: &str, accept: impl Fn(&Frame) -> bool) -> Vec<Frame> {
        let mut seen = Vec::new();
        for _ in 0..200 {
            let frame = self.next().await;
            let done = accept(&frame);
            seen.push(frame);
            if done {
                return seen;
            }
        }
        panic!("never saw {what}");
    }

    /// The next frame. A comment reads back whole as its `event`, with no data.
    async fn next(&mut self) -> Frame {
        loop {
            if let Some((head, rest)) = self.buffer.split_once("\n\n") {
                let raw = head.to_owned();
                self.buffer = rest.to_owned();
                let mut event = None;
                let mut data = String::new();
                for line in raw.lines() {
                    if let Some(name) = line.strip_prefix("event:") {
                        event = Some(name.trim().to_owned());
                    } else if let Some(payload) = line.strip_prefix("data:") {
                        data.push_str(payload.trim());
                    }
                }
                return event.map_or_else(
                    || Frame {
                        data: Value::Null,
                        event: raw,
                    },
                    |event| Frame {
                        data: serde_json::from_str(&data)
                            .unwrap_or_else(|error| panic!("frame data is JSON: {error}: {data}")),
                        event,
                    },
                );
            }
            let chunk = time::timeout(BUDGET, self.response.chunk())
                .await
                .expect("a frame arrives inside the budget")
                .expect("the body reads")
                .expect("the stream stays open");
            self.buffer.push_str(&String::from_utf8_lossy(&chunk));
        }
    }

    /// Read until a frame the predicate accepts, and return it.
    async fn until(&mut self, what: &str, accept: impl Fn(&Frame) -> bool) -> Frame {
        for _ in 0..200 {
            let frame = self.next().await;
            if accept(&frame) {
                return frame;
            }
        }
        panic!("never saw {what}");
    }
}

/// The whole live channel in one pass: the snapshot a client renders from, the
/// events a mutation through the ordinary routes produces, and the frame format
/// itself.
///
/// `slow_` because it clones a fixture root and drives a real reconcile.
#[tokio::test]
async fn slow_the_stream_opens_with_a_snapshot_and_follows_the_mutations() {
    let tmp = TempDir::new().unwrap();
    let home = testfix::home_with_root_and_worktree(&tmp);
    let daemon = Harness::start(&home, false).await;
    let mut frames = daemon.stream().await;

    // ── the snapshot ────────────────────────────────────────────────────────────
    let opening = frames.next().await;
    assert_eq!(opening.event, "snapshot", "the first frame renders the UI");
    assert_eq!(
        opening.data["event"], "snapshot",
        "the tag travels in the payload too, for an `onmessage` client"
    );
    let snapshot: Snapshot = serde_json::from_value(opening.data).unwrap();
    let root = snapshot
        .roots
        .iter()
        .find(|row| row.slug == testfix::SLUG)
        .expect("the declared root is in the snapshot");
    assert_eq!(
        root.url,
        roots::list(&home).unwrap()[0].url,
        "the declared url travels, so a UI can name the remote"
    );
    assert_eq!(
        root.trunk,
        roots::trunk_dir(&home, testfix::SLUG).display().to_string()
    );
    assert_eq!(
        root.trunk_branch, "main",
        "the branch travels beside the path: the checkout is named by it, and folding `/` to `-` is not reversible, so a UI cannot read it back off the path"
    );
    let worktree = root
        .worktrees
        .iter()
        .find(|tree| tree.name == "feat")
        .expect("the declared worktree travels with its root");
    assert!(worktree.declared && worktree.present);
    assert_eq!(worktree.branch, "feature/x");
    assert_eq!(
        worktree.path,
        testfix::code_dir(&home, testfix::SLUG)
            .join("feat")
            .display()
            .to_string(),
        "a UI opens a terminal at this path"
    );
    assert_eq!(
        worktree.status.as_ref().unwrap().branch.as_deref(),
        Some("feature/x"),
        "the checked-out branch travels beside the declared one"
    );

    // ── a nudge, and the convergence it announces ───────────────────────────────
    assert_eq!(
        daemon.post("/api/roots/reconcile", &json!({})).await["ok"],
        true,
        "the nudge is accepted"
    );
    let announced = frames
        .until("the declared set announced", |frame| {
            frame.event == "roots_changed" && frame.data["roots"] == json!([testfix::SLUG])
        })
        .await;
    assert_eq!(announced.event, "roots_changed");
    let started = frames
        .until("a reconcile to start", |frame| {
            frame.event == "task_started"
        })
        .await;
    assert_eq!(started.data["kind"], "reconcile");
    assert_eq!(started.data["slug"], testfix::SLUG);
    let finished = frames
        .until("that reconcile to finish", |frame| {
            frame.event == "task_finished"
        })
        .await;
    assert_eq!(finished.data["outcome"], "ok");

    // ── a remove, through the ordinary route, seen on the stream ────────────────
    // The route nudges the watcher after itself, so an attached UI learns the root
    // is gone without polling — the evented interplay, end to end.
    assert_eq!(
        daemon
            .post("/api/roots/remove", &json!({"slug": testfix::SLUG}))
            .await["ok"],
        true,
        "the remove is accepted"
    );
    let emptied = frames
        .until("the empty set announced", |frame| {
            frame.event == "roots_changed" && frame.data["roots"] == json!([])
        })
        .await;
    assert_eq!(emptied.event, "roots_changed");
    assert!(!roots::root_dir(&daemon.home, testfix::SLUG).exists());
    assert!(!roots::code_dir(&daemon.home, testfix::SLUG).exists());

    daemon.state.shutdown.fire();
}

/// **The accept-only contract's other half.** `POST /api/roots/sync` answers
/// `{"sync":"accepted"}` and nothing else, so everything the operator actually wants to
/// know arrives here — which is what makes this the test that the route is honest.
///
/// A client attached *before* the request sees, in order: `root_sync_changed` on
/// accept (broadcast to every viewer, not only the caller that asked), the sync taking
/// the root's background slot, its completion, and a second `root_sync_changed` — after
/// which the snapshot the same connection opened with reports the sync settled and the
/// trunk sits on the commit that was fetched.
///
/// `slow_` because it drives a real fetch over a real fixture clone.
#[tokio::test]
async fn slow_a_sync_is_accepted_and_announced_on_the_stream() {
    let tmp = TempDir::new().unwrap();
    let home = testfix::home_with_root(&tmp);
    commit_ahead(&tmp);
    let daemon = Harness::start(&home, false).await;
    let mut frames = daemon.stream().await;
    assert_eq!(frames.next().await.event, "snapshot");

    let ack = daemon
        .post("/api/roots/sync", &json!({"slug": testfix::SLUG}))
        .await;
    assert_eq!(
        ack["data"],
        json!({"sync": "accepted"}),
        "the route's whole answer is the ack"
    );

    let seen = frames
        .collect_until("the sync to finish", |frame| {
            frame.event == "task_finished" && frame.data["kind"] == "sync"
        })
        .await;
    let named = |event: &str| -> Vec<&Frame> {
        seen.iter()
            .filter(|frame| frame.event == event && frame.data["slug"] == testfix::SLUG)
            .collect()
    };

    assert!(
        named("root_sync_changed").len() >= 2,
        "one announcement on accept and one on completion: {seen:?}"
    );
    assert!(
        named("task_started")
            .iter()
            .any(|frame| frame.data["kind"] == "sync"),
        "the sync takes the root's background slot: {seen:?}"
    );
    assert_eq!(
        seen.last().unwrap().data["outcome"],
        "ok",
        "{:?}",
        seen.last()
    );

    // …and the state those level-triggered frames told the client to re-read.
    let snapshot: Snapshot = daemon.get("/api/roots").await;
    let root = snapshot
        .roots
        .iter()
        .find(|row| row.slug == testfix::SLUG)
        .expect("the synced root is in the snapshot");
    assert!(!root.syncing, "the sync has settled");
    assert!(
        root.sync_note.is_none(),
        "a clean fast-forward leaves no note: {:?}",
        root.sync_note
    );
    assert!(
        roots::trunk_dir(&home, testfix::SLUG)
            .join("AHEAD.md")
            .exists(),
        "the trunk moved onto the fetched commit"
    );

    daemon.state.shutdown.fire();
}

/// `GET /api/roots` answers the same shape the stream opens with — one decoder for a
/// client that streams and a client that polls.
#[tokio::test]
async fn slow_the_roots_route_answers_the_snapshot_shape() {
    let tmp = TempDir::new().unwrap();
    let home = testfix::home_with_root_and_worktree(&tmp);
    let daemon = Harness::start(&home, false).await;

    let snapshot: Snapshot = daemon.get("/api/roots").await;

    assert_eq!(snapshot.roots.len(), 1);
    let root = &snapshot.roots[0];
    assert_eq!(root.slug, testfix::SLUG);
    assert!(!root.syncing && root.sync_note.is_none());
    assert_eq!(root.pool.target, 0, "nothing declared a warm pool");
    assert!(
        root.trunk_status.is_some(),
        "a realized root reports its trunk's own drift"
    );
    // The engine set may not have caught up with this fresh daemon yet; either way the
    // row is present, which is what a UI renders.
    assert!(
        matches!(
            root.status,
            RootStatus::Ready | RootStatus::Unknown | RootStatus::Cloning
        ),
        "{:?}",
        root.status
    );

    daemon.state.shutdown.fire();
}

/// The log tail: the ring travels in the snapshot, and a line recorded afterwards
/// arrives as its own frame on an already-open connection — after the heartbeat a
/// silent connection writes as a bare comment line.
#[tokio::test]
async fn the_stream_carries_the_log_ring_and_the_lines_after_it() {
    let tmp = TempDir::new().unwrap();
    let clock = Arc::new(TestClock::new());
    let driven: Arc<dyn Clock> = Arc::<TestClock>::clone(&clock);
    let daemon = Harness::start_with(tmp.path(), false, driven, false).await;
    daemon.state.logs.record(line("before the connection"));

    let mut frames = daemon.stream().await;
    let opening = frames.next().await;
    let snapshot: Snapshot = serde_json::from_value(opening.data).unwrap();
    assert!(
        snapshot
            .logs
            .iter()
            .any(|entry| entry.message == "before the connection"),
        "the ring is queryable through the snapshot"
    );

    clock.advance(stream::HEARTBEAT);
    assert_eq!(frames.next().await.event, ": beat");

    daemon.state.logs.record(line("after the connection"));
    let frame = frames
        .until("the new line", |frame| frame.event == "log")
        .await;
    assert_eq!(frame.data["message"], "after the connection");
    assert_eq!(frame.data["level"], "info");

    daemon.state.shutdown.fire();
}

/// An attached stream must not hold a drain open: `axum::serve` waits for in-flight
/// responses, and an SSE response never ends on its own.
#[tokio::test]
async fn an_open_stream_does_not_hold_the_drain_open() {
    let tmp = TempDir::new().unwrap();
    let daemon = Harness::start(tmp.path(), true).await;
    let mut frames = daemon.stream().await;
    assert_eq!(frames.next().await.event, "snapshot");

    assert_eq!(
        daemon.post("/api/daemon/shutdown", &json!({})).await["ok"],
        true,
        "the shutdown request is accepted"
    );

    let closed = time::timeout(BUDGET, async {
        while net::TcpStream::connect(daemon.addr).await.is_ok() {
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(closed.is_ok(), "the port never stopped accepting");
}

/// Doctor's second half, over HTTP: the plumbing checks v1 specified and never
/// shipped, with the share report still beside them.
#[tokio::test]
async fn slow_doctor_reports_the_plumbing_checks_beside_the_share_report() {
    let tmp = TempDir::new().unwrap();
    let home = testfix::home_with_root_and_worktree(&tmp);
    // The exact invisibility v1 shipped with: the bare stands, the checkout is gone.
    fs::remove_dir_all(roots::trunk_dir(&home, testfix::SLUG)).unwrap();
    let daemon = Harness::start(&home, false).await;

    let data: DoctorData = serde_json::from_value(
        daemon.post("/api/doctor", &json!({"dry_run": true})).await["data"].clone(),
    )
    .unwrap();

    let find = |kind: CheckKind| {
        data.checks
            .iter()
            .find(|check| check.check == kind)
            .unwrap_or_else(|| panic!("no {kind:?} check in {:?}", data.checks))
    };
    assert_eq!(find(CheckKind::Manifest).status, CheckStatus::Ok);
    assert_eq!(find(CheckKind::Bare).status, CheckStatus::Ok);
    assert_eq!(find(CheckKind::Trunk).status, CheckStatus::Missing);
    assert_eq!(
        find(CheckKind::Trunk).slug.as_deref(),
        Some(testfix::SLUG),
        "every per-root finding names its root"
    );
    assert!(
        data.checks
            .iter()
            .all(|check| check.check != CheckKind::Root),
        "a root that answered contributes no `root` row: {:?}",
        data.checks
    );

    daemon.state.shutdown.fire();
}

/// The refusal's whole life over the wire: a root still on the legacy layout reads
/// `degraded` in `GET /api/roots` **with the reason beside it**, and a scoped
/// `POST /api/doctor {"fix": true}` both migrates it and leaves it `ready` — no
/// second request, no restart.
///
/// The second half is the one that needs a live daemon to pin. Convergence is
/// push-based, and the migration touches nothing the watcher watches (it renames
/// directories under the root; the watch is on `manifest.toml`), so without the
/// route's own nudge the engine would sit on a `degraded` it earned before the fix,
/// over a disk that has been realized since.
#[tokio::test]
async fn slow_doctor_fix_migrates_a_legacy_root_and_leaves_it_ready() {
    let tmp = TempDir::new().unwrap();
    // a home declaring `o/r` over the layout grove laid down before the trunk was named
    // by its branch (the bare at `.git`, the trunk checkout at `.trunk`), built by hand
    // because a fixture produced by grove's own writers cannot regress with them
    let home = {
        let src = tmp.path().join("src");
        testfix::fixture_repo(&src);

        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        manifest::add_root(
            &roots::manifest_path(&home),
            testfix::SLUG,
            src.to_str().unwrap(),
        )
        .unwrap();

        let code = roots::code_dir(&home, testfix::SLUG);
        fs::create_dir_all(&code).unwrap();
        let bare = code.join(layout::LEGACY_BARE);
        let trunk = code.join(layout::LEGACY_TRUNK);
        let text = |path: &Path| path.to_str().expect("fixture paths are utf-8").to_owned();
        testfix::git(&home, &["clone", "-q", "--bare", &text(&src), &text(&bare)]);
        testfix::git(&bare, &["worktree", "add", "-q", &text(&trunk), "main"]);
        home
    };
    let daemon = Harness::start(&home, false).await;

    let degraded = until(&daemon, "the legacy root to be refused", |root| {
        (root.status == RootStatus::Degraded).then(|| root.error.clone())
    })
    .await;
    let error = degraded.expect("a refused root carries the reason it was refused");
    assert!(error.contains("legacy layout"), "{error}");
    assert!(error.contains("grove doctor --fix"), "{error}");

    let fixed = daemon
        .post("/api/doctor", &json!({"slug": testfix::SLUG, "fix": true}))
        .await;
    assert_eq!(fixed["ok"], true, "the fix is accepted");
    // The legacy code dir had no root directory behind it; the whole-home rows read the
    // home the fix left, so the migrated root is no longer orphan code.
    let data: DoctorData = serde_json::from_value(fixed["data"].clone()).unwrap();
    assert!(
        data.checks
            .iter()
            .any(|check| check.check == CheckKind::OrphanCode && check.status == CheckStatus::Ok),
        "{:?}",
        data.checks
    );

    let ready = until(&daemon, "the migrated root to re-derive", |root| {
        (root.status == RootStatus::Ready).then(|| root.error.clone())
    })
    .await;
    assert_eq!(ready, None, "a ready root carries no failure text");
    assert!(roots::bare_dir(&home, testfix::SLUG).is_dir());
    assert!(roots::code_dir(&home, testfix::SLUG).join("main").is_dir());
}

/// A clone URL can carry a token, and the snapshot is read by whatever reaches the
/// port: neither the row's `url` nor the degrade text it carries shows the userinfo.
#[tokio::test]
async fn a_rows_url_and_error_carry_no_userinfo() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let url = "https://alice:t0ken@127.0.0.1:1/o/r.git";
    manifest::add_root(&roots::manifest_path(&home), testfix::SLUG, url).unwrap();
    let daemon = Harness::start(&home, false).await;

    let row = until(&daemon, "the unreachable root to degrade", |root| {
        (root.status == RootStatus::Degraded).then(|| root.clone())
    })
    .await;
    assert_eq!(row.url, "https://***@127.0.0.1:1/o/r.git");
    let error = row.error.expect("a degraded root carries its reason");
    assert!(error.contains("***@127.0.0.1:1"), "{error}");
    assert!(!error.contains("t0ken"), "{error}");
}

/// Poll `GET /api/roots` for `o/r` until `probe` accepts its row, or fail the test.
///
/// A poll over the snapshot rather than a wait on the stream, for the reason the
/// engine suite polls: what is asserted here is a *settled* row, and waiting on the
/// event that happens to carry it would couple the assertion to an event order
/// neither the refusal nor the migration promises.
#[expect(
    clippy::future_not_send,
    reason = "awaited inline on the test's own task, never spawned; Harness is not Sync"
)]
async fn until<T>(daemon: &Harness, what: &str, probe: impl Fn(&RootView) -> Option<T>) -> T {
    // One budget around the whole loop rather than a count of turns: a snapshot is a
    // full round trip, so a fixed number of them is a deadline nobody can read off
    // the page — and on the failing path, the only one that ever spends it, that is
    // what turns a regression into a several-minute test.
    time::timeout(BUDGET, async {
        loop {
            let snapshot: Snapshot = daemon.get("/api/roots").await;
            if let Some(row) = snapshot.roots.iter().find(|row| row.slug == testfix::SLUG)
                && let Some(value) = probe(row)
            {
                return value;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// A whole-home doctor over a root whose lane will not answer: the root is *named*
/// as unavailable, its engine status still travels, and the run still succeeds —
/// v1's "a slow root contributes nothing", made visible.
///
/// The budget is 30 s on the injected clock, so this costs milliseconds: the lane is
/// wedged, the fake clock is walked past the budget, and the route gives up on that
/// root exactly as it would after half a minute of a real one.
#[tokio::test]
async fn slow_a_wedged_root_is_reported_rather_than_failing_the_whole_run() {
    let tmp = TempDir::new().unwrap();
    let home = testfix::home_with_root(&tmp);
    let clock = Arc::new(TestClock::new());
    let driven: Arc<dyn Clock> = Arc::<TestClock>::clone(&clock);
    let daemon = Harness::start_with(&home, false, driven, true).await;

    // The engine has to exist before the wedge, or the root would have no status to
    // report and the assertion below would pass for the wrong reason.
    for _ in 0..500 {
        match daemon.state.engines.get() {
            Some(engines) if !engines.slugs().await.is_empty() => break,
            _ => time::sleep(Duration::from_millis(10)).await,
        }
    }

    // Hold the root's lane with a job that never returns. Foreground, like doctor's
    // own — a queue in front of it is what a genuinely wedged root looks like.
    let lanes = Arc::clone(&daemon.state.lanes);
    let (release, held) = oneshot::channel::<()>();
    let holder = tokio::spawn(async move {
        lanes
            .run(testfix::SLUG, Priority::Foreground, move || {
                held.blocking_recv().unwrap();
            })
            .await
    });
    time::sleep(Duration::from_millis(50)).await;

    let doctor = tokio::spawn({
        let client = daemon.client.clone();
        let url = daemon.url("/api/doctor");
        async move {
            client
                .post(url)
                .json(&json!({"dry_run": true}))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        }
    });
    time::sleep(Duration::from_millis(100)).await;
    clock.advance(Duration::from_secs(31));

    let body: Value = serde_json::from_str(&doctor.await.unwrap()).unwrap();
    assert_eq!(
        body["ok"], true,
        "a wedged root is not a failed run: {body}"
    );
    let data: DoctorData = serde_json::from_value(body["data"].clone()).unwrap();

    let wedged = data
        .checks
        .iter()
        .find(|check| check.check == CheckKind::Root)
        .unwrap_or_else(|| panic!("the wedged root is named: {:?}", data.checks));
    assert_eq!(wedged.status, CheckStatus::Unavailable);
    assert_eq!(wedged.slug.as_deref(), Some(testfix::SLUG));
    assert!(
        wedged.detail.as_ref().unwrap().contains("budget"),
        "{:?}",
        wedged.detail
    );
    assert!(
        data.checks
            .iter()
            .any(|check| check.check == CheckKind::Manifest && check.status == CheckStatus::Ok),
        "the manifest check answers off any lane, so a wedged root cannot hide it"
    );
    assert!(
        data.statuses
            .iter()
            .any(|status| status.slug == testfix::SLUG),
        "v1 semantics: the skipped root's engine status still travels"
    );
    assert!(
        data.report.is_empty() && data.pools.is_empty(),
        "…and it contributes nothing else"
    );

    release.send(()).unwrap();
    holder.await.unwrap().unwrap();
    daemon.state.shutdown.fire();
}

fn line(message: &str) -> LogLine {
    LogLine {
        at_ms: 1_577_836_800_000,
        level: LogLevel::Info,
        target: "grove_daemon::tests".into(),
        message: message.to_owned(),
        fields: Vec::new(),
    }
}
