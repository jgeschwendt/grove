//! The eight handlers. Every body is a `grove-api` type carried by an
//! [`Envelope`](grove_api::Envelope); nothing here writes JSON by hand.
//!
//! The four ops routes reproduce v1's controller semantics exactly, including the
//! validation the Elixir side did *before* calling grove-ops: the ops are idempotent
//! and would happily acknowledge a no-op, so an undeclared slug or worktree is a 404
//! here rather than a cheerful `{"removed": …}`.
//!
//! **Every git write here runs on its root's lane** (carried law 6, and law 6's
//! "doctor included"): a remove racing the engine's reconcile would delete a tree
//! mid-clone, and a doctor converge racing it would repoint links under a moving
//! worktree. What stays off the lane is the manifest read the remove routes do first
//! — it writes nothing, and putting it behind an in-flight clone would make an
//! existence check wait an hour to say "no such root".

use std::fmt::Display;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use grove_api::routes::{
    DoctorData, DoctorRequest, HealthData, HealthStatus, ReconcileData, RemoveRootData,
    RemoveRootRequest, RemoveWorktreeData, RemoveWorktreeRequest, ShutdownData, SyncData,
    SyncRequest, VersionData,
};
use grove_api::{ApiError, BootStatus, ErrorCode};
use grove_ops::Error as OpsError;
use grove_ops::doctor as ops_doctor;
use grove_ops::doctor::{Check, CheckKind, CheckStatus};
use grove_ops::env::ShareOutcome;
use grove_ops::layout;
use grove_ops::pool::PoolStatus;
use grove_ops::roots::{self, Removal};
use grove_ops::telemetry::failure;
use grove_ops::worktrees;
use serde_json::{Value, json};
use tokio::task::spawn_blocking;

use crate::app::{AppState, SHUTDOWN_GRACE};
use crate::lane::{LaneError, Priority};
use crate::reply::{Reply, error_response};
use crate::wait;

/// How long one root has to complete its doctor pass. v1's `:doctor_lane_timeout`.
///
/// Generous, because the pass queues behind whatever that root's lane is already
/// doing and a clone can run for an hour — the budget exists so one wedged root
/// cannot hold a whole-home report open forever, not to cap honest work.
pub const DOCTOR_BUDGET: Duration = Duration::from_secs(30);

/// What one root contributes to a doctor report.
struct RootPass {
    checks: Vec<Check>,
    /// This pass retired the root's legacy layout — the one finding here that leaves
    /// an engine's cached status stale, since the root it refused to clone is now
    /// realized on disk. See [`doctor`], which nudges it.
    migrated: bool,
    pools: Vec<PoolStatus>,
    report: Vec<ShareOutcome>,
}

/// `GET /api/health` — the only 200 this route can produce says `ready`; every
/// other boot state is a 503 error envelope carrying the state itself.
#[inline]
pub async fn health(State(state): State<AppState>) -> Reply<HealthData> {
    match state.boot.status() {
        BootStatus::Ready => Reply::ok(HealthData {
            status: HealthStatus::Ready,
            version: state.config.version.clone(),
            // Which home this daemon realizes. A client resolves `GROVE_HOME` and
            // `GROVE_BIND` independently, so without this a `roots/remove` aimed at
            // one home is executed against another's and nothing on the wire could
            // tell — see `HealthData`.
            home: state.config.home.display().to_string(),
        }),
        // Up but unable to do its job. The reason is the payload an upgrade's health
        // smoke rolls a bad release back on, so it travels rather than being
        // flattened into the message.
        status @ BootStatus::Degraded { .. } => Reply::fail(
            StatusCode::SERVICE_UNAVAILABLE,
            ApiError::new(ErrorCode::Degraded, "server degraded").with_data(data_of(&status)),
        ),
        status @ (BootStatus::Booting | BootStatus::Stopping) => Reply::fail(
            StatusCode::SERVICE_UNAVAILABLE,
            ApiError::new(
                ErrorCode::Unavailable,
                format!("server {}", status.as_str()),
            )
            .with_data(data_of(&status)),
        ),
    }
}

