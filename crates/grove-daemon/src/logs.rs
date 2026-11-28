//! The log ring — v1's `LogBuffer`, as a `tracing` layer.
//!
//! A bounded ring of the last [`CAPACITY`] lines, plus a broadcast of each line as it
//! lands. `GET /api/events` carries both: the ring in the snapshot it opens with, the
//! broadcast as `log` frames after that. Nothing else reads it; the daemon's own
//! diagnostics still go to stderr through whatever subscriber the process installed.
//!
//! ## Why a channel of its own, beside the event bus
//!
//! The [`EventBus`](crate::EventBus) carries level-triggered state: "something
//! changed, re-read it". Losing one of those costs a moment of staleness. A log line
//! is the opposite — it *is* the information, and a dropped one is gone. Sharing a
//! buffer would let a chatty minute evict pending state events and leave a UI stale
//! for the wrong reason, so the two are separate channels with separate capacities
//! and separate lag handling: the bus's overflow triggers a resync, this one's is
//! reported as a count of lines nobody will see.
//!
//! ## What a line may carry
//!
//! A `tracing` event carries whatever fields its macro was given, and a stream that
//! forwarded all of them would publish whatever a future `warn!` happens to attach.
//! So the layer records a fixed shape — level, target, message — plus only the
//! [`FIELDS`] grove itself keys on, and renders every value through [`redact`], which
//! strips URL userinfo. Anything else is dropped at the layer, before it can reach a
//! subscriber.

use std::collections::VecDeque;
use std::fmt::{self, Debug};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::UNIX_EPOCH;

use grove_api::events::{LogField, LogLevel, LogLine};
use grove_ops::clock::Clock;
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

/// How many lines the ring holds. v1's `LogBuffer` size, carried.
pub const CAPACITY: usize = 500;

/// How many lines a live subscriber may fall behind before it is told how many it lost.
///
/// Smaller than the ring: a subscriber this far behind is not going to catch
/// up, and the ring is what a reconnect reads anyway.
pub const CHANNEL_DEPTH: usize = 256;

/// The default capture level: `debug` and `trace` are dropped.
///
/// The ring is a UI affordance, and one debug-level module can produce thousands of
/// lines a second; what reaches an operator's screen should be what grove chose to
/// say out loud. `GROVE_LOG_RING` raises or lowers it.
pub const DEFAULT_LEVEL: Level = Level::INFO;

/// The structured fields a line may carry, alphabetically. Everything grove's own
/// `tracing` macros key on, and nothing else — see the module doc.
pub const FIELDS: &[&str] = &[
    "bind", "code", "count", "engines", "error", "from", "home", "kind", "missed", "name",
    "outcome", "path", "pool", "pruned", "reason", "slug", "status", "target", "to", "version",
];

/// The bounded ring, and the broadcast beside it.
pub struct LogRing {
    clock: Arc<dyn Clock>,
    level: Level,
    lines: Mutex<VecDeque<LogLine>>,
    tx: broadcast::Sender<LogLine>,
}

impl Debug for LogRing {
    #[expect(
        clippy::renamed_function_params,
        reason = "a one-letter name would trip `min_ident_chars`"
    )]
    #[inline]
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("LogRing")
            .field("level", &self.level)
            .finish_non_exhaustive()
    }
}

impl LogRing {
    /// The `tracing` layer that feeds this ring. Install it beside whatever else the
    /// process logs through; it writes nowhere else.
    #[inline]
    #[must_use]
    pub fn layer(self: &Arc<Self>) -> LogLayer {
        LogLayer {
            ring: Arc::clone(self),
        }
    }

    /// Build a line from a `tracing` event's parts. Separated from the layer so the
    /// whitelist and the redaction are testable without a subscriber.
    fn line(&self, metadata: &Metadata<'_>, message: String, fields: Vec<LogField>) -> LogLine {
        let level = match *metadata.level() {
            Level::ERROR => LogLevel::Error,
            Level::WARN => LogLevel::Warn,
            Level::INFO => LogLevel::Info,
            Level::DEBUG => LogLevel::Debug,
            _ => LogLevel::Trace,
        };
        LogLine {
            at_ms: self.now_ms(),
            level,
            target: metadata.target().to_owned(),
            message,
            fields,
        }
    }

