//! The phase-5 gate: the real `grove` binary, driven end to end, twice.
//!
//! Every other test in this crate calls a function. These two spawn
//! `CARGO_BIN_EXE_grove` and read its exit code and its stdout, which is the only way
//! to prove the parts actually meet — that the clap tree reaches the dispatch, that
//! the dispatch reads `GROVE_HOME` from the environment an operator sets,
//! that the client and the daemon agree on the wire, and that an exit code survives
//! the trip from a `CliError` to a process.
//!
//! The same flow runs against both halves of the single-realizer gate:
//!
//! - [`slow_the_served_flow_drives_a_real_daemon`] — a daemon is up, so every mutating
//!   command declares and delegates, and the *daemon* is what puts the directories on
//!   disk. The assertions wait for that to happen rather than assuming it already has.
//! - [`slow_the_offline_flow_realizes_in_process`] — nothing is listening, so the CLI
//!   realizes inline and every effect is on disk the moment the process exits.
//!
//! Hermetic by construction: a `TempDir` workspace home, a `TempDir` install root
//! beside it, a redirected `HOME` over both, a local fixture repo as the remote (no
//! network), and the daemon on the socket under that home, which nothing else on the
//! machine can be holding.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{fs, thread};

use grove_ops::clock::{Clock as _, SystemClock};
use grove_ops::{roots, testfix};
use nix::sys::signal;
use nix::unistd::Pid;
use tempfile::TempDir;

use crate::common::grove_bin;

const BRANCH: &str = "feature/x";
const NAME: &str = "feature-x";

/// Gap between `realized` polls — the same event-poor busy-wait `ServerControl` runs,
/// and bounded the same way, off the clock seam.
const POLL: Duration = Duration::from_millis(50);

/// How long the served flow waits for the daemon to realize a declaration. Generous:
/// the work is a real clone plus a real `git worktree add`, queued on the root's lane
/// behind whatever the reconcile pass is already doing.
const REALIZE_BUDGET: Duration = Duration::from_secs(30);

const SLUG: &str = "o/r";

/// What one `grove …` invocation produced.
struct Run {
    code: i32,
    stderr: String,
    stdout: String,
}

impl Run {
    /// Succeeded, and said every `needle` on stdout.
    #[track_caller]
    fn passes(&self, needles: &[&str]) {
        assert_eq!(
            self.code, 0,
            "expected success\n--- stdout ---\n{}\n--- stderr ---\n{}",
            self.stdout, self.stderr
        );
        for needle in needles {
            assert!(
                self.stdout.contains(needle),
                "stdout missing {needle:?}\n--- stdout ---\n{}",
                self.stdout
            );
        }
    }
}

/// A `grove serve` child, killed when the test's binding goes out of scope — including
/// on a panic, so a failed assertion never strands a daemon holding a socket.
struct Serving {
    child: Child,
    #[expect(
        dead_code,
        reason = "held so the drain thread's sink outlives the child; read only when \
                  a boot failure needs explaining"
    )]
    log: Arc<Mutex<Vec<String>>>,
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.child.kill().unwrap_or_default();
        drop(self.child.wait());
    }
}

/// Move the fixture source one commit ahead of everything cloned from it, so a sync
/// has something to fast-forward onto. Inside the test's own scratch, so it touches
/// nothing else.
fn ahead(src: &str) {
    let src = Path::new(src);
    fs::write(src.join("AHEAD.md"), "ahead").unwrap();
    let id = ["-c", "user.email=t@grove", "-c", "user.name=grove"];
    testfix::git(src, &[&id[..], &["add", "."]].concat());
    testfix::git(src, &[&id[..], &["commit", "-q", "-m", "ahead"]].concat());
}

fn code_dir(home: &Path) -> PathBuf {
    roots::code_dir(home, SLUG)
}