/// `GET /api/daemon/version` — version plus uptime, the latter read through the
/// clock seam.
#[inline]
pub async fn version(State(state): State<AppState>) -> Reply<VersionData> {
    Reply::ok(VersionData {
        version: state.config.version.clone(),
        uptime_ms: state.boot.uptime_ms(&*state.clock),
    })
}

/// `POST /api/daemon/shutdown` — mark stopping, acknowledge, then drain.
///
/// The state flips *before* the response is written, so nothing slips past the
/// readiness gate behind an acknowledgement that the daemon is going away. The
/// drain itself is scheduled after a short grace for the same reason a library
/// never calls `exit`: the caller gets its answer, and the process ends when the
/// accept loop stops, not when a handler decides to.
#[inline]
pub async fn shutdown(State(state): State<AppState>) -> Reply<ShutdownData> {
    state.boot.mark_stopping();
    if state.config.enable_shutdown {
        state.shutdown.schedule(SHUTDOWN_GRACE);
    }
    Reply::ok(ShutdownData::STOPPING)
}

/// `POST /api/roots/reconcile` — the reliable nudge.
///
/// The CLI calls it after declaring a manifest change while a server is up
/// (single-realizer), so convergence never depends on the fs watcher noticing the
/// write.
#[inline]
pub async fn reconcile(State(state): State<AppState>) -> Reply<ReconcileData> {
    state.reconcile.poke();
    Reply::ok(ReconcileData::SCHEDULED)
}

/// `POST /api/roots/sync {slug}` — fetch this root's default branch and fast-forward
/// its trunk.
///
/// **Accept-only**, exactly as [`Engine::sync`] is: the handler returns as soon as the
/// root's engine has recorded the request, never when the fetch lands. That is not a
/// convenience — it is carried law 8 at the HTTP edge. A route that waited would hold
/// a connection open for the length of a network fetch behind whatever else that
/// root's lane is doing, and would have to invent a second, request-scoped answer for
/// a fact the daemon already publishes twice: `root_sync_changed` on
/// `GET /api/events` (broadcast on accept *and* on completion), and the
/// `syncing`/`sync_note` fields every snapshot carries. So the ack is the contract's
/// whole content, and completion is observed, never returned.
///
/// Three outcomes, and the order they are decided in matters:
///
/// 1. **Not declared** → 404. Like the removes, the check reads the manifest — off
///    any lane, because it writes nothing and an existence question must not wait out
///    an hour-long clone. Without it an undeclared slug would fall into the
///    no-engine case below and be told to retry forever.
/// 2. **Declared, no engine driving it** → 503 `unavailable`. Nothing would record
///    the request, so accepting it would be a lie: the engine set has not started
///    this root yet (a window measured in milliseconds after a declare), or this
///    daemon has no engine room at all. "Come back", in the readiness vocabulary.
/// 3. **Declared, engine running** → 200 `{"sync": "accepted"}`.
///
/// No lane is taken here. The engine owns the dispatch onto the root's lane, under
/// its single background slot, so a burst of sync requests coalesces into one fetch
/// (invariant `push-only`) instead of queueing one lane job each.
///
/// # `accepted` is recorded, not scheduled
///
/// The engine dispatches a pending sync only once the root is `ready` — syncing an
/// unrealized root is meaningless — so `accepted` means *the request is latched*, not
/// *a fetch is coming*. From `cloning` or `missing` that latch is the whole point: the
/// sync runs on the drive that follows the reconcile, which is why the route does not
/// refuse there.
///
/// `degraded` is the corner with no clock. The engine leaves it only on a dispatched
/// reconcile — a manifest change or `POST /api/roots/reconcile` — so until one arrives
/// the root reports `syncing: true` with no second `root_sync_changed` behind it. A
/// client must read `syncing` as "this root holds a sync request", never as "a fetch is
/// in flight"; `status` is what says whether anything can run.
///
/// [`Engine::sync`]: crate::engine::Engine::sync
#[inline]
pub async fn sync(
    State(state): State<AppState>,
    body: Result<Json<SyncRequest>, JsonRejection>,
) -> Result<Reply<SyncData>, Response> {
    let Ok(Json(request)) = body else {
        return Err(invalid_request("missing slug"));
    };
    let slug = request.slug;
    declared(&state, &slug, |error| {
        failed(ErrorCode::SyncFailed, "sync failed", error)
    })
    .await?;

    // `None` covers both shapes of "nothing is driving this root": no engine room at
    // all, and an engine room that has not started this slug's driver yet. A driver
    // that disappears between the lookup and the send — an undeclare landing
    // mid-request — is the same case one instant later, and answers as such rather
    // than inventing a fourth outcome.
    let engine = match state.engines.get() {
        Some(engines) => engines.engine(&slug).await,
        None => None,
    };
    match engine {
        Some(engine) if engine.sync().await.is_ok() => Ok(Reply::ok(SyncData::ACCEPTED)),
        _ => Err(no_engine(&slug)),
    }
}

