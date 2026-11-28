//! Local daemon custody: `on` / `off` / `reboot`.
//!
//! [`ServerControl`] launches the daemon as a detached child, tracks it by PID file
//! under `GROVE_HOME`, and stops it gracefully (drain over the API, then signal).
//! The CLI is not itself a daemon — this type *controls* one. Since v2 ships a
//! single executable, the thing it launches is the grove binary itself: the launcher
//! contract is `<this binary> serve`. Under launchd the server agent `grove setup`
//! writes runs `~/.local/bin/grove serve` instead, and `off`/`reboot` hand that
//! process to launchctl rather than racing `KeepAlive`'s respawn.
//!
//! Every external dependency is held as data (paths, bind, timeouts, the [`Clock`],
//! the server [`Interface`]), so tests construct the struct with fakes — no env
//! reads, no globals, parallel-safe.

use std::env;
use std::fmt;
use std::fs;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs as _};
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use grove_ops::clock::{Clock, SystemClock};
use nix::errno::Errno;
use nix::sys::signal::{self, Signal};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};

use crate::api::ApiClient;
use crate::error::CliError;
use crate::setup::{SERVER, bootout, gui};
// Custody's budgets live with every other budget the CLI spends — see
// [`crate::timeouts`] for why they are one module rather than literals at the sites
// that spend them.
use crate::timeouts::{
    CUSTODY_PROBE as PROBE_TIMEOUT, KILL as KILL_TIMEOUT, POLL_INTERVAL, READY as READY_TIMEOUT,
    STOP_GRACE,
};

/// How [`ServerControl`] talks to the daemon it manages. Production speaks `Http`
/// (readiness via `GET /api/health`, graceful stop via `POST /api/daemon/shutdown`);
/// tests use `Tcp` against a fake child, probing only that the port is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Interface {
    Http,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "constructed only in tests; production always speaks Http"
        )
    )]
    Tcp,
}

/// What a candidate pid *is*, beyond bare liveness — so a recycled pid (the same
/// number reassigned to an unrelated process) reads as stale rather than as our
/// daemon still running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PidState {
    /// Alive and ours to inspect; carries its start-time identity token (`None`
    /// when the platform probe is unavailable — then only liveness is known).
    Alive(Option<u64>),
    /// No such process (`ESRCH`) — the pid file is stale.
    Dead,
    /// Alive but owned by another user (`EPERM`): running, not inspectable. The
    /// pid file must NOT be cleared — a live process still holds the port.
    Foreign,
}

/// Probe a pid: liveness (via `kill(pid, 0)`) plus, when it's alive and ours, a
/// start-time identity token so a recycled pid is detected. Seam: a field on
/// [`ServerControl`], so tests inject `Dead`/`Alive`/`Foreign` without a real
/// process.
type PidProbe = fn(Pid) -> PidState;

/// Controls the local grove daemon: start, stop, restart.
pub struct ServerControl {
    /// The server agent's launchd target (`gui/<uid>/dev.gigantic.grove`); `None` in
    /// tests, so none can reach the operator's own agent.
    agent: Option<String>,
    bind: SocketAddr,
    clock: Arc<dyn Clock>,
    home: PathBuf,
    interface: Interface,
    kill_timeout: Duration,
    pid_probe: PidProbe,
    ready_timeout: Duration,
    server_args: Vec<String>,
    server_program: fn() -> PathBuf,
    stop_grace: Duration,
}

impl fmt::Debug for ServerControl {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerControl")
            .field("agent", &self.agent)
            .field("bind", &self.bind)
            .field("home", &self.home)
            .field("interface", &self.interface)
            .finish_non_exhaustive()
    }
}

impl ServerControl {
    /// An `ApiClient` bound to this server's address with the probe budget — the
    /// one place the readiness/identity HTTP policy (timeout, proxy) is set.
    fn api_client(&self) -> ApiClient {
        ApiClient::at(self.bind, PROBE_TIMEOUT).for_home(&self.home)
    }

    /// Block until `pid` is gone or `timeout` elapses. Returns `true` if it exited.
    fn await_exit(&self, pid: Pid, timeout: Duration) -> bool {
        self.poll_until(timeout, || self.has_exited(pid))
    }

    /// Block until the bind port stops accepting connections or `timeout` elapses.
    /// Returns `true` once the port is closed (the pid-less drain finished).
    fn await_port_closed(&self, timeout: Duration) -> bool {
        self.poll_until(timeout, || !self.port_open())
    }