/// Run the real binary with `home`, and so against the daemon on its socket.
fn grove(home: &Path, args: &[&str]) -> Run {
    let mut cmd = Command::new(grove_bin());
    let _: &mut Command = cmd
        .args(args)
        .env("GROVE_HOME", home)
        // The watch is opportunistic coverage for hand-edits; the CLI's nudge is the
        // reliable path and the one under test. Leaving it on would let an autonomous
        // convergence pass, rather than the command, be what realized a declaration.
        .env("GROVE_MANIFEST_FS_WATCH", "0");
    hermetic_roots(&mut cmd, home);
    let out = cmd.output().expect("the grove binary runs");
    Run {
        code: out.status.code().unwrap_or(-1),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
    }
}

/// Point a child's `HOME` inside the scratch the workspace home was laid inside, so
/// nothing it resolves off `HOME` lands in the operator's own — derived from the one
/// path every helper here already takes, rather than threaded through this file's
/// every call site.
fn hermetic_roots(cmd: &mut Command, home: &Path) {
    let _: &mut Command = cmd.env(
        "HOME",
        home.parent().expect("the home lives inside the scratch"),
    );
}

/// A listener on `home`'s socket, its `run/` made owner-only as the daemon makes it.
fn listen(home: &Path) -> UnixListener {
    let socket = grove_ops::socket(home);
    let run = socket.parent().unwrap();
    fs::create_dir_all(run).unwrap();
    fs::set_permissions(run, fs::Permissions::from_mode(0o700)).unwrap();
    UnixListener::bind(socket).unwrap()
}

/// A home directory and a local fixture repo to clone from, both inside one scratch
/// that reclaims them together.
fn scratch(tmp: &TempDir) -> (PathBuf, String) {
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    // The slug `clone add` derives is the source's last two path segments.
    let src = tmp.path().join("src/o/r");
    testfix::fixture_repo(&src);
    (home, src.to_str().unwrap().to_owned())
}

/// Start `grove serve` on `home`, then wait until its first roots read has moved
/// health off `booting`.
///
/// stderr is drained on a thread for the child's whole life: a daemon whose log pipe
/// fills blocks in `write`, and a test that stopped reading would wedge the very
/// thing it is driving.
fn serve(home: &Path) -> Serving {
    let mut cmd = Command::new(grove_bin());
    let _: &mut Command = cmd
        .arg("serve")
        .env("GROVE_HOME", home)
        .env("GROVE_MANIFEST_FS_WATCH", "0")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    hermetic_roots(&mut cmd, home);
    let mut child = cmd.spawn().expect("the grove binary runs");

    let stderr = child.stderr.take().expect("stderr is piped");
    let log = Arc::new(Mutex::new(Vec::new()));
    drop(thread::spawn({
        let log = Arc::clone(&log);
        move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                log.lock().unwrap().push(line);
            }
        }
    }));
    until("answered ready", || grove(home, &["ok"]).code == 0);
    Serving { child, log }
}

/// Poll `done` until it holds or the budget runs out, off the clock seam.
#[track_caller]
fn until(what: &str, done: impl Fn() -> bool) {
    let clock = SystemClock;
    let deadline = clock.deadline(REALIZE_BUDGET);
    while !done() {
        assert!(
            !deadline.expired(&clock),
            "the daemon never {what} inside {}s",
            REALIZE_BUDGET.as_secs()
        );
        thread::sleep(POLL);
    }
}

fn manifest(home: &Path) -> String {
    fs::read_to_string(home.join("manifest.toml")).unwrap_or_default()
}