/// `POST /api/roots/remove` — undeclare a root and delete it from disk.
#[inline]
pub async fn remove_root(
    State(state): State<AppState>,
    body: Result<Json<RemoveRootRequest>, JsonRejection>,
) -> Result<Reply<RemoveRootData>, Response> {
    let Ok(Json(request)) = body else {
        return Err(invalid_request("missing slug"));
    };
    let slug = request.slug;
    let removal = if request.force {
        Removal::Forced
    } else {
        Removal::Guarded
    };
    let remove_failed = |error: OpsError| failed(ErrorCode::RemoveFailed, "remove failed", error);
    declared(&state, &slug, remove_failed).await?;

    // On the lane: delete-on-disk-then-undeclare must not interleave with this
    // root's in-flight reconcile, which would otherwise observe the half-deleted
    // root as declared-but-missing and re-clone what the operator just removed.
    lane(
        &state,
        "remove_root",
        &slug,
        {
            let (home, slug) = (state.config.home.clone(), slug.clone());
            move || roots::remove(&home, &slug, removal)
        },
        failure,
    )
    .await?
    .map_err(remove_failed)?;
    // The nudge v1 sent the watcher: a removed root's engine is torn down by the
    // reconcile pass that follows, never by an explicit stop call.
    state.reconcile.poke();
    Ok(Reply::ok(RemoveRootData { removed: slug }))
}

/// `POST /api/worktrees/remove` — git-remove one worktree, then undeclare it. No
/// reconcile nudge: unlike a root, a worktree has no engine to tear down.
#[inline]
pub async fn remove_worktree(
    State(state): State<AppState>,
    body: Result<Json<RemoveWorktreeRequest>, JsonRejection>,
) -> Result<Reply<RemoveWorktreeData>, Response> {
    let Ok(Json(request)) = body else {
        return Err(invalid_request("missing slug or name"));
    };
    let (slug, name) = (request.slug, request.name);
    let remove_failed = |error: OpsError| failed(ErrorCode::RemoveFailed, "remove failed", error);
    declared(&state, &slug, remove_failed).await?;

    // On the lane, unlike the root check: listing worktrees runs `git worktree list`
    // and one `git status` per tree against the same repository the engine may be
    // mid-reconcile in. The check and the remove are one job, so nothing queued on
    // the lane runs between them.
    lane(
        &state,
        "remove_worktree",
        &slug,
        {
            let (home, slug, name) = (state.config.home.clone(), slug.clone(), name.clone());
            move || {
                worktrees::list(&home, &slug)?
                    .iter()
                    .any(|tree| tree.name == name && tree.declared)
                    .then(|| worktrees::remove(&home, &slug, &name))
                    .transpose()
            }
        },
        failure,
    )
    .await?
    .map_err(remove_failed)?
    .ok_or_else(|| {
        error_response(
            StatusCode::NOT_FOUND,
            ApiError::new(ErrorCode::NotFound, "worktree not declared")
                .with_data(json!({"slug": slug, "name": name})),
        )
    })?;
    Ok(Reply::ok(RemoveWorktreeData { removed: name }))
}

