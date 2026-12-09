//! grove-ops — synchronous git/repository + manifest operations for grove.
//!
//! The local mutation layer, and a library only: the CLI, the daemon's per-root
//! lanes, and the offline realizer all call it in-process. The authority is the
//! files — `manifest.toml` (desired state) and git on disk (actual state); this
//! crate is how anyone with local filesystem access changes them.

#![expect(
    clippy::pub_use,
    reason = "the flat error surface every crate imports; clippy rejects an item-level expect on a `use`"
)]

pub mod clock;
pub mod doctor;
pub mod env;
mod error;
pub mod git;
pub mod layout;
pub mod manifest;
pub mod pool;
pub mod roots;
pub mod telemetry;
// Shared git/home fixtures. `test-util` publishes them to OTHER crates' tests (the
// daemon's HTTP suite needs a real cloned root to remove); the feature is off by
// default and belongs under `[dev-dependencies]` only, so they cannot link into the
// shipped binary.
#[cfg(any(test, feature = "test-util"))]
pub mod testfix;
pub mod wire;
pub mod worktrees;

pub use error::{Error, Result};

use opentelemetry_http as _;
use std::env::var_os;
use std::path::{Path, PathBuf};

/// The data dir every grove process reads and writes.
///
/// `GROVE_HOME`, else `$HOME/.grove`, else `./.grove`. **One resolution, called by
/// all three entry points** — the CLI's dispatch, the launcher's
/// [`ServerControl`](../grove/struct.ServerControl.html), and the daemon's
/// `Config::from_env`. It lives in the crate that owns the on-disk layout beside
/// [`roots::root_dir`], because a second spelling of this rule is a split brain
/// between what `grove serve` realizes, what `grove on` pid-files, and what the
/// offline realizer writes — and nothing would fail while the copies agreed.
#[inline]
#[must_use]
pub fn home() -> PathBuf {
    var_os("GROVE_HOME").map_or_else(
        || {
            let home = var_os("HOME").unwrap_or_else(|| ".".into());
            PathBuf::from(home).join(".grove")
        },
        PathBuf::from,
    )
}

/// The unix socket `home`'s daemon serves its API on: `<home>/run/grove.sock`.
///
/// Derived from the home and nothing else, so a client pointed at a home can only
/// reach that home's daemon. The daemon creates `run/` owner-only; the path must fit
/// a `sockaddr_un` (104 bytes on macOS), which bounds how deep a home may sit.
#[inline]
#[must_use]
pub fn socket(home: &Path) -> PathBuf {
    home.join("run/grove.sock")
}

/// Realize the whole manifest offline.
///
/// Adopt undeclared on-disk bares (global discovery), then reconcile every declared
/// root (clone declared-but-missing). A per-root clone/guard failure becomes an
/// `Applied{status: Failed}` rather than aborting the sweep. The single-realizer
/// composition the offline CLI (`grove apply`) drives directly; a running daemon
/// drives it per-root through its engines.
#[inline]
pub fn apply(home: &Path) -> Result<Vec<roots::Applied>> {
    drop(roots::adopt(home)?);
    Ok(roots::list(home)?
        .iter()
        .map(|root| {
            roots::reconcile_one(home, &root.slug).unwrap_or_else(|err| roots::Applied {
                slug: root.slug.clone(),
                status: wire::ReconcileStatus::Failed,
                default_branch: None,
                error: Some(format!("{err:#}")),
            })
        })
        .collect())
}

/// End-to-end ops scenarios at the public library seam.
///
/// The op inventory the daemon's routes are built against. These carry over the
/// dispatch tests the v1 Port binary held: same scenarios, same assertions, no
/// framing. They live here rather than in `tests/` because they lean on [`testfix`],
/// which is `#[cfg(any(test, feature = "test-util"))] pub` — off by default, and a
/// `[dev-dependencies]` opt-in for the crates that need it.
#[cfg(test)]
mod tests {
    use super::apply;
    use crate::doctor::run as doctor;
    use crate::{env, git, manifest, pool, roots, testfix, wire, worktrees};
    use std::fs::{symlink_metadata, write};
    use std::path::PathBuf;
    use tempfile::TempDir;

    const SLUG: &str = "o/r";

