//! The three guards every request passes: host, readiness, then mutation.
//!
//! All are compensating controls for an unauthenticated API, and all retire only
//! when served-mode auth lands — together with the loopback bind gate they are the
//! whole of carried law 10.

use std::net::{IpAddr, SocketAddr};

use axum::extract::{Request, State};
use axum::http::header::{HOST, ORIGIN};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use grove_api::{ApiError, BootStatus, ErrorCode};

use crate::app::AppState;
use crate::reply::error_response;

/// Routes that answer while the daemon is draining or degraded.
///
/// Health, so the state stays *observable* — it is what `grove upgrade`'s smoke reads
/// to decide a release went bad — shutdown, so a late or repeated stop request
/// (and stopping an already-degraded daemon) is not itself 503'd, and the reconcile
/// nudge, which only schedules a roots read and is how a daemon degraded by an
/// unreadable manifest learns it was fixed.
// ※ readiness-whitelist
const READINESS_WHITELIST: [&str; 3] = [
    "/api/health",
    "/api/daemon/shutdown",
    "/api/roots/reconcile",
];

/// The **fixed** allowlist of hosts an `Origin` — and, with the bind address, a
/// `Host` — may name.
///
/// Fixed, never the request's own `Host` header, is what makes this a DNS-rebinding
/// defense rather than a decoration: a page served from `evil.example` still sends
/// `Origin: https://evil.example` and `Host: evil.example` after its name has been
/// rebound to 127.0.0.1, so both fail this list where an origin-matches-host check
/// would pass.
// ※ unauthenticated-api
const LOOPBACK_ORIGINS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// Refuse any request whose `Host` is not a loopback name or the bind address.
///
/// The read half of the rebinding defense: a rebound page's GET is same-origin to
/// its browser, so it carries no `Origin` for [`mutation`] to refuse, but its `Host`
/// still names the attacker. Every route, reads and the event stream included. A
/// missing or unparseable `Host` fails closed — no browser omits it, and every
/// client grove ships addresses the daemon by the literal it bound.
#[inline]
pub async fn host(State(bind): State<SocketAddr>, request: Request, next: Next) -> Response {
    let allowed = request
        .headers()
        .get(HOST)
        .and_then(|host| authority_host(host.to_str().ok()?))
        .is_some_and(|host| {
            LOOPBACK_ORIGINS
                .iter()
                .any(|name| name.eq_ignore_ascii_case(host))
                || host.parse::<IpAddr>() == Ok(bind.ip())
        });
    if allowed {
        return next.run(request).await;
    }
    error_response(
        StatusCode::FORBIDDEN,
        ApiError::new(ErrorCode::Forbidden, "request host refused"),
    )
}

/// 503 every non-whitelisted `/api` route while the daemon is draining or degraded.
///
/// Note what is *not* gated: `booting`. v1's plug tested only `:stopping` and
/// `{:degraded,_}`, and its endpoint was listening before the post-boot ready signal
/// — so a request arriving in that window was served. Carried as written; in v2 the
/// window runs from `Daemon::bind` to the watcher's first roots read.
#[inline]
pub async fn readiness(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if !is_api(path) || READINESS_WHITELIST.contains(&path) {
        return next.run(request).await;
    }
    let message = match state.boot.status() {
        BootStatus::Stopping => "server is draining",
        BootStatus::Degraded { .. } => "server is degraded",
        BootStatus::Booting | BootStatus::Ready => return next.run(request).await,
    };
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ApiError::new(ErrorCode::Unavailable, message),
    )
}

/// Refuse a state-changing `/api` request that carries a non-loopback `Origin`.
///
/// Safe methods pass untouched. For the rest the rule is v1's, verbatim: allow when
/// there is **no `Origin`** — the CLI and every other non-browser client send none,
/// so dropping this allowance breaks every mutation grove itself performs — or when
/// the origin's host is one of [`LOOPBACK_ORIGINS`].
///
/// Residual, accepted until auth lands: another app already on a loopback port can
/// present a loopback origin. Closing that needs request authentication, which is
/// the work this guard stands in for.
// ※ mutation-guard
#[inline]
pub async fn mutation(request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let safe = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if safe || !is_api(path) {
        return next.run(request).await;
    }
    let allowed = request.headers().get(ORIGIN).is_none_or(|origin| {
        origin
            .to_str()
            .ok()
            .and_then(origin_host)
            .is_some_and(|host| LOOPBACK_ORIGINS.contains(&host))
    });
    if allowed {
        return next.run(request).await;
    }
    error_response(
        StatusCode::FORBIDDEN,
        ApiError::new(ErrorCode::Forbidden, "cross-origin request refused"),
    )
}