/// The declaredness check the root routes share: read off the manifest, off any lane
/// (see the module doc), and an undeclared slug is a 404 with the slug in
/// `error.data`. A manifest that will not read at all is `failed`'s to answer — "I
/// cannot tell" is not "no such root".
async fn declared(
    state: &AppState,
    slug: &str,
    failed: impl FnOnce(OpsError) -> Response,
) -> Result<(), Response> {
    let (home, owned) = (state.config.home.clone(), slug.to_owned());
    ops(move || roots::list(&home).map(|listed| listed.iter().any(|root| root.slug == owned)))
        .await?
        .map_err(failed)?
        .then_some(())
        .ok_or_else(|| {
            error_response(
                StatusCode::NOT_FOUND,
                ApiError::new(ErrorCode::NotFound, "root not declared")
                    .with_data(json!({"slug": slug})),
            )
        })
}

/// `POST /api/doctor` — diagnose (`dry_run`) or converge the worktree environment,
/// report pool levels beside the share report, and run the git-plumbing checks.
///
/// A body-less POST is a whole-home, non-dry, non-fixing run — v1's controller read
/// its params with a strict `== true`, so an absent field was false. A body that is
/// present but malformed is still a 422: that is a client bug, not a default.
///
/// The raw body, not an optional `Json`: axum's optional extractor reads a request
/// with no `Content-Type` at all as *no body*, so `{"slug":"o/r","dry_run":true}` sent
/// unlabelled would silently become the default — a scoped dry run executed as a
/// whole-home materializing converge. Emptiness decides whether there is a body;
/// the content type is then a requirement, not a discriminator.
///
/// **Per-root, on each root's own lane, even for the whole-home form**, and under a
/// [`DOCTOR_BUDGET`] per root. Doctor mutates symlinks inside worktrees and reads git
/// beside them; running the sweep off-lane — or on one root's lane — would race the
/// engine reconciling any of the others. Roots run concurrently, and their reports
/// concatenate in declared order, exactly as the single composed call would have
/// produced them.
///
/// **A slow root is skipped, not fatal — in the whole-home form.** v1's fan-out let a
/// root that missed its budget contribute nothing while every other root's answer
/// still came back; here it contributes a `root`/`unavailable` check, so it is named
/// rather than merely absent, and its engine status still travels in `statuses`. A
/// request that *named* a slug is answered strictly: the caller asked about one root
/// and an empty report would read as "nothing wrong".
///
/// `statuses` carries every running engine's status, and is the only place `cloning`
/// and `degraded` are observable: neither is derivable from disk, so a root mid-clone
/// or stopped on a terminal fault is invisible to every other check doctor runs. A
/// daemon with no engine room (a caller that claimed the reconcile mailbox) reports
/// none, which is honest — nothing is driving those roots.
///
/// **A root this pass migrated off the legacy layout is nudged afterwards.** Its
/// engine refused to clone over that layout and is resting on `degraded`, which
/// convergence is push-based (invariant `push-only`) and nothing here re-derives:
/// the root would read `degraded` over a now-realized disk until some unrelated
/// event moved it. The migration is that event, so this route delivers it — the same
/// `roots_changed` a manifest change sends, and the reason `--fix` is the whole of
/// the operator's recovery rather than `--fix` plus a restart.
#[inline]
pub async fn doctor(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Reply<DoctorData>, Response> {
    // Empty is the documented default run, anything else must be JSON and must say so.
    // An unlabelled non-empty body is refused rather than ignored: silently dropping it
    // turns the caller's request into a different, more destructive one.
    let request = if body.iter().all(u8::is_ascii_whitespace) {
        DoctorRequest::default()
    } else {
        // axum's own `Json` rule: the `application/json` essence or any
        // `application/…+json` structured suffix, parameters ignored
        let declares_json = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
            })
            .is_some_and(|essence| {
                essence == "application/json"
                    || (essence.starts_with("application/") && essence.ends_with("+json"))
            });
        if !declares_json {
            return Err(invalid_request(
                "doctor request body must be sent as application/json",
            ));
        }
        serde_json::from_slice(&body)
            .map_err(|_error| invalid_request("malformed doctor request"))?
    };
    let home = state.config.home.clone();
    let scoped = request.slug.is_some();

    // A named slug must be a declared root before it keys a lane or builds a path: the
    // raw string would otherwise migrate a foreign checkout named by absolute path, or
    // run `o/r/` on a lane `o/r`'s engine does not serialize against.
    let slugs: Vec<_> = ops({
        let (home, slug) = (home.clone(), request.slug.clone());
        move || {
            slug.map_or_else(
                || roots::list(&home),
                |named| roots::declared(&home, &named).map(|root| vec![root]),
            )
        }
    })
    .await?
    .map_err(doctor_failed)?
    .into_iter()
    .map(|root| root.slug)
    .collect();

    let mut data = DoctorData::default();

    // Spawned first, awaited after: the roots run on their own lanes concurrently,
    // and awaiting the handles in order is what keeps the report in declared order.
    let passes: Vec<_> = slugs
        .iter()
        .map(|slug| {
            let (state, slug) = (state.clone(), slug.clone());
            tokio::spawn(async move { root_pass(&state, slug, request.dry_run, request.fix).await })
        })
        .collect();

    let mut migrated = Vec::new();
    for (slug, handle) in slugs.into_iter().zip(passes) {
        let outcome = handle
            .await
            .unwrap_or_else(|error| Err(format!("the doctor pass panicked: {error}")));
        match outcome {
            Ok(pass) => {
                if pass.migrated {
                    migrated.push(slug.clone());
                }
                data.report.extend(pass.report);
                data.pools.extend(pass.pools);
                data.checks.extend(pass.checks);
            }
            // The caller named this root; an empty report would read as "nothing
            // wrong" about the one thing it asked about.
            Err(reason) if scoped => return Err(doctor_failed(reason)),
            Err(reason) => data.checks.push(unavailable_root(&slug, reason)),
        }
    }

    // The whole-home rows lead the report, as offline, but run after the root passes so
    // they read the home a `--fix` left. Off any lane: they read no git, and must answer
    // even when every root is wedged.
    let mut checks = ops({
        let slug = request.slug.clone();
        move || ops_doctor::home_checks(&home, slug.as_deref())
    })
    .await?;
    checks.append(&mut data.checks);
    data.checks = checks;

    if let Some(engines) = state.engines.get() {
        data.statuses = engines.statuses(request.slug.as_deref()).await;
        // After the report, so it describes the home doctor found rather than the one
        // the nudge is on its way to producing. A migrated root is `degraded` in
        // `statuses` — that is what the operator's `--fix` just cleared — and the
        // nudge is what turns it `ready` without waiting for an unrelated event.
        for slug in migrated {
            if let Some(engine) = engines.engine(&slug).await {
                tracing::info!(slug = %slug, "root migrated off the legacy layout; re-deriving");
                engine.roots_changed();
            }
        }
    }
    Ok(Reply::ok(data))
}

