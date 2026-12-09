//! Daemon configuration.

use std::env;
use std::path::PathBuf;
use std::time::Duration;

use tracing::Level;

use crate::app::DEFAULT_DRAIN;
use crate::engine::DEFAULT_CLONE_LIMIT;
use crate::lane::DEFAULT_IDLE;
use crate::logs::{DEFAULT_LEVEL, parse_level};

/// The version this daemon reports on `/api/health` and `/api/daemon/version`: the
/// release's `YYYY.M.N` when the release workflow stamps `GROVE_VERSION` at build
/// time, else the workspace version.
pub const VERSION: &str = match option_env!("GROVE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// Everything the daemon needs before it can bind: which home it realizes — and so
/// where it listens, [`Config::socket`] — whether the shutdown route is armed, and the
/// version it publishes.
#[derive(Clone, Debug, Eq, PartialEq)]
#[expect(
    clippy::exhaustive_structs,
    reason = "consumers read and assign its fields and the shape is shared across crates"
)]
pub struct Config {
    /// How many roots may hold a clone at once. `GROVE_CLONE_LIMIT`.
    pub clone_limit: usize,
    /// How long the whole graceful drain has once shutdown is requested — open
    /// responses first, then lane work. See [`crate::app::DEFAULT_DRAIN`] for why it
    /// is a bound rather than a target.
    pub drain_budget: Duration,
    /// Whether `POST /api/daemon/shutdown` actually drains the server. Always true
    /// in production; a test that wants the acknowledgement without losing its
    /// server turns it off, exactly as v1's `:enable_shutdown` did.
    pub enable_shutdown: bool,
    /// Whether to watch `manifest.toml` for out-of-band edits.
    ///
    /// **Off in [`Config::new`], on in [`Config::from_env`]** — the deliberate split
    /// v1 expressed as "default on, off in test". The HTTP nudge is the reliable
    /// path and every test drives it; a filesystem watch in a test turns the test's
    /// own writes to its home into autonomous convergence passes racing its
    /// assertions. `GROVE_MANIFEST_FS_WATCH=0` turns it off in production too.
    pub fs_watch: bool,
    /// The home directory the daemon realizes.
    pub home: PathBuf,
    /// How long a per-root lane sits idle before reaping itself.
    pub lane_idle: Duration,
    /// The level at or above which lines enter the log ring `GET /api/events`
    /// streams. `GROVE_LOG_RING`; `debug` and below are dropped by default.
    ///
    /// Separate from `GROVE_LOG`, which is what the *process* writes to stderr:
    /// one is a UI feed, the other a file an operator greps, and wanting a debug
    /// log on disk is not wanting one in a dashboard.
    pub log_level: Level,
    /// The version published on `/api/health` and `/api/daemon/version`.
    pub version: String,
}

impl Config {
    /// Resolve from the environment: `GROVE_HOME` (→ `~/.grove`), `GROVE_CLONE_LIMIT`,
    /// `GROVE_LOG_RING` and `GROVE_MANIFEST_FS_WATCH`.
    #[inline]
    #[must_use]
    pub fn from_env() -> Self {
        // `grove_ops::home`, not a second copy of the rule: the daemon realizes the
        // home the CLI beside it resolves, and a divergence here would be a split
        // brain nothing fails on until the two disagree.
        let mut config = Self::new(grove_ops::home());
        config.fs_watch = flag_value(env::var("GROVE_MANIFEST_FS_WATCH").ok().as_deref(), true);
        // An unparseable or zero limit falls back to the default rather than
        // failing the boot or, worse, reading as "no clones at all".
        config.clone_limit = env::var("GROVE_CLONE_LIMIT")
            .ok()
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .filter(|limit| *limit > 0)
            .unwrap_or(DEFAULT_CLONE_LIMIT);
        config.log_level = parse_level(env::var("GROVE_LOG_RING").ok().as_deref(), DEFAULT_LEVEL);
        config
    }

    /// A config for `home`.
    #[inline]
    #[must_use]
    pub fn new<H: Into<PathBuf>>(home: H) -> Self {
        Self {
            clone_limit: DEFAULT_CLONE_LIMIT,
            drain_budget: DEFAULT_DRAIN,
            enable_shutdown: true,
            fs_watch: false,
            home: home.into(),
            lane_idle: DEFAULT_IDLE,
            log_level: DEFAULT_LEVEL,
            version: VERSION.to_owned(),
        }
    }

    /// The unix socket the daemon listens on: the home's, and no other.
    #[inline]
    #[must_use]
    pub fn socket(&self) -> PathBuf {
        grove_ops::socket(&self.home)
    }