/// Whether a path is on the JSON API — the surface v1 put behind its `:api`
/// pipeline. Prefix-matched on the *segment*, so a hypothetical `/apidocs` is not
/// swept in by a bare `starts_with("/api")`.
fn is_api(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

/// The host of an `Origin` header value (`scheme://host[:port]`).
///
/// `None` for anything that is not that shape — `null` from a sandboxed frame, a
/// bare host, an authority carrying userinfo — and a `None` host is refused, so the
/// unparseable cases fail closed rather than matching an empty string against the
/// allowlist.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the one non-test caller is `mutation`; the tests call it directly"
    )
)]
fn origin_host(origin: &str) -> Option<&str> {
    authority_host(origin.split_once("://")?.1.split(['/', '?', '#']).next()?)
}

/// The host of an authority (`host[:port]`, an IPv6 literal bracketed) — the whole
/// of a `Host` header, the tail of an `Origin`. Userinfo yields `None`.
fn authority_host(authority: &str) -> Option<&str> {
    if authority.contains('@') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        // An IPv6 literal: the host is inside the brackets, and the `:`s within it
        // are not the port separator.
        return rest.split_once(']').map(|(host, _)| host);
    }
    let host = authority.split(':').next()?;
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::{LOOPBACK_ORIGINS, READINESS_WHITELIST, is_api, origin_host};
    use crate::app::{AppState, router};
    use crate::config::Config;
    use crate::logs::LogRing;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header::HOST};
    use grove_ops::clock::{Clock, SystemClock};
    use std::net::SocketAddr;
    use std::sync::Arc;
    use tower::ServiceExt as _;

    /// A rebound page's same-origin GET carries no `Origin`, only its own name as
    /// `Host`: it must read neither the snapshot nor the stream, while every name
    /// grove's own clients address the daemon by — the bind literal included — passes.
    #[tokio::test]
    async fn the_host_guard_refuses_a_rebound_read() {
        let home = tempfile::TempDir::new().unwrap();
        let config = Config::new(home.path(), SocketAddr::from(([127, 9, 9, 9], 7777))).unwrap();
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let logs = Arc::new(LogRing::new(Arc::clone(&clock), config.log_level));
        let app = router(AppState::new(config, clock, logs).0);
        for (path, host, status) in [
            (
                "/api/roots",
                Some("evil.example:7777"),
                StatusCode::FORBIDDEN,
            ),
            (
                "/api/events",
                Some("evil.example:7777"),
                StatusCode::FORBIDDEN,
            ),
            (
                "/api/roots",
                Some("localhost@evil.example"),
                StatusCode::FORBIDDEN,
            ),
            ("/api/roots", Some("127.0.0.2:7777"), StatusCode::FORBIDDEN),
            ("/api/roots", None, StatusCode::FORBIDDEN),
            ("/api/roots", Some("LocalHost"), StatusCode::OK),
            ("/api/roots", Some("127.0.0.1:7777"), StatusCode::OK),
            ("/api/roots", Some("[::1]:7777"), StatusCode::OK),
            ("/api/roots", Some("127.9.9.9:7777"), StatusCode::OK),
        ] {
            let request = host.into_iter().fold(Request::get(path), |builder, name| {
                builder.header(HOST, name)
            });
            let response = app
                .clone()
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{path} with Host {host:?}");
        }
    }

    #[test]
    fn the_api_surface_is_matched_by_segment() {
        assert!(is_api("/api") && is_api("/api/health") && is_api("/api/roots/remove"));
        assert!(!is_api("/apidocs"), "a sibling path is not the API");
        assert!(!is_api("/") && !is_api("/health"));
    }

    #[test]
    fn origin_host_reads_the_shapes_a_browser_sends() {
        assert_eq!(origin_host("http://127.0.0.1:7777"), Some("127.0.0.1"));
        assert_eq!(origin_host("https://localhost"), Some("localhost"));
        assert_eq!(origin_host("http://[::1]:7777"), Some("::1"));
        assert_eq!(
            origin_host("https://evil.example:443"),
            Some("evil.example")
        );
        // A rebound attacker origin still names the attacker's host.
        assert_eq!(
            origin_host("http://evil.example:7777"),
            Some("evil.example")
        );
    }

    /// Everything unparseable fails closed: no host means no match, and no match
    /// means refused.
    #[test]
    fn an_unparseable_origin_has_no_host() {
        assert_eq!(origin_host("null"), None);
        assert_eq!(origin_host("127.0.0.1:7777"), None, "no scheme");
        assert_eq!(origin_host("http://"), None, "empty authority");
        assert_eq!(
            origin_host("http://localhost@evil.example"),
            None,
            "userinfo could disguise the real host"
        );
        for host in [origin_host("null"), origin_host("http://")] {
            assert!(!host.is_some_and(|name| LOOPBACK_ORIGINS.contains(&name)));
        }
    }

    /// The two lists are the guards' whole policy, so they are pinned as literals
    /// rather than only exercised through a request.
    #[test]
    fn the_allowlists_are_exactly_v1s() {
        assert_eq!(LOOPBACK_ORIGINS, ["localhost", "127.0.0.1", "::1"]);
        assert_eq!(
            READINESS_WHITELIST,
            [
                "/api/health",
                "/api/daemon/shutdown",
                "/api/roots/reconcile"
            ],
            "widening this list exposes a route on a draining server"
        );
    }
}