    /// A poisoned ring is not a reason to stop serving: the guarded value is a deque
    /// of owned lines, so a panicking holder cannot have left it half-built.
    fn lines(&self) -> MutexGuard<'_, VecDeque<LogLine>> {
        self.lines.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A ring capturing at `level`, stamping through `clock`.
    #[inline]
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, level: Level) -> Self {
        Self {
            clock,
            level,
            lines: Mutex::new(VecDeque::with_capacity(CAPACITY)),
            tx: broadcast::channel(CHANNEL_DEPTH).0,
        }
    }

    /// Milliseconds since the Unix epoch, read through the clock seam — a *label* on
    /// a line, never a budget (see `Clock::wall`). `pub(crate)` so the stream's own
    /// synthetic lines are stamped the same way rather than re-deriving the epoch
    /// arithmetic beside it.
    pub(crate) fn now_ms(&self) -> u64 {
        self.clock
            .wall()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            })
    }

    /// The ring's contents, oldest first — what a snapshot carries.
    #[inline]
    #[must_use]
    pub fn recent(&self) -> Vec<LogLine> {
        self.lines().iter().cloned().collect()
    }

    /// Append one line, evicting the oldest once full, and publish it.
    ///
    /// Public so the SSE seam can be tested without installing a global subscriber:
    /// a process has exactly one, and a test that needed it could not run beside its
    /// neighbours.
    #[inline]
    pub fn record(&self, line: LogLine) {
        {
            let mut lines = self.lines();
            if lines.len() == CAPACITY {
                let _evicted = lines.pop_front();
            }
            lines.push_back(line.clone());
        }
        // Errs only when nobody is attached, which is the daemon's ordinary state.
        let _sent = self.tx.send(line);
    }

    /// Every line recorded from now on.
    #[inline]
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<LogLine> {
        self.tx.subscribe()
    }
}

/// The `tracing` layer half of a [`LogRing`].
#[derive(Clone, Debug)]
pub struct LogLayer {
    ring: Arc<LogRing>,
}

#[expect(
    clippy::missing_trait_methods,
    reason = "every other `Layer` hook keeps its default; this layer only listens for events"
)]
impl<S: Subscriber> Layer<S> for LogLayer {
    /// Tells the subscriber not to evaluate callsites this layer would drop anyway.
    /// A hint, not a filter: a sibling layer wanting `debug` still gets it, because
    /// the composed hint is the most verbose of the layers'.
    #[inline]
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::from_level(self.ring.level))
    }

    #[inline]
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        // `Level`'s ordering is verbosity: TRACE is the greatest, ERROR the least.
        if *metadata.level() > self.ring.level {
            return;
        }
        let mut collector = Collector::default();
        event.record(&mut collector);
        self.ring.record(
            self.ring
                .line(metadata, collector.message, collector.fields),
        );
    }
}

/// Pulls the message and the whitelisted fields out of one event.
#[derive(Default)]
struct Collector {
    fields: Vec<LogField>,
    message: String,
}

impl Collector {
    fn push(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = redact(value);
        } else if FIELDS.contains(&field.name()) {
            self.fields.push(LogField {
                name: field.name().to_owned(),
                value: redact(value),
            });
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "typed values the whitelist never keys on fall back to `record_debug` by default"
)]
impl Visit for Collector {
    #[inline]
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.push(field, &format!("{value:?}"));
    }

    #[inline]
    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(field, value);
    }
}