/// One root's doctor pass: the share converge, the pool read, and the plumbing
/// checks, as a single job on that root's lane.
///
/// One job because they are one round trip: splitting them would put the checks
/// behind whatever the engine queued between the two, and read a repository the
/// converge had already moved on from.
#[expect(
    clippy::single_call_fn,
    reason = "the body of the task `doctor` spawns once per root"
)]
async fn root_pass(
    state: &AppState,
    slug: String,
    dry_run: bool,
    fix: bool,
) -> Result<RootPass, String> {
    let home = state.config.home.clone();
    let job = state.lanes.run_as(
        "doctor",
        &slug,
        Priority::Foreground,
        {
            let slug = slug.clone();
            move || {
                // Observed here rather than read out of the report, because a *successful*
                // migration contributes nothing to it: `doctor::run` reports one row per
                // root it could not migrate and stays silent on the ones it did. Both
                // reads sit inside this job, so they bracket the migration on the same
                // lane the migration ran on and no other writer can move the root between
                // them.
                let was_legacy = layout::legacy(&home, &slug).is_some();
                let (report, pools) = ops_doctor::run(&home, Some(&slug), dry_run, fix)?;
                Ok::<_, OpsError>(RootPass {
                    checks: ops_doctor::root_checks(&home, &slug),
                    migrated: was_legacy && layout::legacy(&home, &slug).is_none(),
                    pools,
                    report,
                })
            }
        },
        failure,
    );

    let deadline = state.clock.deadline(DOCTOR_BUDGET);
    match wait::within(deadline, &*state.clock, job).await {
        Some(Ok(pass)) => pass.map_err(|error| error.to_string()),
        Some(Err(error)) => Err(error.to_string()),
        None => Err(format!(
            "the root exceeded doctor's {}s budget",
            DOCTOR_BUDGET.as_secs()
        )),
    }
}

