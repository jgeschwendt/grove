//! HTTP client for the daemon API.
//!
//! Decodes [`grove_api::Envelope`] — the contract crate both ends compile against,
//! so neither can drift from the other's spelling. Synchronous: the CLI is one-shot,
//! and none of these calls run inside `grove serve`'s runtime.
//!
//! Every budget spent here comes from [`crate::timeouts`]; none is written inline.

use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use grove_api::routes::{
    DoctorData, DoctorRequest, HealthData, HealthStatus, Snapshot, SyncData, SyncRequest,
};
use grove_api::{Envelope, RemoveRootRequest, RemoveWorktreeRequest};
use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::CliError;
use crate::server::resolve_bind;
use crate::timeouts;

/// How many times one request is sent at most: enough to span the moment launchd takes
/// to respawn a daemon a swap just restarted.
const SENDS: u32 = 3;

/// The three outcomes of probing the daemon, which the CLI's single-realizer decision
/// turns on (carried law 2).
///
/// Only a refused/failed *connection* means "no daemon". A timeout — or any other
/// post-connect error — means something is there and not answering in time, which must
/// NOT trigger in-process realization: two realizers racing is a dual clone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reachability {
    /// Connected but timed out, or another transport error after connect. A daemon is
    /// up but busy: treat as online, never realize in-process.
    Busy,
    /// Connection refused / no listener. The CLI realizes in-process.
    Offline,
    /// A daemon answered — any HTTP status, 5xx included. Delegate to it.
    Up,
}

/// A client bound to one daemon's base URL.
#[derive(Debug)]
pub struct ApiClient {
    base: String,
    /// The home this client was pointed at, when it was pointed at one — see
    /// [`ApiClient::reachable`]. `None` for the clients that address a *specific*
    /// daemon by socket (process custody), where the
    /// caller already knows whose daemon it is.
    home: Option<PathBuf>,
    http: Client,
    probe_timeout: Duration,
}

impl ApiClient {
    /// A client pointed at `addr` with an explicit probe budget — the constructor
    /// process custody and the dispatch tests use.
    #[inline]
    #[must_use]
    pub fn at(addr: SocketAddr, probe_timeout: Duration) -> Self {
        Self::new(format!("http://{addr}"), probe_timeout)
    }