    /// Poll until *our* child reports ready, or the timeout elapses. Readiness
    /// means the spawned `child` is still alive AND health answers 2xx: a child
    /// that dies on spawn (e.g. `EADDRINUSE` because another server already holds
    /// the bind) must not read as success off that other server's 200. The child
    /// is checked first each round so a foreign 200 can't win a race against the
    /// death we're about to observe.
    // ※ cli-health-poll
    fn await_ready(&self, child: Pid) -> Result<(), CliError> {
        let deadline = self.clock.deadline(self.ready_timeout);
        loop {
            if self.has_exited(child) {
                fs::remove_file(self.pid_path()).unwrap_or_default();
                return Err(CliError::Daemon(format!(
                    "grove server process exited immediately; check logs at {} \
                     (another process may already be bound at {})",
                    self.log_path().display(),
                    self.bind
                )));
            }
            if self.is_ready() {
                return Ok(());
            }
            if deadline.expired(&*self.clock) {
                return Err(CliError::Daemon(format!(
                    "server did not become ready at {} within {:?}; check logs at {}",
                    self.bind,
                    self.ready_timeout,
                    self.log_path().display()
                )));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Re-verify identity, then signal `pid` and wait up to `timeout` for it to
    /// exit. Returns whether the daemon is gone. A pid that was recycled inside
    /// the grace window (Alive under a start time that no longer matches the one
    /// we recorded) is NOT ours — report it gone WITHOUT signalling the stranger.
    fn escalate(
        &self,
        pid: Pid,
        recorded_start: Option<u64>,
        sig: Signal,
        timeout: Duration,
    ) -> bool {
        if self.pid_recycled(pid, recorded_start) {
            return true; // our server already exited; an unrelated process holds the pid
        }
        signal::kill(pid, sig).unwrap_or_default();
        self.await_exit(pid, timeout)
    }

    /// Resolve from the environment: `GROVE_HOME` (→ `~/.grove`) and `GROVE_BIND`
    /// (→ `127.0.0.1:7777`). An unparseable `GROVE_BIND` is a loud error, never a
    /// silent default — otherwise `on`/`off` would target one address while the API
    /// client talks to another.
    #[inline]
    pub fn from_env() -> Result<Self, CliError> {
        let home = grove_ops::home();
        let bind = resolve_bind(env::var("GROVE_BIND").ok())?;
        Ok(Self {
            agent: Some(format!("{}/{}", gui(), SERVER)),
            bind,
            clock: Arc::new(SystemClock),
            home,
            interface: Interface::Http,
            kill_timeout: KILL_TIMEOUT,
            pid_probe: probe_pid,
            ready_timeout: READY_TIMEOUT,
            server_args: vec!["serve".to_owned()],
            server_program: || env::current_exe().unwrap_or_default(),
            stop_grace: STOP_GRACE,
        })
    }

    /// Whether `pid` is gone. Reaps first: a fake child under the test process
    /// becomes a zombie on kill and would otherwise answer `kill(0)` alive
    /// forever; `waitpid(WNOHANG)` reaps it and reports exit. Production's daemon
    /// is reparented to init (`waitpid` → `ECHILD`), so we fall back to the pid
    /// probe there.
    fn has_exited(&self, pid: Pid) -> bool {
        match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => false,
            Ok(_) => true, // exited/signaled — reaped, gone
            Err(_) => matches!((self.pid_probe)(pid), PidState::Dead),
        }
    }

    /// Whether the listener on the bind port is a grove server: `/api/health`
    /// answers the grove envelope (a JSON object carrying `ok`) at ANY status —
    /// a draining server 503s but still speaks it. Gates the pid-less drain so
    /// `off` never POSTs a shutdown at, or waits on, an unrelated service that
    /// happens to hold the bind. `Tcp` (tests) has no body to inspect, so it
    /// conservatively reads as grove.
    fn identifies_as_grove(&self) -> bool {
        if self.interface != Interface::Http {
            return true;
        }
        self.api_client().speaks_grove()
    }

    /// One readiness probe. `Http` means a real grove daemon — `GET /api/health`
    /// must return 2xx (the boot state is `ready`), so we never report ready on a
    /// merely-open socket. `Tcp` (tests) just checks the port accepts a connection.
    fn is_ready(&self) -> bool {
        match self.interface {
            Interface::Http => self.api_client().health_ok(),
            Interface::Tcp => TcpStream::connect_timeout(&self.bind, PROBE_TIMEOUT).is_ok(),
        }
    }

    /// Launch the detached child and record its real pid. Returns the child pid so
    /// [`on`](Self::on) can gate readiness on our own child staying alive. The caller
    /// holds the start lock and clears the pid file on error. No stdio: the daemon
    /// writes its own log.
    fn launch(&self, mut cmd: Command) -> Result<Pid, CliError> {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0) // detach from the CLI's process group
            .spawn()
            .map_err(|error| CliError::Daemon(format!("spawn server: {error}")))?;

        // Record pid + start-time identity so a later recycled pid reads as stale.
        // `<pid>\nv2:<start>\n`; a bare `<pid>` (no probe) stays liveness-only.
        // The `v2:` prefix versions the token DERIVATION: a reader that finds a
        // token in another format (a pre-v2 file, or a future v3) must treat the
        // identity as unverifiable — liveness-only — never as stale, or a
        // derivation change would delete a live server's pid file at upgrade.
        let pid = Pid::from_raw(child.id().cast_signed());
        let contents = match (self.pid_probe)(pid) {
            PidState::Alive(Some(start)) => format!("{}\nv2:{start}\n", child.id()),
            PidState::Alive(None) | PidState::Dead | PidState::Foreign => child.id().to_string(),
        };
        fs::write(self.pid_path(), contents)
            .map_err(|error| CliError::Daemon(format!("write pid: {error}")))?;
        Ok(pid)
    }

    /// The server agent's target when launchd has it loaded for THIS home: the CLI may
    /// be pointed at another `GROVE_HOME` than the agent serves, and must not stop it.
    fn launchd(&self) -> Option<&str> {
        let target = self.agent.as_deref()?;
        let out = Command::new("launchctl")
            .args(["print", target])
            .output()
            .ok()?;
        let home = format!("GROVE_HOME => {}\n", self.home.display());
        (out.status.success() && String::from_utf8_lossy(&out.stdout).contains(&home))
            .then_some(target)
    }

    /// Acquire an exclusive advisory lock for the start critical section. Held
    /// for the lifetime of the returned handle (released on drop). `O_NOFOLLOW`
    /// refuses a symlinked lock path (no redirect into truncating another file).
    ///
    /// `O_CLOEXEC` is load-bearing, not hygiene. `flock` belongs to the open file
    /// *description*, which a spawned child inherits: without it, the daemon we are
    /// about to launch keeps this lock for its whole life, and the next `grove on`
    /// blocks forever on `flock` instead of reporting the conflict it can already
    /// see. (`rustix::fs::open` passes exactly the flags given — unlike `std`, which
    /// adds `O_CLOEXEC` for you.) Pinned by
    /// `a_second_on_conflicts_instead_of_blocking_on_the_leaked_lock`.
    fn lock_start(&self) -> Result<OwnedFd, CliError> {
        let lock = open(
            self.home.join("grove.lock"),
            OFlags::CLOEXEC | OFlags::CREATE | OFlags::WRONLY | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|error| CliError::Daemon(format!("open start lock: {error}")))?;
        flock(&lock, FlockOperation::LockExclusive)
            .map_err(|error| CliError::Daemon(format!("acquire start lock: {error}")))?;
        Ok(lock)
    }

    fn log_path(&self) -> PathBuf {
        self.home.join("serve.log")
    }

    /// Stop the daemon. First ask it to drain and stop itself over the API; if it
    /// hasn't exited within the grace period, escalate to SIGTERM, then SIGKILL.
    /// A daemon with no pid file — one managed by an external supervisor (served
    /// mode) — is drained over the API instead (see [`off_pidless`](Self::off_pidless)).
    #[inline]
    pub fn off(&self) -> Result<(), CliError> {
        if let Some(target) = self.launchd() {
            if !bootout(target) {
                return Err(CliError::Daemon(format!(
                    "launchctl bootout {target} failed"
                )));
            }
            println!("grove server stopped (booted out {target}; `grove setup` loads it again)");
            return Ok(());
        }
        let Some((pid, recorded_start)) = self.running_server() else {
            return self.off_pidless();
        };

        // Graceful: let the daemon drain in-flight work and exit on its own. Gated on
        // identity like the pid-less path — a pid file and the bind can disagree
        // (GROVE_BIND moved since `grove on`, or the daemon lost its listener and a
        // local service took the port), and `off` never POSTs a shutdown at a stranger.
        // A stranger also can't answer for our pid, so an unverified drain would mean
        // waiting out the full stop grace before signalling the process we do own.
        let drained = self.identifies_as_grove()
            && self.request_shutdown()
            && self.await_exit(pid, self.stop_grace);

        // Escalate SIGTERM → SIGKILL, honoring the final wait: if even SIGKILL
        // didn't take within the window, the process is still alive. Each step
        // re-verifies identity first — a pid recycled inside the grace window is
        // not ours and must not be signalled.
        let exited = drained
            || self.escalate(pid, recorded_start, Signal::SIGTERM, self.stop_grace)
            || self.escalate(pid, recorded_start, Signal::SIGKILL, self.kill_timeout);

        if !exited {
            // Leave the pid file in place so the operator can see what's still
            // bound and retry; exit nonzero carrying the pid.
            return Err(CliError::Daemon(format!(
                "grove server (pid {pid}) did not exit after SIGKILL; pid file left at {}",
                self.pid_path().display()
            )));
        }

        fs::remove_file(self.pid_path()).unwrap_or_default();
        if drained {
            println!("grove server stopped");
        } else {
            println!("grove server stopped (forced; in-flight requests may have been interrupted)");
        }
        Ok(())
    }

    /// Stop a daemon that answers on the bind port but has no pid file to signal —
    /// e.g. one a supervisor started in served mode. Nothing answering → not
    /// running (success). A listener that does not identify as a grove server →
    /// also not running (success): `off` stays a safe no-op when a stranger holds
    /// the bind. A grove listener → drain over the API and wait for the port to
    /// close. A refused/failed drain can't be escalated without a pid, so it's a
    /// [`CliError::Daemon`]: the operator must stop it through whatever
    /// supervises it.
    fn off_pidless(&self) -> Result<(), CliError> {
        if !self.port_open() {
            println!("grove server is not running");
            return Ok(());
        }
        if !self.identifies_as_grove() {
            println!(
                "grove server is not running (another process is listening at {})",
                self.url()
            );
            return Ok(());
        }
        if self.request_shutdown()
            && self.await_port_closed(self.stop_grace.saturating_add(self.kill_timeout))
        {
            println!("grove server stopped");
            return Ok(());
        }
        Err(CliError::Daemon(format!(
            "a grove server is bound at {} but has no pid file at {}; it cannot be \
             force-stopped — stop it through whatever supervises it",
            self.url(),
            self.pid_path().display()
        )))
    }

    /// Start the daemon. Errors with [`CliError::Conflict`] if already running.
    #[inline]
    pub fn on(&self) -> Result<(), CliError> {
        fs::create_dir_all(&self.home).map_err(|error| {
            CliError::Daemon(format!("create {}: {error}", self.home.display()))
        })?;

        // Resolve the launcher before locking, so a missing binary errors cheaply.
        let cmd = self.server_command()?;

        // Serialize the liveness-check → spawn → pid-write under an exclusive
        // lock, so two concurrent `grove on` can't both start a daemon. Released
        // before the readiness wait (a second `on` then sees the live pid).
        let child = {
            let _lock = self.lock_start()?;
            if let Some(pid) = self.running_pid() {
                return Err(CliError::Conflict(format!(
                    "server already running (pid {pid}) at {}",
                    self.url()
                )));
            }
            // No pid file, but the bind is already held (a supervisor-managed
            // grove, or another service): a spawn is doomed to EADDRINUSE — and
            // worse, the squatter's 200 could answer OUR readiness poll during
            // the child's boot window. Refuse up front instead. Http-only: under
            // the `Tcp` test seam the pre-bound listener IS the fake readiness.
            if self.interface == Interface::Http && self.port_open() {
                return Err(CliError::Conflict(format!(
                    "something is already listening at {} (no pid file — a \
                     supervisor-managed grove server or another service); \
                     refusing to start a second server",
                    self.url()
                )));
            }
            match self.launch(cmd) {
                Ok(child) => child,
                Err(error) => {
                    fs::remove_file(self.pid_path()).unwrap_or_default();
                    return Err(error);
                }
            }
        };

        // A readiness timeout leaves the (running) child + pid in place so the
        // operator can inspect logs / `grove off` it.
        self.await_ready(child)?;
        println!("grove server listening at {}", self.url());
        Ok(())
    }

    fn pid_path(&self) -> PathBuf {
        self.home.join("grove.pid")
    }

    /// Whether the recorded server pid is no longer ours: gone (`Dead`), or Alive
    /// under a start-time identity that no longer matches the recorded one (the
    /// pid was recycled). A `Foreign` or unverifiable (`None`) identity stays ours
    /// to signal. Clears the pid file when it detects a recycle/death.
    fn pid_recycled(&self, pid: Pid, recorded_start: Option<u64>) -> bool {
        match (self.pid_probe)(pid) {
            PidState::Dead => {
                fs::remove_file(self.pid_path()).unwrap_or_default();
                true
            }
            PidState::Alive(Some(cur)) if recorded_start.is_some_and(|rec| rec != cur) => {
                fs::remove_file(self.pid_path()).unwrap_or_default();
                true
            }
            PidState::Alive(_) | PidState::Foreign => false,
        }
    }

    /// The shared shape of every wait in this file: poll `done` until it holds or
    /// the budget runs out. The budget is a [`Deadline`](grove_ops::clock::Deadline)
    /// off the injected clock, never an inline wall-clock read — that is what makes
    /// a "30 s ready timeout" testable without waiting 30 seconds for it.
    fn poll_until(&self, timeout: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = self.clock.deadline(timeout);
        loop {
            if done() {
                return true;
            }
            if deadline.expired(&*self.clock) {
                return false;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Whether the bind port currently accepts a TCP connection — a pid-less
    /// liveness probe (is a server there at all?) and the drain-complete signal
    /// (has it stopped accepting?).
    fn port_open(&self) -> bool {
        TcpStream::connect_timeout(&self.bind, PROBE_TIMEOUT).is_ok()
    }

    /// Restart the daemon: stop (awaiting full exit) then start — or, for the server
    /// agent, hotswap's kick (one `kickstart -k`, or a reload from its plist under a managed
    /// launch constraint, which a kickstart after a binary change trips), whose SIGTERM
    /// drains before launchd starts it again.
    #[inline]
    pub fn reboot(&self) -> Result<(), CliError> {
        if let Some(target) = self.launchd() {
            let out = Command::new("sh")
                .args(["-c", hotswap::KICK, SERVER, &gui()])
                .output()
                .map_err(|error| CliError::Daemon(format!("kick {target}: {error}")))?;
            if !out.status.success() {
                // a failed reload leaves the agent booted out: say why, and how to load it
                let said = String::from_utf8_lossy(&out.stdout);
                return Err(CliError::Daemon(format!(
                    "kick {target} failed: {}; `grove setup` loads it again",
                    said.trim()
                )));
            }
            println!("grove server restarting under launchd ({target})");
            return Ok(());
        }
        self.off()?;
        self.on()
    }

    /// Ask the daemon to drain and stop itself. Returns `true` only when the
    /// shutdown request was accepted (so the caller can wait for a clean exit);
    /// `Tcp` interface (tests) and any transport error fall straight through to
    /// signalling.
    fn request_shutdown(&self) -> bool {
        self.interface == Interface::Http && self.api_client().request_shutdown()
    }

    /// The live server PID, if the PID file names a running process *with the
    /// recorded identity*. Clears the file when the pid is gone (`ESRCH`) or has
    /// been recycled (start-time mismatch); a live-but-foreign pid (`EPERM`) is
    /// reported running and its file preserved.
    #[inline]
    #[must_use]
    pub fn running_pid(&self) -> Option<Pid> {
        self.running_server().map(|(pid, _)| pid)
    }

    /// Resolve the running server as `(pid, recorded_start)` — the pid plus its
    /// recorded `v2:` start-time identity token (`None` for a legacy/absent/foreign
    /// token). Same staleness handling as [`running_pid`](Self::running_pid); `off`
    /// carries the recorded start so each escalation signal can re-verify identity.
    fn running_server(&self) -> Option<(Pid, Option<u64>)> {
        let raw = fs::read_to_string(self.pid_path()).ok()?;
        let mut lines = raw.lines();
        let pid = Pid::from_raw(lines.next()?.trim().parse::<i32>().ok()?);
        // Only a `v2:` token participates in the identity comparison. Any other
        // shape (absent, pre-v2 legacy, future format) leaves `recorded_start`
        // None ⇒ liveness-only below — a live process is never read as stale
        // because the token DERIVATION changed underneath it.
        let recorded_start = lines
            .next()
            .and_then(|line| line.trim().strip_prefix("v2:"))
            .and_then(|token| token.parse::<u64>().ok());

        match (self.pid_probe)(pid) {
            PidState::Dead => {
                fs::remove_file(self.pid_path()).unwrap_or_default();
                None
            }
            // Alive but not ours to inspect — never clear a file a live process holds.
            PidState::Foreign => Some((pid, recorded_start)),
            PidState::Alive(current_start) => {
                // A recorded identity that no longer matches ⇒ the pid was recycled.
                match (recorded_start, current_start) {
                    (Some(rec), Some(cur)) if rec != cur => {
                        fs::remove_file(self.pid_path()).unwrap_or_default();
                        None
                    }
                    _ => Some((pid, recorded_start)),
                }
            }
        }
    }

    /// The command that launches the daemon. Seam: the program/args are fields, so
    /// tests inject a fake. Production runs `<this binary> serve`.
    fn server_command(&self) -> Result<Command, CliError> {
        let program = (self.server_program)();
        if !program.exists() {
            return Err(CliError::Daemon(format!(
                "no grove binary to launch at {}",
                program.display()
            )));
        }
        let mut cmd = Command::new(&program);
        // Hand the child the RESOLVED bind and home this CLI decided on. The CLI
        // accepts a hostname (`localhost:7777`, resolved above) but the daemon binds
        // only literal IPs, and a child that inherited a *different* `GROVE_HOME`
        // would realize a different manifest than the one the operator is looking at.
        let _: &mut Command = cmd
            .args(&self.server_args)
            .env("GROVE_BIND", self.bind.to_string())
            .env("GROVE_HOME", &self.home);
        Ok(cmd)
    }

    fn url(&self) -> String {
        format!("http://{}", self.bind)
    }
}

/// Resolve `GROVE_BIND` to a socket address. A literal `host:port` parses
/// directly; anything else (e.g. `localhost:8080`) goes through name resolution
/// so the CLI and the API client agree on the target. An absent value is the
/// default; an unresolvable one is an error — a silent fallback to the default
/// would send `on`/`off` to a different address than the API client uses.
///
/// Note the asymmetry with the daemon's own [`grove_daemon::parse_bind`], which
/// refuses a hostname outright: the daemon decides what to *expose* and must not
/// let a resolver choose that; the CLI only has to reach whatever is listening.
pub fn resolve_bind(raw: Option<String>) -> Result<SocketAddr, CliError> {
    let Some(raw) = raw else {
        return Ok(grove_daemon::DEFAULT_BIND);
    };
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    raw.to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
        .ok_or_else(|| {
            CliError::Daemon(format!(
                "GROVE_BIND {raw:?} is not a valid socket address or resolvable host:port"
            ))
        })
}

/// Probe a pid's liveness + identity (see [`PidState`]). `EPERM` means a live
/// process owned by another user — reported `Foreign`, never `Dead`, so its pid
/// file is preserved. Any other `kill` error is treated as gone.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the production pid probe, installed once as a fn-pointer seam; the tests give it more callers"
    )
)]
fn probe_pid(pid: Pid) -> PidState {
    match signal::kill(pid, None) {
        Ok(()) => PidState::Alive(process_start_time(pid)),
        Err(Errno::EPERM) => PidState::Foreign,
        Err(_) => PidState::Dead,
    }
}

/// A pid's start time as an opaque identity token — stable for the life of the
/// process, distinct across a recycled pid. `None` when the platform probe is
/// unavailable, in which case identity can't be verified (liveness only).
#[cfg(target_os = "linux")]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "`probe_pid`'s one identity read; the tests give it its second caller"
    )
)]
fn process_start_time(pid: Pid) -> Option<u64> {
    // /proc/<pid>/stat field 22 (starttime), in clock ticks since boot. `comm`
    // (field 2) may contain spaces and ')', so split after the final ')'.
    let stat = fs::read_to_string(format!("/proc/{}/stat", pid.as_raw())).ok()?;
    let after = stat.rsplit_once(')')?.1;
    after.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// Darwin: no `/proc`, and the `sysctl` FFI would need `unsafe` (forbidden
/// workspace-wide), so read the kernel-reported start time via `ps`. `lstart` is
/// an absolute, per-process-stable timestamp — a recycled pid started later
/// yields a different string — hashed to the token with FNV-1a, NOT
/// `DefaultHasher`: the token is written by one binary and compared by a
/// *different* binary after an upgrade, and `DefaultHasher`'s algorithm is
/// documented as unstable across Rust releases (a rustc bump would read every
/// live server as recycled). FNV-1a is fixed by its constants.
#[cfg(target_os = "macos")]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "`probe_pid`'s one identity read; the tests give it its second caller"
    )
)]
fn process_start_time(pid: Pid) -> Option<u64> {
    let out = ps_start_command(pid).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let text = text.trim();
    // FNV-1a, 64-bit: build-stable by construction (offset basis and prime are the spec);
    // not for security, only a cheap deterministic fingerprint of `lstart`
    (!text.is_empty()).then(|| {
        text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "`probe_pid`'s one identity read; the tests give it its second caller"
    )
)]
fn process_start_time(_pid: Pid) -> Option<u64> {
    None
}