/// The whole served lifecycle through the real binary: declare → the daemon realizes →
/// read it back → doctor → remove → remove → stop.
///
/// Every mutating step here proves the *delegating* arm of the single-realizer gate:
/// the CLI writes the manifest and nudges, and the directory appears because the
/// daemon put it there.
#[test]
fn slow_the_served_flow_drives_a_real_daemon() {
    let tmp = TempDir::new().unwrap();
    let (home, src) = scratch(&tmp);
    let _daemon = serve(&home);
    let trunk_dir = || roots::trunk_dir(&home, SLUG);

    grove(&home, &["ok"]).passes(&["grove server:"]);

    // clone add — declared here, cloned there.
    grove(&home, &["clone", "add", &src]).passes(&["grove server is realizing it"]);
    assert!(manifest(&home).contains(r#"[roots."o/r"]"#), "declared");
    until("cloned the root", || trunk_dir().is_dir());

    // tree add — same shape, one level down. The name is the branch with `/` folded.
    grove(&home, &["tree", "add", SLUG, BRANCH, "--base", "main"])
        .passes(&["grove server is creating it"]);
    until("created the worktree", || {
        code_dir(&home).join(NAME).is_dir()
    });

    // tree list against a running daemon reports what only the daemon knows — the
    // engine status and the pool level — beside the worktrees.
    grove(&home, &["tree", "list", SLUG]).passes(&["root o/r:", "pool 0/0", NAME]);

    grove(&home, &["doctor", SLUG]).passes(&["check "]);

    // sync — the one delegating command that is *not* synchronous. It exits on the
    // ack, so the trunk is still where it was; the daemon's engine moves it, and the
    // wait below is exactly what an operator does with `grove tree list`.
    ahead(&src);
    grove(&home, &["sync", SLUG]).passes(&["sync accepted for o/r"]);
    until("fast-forwarded the trunk", || {
        trunk_dir().join("AHEAD.md").is_file()
    });

    // The destructive pair, both synchronous through the daemon: by the time the
    // command has exited, the daemon has already done the work on the root's lane.
    grove(&home, &["tree", "remove", SLUG, NAME]).passes(&["grove server is deleting it"]);
    assert!(!code_dir(&home).join(NAME).exists(), "the worktree is gone");

    grove(&home, &["clone", "remove", SLUG]).passes(&["grove server is deleting it"]);
    assert!(!code_dir(&home).exists(), "the checkouts are gone");
    assert!(
        !roots::root_dir(&home, SLUG).exists(),
        "and so is everything grove owned for the root"
    );
    assert!(!manifest(&home).contains(r#"[roots."o/r"]"#), "undeclared");

    // `off` with no pid file is the served-mode drain: identify the listener as grove,
    // POST the shutdown, wait for the socket to close.
    grove(&home, &["off"]).passes(&["grove server stopped"]);
    assert_eq!(
        grove(&home, &["ok"]).code,
        4,
        "a stopped daemon is exit 4, the code every script branches on"
    );
}

/// The same lifecycle with nothing listening: the CLI is the realizer, so every effect
/// is on disk the moment each command returns.
#[test]
fn slow_the_offline_flow_realizes_in_process() {
    let tmp = TempDir::new().unwrap();
    let (home, src) = scratch(&tmp);
    // No daemon, so no socket under the home: `reachable` reads Offline.
    assert_eq!(grove(&home, &["ok"]).code, 4, "no daemon is exit 4");

    grove(&home, &["clone", "add", &src]).passes(&["cloned  o/r"]);
    // through the layout helpers rather than by hand — an e2e test that spelled either
    // would pin the layout twice
    assert!(roots::bare_dir(&home, SLUG).is_dir(), "the bare is here");
    assert!(roots::trunk_dir(&home, SLUG).is_dir(), "and the trunk");

    grove(&home, &["tree", "add", SLUG, BRANCH, "--base", "main"]).passes(&["created worktree"]);
    assert!(code_dir(&home).join(NAME).is_dir(), "realized in-process");

    grove(&home, &["tree", "list", SLUG]).passes(&[NAME, BRANCH]);

    // `--verbose` adds grove's own directory for this root; the default listing does
    // not, which is the whole point of the flag.
    let root = roots::root_dir(&home, SLUG).display().to_string();
    assert!(!grove(&home, &["tree", "list", SLUG]).stdout.contains(&root));
    grove(&home, &["tree", "list", SLUG, "--verbose"]).passes(&[root.as_str()]);

    // The workspace file is the editor's view of the same join, written on demand —
    // and once it exists, a `tree` mutation says it has gone stale.
    grove(&home, &["workspace"]).passes(&["grove.code-workspace"]);
    let workspace = fs::read_to_string(home.join("grove.code-workspace")).unwrap();
    assert!(workspace.contains("o/r · main"), "{workspace}");
    assert!(
        workspace.contains(&code_dir(&home).join(NAME).display().to_string()),
        "{workspace}"
    );

    // Doctor offline runs the same share pass plus the plumbing checks, and derives
    // the one status a filesystem can support.
    grove(&home, &["doctor", SLUG]).passes(&["check manifest: 1 ok"]);

    // sync offline: this process is the realizer, so the fetch has already happened by
    // the time the command exits — and the report the delegating arm cannot give is
    // printed instead of an ack.
    ahead(&src);
    grove(&home, &["sync", SLUG]).passes(&["synced o/r: fetched, trunk updated", "  tip "]);
    assert!(roots::trunk_dir(&home, SLUG).join("AHEAD.md").is_file());

    // `apply` never delegates, so it is the same command in both worlds — here it is
    // a no-op over an already-realized home, which must still be exit 0.
    grove(&home, &["apply"]).passes(&["present o/r"]);

    grove(&home, &["tree", "remove", SLUG, NAME]).passes(&[
        "removed worktree",
        "workspace file is stale: run grove workspace",
    ]);
    assert!(!code_dir(&home).join(NAME).exists());

    grove(&home, &["clone", "remove", SLUG]).passes(&["removed o/r"]);
    assert!(!code_dir(&home).exists());
    assert!(!roots::root_dir(&home, SLUG).exists());
    assert!(!manifest(&home).contains(r#"[roots."o/r"]"#), "undeclared");

    // And the exit codes an operator reads. Listing a root that is not there is not an
    // error — a read of nothing is an empty list — while creating a worktree under one
    // cannot work.
    grove(&home, &["tree", "list", "o/nope"]).passes(&["no worktrees for o/nope"]);
    assert_eq!(grove(&home, &["tree", "add", "o/nope", "x"]).code, 1);
    // Removing what was never declared is exit 3 and deletes nothing — `<home>/code/
    // <slug>` is a real directory whether or not grove put it there, and the offline
    // arm used to `remove_dir_all` any valid-shaped slug and report success.
    let stranger = home.join("code/mine/notes");
    fs::create_dir_all(&stranger).unwrap();
    fs::write(stranger.join("IMPORTANT.txt"), "not grove's").unwrap();
    assert_eq!(grove(&home, &["clone", "remove", "mine/notes"]).code, 3);
    assert!(stranger.join("IMPORTANT.txt").exists(), "nothing deleted");
    assert_eq!(grove(&home, &["tree", "remove", "o/nope", "x"]).code, 3);
    grove(&home, &["version"]).passes(&["grove 0."]);
}

/// The daemon's own startup refusal is a daemon failure: a `run/` others can enter
/// never gets a socket, and `grove serve` exits 4 saying why.
#[test]
fn serve_refuses_a_run_dir_open_to_others_at_exit_4() {
    let tmp = TempDir::new().unwrap();
    let (home, _) = scratch(&tmp);
    let run_dir = home.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let run = grove(&home, &["serve"]);
    assert_eq!(run.code, 4, "{}", run.stderr);
    assert!(run.stderr.contains("mode 0700"), "{}", run.stderr);
}

/// The socket's whole lifecycle against the built binary: served from an owner-only
/// `run/`, a second instance refused at exit 4 while the first keeps answering, the
/// socket file a kill leaves behind replaced by the next start, and a drained daemon
/// taking its socket with it.
#[test]
fn slow_the_socket_is_single_instance_and_recovers_after_a_kill() {
    let tmp = TempDir::new().unwrap();
    let (home, _) = scratch(&tmp);
    let socket = grove_ops::socket(&home);
    let mut first = serve(&home);
    let mode = fs::metadata(socket.parent().unwrap())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700, "run/ is owner-only");

    let second = grove(&home, &["serve"]);
    assert_eq!(second.code, 4, "{}", second.stderr);
    assert!(
        second.stderr.contains("another grove server"),
        "{}",
        second.stderr
    );
    grove(&home, &["ok"]).passes(&["grove server: ready"]);

    // a kill skips the drain: the socket file stays, and nothing answers on it
    first.child.kill().unwrap();
    drop(first.child.wait());
    assert!(socket.exists() && UnixStream::connect(&socket).is_err());
    assert_eq!(grove(&home, &["ok"]).code, 4, "a stale socket is no daemon");

    let _again = serve(&home);
    grove(&home, &["off"]).passes(&["grove server stopped"]);
    assert!(!socket.exists(), "a drained daemon unlinks its socket");
}

/// Every stop signal runs the shutdown route's drain and exits 0, and the daemon's own
/// log holds both ends: the start line with its pid, the exit line naming the signal.
#[test]
fn every_stop_signal_drains_and_exits_0_with_an_exit_line() {
    use nix::sys::signal::Signal::{SIGHUP, SIGINT, SIGTERM};
    for (stop, name) in [(SIGTERM, "SIGTERM"), (SIGINT, "SIGINT"), (SIGHUP, "SIGHUP")] {
        let tmp = TempDir::new().unwrap();
        let (home, _) = scratch(&tmp);
        let mut daemon = serve(&home);
        let pid = daemon.child.id();
        signal::kill(Pid::from_raw(pid.cast_signed()), stop).unwrap();
        assert!(daemon.child.wait().unwrap().success(), "{name}");
        let log = fs::read_to_string(home.join("serve.log")).unwrap();
        assert!(log.contains(&format!("pid={pid}")), "{log}");
        assert!(
            log.contains(&format!("grove server stopped reason={name}")),
            "{log}"
        );
    }
}

/// A daemon of another version is reported on stderr, with the fix, and the command
/// still does its work.
#[test]
fn a_daemon_of_another_version_is_named_with_the_fix() {
    let tmp = TempDir::new().unwrap();
    let (home, _) = scratch(&tmp);
    let listener = listen(&home);
    drop(thread::spawn(move || {
        let body = r#"{"ok":true,"data":{"status":"ready","version":"0.0.0-skew","home":"/x"}}"#;
        for mut stream in listener.incoming().flatten() {
            drop(stream.read(&mut [0u8; 1024]));
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
            stream
                .write_all(format!("{head}{body}").as_bytes())
                .unwrap_or_default();
        }
    }));
    let run = grove(&home, &["ok"]);
    run.passes(&["(v0.0.0-skew)"]);
    assert!(
        run.stderr
            .contains("is 0.0.0-skew; restart it: `grove reboot`\n"),
        "{}",
        run.stderr
    );
}

/// A daemon that answers the probe and then hangs up mid-snapshot is a transport
/// failure, which `tree list` answers from the disk without a word on stderr — only a
/// daemon that answered and could not be understood is worth saying so.
#[test]
fn a_daemon_hanging_up_mid_snapshot_lists_from_disk_silently() {
    let tmp = TempDir::new().unwrap();
    let (home, _) = scratch(&tmp);
    let listener = listen(&home);
    drop(thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            drop(stream.read(&mut [0u8; 1024]));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 99\r\n\r\n{")
                .unwrap_or_default();
        }
    }));
    let run = grove(&home, &["tree", "list", SLUG]);
    run.passes(&["no worktrees for o/r"]);
    assert_eq!(run.stderr, "");
}

/// A root whose remote will not clone fails the apply: exit 1, and the failure on
/// stderr, the half an operator pipes somewhere else.
#[test]
fn an_unclonable_root_fails_the_apply() {
    let tmp = TempDir::new().unwrap();
    let (home, src) = scratch(&tmp);
    let toml = format!("[roots.\"{SLUG}\"]\nurl = \"{src}/missing\"\n");
    fs::write(home.join("manifest.toml"), toml).unwrap();
    let run = grove(&home, &["apply"]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert!(run.stderr.contains("failed  o/r: "), "{}", run.stderr);
}