    /// GET `path`, or POST `body` to it, and decode the envelope that comes back.
    ///
    /// Resends only what provably never left — a failed connect, which is what a daemon
    /// mid-respawn answers — plus, for a read, any transport failure short of a
    /// timeout, since a second read costs nothing and a timeout would only spend the
    /// budget again. A mutation that left and got no answer has an unknown outcome:
    /// [`CliError::Unknown`], never resent.
    fn call<B: Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<&B>,
        timeout: Duration,
        what: &str,
    ) -> Result<T, CliError> {
        let url = format!("{}{path}", self.base);
        let mut sent = 1;
        let error = loop {
            let request = body.map_or_else(
                || self.http.get(&url),
                |body| self.http.post(&url).json(body),
            );
            let answer = request.timeout(timeout).send().and_then(|response| {
                let status = response.status();
                response.bytes().map(|bytes| (status, bytes))
            });
            match answer {
                Ok((status, bytes)) => return decode(status, &bytes, what),
                Err(error)
                    if sent < SENDS
                        && (error.is_connect() || body.is_none() && !error.is_timeout()) =>
                {
                    thread::sleep(timeouts::RESEND.saturating_mul(sent));
                    sent = sent.saturating_add(1);
                }
                Err(error) => break error,
            }
        };
        Err(if error.is_connect() {
            self.unreachable(&error)
        } else if body.is_none() {
            CliError::Daemon(format!(
                "grove server at {} broke off mid-{what} ({error})",
                self.base
            ))
        } else {
            CliError::Unknown(format!(
                "outcome unknown: the {what} request reached grove server at {} and no \
                 answer came back ({error}); check its state before retrying",
                self.base
            ))
        })
    }

    /// `POST /api/doctor` — converge (or, under `dry_run`, merely diagnose) the
    /// worktree environment and return the report to render.
    ///
    /// Request/response, not a nudge: the daemon owns the mutation (single-realizer),
    /// and the CLI prints and exit-codes on what comes back.
    #[inline]
    pub fn doctor(
        &self,
        slug: Option<&str>,
        dry_run: bool,
        fix: bool,
    ) -> Result<DoctorData, CliError> {
        self.call(
            "/api/doctor",
            Some(&DoctorRequest {
                slug: slug.map(str::to_owned),
                dry_run,
                fix,
            }),
            timeouts::OPS,
            "doctor",
        )
    }

    /// Bind this client to the home its caller was pointed at, arming the identity
    /// check in [`Self::reachable`].
    #[inline]
    #[must_use]
    pub fn for_home<Home: Into<PathBuf>>(mut self, home: Home) -> Self {
        self.home = Some(home.into());
        self
    }

    /// [`Self::from_env`] over an explicit bind, validated exactly as `grove on`
    /// validates it. A malformed one fails reqwest's URL build, which is not a connect
    /// error, so unchecked it read as `Busy` — a daemon that does not exist, waited on.
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "`from_env`'s one validated read; the tests give it its second caller"
        )
    )]
    fn from_bind(bind: Option<String>) -> Result<Self, CliError> {
        resolve_bind(bind.clone()).map(drop)?;
        let bind = bind.unwrap_or_else(default_bind);
        Ok(Self::new(format!("http://{bind}"), timeouts::PROBE).for_home(grove_ops::home()))
    }

    /// Target the daemon at `GROVE_BIND` (default `127.0.0.1:7777`), on behalf of
    /// `GROVE_HOME`.
    ///
    /// The raw bind goes into the URL unresolved: unlike the daemon — which decides
    /// what to *expose* and so refuses a hostname outright — the client only has to
    /// reach whatever is listening, and `GROVE_BIND=localhost:7777` must keep working.
    #[inline]
    pub fn from_env() -> Result<Self, CliError> {
        Self::from_bind(env::var("GROVE_BIND").ok())
    }

    fn get(&self, path: &str, timeout: Duration) -> reqwest::Result<Response> {
        self.http
            .get(format!("{}{path}", self.base))
            .timeout(timeout)
            .send()
    }

    /// The health payload when the daemon answers a ready 200; `None` on any
    /// non-2xx (a draining daemon's 503), transport error, or decode failure.
    #[inline]
    #[must_use]
    pub fn health(&self) -> Option<HealthData> {
        ready(self.get("/api/health", timeouts::HEALTH).ok()?)
    }

    /// `true` when `GET /api/health` returns 2xx within the probe budget — the
    /// readiness gate (the boot state is `ready`), never a merely-open socket.
    #[inline]
    #[must_use]
    pub fn health_ok(&self) -> bool {
        self.get("/api/health", self.probe_timeout)
            .is_ok_and(|response| response.status().is_success())
    }

    /// Whether `theirs` names a home other than the one this client was pointed at;
    /// never, for a client pointed at none.
    fn is_another_home(&self, theirs: &str) -> bool {
        // Canonicalized, because `/tmp` and `/private/tmp` are the same home and a
        // string compare would call a daemon a stranger over a symlink.
        let resolve = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        self.home
            .as_deref()
            .is_some_and(|mine| resolve(Path::new(theirs)) != resolve(mine))
    }

    #[expect(
        clippy::expect_used,
        reason = "a client that cannot build leaves no honest fallback; see the note on `http`"
    )]
    fn new(base: String, probe_timeout: Duration) -> Self {
        Self {
            base,
            home: None,
            // No proxy: an `HTTP_PROXY` in the operator's environment must not sit
            // between the CLI and a daemon on its own loopback address — and would
            // also destroy the connect-vs-everything-else classification
            // [`Reachability`] is built on.
            //
            // `expect`, never `unwrap_or_default()`: the default client is
            // `Client::new()`, i.e. this same builder MINUS `no_proxy` — so the
            // fallback would silently hand back a proxy-honouring client whose
            // `is_connect()` verdicts no longer mean what `reachable()` reads them to
            // mean, and would panic on its own `expect` anyway when the real cause
            // (a TLS backend that will not initialise) recurred. Naming it is the
            // only honest option left.
            http: Client::builder()
                .no_proxy()
                .build()
                .expect("grove: could not build the HTTP client"),
            probe_timeout,
        }
    }

    /// `grove ok`: ready → the status line; reachable but not ready → `Unhealthy`
    /// (exit 6); unreachable → `Daemon` (exit 4).
    ///
    /// The one route whose error envelope is *not* an `Api` failure: an unhealthy
    /// daemon answering correctly about being unhealthy is exactly what exit 6 names.
    #[inline]
    pub fn ok(&self) -> Result<String, CliError> {
        let response = self.get("/api/health", timeouts::HEALTH).map_err(|error| {
            CliError::Daemon(format!(
                "cannot reach grove server at {} ({error}); is it running? try `grove on`",
                self.base
            ))
        })?;
        let healthy = response.status().is_success();
        // A body that never arrives is transport, as in [`Self::decode`]; one that is not
        // an envelope is protocol.
        let body = response.bytes().map_err(|error| {
            CliError::Daemon(format!(
                "grove server at {} closed the connection mid-health ({error})",
                self.base
            ))
        })?;
        let envelope: Envelope<HealthData> = serde_json::from_slice(&body).map_err(|error| {
            CliError::Api(format!("invalid response from {}: {error}", self.base))
        })?;

        match envelope {
            Envelope::Ok(data) if healthy => {
                self.skew(&data.version);
                Ok(format!(
                    "grove server: {} (v{})",
                    spelling(data.status),
                    data.version
                ))
            }
            // A success payload behind a failure status. The daemon never writes one,
            // so the status wins and the operator is told what it claimed to be.
            Envelope::Ok(data) => Err(CliError::Unhealthy(format!(
                "status {}",
                spelling(data.status)
            ))),
            Envelope::Err(error) => Err(CliError::Unhealthy(error.to_string())),
        }
    }

    /// Classify the daemon at the base URL (see [`Reachability`]).
    ///
    /// The whole single-realizer gate rests on this one match arm: a connection-level
    /// failure is the *only* signal for "no daemon", and everything else — timeouts
    /// included — is a daemon that exists and is slow.
    ///
    /// **…and a daemon serving a different home is not this home's realizer.** The
    /// CLI resolves `GROVE_HOME` and `GROVE_BIND` as two unrelated facts, so a client
    /// scoped to one home routinely finds a *stranger's* daemon on the default bind —
    /// and used to hand it `roots/remove`, which deleted from the daemon's home and
    /// printed success. Nothing on the wire could catch it until `/api/health` began
    /// carrying the home. A daemon that answers for somewhere else is `Offline` for
    /// *us*: there is no realizer for this home, so the CLI realizes in-process,
    /// against the home the operator actually named. The dual-clone risk the tri-state
    /// exists to prevent needs two realizers over ONE home, which this is not.
    // ※ reachability-tri-state
    #[inline]
    #[must_use]
    pub fn reachable(&self) -> Reachability {
        match self.get("/api/health", self.probe_timeout) {
            Ok(response) => {
                let health = ready(response);
                if self.serves_another_home(health.as_ref()) {
                    return Reachability::Offline;
                }
                if let Some(health) = health {
                    self.skew(&health.version);
                }
                Reachability::Up
            }
            Err(error) if error.is_connect() => Reachability::Offline,
            Err(_) => Reachability::Busy,
        }
    }

    /// Ask a running daemon to reconcile now — realize declared-but-missing roots and
    /// worktrees.
    ///
    /// The CLI calls this after declaring a change while a daemon is up
    /// (single-realizer), so realization is a reliable trigger rather than a hope that
    /// the fs watcher notices the manifest write. Returns as soon as the work is
    /// *scheduled*; a connection failure is `Daemon`, a reachable-but-refusing daemon
    /// (draining → non-2xx) is `Api`.
    #[inline]
    pub fn reconcile(&self) -> Result<(), CliError> {
        self.call::<_, Value>(
            "/api/roots/reconcile",
            Some(&()),
            timeouts::NUDGE,
            "reconcile",
        )
        .map(drop)
    }

    /// `POST /api/roots/remove {slug}` — ask a running daemon to delete a root and
    /// undeclare it, on the root's own lane (serialized against any in-flight
    /// reconcile/sync/fill, so the remove never races the realizer).
    #[inline]
    pub fn remove_root(&self, slug: &str, force: bool) -> Result<(), CliError> {
        self.call::<_, Value>(
            "/api/roots/remove",
            Some(&RemoveRootRequest {
                slug: slug.to_owned(),
                force,
            }),
            timeouts::OPS,
            "remove",
        )
        .map(drop)
    }

    /// `POST /api/worktrees/remove {slug, name}` — the worktree analogue of
    /// [`Self::remove_root`].
    #[inline]
    pub fn remove_tree(&self, slug: &str, name: &str) -> Result<(), CliError> {
        self.call::<_, Value>(
            "/api/worktrees/remove",
            Some(&RemoveWorktreeRequest {
                slug: slug.to_owned(),
                name: name.to_owned(),
            }),
            timeouts::OPS,
            "remove",
        )
        .map(drop)
    }

    /// Ask the daemon to drain and stop itself. `true` only when the request was
    /// accepted, so the caller knows whether it may wait for a clean exit or must
    /// escalate to a signal.
    #[inline]
    #[must_use]
    pub fn request_shutdown(&self) -> bool {
        self.http
            .post(format!("{}/api/daemon/shutdown", self.base))
            .timeout(self.probe_timeout)
            .send()
            .is_ok_and(|response| response.status().is_success())
    }

    /// Does the daemon that just answered realize a *different* home than this client
    /// was pointed at?
    ///
    /// Only a decoded, ready payload naming a home that differs counts. Anything else
    /// — a non-2xx, an undecodable body, a client with no home of its own — is "not
    /// proven different", which keeps the answer `Up` and leaves the single-realizer
    /// gate exactly as it was.
    fn serves_another_home(&self, health: Option<&HealthData>) -> bool {
        health.is_some_and(|data| self.is_another_home(&data.home))
    }

    /// One stderr line when the daemon answering runs another version than this CLI,
    /// naming the fix; the command carries on, since a restart is the operator's call.
    fn skew(&self, theirs: &str) {
        if theirs != crate::VERSION {
            eprintln!(
                "grove: this CLI is {} but the server at {} is {theirs}; restart it: \
                 `grove reboot`",
                crate::VERSION,
                self.base
            );
        }
    }

    /// `GET /api/roots` — the whole observable world: every declared root with its
    /// engine status, pool level and worktrees. What `grove tree list` renders when a
    /// daemon is up.
    #[inline]
    pub fn snapshot(&self) -> Result<Snapshot, CliError> {
        self.call("/api/roots", None::<&()>, timeouts::SNAPSHOT, "roots")
    }

    /// `true` when the listener speaks the grove envelope: `/api/health` returns a
    /// JSON object carrying a boolean `ok` at ANY status (a draining daemon 503s but
    /// still speaks it) — and does not name a home other than this client's. This is
    /// what keeps `grove off` from aiming a shutdown POST at an unrelated service that
    /// happens to hold the bind, or at another home's daemon on it.
    ///
    /// Deliberately shallower than a typed decode: identification must survive a
    /// version skew that a strict `Envelope<HealthData>` decode would reject, and
    /// `ok` is the one field every envelope on this surface has. A body naming no
    /// home (a draining 503, an older daemon) is not proven another's, as in
    /// [`reachable`](Self::reachable).
    #[inline]
    #[must_use]
    pub fn speaks_grove(&self) -> bool {
        self.get("/api/health", self.probe_timeout)
            .ok()
            .and_then(|response| response.json::<Value>().ok())
            .is_some_and(|value| {
                value.get("ok").is_some_and(Value::is_boolean)
                    && !value
                        .pointer("/data/home")
                        .and_then(Value::as_str)
                        .is_some_and(|theirs| self.is_another_home(theirs))
            })
    }

    /// `POST /api/roots/sync {slug}` — ask a running daemon to fetch one root and
    /// fast-forward its trunk.
    ///
    /// **Accept-only**, like the reconcile nudge and unlike doctor: the ack says the
    /// root's engine recorded the request, never that the fetch finished, so this
    /// spends [`timeouts::NUDGE`] rather than the ops budget. What the sync *did* is
    /// read afterwards — `grove tree list` (the snapshot's `syncing`/`sync_note`), or
    /// the `root_sync_changed` event a UI is already subscribed to.
    ///
    /// The ack is decoded through [`SyncData`] rather than discarded: it is one of
    /// the two acks on this surface (`accepted` here, `scheduled` for the whole-home
    /// nudge), and a daemon answering the wrong one is drift this decode catches.
    ///
    /// [`timeouts::NUDGE`]: crate::timeouts::NUDGE
    #[inline]
    pub fn sync(&self, slug: &str) -> Result<SyncData, CliError> {
        self.call(
            "/api/roots/sync",
            Some(&SyncRequest {
                slug: slug.to_owned(),
            }),
            timeouts::NUDGE,
            "sync",
        )
    }

    fn unreachable(&self, error: &reqwest::Error) -> CliError {
        CliError::Daemon(format!(
            "cannot reach grove server at {} ({error})",
            self.base
        ))
    }
}

