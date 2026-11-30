//! `OTel` export for grove-ops.
//!
//! Off unless `GROVE_TELEMETRY` is set **and** `GROVE_OTLP_TRACES_ENDPOINT` names a
//! collector — there is no default destination, so opting in never exports repo
//! identity to a host nobody named. When on, an op runs in a span optionally parented
//! to a W3C `traceparent` its caller supplies.
//!
//! The transport is OTLP/HTTP with a JSON body, the shape floodgate's `POST /api/span`
//! takes, through a batch span processor: finished spans queue and a thread of the
//! processor's own posts them every few seconds over reqwest-blocking, so an export
//! never sits on an op or a runtime thread. An `Origin` of the endpoint's own
//! `scheme://authority` rides every post, because a loopback collector that refuses a
//! write without one (floodgate does) would otherwise answer 403. [`redact_url`] and
//! the attribute discipline are transport-independent.
//!
//! `grove serve` calls [`init`] after its subscriber and holds the [`Telemetry`]
//! handle until the runtime has drained; dropping it flushes what is queued. The
//! daemon's lane runs each named op through [`in_op`]. See
//! `docs/architecture.html#telemetry`.

use std::convert::Infallible;
use std::env::var;
use std::fmt::Display;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result as AnyResult;
use opentelemetry::{
    Context, KeyValue, Value, global,
    propagation::{Extractor, TextMapPropagator as _},
    trace::{SpanKind, Status, TraceContextExt as _, Tracer as _},
};
use opentelemetry_otlp::{Protocol, SpanExporter, WithExportConfig as _, WithHttpConfig as _};
use opentelemetry_sdk::{Resource, propagation::TraceContextPropagator, trace::SdkTracerProvider};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Provider handle. Flushes + shuts down on drop so a one-shot process exports
/// its spans before exit. `None` when telemetry is off.
#[derive(Debug)]
pub struct Telemetry(Option<SdkTracerProvider>);

struct Traceparent<'header>(&'header str);

impl Drop for Telemetry {
    #[inline]
    fn drop(&mut self) {
        if let Some(provider) = self.0.as_ref() {
            drop(provider.force_flush());
            drop(provider.shutdown());
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the default `get_all` wraps the one value, which is right for a single header"
)]
impl Extractor for Traceparent<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        key.eq_ignore_ascii_case("traceparent").then_some(self.0)
    }

    fn keys(&self) -> Vec<&str> {
        vec!["traceparent"]
    }
}

/// Initialise `OTel` if `GROVE_TELEMETRY` opts in; otherwise a no-op handle.
#[inline]
#[must_use]
pub fn init() -> Telemetry {
    init_with(|key| var(key).ok())
}

/// [`init`] over an injected environment.
///
/// Edition 2024 makes `set_var` unsafe, and this workspace forbids unsafe, so the
/// tests reach the opt-in through here.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the tests inject the environment through it"
    )
)]
fn init_with(env: impl Fn(&str) -> Option<String>) -> Telemetry {
    if !matches!(
        env("GROVE_TELEMETRY").as_deref(),
        Some("1" | "true" | "yes")
    ) {
        return Telemetry(None);
    }

    // No default destination. Spans carry `grove.slug` and a redacted `grove.url`,
    // so a built-in fallback host would make opting telemetry in an opt-in to
    // exporting repo identity somewhere the operator never named. Unset is a
    // no-op handle, not an egress — and so is empty, which otlp would otherwise
    // resolve through OTEL_EXPORTER_OTLP_* to localhost:4318.
    match env("GROVE_OTLP_TRACES_ENDPOINT")
        .filter(|endpoint| !endpoint.is_empty())
        .map(build)
    {
        Some(Ok(provider)) => {
            global::set_tracer_provider(provider.clone());
            ENABLED.store(true, Ordering::Relaxed);
            Telemetry(Some(provider))
        }
        _ => Telemetry(None),
    }
}

#[expect(
    clippy::single_call_fn,
    reason = "the lazy step `init_with` maps over the configured endpoint"
)]
fn build(endpoint: String) -> AnyResult<SdkTracerProvider> {
    // a loopback collector may refuse a write that carries no Origin (floodgate does)
    let origin = endpoint.split_once("://").map(|(scheme, after)| {
        format!("{scheme}://{}", after.split('/').next().unwrap_or_default())
    });
    let exporter = SpanExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpJson)
        .with_endpoint(endpoint)
        .with_headers(
            origin
                .map(|origin| ("Origin".to_owned(), origin))
                .into_iter()
                .collect(),
        )
        // bound each post so a slow/hung OTLP endpoint can't pin the batch thread
        .with_timeout(Duration::from_secs(5))
        .build()?;

    let provider = SdkTracerProvider::builder()
        // the batch processor posts from its own thread, never from an op or the runtime
        .with_batch_exporter(exporter)
        .with_resource(Resource::builder().with_service_name("grove").build())
        .build();

    Ok(provider)
}