    /// Bound concurrent clones differently.
    #[inline]
    #[must_use]
    pub const fn with_clone_limit(mut self, limit: usize) -> Self {
        self.clone_limit = limit;
        self
    }

    /// Bound the graceful drain at `budget` instead of [`DEFAULT_DRAIN`].
    #[inline]
    #[must_use]
    pub const fn with_drain_budget(mut self, budget: Duration) -> Self {
        self.drain_budget = budget;
        self
    }

    /// Turn the filesystem watch on or off.
    #[inline]
    #[must_use]
    pub const fn with_fs_watch(mut self, enabled: bool) -> Self {
        self.fs_watch = enabled;
        self
    }

    /// Reap idle lanes after `idle` instead of [`DEFAULT_IDLE`].
    #[inline]
    #[must_use]
    pub const fn with_lane_idle(mut self, idle: Duration) -> Self {
        self.lane_idle = idle;
        self
    }

    /// Arm or disarm the shutdown route.
    #[inline]
    #[must_use]
    pub const fn with_shutdown_enabled(mut self, enabled: bool) -> Self {
        self.enable_shutdown = enabled;
        self
    }
}

/// The flag's rule, separated from the environment read so it is testable: `0`,
/// `false`, `no` and `off` are off, anything else present is on, absent is `default`.
///
/// A pure function rather than a test that sets the variable — `std::env::set_var`
/// is `unsafe` in edition 2024 (it races every other thread's `getenv`) and this
/// workspace forbids `unsafe`, so the environment is read at exactly one place and
/// the decision is tested where it lives.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the one non-test caller is `Config::from_env`; the tests call it directly"
    )
)]
fn flag_value(raw: Option<&str>, default: bool) -> bool {
    raw.map_or(default, |raw| {
        !matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::Config;
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn a_config_defaults_to_an_armed_shutdown_and_the_crate_version() {
        let config = Config::new("/tmp/home");
        assert_eq!(config.socket(), Path::new("/tmp/home/run/grove.sock"));
        assert!(config.enable_shutdown);
        assert_eq!(config.version, env!("CARGO_PKG_VERSION"));
        assert!(!config.with_shutdown_enabled(false).enable_shutdown);
    }

    /// The engine-room defaults, and the fs-watch split: a hand-built config (every
    /// test's, and the only constructor that does not read the environment) leaves
    /// the filesystem watch off, so a test's own writes to its home never become
    /// autonomous convergence passes racing its assertions.
    #[test]
    fn a_hand_built_config_leaves_the_fs_watch_off() {
        let config = Config::new("/tmp/home");
        assert!(!config.fs_watch, "fs-watch is opt-in, not opt-out");
        assert_eq!(config.clone_limit, super::DEFAULT_CLONE_LIMIT);
        assert_eq!(config.lane_idle, super::DEFAULT_IDLE);
        assert_eq!(config.drain_budget, super::DEFAULT_DRAIN);
        assert_eq!(config.log_level, super::DEFAULT_LEVEL);

        assert!(config.clone().with_fs_watch(true).fs_watch);
        assert_eq!(config.clone().with_clone_limit(1).clone_limit, 1);
        assert_eq!(
            config
                .clone()
                .with_drain_budget(Duration::from_secs(2))
                .drain_budget,
            Duration::from_secs(2)
        );
        assert_eq!(
            config.with_lane_idle(Duration::from_secs(1)).lane_idle,
            Duration::from_secs(1)
        );
    }

    /// The drain budget must sit under the CLI's own `STOP_GRACE` (10 s), or a
    /// graceful stop always ends in the escalation ladder it exists to avoid.
    #[test]
    fn the_drain_budget_fits_inside_the_cli_stop_grace() {
        assert!(
            super::DEFAULT_DRAIN < Duration::from_secs(10),
            "a drain longer than `grove off`'s grace is a drain that never completes"
        );
    }

    /// The environment flag's spellings, since "the watcher silently stayed on"
    /// is not a failure anything else would surface.
    #[test]
    fn an_off_flag_reads_the_usual_spellings() {
        for raw in ["0", "false", "no", "off", "OFF", " false "] {
            assert!(!super::flag_value(Some(raw), true), "{raw:?} is off");
        }
        for raw in ["1", "true", "yes", ""] {
            assert!(super::flag_value(Some(raw), false), "{raw:?} is on");
        }
        assert!(super::flag_value(None, true), "absent takes the default");
        assert!(!super::flag_value(None, false));
    }
}