/// Strip URL userinfo from a value on its way onto the wire.
///
/// A clone URL is the one piece of grove's own data that can carry a secret
/// (`https://user:token@host/…`), and it reaches a log line through git's stderr as
/// often as through a field grove wrote deliberately. v1 redacted `grove.url` on its
/// spans; this is the same rule applied where every value passes.
#[inline]
#[must_use]
pub fn redact(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some((head, after)) = rest.split_once("://") {
        out.push_str(head);
        out.push_str("://");
        // Userinfo ends at the last `@` before the authority's own delimiters: a raw
        // `@` in a password is the userinfo's, not the host's.
        let (authority, _) =
            after.split_at(after.find(['/', '?', '#', ' ']).unwrap_or(after.len()));
        if let Some(host) = authority
            .rfind('@')
            .and_then(|at| after.split_at(at).1.strip_prefix('@'))
        {
            out.push_str("***@");
            rest = host;
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Parse a level name for `GROVE_LOG_RING`; anything unrecognized takes `default`
/// rather than failing a boot over a log setting.
#[inline]
#[must_use]
pub fn parse_level(raw: Option<&str>, default: Level) -> Level {
    match raw.map(|raw| raw.trim().to_ascii_lowercase()).as_deref() {
        Some("error") => Level::ERROR,
        Some("warn") => Level::WARN,
        Some("info") => Level::INFO,
        Some("debug") => Level::DEBUG,
        Some("trace") => Level::TRACE,
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::{CAPACITY, DEFAULT_LEVEL, LogRing, parse_level, redact};
    use grove_api::events::LogLevel;
    use grove_ops::clock::{TEST_EPOCH_SECS, TestClock};
    use std::sync::Arc;
    use tracing::Level;
    use tracing::level_filters::LevelFilter;
    use tracing::subscriber::with_default;
    use tracing_subscriber::layer::SubscriberExt as _;

    fn ring(level: Level) -> Arc<LogRing> {
        Arc::new(LogRing::new(Arc::new(TestClock::new()), level))
    }

    /// The layer's whole contract in one pass: the message, the whitelisted field,
    /// the level, and the timestamp read through the clock seam.
    #[test]
    fn a_captured_event_becomes_a_line() {
        let ring = ring(DEFAULT_LEVEL);
        let subscriber = tracing_subscriber::registry().with(ring.layer());
        with_default(subscriber, || {
            tracing::info!(slug = "o/r", "engine reconciled");
        });

        let lines = ring.recent();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].message, "engine reconciled");
        assert_eq!(lines[0].level, LogLevel::Info);
        assert_eq!(lines[0].fields.len(), 1);
        assert_eq!(lines[0].fields[0].name, "slug");
        assert_eq!(lines[0].fields[0].value, "o/r");
        assert_eq!(lines[0].at_ms, TEST_EPOCH_SECS * 1000);
        assert!(lines[0].target.starts_with("grove_daemon"));
    }

    /// The whitelist, from both directions: a field grove keys on travels, and one it
    /// does not is dropped at the layer rather than published.
    #[test]
    fn an_unlisted_field_never_reaches_a_line() {
        let ring = ring(DEFAULT_LEVEL);
        let subscriber = tracing_subscriber::registry().with(ring.layer());
        with_default(subscriber, || {
            tracing::warn!(slug = "o/r", authorization = "hunter2", "careful");
        });

        let fields = &ring.recent()[0].fields;
        assert_eq!(fields.len(), 1, "{fields:?}");
        assert_eq!(fields[0].name, "slug");
    }

    /// Debug is dropped by default — the ring is what an operator reads, not a
    /// firehose — even beside a sibling layer that wants everything; raising the
    /// level turns it back on, each line keeping its own level.
    #[test]
    fn debug_is_dropped_at_the_default_level_and_kept_when_asked_for() {
        for (level, want) in [
            (DEFAULT_LEVEL, &[][..]),
            (Level::DEBUG, &[LogLevel::Debug][..]),
            (Level::TRACE, &[LogLevel::Debug, LogLevel::Trace][..]),
        ] {
            let ring = ring(level);
            let subscriber = tracing_subscriber::registry()
                .with(ring.layer())
                .with(LevelFilter::TRACE);
            with_default(subscriber, || {
                tracing::debug!("chatter");
                tracing::trace!("more");
            });
            let levels: Vec<_> = ring.recent().into_iter().map(|line| line.level).collect();
            assert_eq!(levels, want, "at {level}");
        }
    }

    /// A URL's userinfo never reaches the wire — in a field or in the message.
    #[test]
    fn userinfo_is_redacted_wherever_it_appears() {
        assert_eq!(
            redact("clone https://alice:t0ken@github.com/o/r.git failed"),
            "clone https://***@github.com/o/r.git failed"
        );
        assert_eq!(redact("git@github.com:o/r.git"), "git@github.com:o/r.git");
        assert_eq!(redact("https://github.com/o/r"), "https://github.com/o/r");
        assert_eq!(
            redact("a https://u:p@x/1 and b https://v:q@y/2"),
            "a https://***@x/1 and b https://***@y/2"
        );
        assert_eq!(redact("https://u:p@ss@host/o/r"), "https://***@host/o/r");

        let ring = ring(DEFAULT_LEVEL);
        let subscriber = tracing_subscriber::registry().with(ring.layer());
        with_default(subscriber, || {
            tracing::error!(error = "fatal: https://u:p@host/o/r.git", "clone failed");
        });
        assert_eq!(
            ring.recent()[0].fields[0].value,
            "fatal: https://***@host/o/r.git"
        );
    }

    /// Bounded, and it drops the *oldest*: a ring that shed new lines would show an
    /// operator the start of an incident and none of it.
    #[test]
    fn the_ring_holds_the_newest_lines_only() {
        let ring = ring(DEFAULT_LEVEL);
        let subscriber = tracing_subscriber::registry().with(ring.layer());
        with_default(subscriber, || {
            for n in 0..CAPACITY + 10 {
                tracing::info!(count = n, "line");
            }
        });

        let lines = ring.recent();
        assert_eq!(lines.len(), CAPACITY);
        assert_eq!(
            lines[0].fields[0].value, "10",
            "the oldest ten were evicted"
        );
        assert_eq!(
            lines[CAPACITY - 1].fields[0].value,
            (CAPACITY + 9).to_string()
        );
    }

    /// Every recorded line also reaches a live subscriber — the SSE stream's half.
    #[tokio::test]
    async fn a_subscriber_sees_each_line_as_it_lands() {
        let ring = ring(DEFAULT_LEVEL);
        let mut rx = ring.subscribe();
        let subscriber = tracing_subscriber::registry().with(ring.layer());
        with_default(subscriber, || tracing::info!("hello"));

        assert_eq!(rx.recv().await.unwrap().message, "hello");
    }

    #[test]
    fn the_ring_level_reads_the_usual_names_and_ignores_nonsense() {
        assert_eq!(parse_level(Some("debug"), DEFAULT_LEVEL), Level::DEBUG);
        assert_eq!(parse_level(Some(" WARN "), DEFAULT_LEVEL), Level::WARN);
        assert_eq!(parse_level(Some("loud"), DEFAULT_LEVEL), DEFAULT_LEVEL);
        assert_eq!(parse_level(None, DEFAULT_LEVEL), DEFAULT_LEVEL);
    }
}