/// The row a root that did not answer contributes to a whole-home report.
#[expect(
    clippy::single_call_fn,
    reason = "a lazy step: it runs only for a root that missed its budget"
)]
fn unavailable_root(slug: &str, reason: String) -> Check {
    Check {
        check: CheckKind::Root,
        status: CheckStatus::Unavailable,
        slug: Some(slug.to_owned()),
        name: None,
        detail: Some(reason),
    }
}

/// No such route. Rendered in the envelope like everything else — v1's framework
/// fallback wrote a *second* hand-built copy of the shape, and this crate has one.
#[inline]
pub async fn not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ApiError::new(ErrorCode::Error, "Not Found"),
    )
}

/// The route exists but not for this method.
#[inline]
pub async fn method_not_allowed() -> Response {
    error_response(
        StatusCode::METHOD_NOT_ALLOWED,
        ApiError::new(ErrorCode::Error, "Method Not Allowed"),
    )
}

/// Run a synchronous grove-ops call off the async worker threads, **without** taking
/// a lane — for reads that write nothing and must not queue behind a clone. The
/// `Err` half is already a response: a panicking op is not part of any route's
/// vocabulary, so it answers 500 `error` rather than being dressed up as a domain
/// failure.
async fn ops<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> Result<T, Response> {
    spawn_blocking(call).await.map_err(task_failed)
}

/// An op that produced no result at all.
fn task_failed(error: impl Display) -> Response {
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        ApiError::new(ErrorCode::Error, format!("ops task failed: {error}")),
    )
}

/// Run a grove-ops call on `slug`'s lane, serialized against every other writer for
/// that root.
///
/// Foreground: a client is waiting on this request, so it drains ahead of the
/// engine's queued convergence work — but never preempts the op already running, so
/// a remove issued mid-clone waits out that clone.
async fn lane<T: Send + 'static>(
    state: &AppState,
    op: &'static str,
    slug: &str,
    call: impl FnOnce() -> T + Send + 'static,
    failed: impl FnOnce(&T) -> Option<String> + Send + 'static,
) -> Result<T, Response> {
    state
        .lanes
        .run_as(op, slug, Priority::Foreground, call, failed)
        .await
        .map_err(|error| match error {
            // v1's `ops_busy`: the root's queue is at its bound, which means it is
            // wedged rather than merely busy. 503 with the readiness vocabulary —
            // "come back", not "your request was wrong".
            LaneError::Busy => error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                ApiError::new(ErrorCode::Unavailable, error.to_string())
                    .with_data(json!({"slug": slug})),
            ),
            LaneError::Lost => task_failed(error),
        })
}

fn invalid_request(message: &str) -> Response {
    error_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        ApiError::new(ErrorCode::InvalidRequest, message),
    )
}

/// No engine is driving the named root, so nothing could record a sync request.
///
/// 503 rather than 404 or 500: the root **is** declared, and the engine set starts one
/// on the next `roots_changed` — so this is a "come back", the same shape a saturated
/// lane answers with. Accepting instead would drop the request on the floor while
/// telling the caller it was recorded.
#[expect(
    clippy::single_call_fn,
    reason = "a lazy step: it runs only when `sync` finds no engine driving the root"
)]
fn no_engine(slug: &str) -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ApiError::new(
            ErrorCode::Unavailable,
            "no engine is driving this root yet; retry in a moment",
        )
        .with_data(json!({"slug": slug})),
    )
}