/// Run `work` in a `grove-ops.<op>` span carrying `grove.slug`; just `work` when telemetry is off.
///
/// The span times `work` only, so a lane op's queue wait is not in it. `failed` reads the
/// result: `Some(why)` marks the span an error with that message, as [`in_span`] does for an
/// `Err`; [`failure`] reads a `Result`.
#[inline]
pub fn in_op<T, F: FnOnce() -> T, G: FnOnce(&T) -> Option<String>>(
    op: &str,
    slug: &str,
    work: F,
    failed: G,
) -> T {
    in_span(op, None, || {
        set_attr("grove.slug", slug.to_owned());
        let out = work();
        // off, the current span is the invalid one and the status is dropped
        if let Some(why) = failed(&out) {
            Context::current().span().set_status(Status::error(why));
        }
        Ok::<_, Infallible>(out)
    })
    .unwrap_or_else(|never| match never {})
}

/// The message of a `Result`'s error: [`in_op`]'s `failed` for an op that returns one.
#[inline]
#[must_use]
pub fn failure<T, E: Display>(result: &Result<T, E>) -> Option<String> {
    result.as_ref().err().map(ToString::to_string)
}

/// Run `op_fn` inside a `grove-ops.<op>` span parented to `traceparent` (when present).
///
/// Marks the span failed if `op_fn` returns `Err` so a failed op doesn't look
/// successful in the trace. No-op — just calls `op_fn` — when telemetry is off.
#[inline]
pub fn in_span<T, E: Display, F: FnOnce() -> Result<T, E>>(
    op: &str,
    traceparent: Option<&str>,
    op_fn: F,
) -> Result<T, E> {
    if !ENABLED.load(Ordering::Relaxed) {
        return op_fn();
    }

    let parent = traceparent.map_or_else(Context::new, |header| {
        TraceContextPropagator::new().extract(&Traceparent(header))
    });
    let tracer = global::tracer("grove-ops");
    let span = tracer
        .span_builder(format!("grove-ops.{op}"))
        .with_kind(SpanKind::Server)
        .start_with_context(&tracer, &parent);

    let _guard = parent.with_span(span).attach();
    let result = op_fn();
    if let Some(err) = result.as_ref().err() {
        Context::current()
            .span()
            .set_status(Status::error(err.to_string()));
    }
    result
}

/// Set an attribute on the currently-active `grove-ops` span.
///
/// No-op when telemetry is off. High-cardinality values (slugs, URLs) belong here on
/// spans, never as metric labels. **Redact secrets first** — a clone URL can carry an
/// embedded token; pass it through [`redact_url`] before setting `grove.url`.
#[inline]
pub fn set_attr<V: Into<Value>>(key: &'static str, value: V) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    Context::current()
        .span()
        .set_attribute(KeyValue::new(key, value));
}