/// `GROVE_BIND`'s default, spelled as the CLI writes it into a URL.
///
/// Derived from the daemon's own [`grove_daemon::DEFAULT_BIND`] rather than written
/// again: a second literal is a split brain waiting to happen — change the daemon's
/// default port and `on`/`off` (which already derive it) follow while `ok`/`doctor`/
/// `apply` keep talking to the old one, and a client that reads
/// connection-refused as `Offline` would then realize in-process beside a daemon that
/// is up. `SocketAddr`'s `Display` is exactly the `host:port` form a URL wants.
#[expect(
    clippy::single_call_fn,
    reason = "the lazy default of `unwrap_or_else` in `from_bind`"
)]
fn default_bind() -> String {
    grove_daemon::DEFAULT_BIND.to_string()
}

/// The health payload of a ready 200; `None` for any other answer.
fn ready(response: Response) -> Option<HealthData> {
    if !response.status().is_success() {
        return None;
    }
    match response.json::<Envelope<HealthData>>().ok()? {
        Envelope::Ok(data) => Some(data),
        Envelope::Err(_) => None,
    }
}

/// The one decode, and the one place the failure taxonomy of an answer is decided.
///
/// - **The body is an error envelope** — the daemon answered, and said no. The
///   `ErrorCode` travels into the message so an operator can match what they see
///   against the contract table; exit 1 (see [`CliError`]'s `From<ApiError>` for
///   why the HTTP taxonomy is not remapped onto the exit codes).
/// - **The body is not an envelope at all** — something is on the port that is not
///   a grove daemon, or a non-2xx with no body. `Api`, exit 1, naming the status.
///
/// A body that never arrived is decided before this, in [`ApiClient::call`].
#[expect(
    clippy::single_call_fn,
    reason = "the answered arm of `call`, kept apart as the one place an answer is classified"
)]
fn decode<T: DeserializeOwned>(status: StatusCode, body: &[u8], what: &str) -> Result<T, CliError> {
    match serde_json::from_slice::<Envelope<T>>(body) {
        Ok(Envelope::Ok(data)) if status.is_success() => Ok(data),
        // A success envelope under a failure status: the daemon never writes one,
        // so trust the status and report the failure rather than the payload.
        Ok(Envelope::Ok(_)) => Err(CliError::Api(format!(
            "grove server {what} failed (HTTP {status})"
        ))),
        Ok(Envelope::Err(error)) => Err(CliError::from(error)),
        Err(_) if !status.is_success() => Err(CliError::Api(format!(
            "grove server {what} failed (HTTP {status})"
        ))),
        Err(error) => Err(CliError::Api(format!("invalid {what} response: {error}"))),
    }
}