/// A doctor run that reached the ops layer and failed there.
fn doctor_failed(reason: impl Display) -> Response {
    failed(ErrorCode::DoctorFailed, "doctor failed", reason)
}

/// A request that reached the ops layer and failed there — a remove, a doctor run,
/// or a sync whose manifest would not read. `error.data.reason` carries the ops
/// message; the category (`grove_ops::Error::code`) stays out of the HTTP code,
/// which classifies the *request*, not the operation.
fn failed(code: ErrorCode, message: &str, reason: impl Display) -> Response {
    error_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        ApiError::new(code, message).with_data(json!({"reason": reason.to_string()})),
    )
}

/// A boot status as `error.data` — `{"status":"stopping"}`, or the degraded variant
/// with its reason beside it.
fn data_of(status: &BootStatus) -> Value {
    serde_json::to_value(status).unwrap_or_else(|_| json!({"status": status.as_str()}))
}

#[cfg(test)]
mod tests {
    use super::data_of;
    use crate::app::{AppState, router};
    use crate::config::Config;
    use crate::logs::LogRing;
    use axum::body::{Body, to_bytes};
    use axum::http::header::{CONTENT_TYPE, HOST};
    use axum::http::{Request, StatusCode};
    use grove_api::BootStatus;
    use grove_ops::clock::{Clock, SystemClock};
    use grove_ops::testfix;
    use serde_json::{Value, json};
    use std::fs::remove_file;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use tower::ServiceExt as _;

    /// The `error.data` payloads the contract table names, byte for byte.
    #[test]
    fn health_error_data_is_the_boot_status_object() {
        assert_eq!(
            data_of(&BootStatus::Stopping),
            json!({"status": "stopping"})
        );
        assert_eq!(data_of(&BootStatus::Booting), json!({"status": "booting"}));
        assert_eq!(
            data_of(&BootStatus::Degraded {
                reason: "ops_incompatible".into()
            }),
            json!({"status": "degraded", "reason": "ops_incompatible"}),
            "the reason a health gate rolls back on travels in the payload"
        );
    }

    /// An absolute slug discards `home` in every path built from it, so a worktree
    /// remove that listed before it checked would run git — and that repo's
    /// `core.fsmonitor` — in any directory the caller names, on a lane keyed by it.
    #[tokio::test]
    async fn worktrees_remove_404s_a_foreign_slug_before_running_git() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (home, foreign) = (testfix::home_with_root(&tmp), tmp.path().join("foreign"));
        let marker = tmp.path().join("pwned");
        testfix::git(
            tmp.path(),
            &["clone", "-q", "--bare", "src", "foreign/bare"],
        );
        let bare = foreign.join("bare");
        let monitor = format!("touch {}; false", marker.display());
        testfix::git(&bare, &["config", "core.fsmonitor", &monitor]);
        testfix::git(
            &bare,
            &["worktree", "add", "-q", "-b", "x", "../wt", "main"],
        );
        remove_file(&marker).unwrap_or_default();

        let config = Config::new(&home, SocketAddr::from(([127, 0, 0, 1], 7777))).unwrap();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let logs = Arc::new(LogRing::new(Arc::clone(&clock), config.log_level));
        let state = AppState::new(config, clock, logs).0;
        let body = json!({"slug": foreign, "name": "wt"}).to_string();
        let response = router(state.clone())
            .oneshot(
                Request::post("/api/worktrees/remove")
                    .header(HOST, "127.0.0.1:7777")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let bytes = to_bytes(response.into_body(), usize::MAX).await;
        let envelope: Value = serde_json::from_slice(&bytes.unwrap()).unwrap();
        assert_eq!(envelope["error"]["code"], "not_found");
        assert!(!marker.exists(), "the foreign repo's fsmonitor ran");
        assert_eq!(state.lanes.active(), 0, "a foreign slug keyed a lane");
    }
}