/// Strip any `userinfo@` (embedded credentials) from a URL before it becomes a span
/// attribute or log field.
///
/// A private-repo clone URL like `https://x-access-token:SECRET@github.com/o/r.git` —
/// the standard agent-driven pattern — must never ship its token to the OTLP backend.
/// Returns the URL with the `user[:pass]@` segment removed; input without a
/// `scheme://authority` shape (scp-style `git@host:o/r`, which carries no password) is
/// returned unchanged.
#[inline]
#[must_use]
pub fn redact_url(url: &str) -> String {
    let Some((scheme, after)) = url.split_once("://") else {
        return url.to_owned();
    };
    // the authority ends at the first `/`, `?`, or `#` (RFC 3986) — bounding only
    // at `/` would mis-classify a query/fragment as part of the host
    let authority_end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let (authority, rest) = after.split_at(authority_end);
    match authority.rsplit_once('@') {
        Some((_userinfo, host)) => format!("{scheme}://{host}{rest}"),
        None => url.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::env::var_os;
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread::spawn;

    use opentelemetry::propagation::Extractor as _;

    use super::{Traceparent, failure, in_op, in_span, init, init_with, redact_url, set_attr};

    fn env<'pairs>(
        pairs: &'pairs [(&'pairs str, &'pairs str)],
    ) -> impl Fn(&str) -> Option<String> + 'pairs {
        move |key| {
            pairs
                .iter()
                .find(|pair| pair.0 == key)
                .map(|pair| pair.1.to_owned())
        }
    }

    /// One process, one lifecycle: `ENABLED` and the global provider are
    /// process-wide, so the off paths run before the opt-in flips them.
    #[test]
    fn exports_spans_only_to_a_named_collector() {
        // off unless the operator's own shell opted in
        assert!(init().0.is_none() | var_os("GROVE_TELEMETRY").is_some());
        assert!(init_with(env(&[("GROVE_TELEMETRY", "1")])).0.is_none());
        // empty is unset too: otlp would fall back to OTEL_* and then localhost:4318
        for endpoint in ["", "not a uri"] {
            let pairs = [
                ("GROVE_TELEMETRY", "1"),
                ("GROVE_OTLP_TRACES_ENDPOINT", endpoint),
            ];
            assert!(init_with(env(&pairs)).0.is_none(), "{endpoint:?}");
        }
        set_attr("grove.slug", "off");
        assert_eq!(in_span("off", None, || Ok::<_, String>(7)), Ok(7));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/v1/traces", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        let _server = spawn(move || {
            for stream in listener.incoming() {
                let mut reader = BufReader::new(stream.unwrap());
                let mut len = 0;
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    let _read = reader.read_line(&mut line).unwrap();
                    head.push_str(&line.to_ascii_lowercase());
                    if let Some((_, value)) =
                        line.to_ascii_lowercase().split_once("content-length:")
                    {
                        len = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                tx.send((head, body)).unwrap();
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 0\r\n\r\n")
                    .unwrap();
            }
        });
        let telemetry = init_with(env(&[
            ("GROVE_TELEMETRY", "true"),
            ("GROVE_OTLP_TRACES_ENDPOINT", endpoint.as_str()),
        ]));
        let parent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let clone = || {
            set_attr("grove.slug", "o/r");
            Ok::<_, String>(())
        };
        assert_eq!(in_span("clone", Some(parent), clone), Ok(()));
        assert_eq!(in_span("fetch", None, || Err::<(), _>("boom")), Err("boom"));
        assert_eq!(in_op("sync", "o/s", || Ok::<_, String>(5), failure), Ok(5));
        assert_eq!(
            in_op("pull", "o/p", || Err::<(), _>("nope"), failure),
            Err("nope")
        );
        // dropping the handle flushes the batch
        drop(telemetry);

        let posts: Vec<(String, Vec<u8>)> = rx.try_iter().collect();
        let head = &posts[0].0;
        assert!(head.contains("post /v1/traces"), "{head}");
        assert!(head.contains(&format!(
            "origin: {}",
            endpoint.trim_end_matches("/v1/traces")
        )));
        assert!(head.contains("application/json"), "{head}");
        let sent = posts
            .iter()
            .flat_map(|post| post.1.clone())
            .collect::<Vec<u8>>();
        // the body is pretty-printed; none of the needles holds a space
        let text: String = String::from_utf8(sent)
            .unwrap()
            .split_whitespace()
            .collect();
        // JSON: names, the attribute, the status message and the parent's ids
        for needle in [
            "\"grove-ops.clone\"",
            "\"grove-ops.fetch\"",
            "\"grove-ops.sync\"",
            "\"stringValue\":\"o/r\"",
            "\"stringValue\":\"o/s\"",
            "\"stringValue\":\"grove\"",
            "\"message\":\"boom\"",
            "\"message\":\"nope\"",
            "\"grove-ops.pull\"",
            "4bf92f3577b34da6a3ce929d0e0e4736",
            "00f067aa0ba902b7",
        ] {
            assert!(text.contains(needle), "{needle} missing from {text}");
        }
        assert_eq!(Traceparent(parent).keys(), ["traceparent"]);
    }

    #[test]
    fn redact_url_strips_embedded_credentials() {
        assert_eq!(
            redact_url("https://x-access-token:TOKEN@github.com/o/r.git"),
            "https://github.com/o/r.git"
        );
        assert_eq!(redact_url("https://user@host/o/r"), "https://host/o/r");
        assert_eq!(redact_url("ssh://git@host:22/o/r"), "ssh://host:22/o/r");
        // No userinfo, no scheme, or scp-style: returned unchanged.
        assert_eq!(
            redact_url("https://github.com/o/r.git"),
            "https://github.com/o/r.git"
        );
        assert_eq!(
            redact_url("git@github.com:o/r.git"),
            "git@github.com:o/r.git"
        );
        assert_eq!(redact_url("https://host"), "https://host");
        // A `?`/`#` before any `/` ends the authority — the host isn't mangled and a
        // query value isn't promoted to be the host.
        assert_eq!(
            redact_url("https://host.com?next=user@example.com"),
            "https://host.com?next=user@example.com"
        );
        assert_eq!(
            redact_url("https://user:secret@host?token=abc"),
            "https://host?token=abc"
        );
    }
}