/// The health status as an operator reads it. Total over the enum, so a second
/// health status added to the contract stops this compiling rather than printing
/// a debug spelling at a human.
const fn spelling(status: HealthStatus) -> &'static str {
    match status {
        HealthStatus::Ready => "ready",
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use grove_api::{RootStatus, SyncData};

    use super::{ApiClient, Reachability};

    const BUDGET: Duration = Duration::from_millis(500);

    /// A throwaway HTTP server answering every request with `status` and `body`.
    fn server(status: &'static str, body: &'static str) -> SocketAddr {
        replying(format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
             content-length: {}\r\n\r\n{body}",
            body.len()
        ))
    }

    /// A throwaway listener writing `reply` verbatim to every request, then hanging up.
    fn replying(reply: String) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                drop(stream.read(&mut [0u8; 1024]));
                stream.write_all(reply.as_bytes()).unwrap_or_default();
            }
        }));
        addr
    }

    /// An ephemeral port with nothing listening (bound, then dropped).
    fn closed_port() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    /// A malformed `GROVE_BIND` is the error `grove on` gives, not `Busy` — while the
    /// default and a hostname still go into the URL as written.
    #[test]
    fn from_bind_refuses_a_malformed_bind() {
        let err = ApiClient::from_bind(Some("127.0.0.1:77777".into()))
            .err()
            .unwrap();
        assert!(
            err.to_string().contains("not a valid socket address"),
            "{err}"
        );
        assert_eq!(
            ApiClient::from_bind(None).unwrap().base,
            "http://127.0.0.1:7777"
        );
        let host = ApiClient::from_bind(Some("localhost:7777".into())).unwrap();
        assert_eq!(host.base, "http://localhost:7777");
    }

    #[test]
    fn health_ok_is_true_only_on_a_2xx() {
        let ready =
            r#"{"ok":true,"data":{"status":"ready","version":"0.1.0","home":"/home/.grove"}}"#;
        assert!(
            ApiClient::at(server("200 OK", ready), BUDGET).health_ok(),
            "a ready 200 is healthy"
        );

        let draining = r#"{"ok":false,"error":{"code":"unavailable","message":"server stopping"}}"#;
        let client = ApiClient::at(server("503 Service Unavailable", draining), BUDGET);
        assert!(!client.health_ok(), "a draining daemon is not ready");
        assert!(
            client.speaks_grove(),
            "…but it still identifies as grove, which gates the pid-less drain"
        );
        assert!(client.health().is_none(), "no payload without a ready 200");
    }

    #[test]
    fn health_decodes_the_envelope_through_the_contract_types() {
        let ready =
            r#"{"ok":true,"data":{"status":"ready","version":"9.9.9","home":"/home/.grove"}}"#;
        let client = ApiClient::at(server("200 OK", ready), BUDGET);
        assert_eq!(
            client.health().expect("a ready 200 carries it").version,
            "9.9.9"
        );
    }

    /// A draining 503, and a 200 whose body is not a success envelope — an error
    /// envelope, or not JSON at all. Each must read as "no health yet", never as an
    /// answer.
    #[test]
    fn health_refuses_anything_but_a_ready_200() {
        let draining = r#"{"ok":false,"error":{"code":"unavailable","message":"draining"}}"#;
        for status in ["503 Service Unavailable", "200 OK"] {
            assert!(
                ApiClient::at(server(status, draining), BUDGET)
                    .health()
                    .is_none(),
                "{status}"
            );
        }
        assert!(
            ApiClient::at(server("200 OK", "not json"), BUDGET)
                .health()
                .is_none(),
            "a body that is not JSON is no health"
        );
        assert!(ApiClient::at(closed_port(), BUDGET).health().is_none());
    }

    /// A listener that is not grove: no envelope, so no shutdown POST is ever aimed
    /// at it.
    #[test]
    fn a_stranger_does_not_speak_grove() {
        assert!(!ApiClient::at(server("200 OK", "hello"), BUDGET).speaks_grove());
        assert!(!ApiClient::at(server("200 OK", r#"{"status":"ok"}"#), BUDGET).speaks_grove());
        assert!(!ApiClient::at(closed_port(), BUDGET).speaks_grove());
        assert!(!ApiClient::at(closed_port(), BUDGET).health_ok());

        // Nor is another home's daemon on the bind, which `grove off` would stop.
        let ready =
            r#"{"ok":true,"data":{"status":"ready","version":"0.1.0","home":"/tmp/theirs"}}"#;
        let at = |home| ApiClient::at(server("200 OK", ready), BUDGET).for_home(home);
        assert!(!at("/tmp/mine").speaks_grove());
        assert!(at("/tmp/theirs").speaks_grove());
    }

    // ─── the tri-state, and the three listeners that produce it ──────────────

    #[test]
    fn reachable_is_offline_only_when_the_connection_is_refused() {
        let client = ApiClient::at(closed_port(), Duration::from_millis(300));
        assert_eq!(client.reachable(), Reachability::Offline);
    }

    #[test]
    fn reachable_is_up_when_a_server_answers() {
        let ready =
            r#"{"ok":true,"data":{"status":"ready","version":"0.1.0","home":"/home/.grove"}}"#;
        assert_eq!(
            ApiClient::at(server("200 OK", ready), BUDGET).reachable(),
            Reachability::Up
        );
        // Any HTTP answer, even one that says the daemon cannot work: it is still a
        // daemon, and it still owns realization.
        assert_eq!(
            ApiClient::at(server("500 Internal Server Error", ""), BUDGET).reachable(),
            Reachability::Up
        );
    }

    /// A daemon realizing somebody ELSE's home is not this home's realizer.
    ///
    /// The failure this closes: `GROVE_HOME=~/.grove-dev grove clone remove o/r` —
    /// the safe-looking way to exercise a second home — found the ordinary daemon on
    /// the default bind, delegated the remove to it, and deleted `~/.grove/code/o/r`
    /// and `~/.grove/roots/o/r` with their uncommitted work, printing success. `GROVE_BIND` has its own default,
    /// so the mismatch is what happens *by default* whenever `GROVE_HOME` is
    /// overridden alone.
    #[test]
    fn a_daemon_serving_another_home_is_offline_for_this_one() {
        let ready =
            r#"{"ok":true,"data":{"status":"ready","version":"0.1.0","home":"/tmp/theirs"}}"#;
        let addr = server("200 OK", ready);

        assert_eq!(
            ApiClient::at(addr, BUDGET)
                .for_home("/tmp/mine")
                .reachable(),
            Reachability::Offline,
            "a stranger's daemon must not be handed this home's mutations"
        );
        assert_eq!(
            ApiClient::at(addr, BUDGET)
                .for_home("/tmp/theirs")
                .reachable(),
            Reachability::Up,
            "…and the daemon for OUR home still owns realization"
        );
        assert_eq!(
            ApiClient::at(addr, BUDGET).reachable(),
            Reachability::Up,
            "a client that named no home (process custody) is unaffected"
        );
    }

    /// Anything short of a decoded, ready payload naming a different home leaves the
    /// tri-state exactly as it was: "not proven different" is not "different".
    #[test]
    fn an_undecodable_health_payload_does_not_downgrade_reachability() {
        for body in [
            "not json",
            r#"{"ok":true,"data":{"status":"ready","version":"0.1.0"}}"#,
        ] {
            assert_eq!(
                ApiClient::at(server("200 OK", body), BUDGET)
                    .for_home("/tmp/mine")
                    .reachable(),
                Reachability::Up,
                "{body}"
            );
        }
        let draining = r#"{"ok":false,"error":{"code":"unavailable","message":"draining"}}"#;
        assert_eq!(
            ApiClient::at(server("503 Service Unavailable", draining), BUDGET)
                .for_home("/tmp/mine")
                .reachable(),
            Reachability::Up
        );
    }

    /// A hanging health endpoint must classify `Busy` — NOT `Offline` — so the caller
    /// delegates instead of racing a second in-process realizer into a dual clone.
    ///
    /// The listener never accepts — the busy shape: the kernel completes the handshake
    /// into its backlog, so the probe connects, then times out. Leaked, so the port
    /// stays held for the life of the test process.
    #[test]
    fn reachable_is_busy_when_the_server_hangs() {
        let hanging = Box::leak(Box::new(TcpListener::bind("127.0.0.1:0").unwrap()));
        let client = ApiClient::at(hanging.local_addr().unwrap(), Duration::from_millis(300));
        assert_eq!(client.reachable(), Reachability::Busy);
    }

    // ─── the decode taxonomy ─────────────────────────────────────────────────

    #[test]
    fn remove_root_ok_envelope_succeeds() {
        let client = ApiClient::at(
            server("200 OK", r#"{"ok":true,"data":{"removed":"o/r"}}"#),
            BUDGET,
        );
        client.remove_root("o/r", false).unwrap();
    }

    /// Carried from v1 verbatim: an error envelope — at HTTP 200, which is how v1's
    /// Elixir remove route answered a not-found — is exit 1, and the server's error
    /// code reaches the operator's message.
    #[test]
    fn remove_tree_error_envelope_maps_to_api() {
        let client = ApiClient::at(
            server(
                "200 OK",
                r#"{"ok":false,"error":{"code":"not_found","message":"undeclared worktree"}}"#,
            ),
            BUDGET,
        );
        let err = client.remove_tree("o/r", "feat").unwrap_err();
        assert_eq!(err.exit_code(), 1, "an error envelope is Api (exit 1)");
        assert!(
            err.to_string().contains("not_found"),
            "surfaces the server's error code: {err}"
        );
    }

    /// The same code arriving with its documented status is still exit 1 — the HTTP
    /// taxonomy is not remapped onto the exit codes.
    #[test]
    fn a_404_error_envelope_is_still_api() {
        let client = ApiClient::at(
            server(
                "404 Not Found",
                r#"{"ok":false,"error":{"code":"not_found","message":"root not declared","data":{"slug":"o/r"}}}"#,
            ),
            BUDGET,
        );
        let err = client.remove_root("o/r", false).unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().contains("not_found"), "{err}");
    }

    /// A non-2xx is a failure whatever its body says — empty, or a success envelope
    /// the daemon never writes under one — and the status is what gets reported.
    #[test]
    fn remove_root_non_2xx_maps_to_api_whatever_the_body() {
        for body in ["", r#"{"ok":true,"data":{"removed":"o/r"}}"#] {
            let client = ApiClient::at(server("503 Service Unavailable", body), BUDGET);
            let err = client.remove_root("o/r", false).unwrap_err();
            assert_eq!(err.exit_code(), 1);
            assert_eq!(
                err.to_string(),
                "grove server remove failed (HTTP 503 Service Unavailable)"
            );
        }
    }

    /// Headers, then a hang-up before the promised body: the daemon died mid-answer,
    /// which is the transport class — exit 4, like a refused connect.
    #[test]
    fn a_body_cut_off_mid_response_maps_to_daemon() {
        let cut = || {
            ApiClient::at(
                replying("HTTP/1.1 200 OK\r\ncontent-length: 99\r\n\r\n{".into()),
                BUDGET,
            )
        };
        for (err, what) in [
            (cut().snapshot().unwrap_err(), "mid-roots"),
            (cut().ok().unwrap_err(), "mid-health"),
        ] {
            assert_eq!(err.exit_code(), 4, "{err}");
            assert!(err.to_string().contains(what), "{err}");
        }
    }

    /// Transport, not protocol: nothing answered, so exit 4 — the code every script
    /// branches on for "the daemon is not there".
    #[test]
    fn a_connection_failure_maps_to_daemon() {
        let client = ApiClient::at(closed_port(), Duration::from_millis(300));
        assert_eq!(client.remove_root("o/r", false).unwrap_err().exit_code(), 4);
        assert_eq!(client.snapshot().unwrap_err().exit_code(), 4);
        assert_eq!(client.reconcile().unwrap_err().exit_code(), 4);
        assert_eq!(client.doctor(None, true, false).unwrap_err().exit_code(), 4);
        assert_eq!(client.sync("o/r").unwrap_err().exit_code(), 4);
        assert_eq!(client.ok().unwrap_err().exit_code(), 4);
    }

    /// The sync ack decodes through the contract type, and the *other* ack does not
    /// pass for it: `scheduled` is the whole-home nudge's answer, `accepted` is one
    /// root's, and a daemon confusing them would otherwise hand the CLI a promise it
    /// never made.
    #[test]
    fn sync_decodes_the_accepted_ack_and_refuses_the_nudge_s() {
        let accepted = ApiClient::at(
            server("200 OK", r#"{"ok":true,"data":{"sync":"accepted"}}"#),
            BUDGET,
        );
        assert_eq!(accepted.sync("o/r").unwrap(), SyncData::ACCEPTED);

        let wrong = ApiClient::at(
            server("200 OK", r#"{"ok":true,"data":{"sync":"scheduled"}}"#),
            BUDGET,
        );
        let err = wrong.sync("o/r").unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().contains("invalid sync response"), "{err}");
    }

    /// An undeclared slug comes back as the 404 error envelope the contract table
    /// names, and reaches the operator as exit 1 with the code and the slug in it.
    #[test]
    fn sync_surfaces_the_not_found_envelope() {
        let client = ApiClient::at(
            server(
                "404 Not Found",
                r#"{"ok":false,"error":{"code":"not_found","message":"root not declared","data":{"slug":"o/r"}}}"#,
            ),
            BUDGET,
        );
        let err = client.sync("o/r").unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().contains("not_found"), "{err}");
    }

    /// A listener that answers, but not in this protocol: exit 1, naming the fact the
    /// body was not an envelope rather than pretending the daemon said something.
    #[test]
    fn a_body_that_is_not_an_envelope_is_api() {
        let client = ApiClient::at(server("200 OK", "<html>hello</html>"), BUDGET);
        let err = client.snapshot().unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().contains("invalid roots response"), "{err}");
    }

    #[test]
    fn ok_reports_the_version_and_maps_an_unhealthy_daemon_to_exit_6() {
        let ready =
            r#"{"ok":true,"data":{"status":"ready","version":"0.1.0","home":"/home/.grove"}}"#;
        assert_eq!(
            ApiClient::at(server("200 OK", ready), BUDGET).ok().unwrap(),
            "grove server: ready (v0.1.0)"
        );

        let degraded = r#"{"ok":false,"error":{"code":"degraded","message":"server degraded"}}"#;
        let err = ApiClient::at(server("503 Service Unavailable", degraded), BUDGET)
            .ok()
            .unwrap_err();
        assert_eq!(err.exit_code(), 6, "reachable but not ready is Unhealthy");
        assert!(err.to_string().contains("degraded"), "{err}");

        // A success payload behind a failure status: the status wins.
        let behind = ApiClient::at(server("503 Service Unavailable", ready), BUDGET)
            .ok()
            .unwrap_err();
        assert_eq!(behind.exit_code(), 6);
        assert_eq!(behind.to_string(), "status ready");
    }

    #[test]
    fn reconcile_maps_a_refusing_server_to_api() {
        let client = ApiClient::at(server("503 Service Unavailable", ""), BUDGET);
        let err = client.reconcile().unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().contains("reconcile failed"), "{err}");
    }

    /// A refused connect never left, so it is sent again — and lands on the daemon that
    /// a restart brings up on the same port a moment later.
    #[test]
    fn a_refused_request_is_sent_again() {
        let addr = closed_port();
        drop(thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            let listener = TcpListener::bind(addr).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            drop(stream.read(&mut [0u8; 1024]));
            let body = r#"{"ok":true,"data":{"reconcile":"scheduled"}}"#;
            let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
            stream
                .write_all(format!("{head}{body}").as_bytes())
                .unwrap_or_default();
        }));
        ApiClient::at(addr, BUDGET).reconcile().unwrap();
    }

    /// A mutation that reached the daemon and got no answer has an unknown outcome
    /// (exit 7) and is sent once; a read in the same spot is sent again.
    #[test]
    fn an_unanswered_mutation_is_unknown_and_a_read_is_resent() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        drop(thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                drop(stream.read(&mut [0u8; 1024]));
                tx.send(()).unwrap_or_default();
            }
        }));
        let err = ApiClient::at(addr, BUDGET)
            .remove_root("o/r", false)
            .unwrap_err();
        assert_eq!(err.exit_code(), 7, "{err}");
        assert!(err.to_string().starts_with("outcome unknown"), "{err}");
        assert_eq!(rx.try_iter().count(), 1, "a mutation is never resent");
        assert_eq!(
            ApiClient::at(addr, BUDGET)
                .snapshot()
                .unwrap_err()
                .exit_code(),
            4
        );
        assert_eq!(rx.try_iter().count(), 3, "a read is");
    }

    /// The doctor payload decodes through the contract types, `error.data` and all —
    /// and an empty `checks`/`pools`/`statuses` is a valid answer, not a decode error.
    #[test]
    fn doctor_decodes_the_contract_payload() {
        let body = r#"{"ok":true,"data":{"report":[
            {"slug":"o/r","path":".env","status":"conflict","reason":"real file"}
        ],"statuses":[{"slug":"o/r","status":"degraded"}]}}"#;
        let data = ApiClient::at(server("200 OK", body), BUDGET)
            .doctor(Some("o/r"), false, false)
            .unwrap();
        assert_eq!(data.report.len(), 1);
        assert_eq!(data.statuses[0].status, RootStatus::Degraded);
        assert!(data.pools.is_empty() && data.checks.is_empty());
    }

    #[test]
    fn a_snapshot_decodes_through_the_contract_types() {
        let body = r#"{"ok":true,"data":{"roots":[{
            "slug":"o/r","url":"file:///src","status":"ready",
            "pool":{"observed":1,"target":2},"syncing":false,
            "root":"/home/roots/o/r","trunk":"/home/code/o/r/main","trunk_branch":"main","worktrees":[
              {"name":"feat","branch":"feature/x","declared":true,"present":true,
               "path":"/home/code/o/r/feat"}
            ]}],"logs":[]}}"#;
        let snapshot = ApiClient::at(server("200 OK", body), BUDGET)
            .snapshot()
            .unwrap();
        assert_eq!(snapshot.roots[0].slug, "o/r");
        assert_eq!(snapshot.roots[0].pool.target, 2);
        assert_eq!(snapshot.roots[0].worktrees[0].name, "feat");
    }
}