    /// A home with `o/r` cloned from a *writable* source repo (the returned path),
    /// so a test may commit to the remote. `testfix::home_with_root`'s source is the
    /// process-lifetime template and must never be written to.
    fn home_with_writable_src(tmp: &TempDir) -> (PathBuf, PathBuf) {
        let src = tmp.path().join("src");
        testfix::fixture_repo(&src);
        let home = tmp.path().join("home");
        drop(roots::add(&home, SLUG, src.to_str().unwrap()).unwrap());
        (home, src)
    }

    /// `add` → `list` → `remove`: the root CRUD trio, with delete-on-disk before
    /// undeclare (D4) observable as a vanished root dir *and* a vanished entry.
    #[test]
    fn root_add_list_remove_round_trip() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = home_with_writable_src(&tmp);

        let declared = roots::list(&home).unwrap();
        assert_eq!(declared.len(), 1);
        assert_eq!(declared[0].slug, SLUG);
        assert!(roots::trunk_dir(&home, SLUG).is_dir());

        roots::remove(&home, SLUG, roots::Removal::Guarded).unwrap();
        assert!(roots::list(&home).unwrap().is_empty());
        assert!(!roots::root_dir(&home, SLUG).exists());
        assert!(!roots::code_dir(&home, SLUG).exists());
    }

    /// `roots.adopt` + `root.reconcile` composed: an on-disk bare nobody declared is
    /// adopted, then realized — the whole `grove apply` sweep in one call.
    #[test]
    fn apply_adopts_an_undeclared_bare_then_realizes_it() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = home_with_writable_src(&tmp);
        // undeclare, leaving the bare + trunk on disk: exactly what adopt is for
        manifest::remove_root(&home.join("manifest.toml"), SLUG).unwrap();
        assert!(roots::list(&home).unwrap().is_empty());

        let applied = apply(&home).unwrap();

        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].slug, SLUG);
        assert_eq!(applied[0].status, wire::ReconcileStatus::Present);
        assert!(applied[0].error.is_none());
    }

    /// A root that cannot be cloned is captured as `failed` rather than aborting the
    /// sweep — the healthy root beside it still reconciles.
    #[test]
    fn apply_reports_a_failed_root_without_aborting_the_sweep() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = home_with_writable_src(&tmp);
        // A local path that is not a repository: the clone fails at gix with no
        // resolver and no socket. A URL here would make the assertion depend on the
        // network answering NXDOMAIN, and cost gix's 20s connect bound where it
        // doesn't (an ISP wildcard, a captive portal).
        manifest::add_root(
            &home.join("manifest.toml"),
            "o/bad",
            tmp.path().join("not-a-repo").to_str().unwrap(),
        )
        .unwrap();

        let applied = apply(&home).unwrap();

        let bad = applied
            .iter()
            .find(|outcome| outcome.slug == "o/bad")
            .unwrap();
        assert_eq!(bad.status, wire::ReconcileStatus::Failed);
        assert!(bad.error.is_some(), "the failure travels with the outcome");
        let good = applied.iter().find(|outcome| outcome.slug == SLUG).unwrap();
        assert_eq!(good.status, wire::ReconcileStatus::Present);
    }

    /// The `doctor` op on an empty home: a well-formed empty report, not an error.
    #[test]
    fn doctor_on_an_empty_home_returns_an_empty_report() {
        let tmp = TempDir::new().unwrap();
        let (report, pools) = doctor(tmp.path(), None, true, false).unwrap();
        assert!(report.is_empty());
        assert!(pools.is_empty());
    }

    /// The realized half: doctor converges the declared shares and reports the pool
    /// level beside them — the operator's window on an under-filled pool.
    #[test]
    fn doctor_materializes_shares_and_reports_pool_levels() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root_and_worktree(&tmp);
        let manifest_path = home.join("manifest.toml");
        manifest::add_share(&manifest_path, SLUG, "symlink", &[".env"]).unwrap();
        // a target with nothing warmed yet — the under-filled pool doctor exists to
        // surface; `pool::status` omits roots with neither a target nor a slot
        manifest::set_pool_size(&manifest_path, SLUG, 1).unwrap();

        let (report, pools) = doctor(&home, Some(SLUG), false, false).unwrap();

        assert!(
            report.iter().any(|outcome| outcome.path == ".env"),
            "the declared share is reported"
        );
        let link = roots::code_dir(&home, SLUG).join("feat/.env");
        assert!(
            symlink_metadata(&link).unwrap().is_symlink(),
            "materialized as a link, not a copy"
        );
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].slug, SLUG);
        assert_eq!(pools[0].observed, 0);
        assert_eq!(pools[0].target, 1);
    }

    /// `worktree.list`'s payload for an *unrealized* root: every leg answers rather
    /// than aborting the read — no worktrees, a zero pool count, one `Error` share row
    /// naming the missing root, and `trunk_status` `None` rather than an error, so a
    /// dashboard renders mid-clone.
    #[test]
    fn worktree_list_carries_shares_and_pool_count() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();

        assert!(worktrees::list(home, SLUG).unwrap().is_empty());
        assert_eq!(worktrees::pool_count(home, SLUG).unwrap(), 0);

        let shares = env::diagnose(home, Some(SLUG)).unwrap();
        assert_eq!(shares.len(), 1, "one row, reporting the unopenable root");
        assert_eq!(shares[0].status, env::ShareStatus::Error);

        assert!(
            roots::trunk_status(home, SLUG).unwrap().is_none(),
            "unrealized root has no status"
        );
    }

    /// The realized half of the pair above: a root with a trunk checkout on disk reports
    /// its git drift inline, so the dashboard reads status and worktrees in one call.
    #[test]
    fn worktree_list_carries_trunk_git_status() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);

        let status = roots::trunk_status(&home, SLUG).unwrap().unwrap();

        assert_eq!(status.branch.as_deref(), Some("main"));
        assert_eq!(status.staged, 0);
        assert_eq!(status.unstaged, 0);
        assert!(status.head.is_some(), "a realized trunk has a head");
    }

    /// `root.sync`: a fetched commit fast-forwards the trunk, and a second sync over
    /// the same tip is `already_current` — the report is flat and fully populated.
    #[test]
    fn root_sync_fast_forwards_then_reports_already_current() {
        let tmp = TempDir::new().unwrap();
        let (home, src) = home_with_writable_src(&tmp);
        {
            write(src.join("NEW.md"), "more").unwrap();
            let id = ["-c", "user.email=t@grove", "-c", "user.name=grove"];
            testfix::git(&src, &[&id[..], &["add", "."]].concat());
            testfix::git(&src, &[&id[..], &["commit", "-q", "-m", "NEW.md"]].concat());
        }

        let report = roots::sync(&home, SLUG).unwrap();
        assert!(report.fetched);
        assert_eq!(report.trunk, git::FastForward::Updated);
        assert_eq!(report.stale_slots_pruned, 0);
        assert!(!report.tip.is_empty());

        let again = roots::sync(&home, SLUG).unwrap();
        assert_eq!(again.trunk, git::FastForward::AlreadyCurrent);
    }

    /// Syncing a root with nothing on disk is `not_ready` — a *transient* wire code,
    /// so the daemon's engine retries it on the next event instead of degrading. The
    /// category, not just the failure, is the contract.
    #[test]
    fn root_sync_on_an_unrealized_root_reports_not_ready() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = home_with_writable_src(&tmp);

        let err = roots::sync(&home, "o/none").unwrap_err();

        assert_eq!(err.code(), "not_ready");
    }

    /// `pool.size` is the read-only declared target (default 0, opt-in); `pool.fill`
    /// adds exactly one warm slot per call.
    #[test]
    fn pool_size_defaults_to_zero_and_fill_adds_one_slot() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = home_with_writable_src(&tmp);

        assert_eq!(pool::size(&home, SLUG).unwrap(), 0);
        assert_eq!(pool::fill(&home, SLUG).unwrap(), 1);
        assert_eq!(pool::fill(&home, SLUG).unwrap(), 2);
    }

    /// `pool.promote` consumes a warm slot; promoting against an empty pool is
    /// `Cold(Empty)` — a fallback signal, not an error.
    #[test]
    fn pool_promote_promotes_then_reports_cold_empty() {
        let tmp = TempDir::new().unwrap();
        let (home, _src) = home_with_writable_src(&tmp);
        let _filled = pool::fill(&home, SLUG).unwrap();

        let promoted = pool::promote(&home, SLUG, "feat", "feature/x", Some("main")).unwrap();
        assert!(matches!(promoted, pool::Promotion::Promoted));

        let cold = pool::promote(&home, SLUG, "feat2", "y", Some("main")).unwrap();
        assert!(matches!(
            cold,
            pool::Promotion::Cold(pool::ColdReason::Empty)
        ));
    }
}