/// The `ps` invocation behind [`process_start_time`], with `LC_ALL`/`TZ` pinned.
/// The token is written by `grove on` and re-read by a *later, separate* CLI
/// process (`off`, the `up` bounce, the `on` conflict check); `lstart`'s string
/// is locale- and timezone-dependent, so without pinning a server started under
/// one `LC_TIME`/`TZ` (e.g. a launchd boot in `C`) would hash differently when
/// read from a localized Terminal — the same live pid would look recycled and
/// its pid file would be wrongly deleted. Forcing a canonical `C`/`UTC` on both
/// writer and reader makes the string deterministic.
#[cfg(target_os = "macos")]
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "`process_start_time`'s one `ps` call; the tests give it its second caller"
    )
)]
fn ps_start_command(pid: Pid) -> Command {
    let mut cmd = Command::new("/bin/ps");
    let _: &mut Command = cmd
        .args(["-o", "lstart=", "-p", &pid.as_raw().to_string()])
        .env("LC_ALL", "C")
        .env("TZ", "UTC");
    cmd
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::process;
    use std::sync::Mutex;

    use grove_ops::clock::TestClock;
    use tempfile::TempDir;

    use super::*;

    /// SIGKILLs a spawned fake child on drop, so a failing assert never leaks it.
    struct KillGuard(Option<Pid>);

    impl Drop for KillGuard {
        fn drop(&mut self) {
            if let Some(pid) = self.0 {
                signal::kill(pid, Signal::SIGKILL).unwrap_or_default();
            }
        }
    }

    /// A `ServerControl` wired to a temp home + a fake long-lived child + short
    /// timeouts. `/bin/sleep` is the fake server (POSIX; unix-only target). The
    /// `Tcp` interface probes the port directly — no HTTP server to stand up.
    ///
    /// The clock is the real one: these ladders poll a *live* process, so a frozen
    /// clock would spin forever rather than fail fast. The seam is exercised on its
    /// own in `a_ready_deadline_expires_on_the_injected_clock`.
    fn control(home: &TempDir, bind: SocketAddr) -> ServerControl {
        ServerControl {
            agent: None,
            bind,
            clock: Arc::new(SystemClock),
            home: home.path().to_path_buf(),
            interface: Interface::Tcp,
            kill_timeout: Duration::from_millis(50),
            pid_probe: probe_pid,
            ready_timeout: Duration::from_secs(2),
            server_args: vec!["600".to_owned()],
            server_program: || PathBuf::from("/bin/sleep"),
            // Short: `off` reaps the fake child (a child of the test process) via
            // waitpid, so a kill is observed promptly and these rarely run their
            // full duration.
            stop_grace: Duration::from_millis(50),
        }
    }

    /// An ephemeral port with nothing listening (listener bound then dropped).
    fn closed_port() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    /// A stranger on the bind: answers every request `200 OK` with `body`, and keeps
    /// each request it read so the test asserts in its own thread — a panic in the
    /// listener's fails no test.
    fn stranger(body: &'static str) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        drop(thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0u8; 1024];
                let read = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]).into_owned();
                seen.lock().unwrap().push(request);
                let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
                stream
                    .write_all(format!("{head}{body}").as_bytes())
                    .unwrap_or_default();
            }
        }));
        (addr, requests)
    }

    /// Whether `off` probed the stranger's health and never sent it a shutdown POST.
    fn probed_never_posted(requests: &Mutex<Vec<String>>) -> bool {
        let requests = requests.lock().unwrap();
        requests
            .iter()
            .any(|request| request.starts_with("GET /api/health"))
            && !requests.iter().any(|request| request.starts_with("POST"))
    }

    #[test]
    fn http_interface_reports_ready_on_200() {
        let home = TempDir::new().unwrap();
        // A throwaway HTTP server that answers the next request with `200 OK` — the
        // minimum for the `Http` readiness probe to succeed.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(thread::spawn(move || {
            for mut stream in listener.incoming().take(2).flatten() {
                drop(stream.read(&mut [0u8; 1024]));
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                    .unwrap_or_default();
            }
        }));
        let sc = ServerControl {
            interface: Interface::Http,
            ..control(&home, addr)
        };
        assert!(sc.is_ready(), "GET /api/health → 200 means ready");
    }

    #[test]
    fn http_interface_not_ready_when_unreachable() {
        let home = TempDir::new().unwrap();
        let sc = ServerControl {
            interface: Interface::Http,
            ..control(&home, closed_port())
        };
        assert!(!sc.is_ready(), "nothing listening → not ready");
    }

    #[test]
    fn running_pid_reports_live_and_clears_stale() {
        let home = TempDir::new().unwrap();
        let sc = control(&home, closed_port());

        assert!(sc.running_pid().is_none(), "no pid file yet");

        fs::write(sc.pid_path(), process::id().to_string()).unwrap();
        assert!(sc.running_pid().is_some(), "our own pid is alive");

        fs::write(sc.pid_path(), "999999999").unwrap();
        assert!(sc.running_pid().is_none(), "dead pid → None");
        assert!(!sc.pid_path().exists(), "stale pid file is cleared");
    }

    /// The real probe records the child's start-time identity beside its pid; a probe
    /// that cannot read one records the bare pid, which reads back liveness-only.
    /// Either way `off` stops what `on` started.
    #[test]
    fn on_starts_fake_then_off_stops_it() {
        let probes: [(PidProbe, bool); 2] = [(probe_pid, true), (|_| PidState::Alive(None), false)];
        for (pid_probe, identity) in probes {
            let home = TempDir::new().unwrap();
            // The test owns a listener on the bind port, so readiness connect succeeds.
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let sc = ServerControl {
                pid_probe,
                ..control(&home, listener.local_addr().unwrap())
            };

            sc.on().expect("on starts the fake server");
            let _guard = KillGuard(sc.running_pid());
            assert!(sc.running_pid().is_some(), "pid file names a live process");
            let recorded = fs::read_to_string(sc.pid_path()).unwrap();
            assert_eq!(recorded.contains("\nv2:"), identity, "{recorded:?}");

            sc.off().expect("off stops it");
            assert!(sc.running_pid().is_none());
            assert!(!sc.pid_path().exists(), "pid file removed on stop");
        }
    }

    /// A launch that fails before any child exists says which step failed and leaves
    /// no pid file behind — not even an unreadable one it found there.
    #[test]
    fn a_failed_launch_clears_the_pid_file() {
        let home = TempDir::new().unwrap();
        let sc = ServerControl {
            server_program: || PathBuf::from("/"), // exists, and cannot be executed
            ..control(&home, closed_port())
        };
        fs::write(sc.pid_path(), "not a pid").unwrap();

        let err = sc.on().unwrap_err();

        assert_eq!(err.exit_code(), 4);
        assert!(err.to_string().starts_with("spawn server"), "{err}");
        assert!(!sc.pid_path().exists());
    }

    /// The start lock must not travel into the daemon we launch. It did in v1: the
    /// `flock` lives on the open file description, the spawned child inherits it,
    /// and the *second* `grove on` then blocks on `flock` forever rather than
    /// reporting the conflict — a hang, on the machine's own `grove on`, with no
    /// diagnostic. `O_CLOEXEC` closes it; this test is what proves the fd is gone.
    #[test]
    fn a_second_on_conflicts_instead_of_blocking_on_the_leaked_lock() {
        let home = TempDir::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let sc = control(&home, listener.local_addr().unwrap());

        sc.on().expect("the first start succeeds");
        let _guard = KillGuard(sc.running_pid());

        // Deadlocks here if the child kept the lock; nextest's slow-timeout is the
        // backstop, and a hang is exactly the failure being pinned.
        let err = sc.on().unwrap_err();
        assert_eq!(err.exit_code(), 5, "already running → Conflict, not a hang");

        sc.off().unwrap();
    }

    #[test]
    fn running_pid_treats_a_recycled_pid_as_stale() {
        let home = TempDir::new().unwrap();
        // Live pid, but a start time that differs from the recorded one → recycled.
        let sc = ServerControl {
            pid_probe: |_| PidState::Alive(Some(222)),
            ..control(&home, closed_port())
        };
        fs::write(sc.pid_path(), format!("{}\nv2:111\n", process::id())).unwrap();
        assert!(sc.running_pid().is_none(), "start-time mismatch → stale");
        assert!(!sc.pid_path().exists(), "a recycled pid file is cleared");
    }

    #[test]
    fn running_pid_matches_on_recorded_identity() {
        let home = TempDir::new().unwrap();
        let sc = ServerControl {
            pid_probe: |_| PidState::Alive(Some(111)),
            ..control(&home, closed_port())
        };
        fs::write(sc.pid_path(), format!("{}\nv2:111\n", process::id())).unwrap();
        assert!(sc.running_pid().is_some(), "matching start time → live");
    }

    #[test]
    fn running_pid_treats_a_legacy_format_token_as_liveness_only() {
        let home = TempDir::new().unwrap();
        // A pre-v2 pid file (bare-number token from an older binary) whose live
        // process probes with a DIFFERENT token value: the derivation changed
        // underneath it, not the process. Identity must degrade to liveness-only
        // — live is live; the file survives. (Deleting it here is the upgrade
        // failure mode: the fresh binary would orphan the running server.)
        let sc = ServerControl {
            pid_probe: |_| PidState::Alive(Some(222)),
            ..control(&home, closed_port())
        };
        fs::write(sc.pid_path(), format!("{}\n111\n", process::id())).unwrap();
        assert!(sc.running_pid().is_some(), "legacy token → liveness-only");
        assert!(
            sc.pid_path().exists(),
            "a live legacy pid file is not cleared"
        );
    }

    #[test]
    fn running_pid_treats_eperm_as_running() {
        let home = TempDir::new().unwrap();
        // EPERM: a live process owned by another user — init, from anyone but root.
        // Must count as running and its pid file must survive (a live process still
        // holds the port).
        assert_eq!(probe_pid(Pid::from_raw(1)), PidState::Foreign);
        let sc = ServerControl {
            pid_probe: |_| PidState::Foreign,
            ..control(&home, closed_port())
        };
        fs::write(sc.pid_path(), "4242").unwrap();
        assert!(sc.running_pid().is_some(), "EPERM → alive");
        assert!(
            sc.pid_path().exists(),
            "a foreign live pid file is not cleared"
        );
    }

    #[test]
    fn process_start_time_is_stable_for_a_live_pid_and_absent_for_a_dead_one() {
        // The identity token must be deterministic across reads of the same live
        // process — a token that drifts would make a live server look recycled.
        let me = Pid::from_raw(process::id().cast_signed());
        let first = process_start_time(me);
        let second = process_start_time(me);
        assert!(first.is_some(), "our own start time is probeable");
        assert_eq!(first, second, "same live pid → same token");
        assert_eq!(process_start_time(Pid::from_raw(999_999_999)), None);
    }

    /// The darwin `ps` probe must pin `LC_ALL`/`TZ`: `lstart`'s string is locale-
    /// and timezone-dependent, and the token is written and re-read by separate
    /// CLI invocations that may run under different environments.
    #[cfg(target_os = "macos")]
    #[test]
    fn ps_start_command_pins_locale_and_timezone() {
        let cmd = ps_start_command(Pid::from_raw(1));
        let envs: Vec<_> = cmd.get_envs().collect();
        let pinned = |name, want| {
            envs.iter()
                .any(|entry| entry.0 == OsStr::new(name) && entry.1 == Some(OsStr::new(want)))
        };
        assert!(pinned("LC_ALL", "C"), "LC_ALL pinned to C");
        assert!(pinned("TZ", "UTC"), "TZ pinned to UTC");
    }

    #[test]
    fn off_reports_failure_when_the_process_survives() {
        let home = TempDir::new().unwrap();
        // A pid that never dies (probe always Alive) and isn't our child
        // (waitpid → ECHILD → falls back to the probe). SIGTERM/SIGKILL to this
        // long-dead pid number are no-ops.
        let sc = ServerControl {
            pid_probe: |_| PidState::Alive(None),
            ..control(&home, closed_port())
        };
        fs::write(sc.pid_path(), "999999999").unwrap();

        let err = sc.off().unwrap_err();
        assert_eq!(err.exit_code(), 4, "survived SIGKILL → Daemon failure");
        assert!(
            sc.pid_path().exists(),
            "pid file kept when the process won't die"
        );
    }

    #[test]
    fn on_conflicts_when_already_running() {
        let home = TempDir::new().unwrap();
        let sc = control(&home, closed_port());
        fs::write(sc.pid_path(), process::id().to_string()).unwrap();

        let err = sc.on().unwrap_err();
        assert_eq!(err.exit_code(), 5, "Conflict");
    }

    #[test]
    fn on_times_out_when_never_ready() {
        let home = TempDir::new().unwrap();
        let sc = ServerControl {
            ready_timeout: Duration::from_millis(300),
            ..control(&home, closed_port())
        };

        let err = sc.on().unwrap_err();
        let _guard = KillGuard(sc.running_pid()); // on() spawned the fake before readiness failed
        assert_eq!(err.exit_code(), 4, "Daemon (readiness timeout)");
    }

    /// The clock seam under the readiness ladder: with a hand-driven clock the
    /// budget expires only when the test says so, so a 30-second production timeout
    /// is testable in microseconds. `/bin/sleep` never opens the port, so the only
    /// way out of the loop is the deadline.
    #[test]
    fn a_ready_deadline_expires_on_the_injected_clock() {
        let home = TempDir::new().unwrap();
        let ticker = Arc::new(TestClock::new());
        let clock: Arc<dyn Clock> = Arc::<TestClock>::clone(&ticker);
        let sc = ServerControl {
            ready_timeout: Duration::from_secs(30),
            clock,
            ..control(&home, closed_port())
        };
        // Advance from the side: the ladder polls a live child, so the clock has to
        // move while the loop is running.
        let hand = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            ticker.advance(Duration::from_secs(31));
        });

        let err = sc.on().unwrap_err();
        let _guard = KillGuard(sc.running_pid());
        hand.join().unwrap();

        assert_eq!(err.exit_code(), 4);
        assert!(err.to_string().contains("did not become ready"));
    }

    #[test]
    fn on_errors_when_no_server_installed() {
        let home = TempDir::new().unwrap();
        let sc = ServerControl {
            server_program: || PathBuf::from("/no/such/grove"),
            ..control(&home, closed_port())
        };

        let err = sc.on().unwrap_err();
        assert_eq!(err.exit_code(), 4, "Daemon (no binary to launch)");
        assert!(sc.running_pid().is_none(), "nothing spawned");
    }

    #[test]
    fn off_is_ok_when_not_running() {
        let home = TempDir::new().unwrap();
        let sc = control(&home, closed_port());
        sc.off().expect("nothing running is a clean stop");
    }

    #[test]
    fn reboot_yields_a_fresh_process() {
        let home = TempDir::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = listener.local_addr().unwrap();
        let sc = control(&home, bind);

        sc.on().unwrap();
        let first = sc.running_pid();
        let _g1 = KillGuard(first);
        assert!(first.is_some());

        sc.reboot().unwrap();
        let second = sc.running_pid();
        let _g2 = KillGuard(second);
        assert!(second.is_some());
        assert_ne!(first, second, "reboot restarts under a new pid");

        sc.off().unwrap();
    }

    #[test]
    fn on_fails_when_the_child_dies_immediately() {
        let home = TempDir::new().unwrap();
        // A server that exits at once (EADDRINUSE, crash, …). Readiness must gate
        // on OUR child staying alive — never report success off a foreign 200 and
        // record the corpse's pid.
        let sc = ServerControl {
            server_args: vec!["0".to_owned()], // `/bin/sleep 0` → immediate exit
            ready_timeout: Duration::from_secs(5),
            ..control(&home, closed_port())
        };
        let err = sc.on().unwrap_err();
        assert_eq!(err.exit_code(), 4, "child exited immediately → Daemon");
        assert!(err.to_string().contains("exited immediately"));
        assert!(
            !sc.pid_path().exists(),
            "the dead child's pid file is removed"
        );
    }

    #[test]
    fn off_drains_a_pidless_server_over_the_api() {
        let home = TempDir::new().unwrap();
        // A throwaway HTTP server that answers `200 OK` to each request until it
        // sees a `POST` (the drain), after which it drops its listener so the port
        // stops accepting — models a pid-less server stopping on `POST
        // /api/daemon/shutdown`.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = [0u8; 1024];
                let read = stream.read(&mut buf).unwrap_or(0);
                // A grove-shaped envelope: `identifies_as_grove` gates the
                // pid-less drain on it before any shutdown POST is sent.
                let body = br#"{"ok":true,"data":{"status":"ready"}}"#;
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .unwrap_or_default();
                stream.write_all(body).unwrap_or_default();
                if buf[..read].starts_with(b"POST") {
                    break; // shutdown accepted → stop accepting connections
                }
            }
        }));
        // A server answering on the port but with NO pid file (served mode: a
        // supervisor owns the process). `off` must drain it over the API, not
        // no-op — otherwise `grove upgrade`'s drain can never land.
        let sc = ServerControl {
            interface: Interface::Http,
            ..control(&home, addr)
        };
        assert!(
            sc.running_pid().is_none(),
            "no pid file for a supervised server"
        );
        sc.off().expect("a pid-less server drains via the API");
    }

    /// An unrelated HTTP service on the bind (no grove envelope), or another home's
    /// daemon (`GROVE_HOME` overridden alone, `GROVE_BIND` left at its default): `off`
    /// keeps its "not running → Ok" contract, and POSTs no shutdown at either once
    /// its identity probe has read the answer.
    #[test]
    fn off_is_a_no_op_when_a_stranger_holds_the_bind() {
        for body in [
            "hello",
            r#"{"ok":true,"data":{"status":"ready","version":"0.1.0","home":"/elsewhere"}}"#,
        ] {
            let home = TempDir::new().unwrap();
            let (addr, requests) = stranger(body);
            let sc = ServerControl {
                interface: Interface::Http,
                ..control(&home, addr)
            };
            sc.off()
                .expect("a foreign listener is a no-op, not an error");
            assert!(probed_never_posted(&requests), "{body}");
        }
    }

    /// The pid-ful mirror. A pid file and the bind can disagree — `GROVE_BIND` moved
    /// since `grove on`, or the daemon lost its listener and a local service took the
    /// port — and the drain is gated on identity there too: the stranger receives no
    /// shutdown POST, and `off` falls straight through to the signal ladder for the
    /// process it actually owns.
    #[test]
    fn off_never_drains_a_stranger_holding_the_bind_of_a_live_pid() {
        let home = TempDir::new().unwrap();
        let (addr, requests) = stranger("hello");
        let sc = ServerControl {
            interface: Interface::Http,
            ..control(&home, addr)
        };
        // A daemon we own that is not the thing on the bind. A bare `<pid>` pid file
        // is what `launch` writes when no start-time probe is available.
        let mut child = Command::new("/bin/sleep").arg("600").spawn().unwrap();
        let pid = Pid::from_raw(child.id().cast_signed());
        let _guard = KillGuard(Some(pid));
        fs::write(sc.pid_path(), child.id().to_string()).unwrap();

        sc.off().expect("the ladder stops the process we own");

        assert!(
            probed_never_posted(&requests),
            "a stranger must never receive the shutdown POST"
        );
        assert!(sc.has_exited(pid), "the signal reached our own process");
        assert!(!sc.pid_path().exists(), "pid file removed on stop");
        drop(child.wait()); // ECHILD: `off`'s own waitpid already reaped it
    }

    #[test]
    fn on_refuses_when_the_bind_is_already_held_without_a_pid() {
        let home = TempDir::new().unwrap();
        // A listener on the bind and NO pid file: spawning is doomed to
        // EADDRINUSE, and the squatter's 200 could answer our readiness poll
        // during the child's boot window — `on` must refuse up front.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let sc = ServerControl {
            interface: Interface::Http,
            ..control(&home, addr)
        };
        let err = sc.on().unwrap_err();
        assert_eq!(err.exit_code(), 5, "held bind → Conflict");
        assert!(err.to_string().contains("already listening"));
        drop(listener);
    }

    #[test]
    fn off_errors_on_a_pidless_server_that_wont_drain() {
        let home = TempDir::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = listener.local_addr().unwrap();
        // Bound at the port, no pid file, and the drain doesn't take (the `Tcp`
        // interface never issues the shutdown). With no pid to signal, `off` must
        // surface a loud error rather than claim success over a live server.
        let sc = control(&home, bind);
        let err = sc.off().unwrap_err();
        assert_eq!(err.exit_code(), 4, "bound but undrainable → Daemon");
        assert!(err.to_string().contains("no pid file"));
    }

    #[test]
    fn escalate_skips_a_dead_or_recycled_pid() {
        // Gone inside the grace window, or alive under a start time that no longer
        // matches the recorded one — the pid recycled to an unrelated process.
        // `escalate` must report either gone WITHOUT signalling whatever holds it.
        let probes: [PidProbe; 2] = [|_| PidState::Dead, |_| PidState::Alive(Some(999))];
        for pid_probe in probes {
            let home = TempDir::new().unwrap();
            let sc = ServerControl {
                pid_probe,
                ..control(&home, closed_port())
            };
            fs::write(sc.pid_path(), "4242\nv2:111\n").unwrap();
            assert!(
                sc.escalate(
                    Pid::from_raw(4242),
                    Some(111),
                    Signal::SIGKILL,
                    sc.kill_timeout
                ),
                "a dead or recycled pid reads as already exited"
            );
            assert!(!sc.pid_path().exists(), "its pid file is cleared");
        }
    }

    #[test]
    fn resolve_bind_parses_literal_resolves_host_and_rejects_garbage() {
        // Absent → the daemon's default bind, shared with it rather than re-typed.
        assert_eq!(
            resolve_bind(None).unwrap(),
            SocketAddr::from(([127, 0, 0, 1], 7777))
        );
        // A literal socket address parses directly.
        assert_eq!(
            resolve_bind(Some("127.0.0.1:8080".into())).unwrap(),
            SocketAddr::from(([127, 0, 0, 1], 8080))
        );
        // A resolvable host:port resolves rather than silently defaulting — this
        // is the case that used to split `on`/`off` from the API client.
        let resolved = resolve_bind(Some("localhost:8080".into())).unwrap();
        assert!(resolved.ip().is_loopback() && resolved.port() == 8080);
        // Garbage is a loud error, never a fallback to the default.
        assert!(
            resolve_bind(Some("not a bind".into())).is_err(),
            "garbage is no bind"
        );
    }

    /// The child inherits the resolved bind and home the CLI decided on: a hostname
    /// the daemon would refuse never reaches it, and the child realizes the same
    /// manifest the operator is looking at.
    #[test]
    fn the_child_command_carries_the_resolved_bind_and_home() {
        let home = TempDir::new().unwrap();
        let sc = control(&home, SocketAddr::from(([127, 0, 0, 1], 7777)));
        let cmd = sc.server_command().unwrap();

        let envs: Vec<_> = cmd.get_envs().collect();
        let value = |name| {
            envs.iter()
                .find(|entry| entry.0 == OsStr::new(name))
                .and_then(|entry| entry.1)
        };
        assert_eq!(value("GROVE_BIND"), Some(OsStr::new("127.0.0.1:7777")));
        assert_eq!(value("GROVE_HOME"), Some(home.path().as_os_str()));
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![OsStr::new("600")],
            "the args are a field, so the fake child is injectable"
        );
    }
}
