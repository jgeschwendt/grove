//! The warm-worktree pool: pre-checked-out slots under `roots/<slug>/pool/` that
//! `promote` claims into user worktrees near-instantly, skipping a cold checkout.
//!
//! Two ops, both serialized on their root's per-root lane like every other
//! mutation on that root (different roots run in parallel):
//!
//! - [`fill`] adds **one** detached slot at the default-branch tip — and *nothing
//!   else*. No share materialization: a slot sits outside the code dir altogether, so
//!   `env::materialize`'s sibling-of-the-trunk depth invariant doesn't hold there
//!   (links would resolve against the pool, not the trunk), and the promote move would
//!   invalidate them regardless. Slots stay out of the declared set because nothing
//!   under `roots/` strips under the code dir `worktrees::actual` reads.
//! - [`promote`] attaches the branch IN the slot (DWIM, like `worktree_add`), then
//!   claims it into the code dir via `git worktree move` (not a bare rename — that
//!   strips git's gitdir pointers), declares it, and materializes shares (now at
//!   canonical depth).
//!
//! **Crash-safety.** Attaching the branch *before* the move is what makes promote
//! convergent under interruption. Any worktree that ever reaches `<root>/<name>`
//! already carries a branch, so a moved-but-undeclared one is adopted by
//! `worktrees::reconcile` (which only sees branch-carrying worktrees) — there is no
//! window where a *detached* orphan is stranded at the user path (which reconcile
//! could neither adopt nor recreate). An attach failure (e.g. the branch is checked
//! out in another worktree) leaves the slot cleanly detached and reusable. Promote
//! never clobbers an existing `<code>/<name>`.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::roots::{self, bare_dir, code_dir, manifest_path, root_dir};
use crate::{Error, env, git, manifest, worktrees};

/// Why a promote declined.
///
/// Distinct signals so the engine maps `Empty` to refill-then-retry/cold vs
/// `Conflict` to never-clobber.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[expect(
    clippy::exhaustive_enums,
    reason = "the engine and the wire-vocab suite match every reason"
)]
pub enum ColdReason {
    /// `<code>/<name>` already exists — a user worktree we must never overwrite.
    Conflict,
    /// The pool had no free slot to claim.
    Empty,
}

/// The outcome of a [`promote`].
///
/// `Cold` is **not** an error — the caller (the engine) maps it to a cold-create
/// fallback; the reason distinguishes an empty pool from a name collision for
/// logging/telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the realizer matches Promoted against Cold"
)]
pub enum Promotion {
    /// No promote happened; fall back to a cold `worktrees::create`.
    Cold(ColdReason),
    /// A warm slot was claimed and is now the user worktree `<name>`.
    Promoted,
}

/// A root's warm-pool state: slots on disk (`observed`) vs. the declared `target`.
///
/// Surfaced by `grove doctor` so an under-filled pool — a failed background refill
/// only retries on the next event — is operator-visible (the no-polling recovery
/// channel the convergence design relies on).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "field order is the wire key order"
)]
#[expect(
    clippy::exhaustive_structs,
    reason = "the HTTP contract and its consumers build and destructure it with a struct literal"
)]
pub struct PoolStatus {
    /// The root the counts belong to.
    pub slug: String,
    /// Slots on disk now.
    pub observed: usize,
    /// The declared `[pool] size`.
    pub target: u32,
}

/// Add one warm slot at the default-branch tip, detached.
///
/// Idempotent toward a target: each call adds exactly one slot, so N calls converge
/// to N slots. Returns the resulting slot count. Errors if the bare repo is missing —
/// the engine only fills a `:ready` root, so a missing bare is a real fault, not a
/// steady state.
// ※ worktree-depth
#[inline]
pub fn fill(home: &Path, slug: &str) -> Result<usize, Error> {
    manifest::validate_slug(slug).map_err(Error::invalid_input)?;
    let bare = bare_dir(home, slug);
    if !bare.exists() {
        return Err(Error::NotReady(format!(
            "cannot fill pool for {slug}: bare repo missing (root not ready)"
        )));
    }
    // Clear git-level ghosts first. A slot dir removed out-of-band leaves a
    // `prunable` registration: the lowest-free-index pick sees the empty path and
    // takes it, but the detached-add then fails ("missing but already registered"),
    // wedging every fill forever. Pruning drops the stale registration so the slot
    // re-realizes cleanly (and keeps `pool_count` honest). Best-effort — a prune
    // hiccup shouldn't block.
    drop(git::worktree_prune(&bare));
    // Seed at the *trunk* branch, resolved through `roots::trunk` — the manifest's
    // declaration when there is one, the bare's HEAD otherwise. A slot exists to be
    // promoted off, so it has to sit where a cold checkout would start; reading HEAD
    // directly would seed a root that has just declared a new trunk onto the old one.
    let tip = roots::trunk(home, slug).map_err(Error::git)?.branch;
    let pool = pool_dir(home, slug);
    fs::create_dir_all(&pool)
        .with_context(|| format!("create {}", pool.display()))
        .map_err(Error::io)?;
    // the lowest-index free `<pool>/slot-<n>` — collision-free and stable, so a
    // crashed-then-retried fill reuses the same name rather than racing ahead
    let slot = {
        let mut index = 0u32;
        loop {
            let cand = pool.join(format!("slot-{index}"));
            if !cand.exists() {
                break cand;
            }
            index = index.saturating_add(1);
        }
    };
    git::worktree_add_detached(&bare, &slot, &tip).map_err(Error::git)?;
    worktrees::pool_count(home, slug)
}

/// Give one warm slot back — the other half of converging on `[pool] size`, for when
/// the declared target *drops* (or is removed entirely).
///
/// Without it `fill`'s add-only convergence is one-way: a root lowered from `size =
/// 2` to `0` kept both checkouts on disk forever, and `doctor` reported `2/0`
/// indefinitely with no command that could fix it. Returns the resulting slot count.
///
/// Non-forced, like `tree remove`: a slot is grove's own disposable checkout, but if
/// somebody has been working in one, git's refusal is the right answer and the
/// operator sees it in the fill task's outcome.
#[inline]
pub fn reclaim(home: &Path, slug: &str) -> Result<usize, Error> {
    manifest::validate_slug(slug).map_err(Error::invalid_input)?;
    let bare = bare_dir(home, slug);
    if !bare.exists() {
        return Ok(0);
    }
    drop(git::worktree_prune(&bare));
    // The highest-indexed slot, so the surviving ones keep the low names `fill`
    // hands out and a later refill reuses the same path rather than climbing.
    if let Some(slot) = slots(home, slug).map_err(Error::git)?.last() {
        git::worktree_remove(&bare, slot).map_err(Error::git)?;
    }
    worktrees::pool_count(home, slug)
}

/// The declared warm-pool target for `slug` (`[pool] size`, default `0`).
///
/// Read-only: the engine reads this to derive its convergence target, keeping the
/// manifest the single source (never cached daemon-side). Lenient like the other
/// `manifest::*` reads.
#[inline]
pub fn size(home: &Path, slug: &str) -> Result<u32, Error> {
    manifest::pool_size(&manifest_path(home), slug).map_err(Error::io)
}

/// Pool state for one root (`Some`) or every declared root (`None`).
///
/// Roots with neither a target nor any slot are omitted — only pools worth reporting.
#[inline]
pub fn status(home: &Path, slug: Option<&str>) -> Result<Vec<PoolStatus>, Error> {
    let slugs = match slug {
        Some(only) => {
            manifest::validate_slug(only).map_err(Error::invalid_input)?;
            vec![only.to_owned()]
        }
        None => roots::list(home)?
            .into_iter()
            .map(|root| root.slug)
            .collect(),
    };
    let mut out = Vec::new();
    for item in slugs {
        let target = size(home, &item).unwrap_or(0);
        let observed = worktrees::pool_count(home, &item).unwrap_or(0);
        if target > 0 || observed > 0 {
            out.push(PoolStatus {
                slug: item,
                observed,
                target,
            });
        }
    }
    Ok(out)
}

/// Claim a warm slot for the user worktree `<name>` on `branch`.
///
/// The branch starts off `base`/HEAD if new, mirroring the cold `worktrees::create`
/// contract. See the module doc for the attach→move→declare→materialize order and
/// its crash-convergence.
// ※ promote-attach-before-move
#[inline]
pub fn promote(
    home: &Path,
    slug: &str,
    name: &str,
    branch: &str,
    base: Option<&str>,
) -> Result<Promotion, Error> {
    manifest::validate_slug(slug).map_err(Error::invalid_input)?;
    manifest::validate_name(name).map_err(Error::invalid_input)?;

    let dest = code_dir(home, slug).join(name);
    if dest.exists() {
        return Ok(Promotion::Cold(ColdReason::Conflict)); // never clobber a user worktree
    }
    // the slot a promote claims is deterministic: lowest by path, none when empty
    let Some(slot) = slots(home, slug).map_err(Error::git)?.into_iter().next() else {
        return Ok(Promotion::Cold(ColdReason::Empty));
    };

    // Attach the branch IN the slot, BEFORE the move. An interrupted promote (attach
    // fails, or a crash) must never leave a *detached* tree at `<code>/<name>` —
    // reconcile drops detached worktrees, so such an orphan is neither adopted nor
    // recreatable and would wedge the name. Attaching first guarantees any tree that
    // reaches the user path carries a branch (⇒ adoptable); a failed attach leaves the
    // slot cleanly detached and reusable, and the caller cold-falls-back.
    //
    // The start point for a *new* branch is the trunk, named explicitly rather than
    // left to git's `HEAD` fallback: the slot is detached, so that fallback is the
    // commit `fill` happened to seed it at, which a trunk change since then leaves
    // stale. `base` — the caller's own start point — still wins, and the manifest
    // still records exactly what the caller declared, so a warm promote and a cold
    // `worktrees::create` leave identical desired state.
    let trunk = roots::trunk(home, slug).map_err(Error::git)?;
    git::attach_branch(&slot, branch, Some(base.unwrap_or(&trunk.branch))).map_err(Error::git)?;
    git::worktree_move(&bare_dir(home, slug), &slot, &dest).map_err(Error::git)?;
    manifest::add_worktree(&manifest_path(home), slug, name, branch, base).map_err(Error::io)?;
    // The worktree now sits at canonical sibling-of-the-trunk depth, so share targets
    // resolve correctly. Best-effort, like the cold path — a share hiccup must not
    // fail an otherwise-complete promote; reconcile/doctor retries it.
    drop(env::materialize(home, Some(slug), env::Fix::Safe));
    Ok(Promotion::Promoted)
}

/// The registered slot worktrees under [`pool_dir`], sorted by path. `pub(crate)`
/// for `roots::sync`, which prunes slots stranded at a pre-sync tip.
pub(crate) fn slots(home: &Path, slug: &str) -> Result<Vec<PathBuf>> {
    let bare = bare_dir(home, slug);
    if !bare.exists() {
        return Ok(Vec::new());
    }
    let mut out: Vec<PathBuf> = git::worktree_list(&bare)?
        .into_iter()
        .map(|wt| wt.path)
        .filter(|path| worktrees::under_pool(home, slug, path))
        .collect();
    out.sort();
    Ok(out)
}

/// The root's warm pool — `roots/<slug>/pool`.
///
/// Grove's own, beside the bare and outside the code dir: a slot is a disposable
/// detached checkout, not one of the root's checkouts, and the code dir holds nothing
/// but the latter.
#[must_use]
pub(crate) fn pool_dir(home: &Path, slug: &str) -> PathBuf {
    root_dir(home, slug).join("pool")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfix::{self, git};
    use tempfile::TempDir;

    /// A home with one cloned root `o/r` (bare + a `main` trunk checkout).
    fn home_with_root(tmp: &TempDir) -> PathBuf {
        testfix::home_with_root(tmp)
    }

    /// The root's checkouts — where a promote lands one.
    fn code(home: &Path) -> PathBuf {
        code_dir(home, "o/r")
    }

    /// The root's warm pool — where a fill lays a slot.
    fn pool(home: &Path) -> PathBuf {
        pool_dir(home, "o/r")
    }

    #[test]
    fn fill_creates_a_detached_slot_at_head_and_is_idempotent_toward_n() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);

        assert_eq!(fill(&home, "o/r").unwrap(), 1, "first slot");
        assert_eq!(
            fill(&home, "o/r").unwrap(),
            2,
            "second slot — converges to N"
        );

        // Slots exist, are checked out at the tip, and are DETACHED (no branch).
        assert_eq!(pool(&home), home.join("roots/o/r/pool"));
        assert!(pool(&home).join("slot-0/README.md").exists());
        assert!(pool(&home).join("slot-1/README.md").exists());
        assert!(
            !code(&home).join("pool").exists(),
            "the pool is grove's own, never an entry of the code dir"
        );
        let bare = bare_dir(&home, "o/r");
        let detached = git::worktree_list(&bare)
            .unwrap()
            .into_iter()
            .filter(|w| w.path.starts_with(pool(&home)))
            .all(|w| w.branch.is_none());
        assert!(detached, "every slot is detached");
    }

    /// Convergence runs both ways. `fill` alone is add-only, so lowering `pool.size`
    /// (or removing the section) left the slots on disk forever and `doctor`
    /// reporting `2/0` with no command that could fix it.
    #[test]
    fn reclaim_gives_a_slot_back_so_a_lowered_target_converges() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        assert_eq!(fill(&home, "o/r").unwrap(), 1);
        assert_eq!(fill(&home, "o/r").unwrap(), 2);

        assert_eq!(reclaim(&home, "o/r").unwrap(), 1, "the highest slot goes");
        assert!(pool(&home).join("slot-0").exists());
        assert!(!pool(&home).join("slot-1").exists());
        assert_eq!(reclaim(&home, "o/r").unwrap(), 0);
        assert_eq!(reclaim(&home, "o/r").unwrap(), 0, "empty is a no-op");
    }

    #[test]
    fn fill_materializes_no_shares_in_slots() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        manifest::add_share(&manifest_path(&home), "o/r", "symlink", &[".env"]).unwrap();
        drop(env::materialize(&home, Some("o/r"), env::Fix::Safe).unwrap());

        assert_eq!(fill(&home, "o/r").unwrap(), 1);
        // The depth invariant: NO share link in the slot (it would dangle).
        assert!(
            !pool(&home).join("slot-0/.env").exists(),
            "no share link warmed into a slot"
        );
    }

    /// A slot dir removed out-of-band leaves a `prunable` registration. Without the
    /// prune-first in `fill`, the lowest-free-index pick re-takes that path and the
    /// detached-add fails ("missing but already registered"), wedging every
    /// subsequent fill. The fix must prune the ghost and refill cleanly.
    #[test]
    fn fill_refills_after_a_slot_dir_is_deleted_out_of_band() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        assert_eq!(fill(&home, "o/r").unwrap(), 1);
        let slot = pool(&home).join("slot-0");
        assert!(slot.exists());

        fs::remove_dir_all(&slot).unwrap(); // stray `rm -rf`, still registered
        assert_eq!(
            worktrees::pool_count(&home, "o/r").unwrap(),
            0,
            "the ghost slot isn't counted"
        );

        let count = fill(&home, "o/r").unwrap();
        assert!(
            slot.join("README.md").exists(),
            "slot re-realized after prune"
        );
        assert_eq!(count, 1, "pool refilled");
    }

    /// Only `fill` treats a missing bare as a fault: there is nothing to reclaim and
    /// nothing to promote, so those converge quietly and the caller goes cold.
    #[test]
    fn fill_errors_when_the_bare_is_missing_while_reclaim_and_promote_find_no_slot() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        assert_eq!(fill(&home, "o/r").unwrap_err().code(), "not_ready");
        assert_eq!(reclaim(&home, "o/r").unwrap(), 0);
        assert_eq!(
            promote(&home, "o/r", "feat", "feature/x", None).unwrap(),
            Promotion::Cold(ColdReason::Empty)
        );
    }

    #[test]
    fn promote_claims_a_slot_moves_attaches_declares_and_links() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        manifest::add_share(&manifest_path(&home), "o/r", "symlink", &[".env"]).unwrap();
        drop(env::materialize(&home, Some("o/r"), env::Fix::Safe).unwrap());
        assert_eq!(fill(&home, "o/r").unwrap(), 1);

        assert_eq!(
            promote(&home, "o/r", "feat", "feature/x", Some("main")).unwrap(),
            Promotion::Promoted
        );

        // Moved into the code dir at <code>/feat, declared, slot consumed.
        assert!(code(&home).join("feat/README.md").exists());
        assert!(!pool(&home).join("slot-0").exists(), "slot consumed");
        assert_eq!(pool_count_(&home), 0);
        let declared = manifest::list_worktrees(&manifest_path(&home), "o/r").unwrap();
        assert!(
            declared
                .iter()
                .any(|w| w.name == "feat" && w.branch == "feature/x")
        );

        // The branch is attached and the share is materialized at correct depth.
        let bare = bare_dir(&home, "o/r");
        let on = git::worktree_list(&bare)
            .unwrap()
            .into_iter()
            .find(|w| {
                w.path.canonicalize().unwrap() == code(&home).join("feat").canonicalize().unwrap()
            })
            .unwrap();
        assert_eq!(on.branch.as_deref(), Some("feature/x"));
        let link = code(&home).join("feat/.env");
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("../main/.env"));
        fs::write(roots::trunk_dir(&home, "o/r").join(".env"), "SECRET").unwrap();
        assert_eq!(
            fs::read_to_string(&link).unwrap(),
            "SECRET",
            "link resolves"
        );
    }

    fn pool_count_(home: &Path) -> usize {
        worktrees::pool_count(home, "o/r").unwrap()
    }

    /// A dotted worktree name used to be declarable, and with the pool inside the code
    /// dir it destroyed the warm pool: `under_pool` counted the pool DIRECTORY as a
    /// slot, the promote's slot pick sorted it ahead of `slot-0`, and promote's `git
    /// worktree move` carried the whole pool — every slot inside it — into the user's
    /// new worktree. The pool has moved out of reach, and both gates still hold: the
    /// name is refused at the API *and* at the hand-edited-manifest path (what the
    /// watcher exists to serve), and the pool dir is never itself a slot.
    #[test]
    fn a_dotted_name_is_refused_and_the_pool_dir_is_never_a_slot() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        let mpath = manifest_path(&home);

        // The API refuses it outright.
        assert!(
            worktrees::create(&home, "o/r", ".hidden", "feature/x", Some("main")).is_err(),
            "`.hidden` is not a declarable worktree name"
        );

        // A hand-edited declaration is skipped by the reader, so reconcile never
        // realizes a worktree at `<code>/.hidden`.
        let doc = fs::read_to_string(&mpath).unwrap();
        fs::write(
            &mpath,
            format!("{doc}\n[roots.\"o/r\".worktrees.\".hidden\"]\nbranch = \"feature/x\"\n"),
        )
        .unwrap();
        assert!(
            manifest::list_worktrees(&mpath, "o/r")
                .unwrap()
                .iter()
                .all(|w| w.name != ".hidden"),
            "a dotted name never reaches the reconciler"
        );
        drop(worktrees::reconcile(&home, "o/r").unwrap());

        assert_eq!(fill(&home, "o/r").unwrap(), 1);
        assert_eq!(fill(&home, "o/r").unwrap(), 2);
        assert_eq!(pool_count_(&home), 2, "two real slots, no phantom");
        assert!(
            !worktrees::under_pool(&home, "o/r", &pool(&home)),
            "the pool directory is not itself a slot"
        );

        assert_eq!(
            promote(&home, "o/r", "mine", "feature/x", Some("main")).unwrap(),
            Promotion::Promoted
        );
        assert!(
            pool(&home).join("slot-1").is_dir(),
            "the warm pool survives the promote"
        );
        assert_eq!(pool_count_(&home), 1, "exactly one slot was claimed");
        assert!(code(&home).join("mine/README.md").exists());
        assert!(
            !code(&home).join("mine/slot-1").exists(),
            "no slot was carried inside the user worktree"
        );
    }

    #[test]
    fn size_reads_the_declared_target_default_zero() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        assert_eq!(size(&home, "o/r").unwrap(), 0, "opt-in default");
        manifest::set_pool_size(&manifest_path(&home), "o/r", 3).unwrap();
        assert_eq!(size(&home, "o/r").unwrap(), 3);
    }

    #[test]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "git's `@{upstream}` revision syntax, not a format argument"
    )]
    fn promote_of_an_existing_branch_matches_the_cold_path() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        // A branch that lives only on the remote — the cold path DWIMs it into a
        // tracking branch; promote must do the same (no bare `-b`).
        let bare = bare_dir(&home, "o/r");
        git(
            &bare,
            &["update-ref", "refs/remotes/origin/remote-only", "HEAD"],
        );
        assert_eq!(fill(&home, "o/r").unwrap(), 1);

        assert_eq!(
            promote(&home, "o/r", "ro", "remote-only", None).unwrap(),
            Promotion::Promoted
        );
        let upstream = String::from_utf8(
            git::git_command()
                .arg("-C")
                .arg(code(&home).join("ro"))
                .args(["rev-parse", "--abbrev-ref", "remote-only@{upstream}"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(upstream.trim(), "origin/remote-only", "warm == cold DWIM");
    }

    #[test]
    fn promote_on_an_empty_pool_signals_cold_empty() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        assert_eq!(
            promote(&home, "o/r", "feat", "feature/x", Some("main")).unwrap(),
            Promotion::Cold(ColdReason::Empty)
        );
        assert!(!code(&home).join("feat").exists(), "no worktree created");
    }

    #[test]
    fn promote_attach_failure_strands_no_orphan_and_keeps_the_slot() {
        // Attaching the branch BEFORE the move means an attach failure can't leave a
        // detached orphan at the user path. Force the failure by promoting a branch
        // already checked out in another worktree (git refuses a second checkout).
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        worktrees::create(&home, "o/r", "held", "taken", Some("main")).unwrap();
        assert_eq!(fill(&home, "o/r").unwrap(), 1);

        let err = promote(&home, "o/r", "feat", "taken", Some("main"));
        assert!(err.is_err(), "attach of an in-use branch fails");

        // No orphan at the user path, and the warm slot survives intact + detached.
        assert!(!code(&home).join("feat").exists(), "no stranded worktree");
        assert_eq!(pool_count_(&home), 1, "slot not consumed on attach failure");
        let bare = bare_dir(&home, "o/r");
        assert!(
            git::worktree_list(&bare)
                .unwrap()
                .into_iter()
                .filter(|w| w.path.starts_with(pool(&home)))
                .all(|w| w.branch.is_none()),
            "the slot is still detached and reusable"
        );

        // The name is NOT wedged: a fresh cold create of <feat> still works.
        worktrees::create(&home, "o/r", "feat", "feature/y", Some("main")).unwrap();
        assert!(code(&home).join("feat/README.md").exists());
    }

    #[test]
    fn status_reports_observed_vs_target_per_pool() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        manifest::set_pool_size(&manifest_path(&home), "o/r", 2).unwrap();
        assert_eq!(fill(&home, "o/r").unwrap(), 1);

        let reported = status(&home, Some("o/r")).unwrap();
        assert_eq!(
            reported,
            vec![PoolStatus {
                slug: "o/r".into(),
                observed: 1,
                target: 2
            }]
        );
        // A root with neither target nor slots is omitted.
        assert!(
            status(&home, None)
                .unwrap()
                .iter()
                .all(|entry| entry.slug == "o/r")
        );
    }

    #[test]
    fn promote_never_clobbers_an_existing_worktree() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        worktrees::create(&home, "o/r", "feat", "feature/x", Some("main")).unwrap();
        fs::write(code(&home).join("feat/UNCOMMITTED"), "work").unwrap();
        assert_eq!(fill(&home, "o/r").unwrap(), 1);

        assert_eq!(
            promote(&home, "o/r", "feat", "other", Some("main")).unwrap(),
            Promotion::Cold(ColdReason::Conflict)
        );
        // The existing worktree and its uncommitted work are untouched; the slot stays.
        assert_eq!(
            fs::read_to_string(code(&home).join("feat/UNCOMMITTED")).unwrap(),
            "work"
        );
        assert_eq!(pool_count_(&home), 1, "slot not consumed on conflict");
    }

    /// Declare `trunk = <branch>` on the fixture root, in place — the manifest is the
    /// only way to say which branch a root integrates on, and there is no writer for
    /// the key (a root declares it by hand, as an operator would).
    fn declare_trunk(home: &Path, branch: &str) {
        let path = manifest_path(home);
        let toml = fs::read_to_string(&path).unwrap();
        let mut out = String::new();
        for line in toml.lines() {
            out.push_str(line);
            out.push('\n');
            if line.starts_with("url = ") {
                out.push_str("trunk = \"");
                out.push_str(branch);
                out.push_str("\"\n");
            }
        }
        fs::write(&path, out).unwrap();
        assert_eq!(
            roots::trunk(home, "o/r").unwrap().branch,
            branch,
            "the declaration is the resolved trunk"
        );
    }

    /// A second branch one commit ahead of `main`, made in the trunk checkout and left
    /// unchecked-out — a tip that is distinguishable from the fixture's `main` tip.
    fn branch_ahead(home: &Path, branch: &str) {
        let trunk = roots::trunk_dir(home, "o/r");
        let id = ["-c", "user.email=t@grove", "-c", "user.name=grove"];
        git(&trunk, &["switch", "-q", "-c", branch]);
        fs::write(trunk.join("AHEAD"), "ahead").unwrap();
        git(&trunk, &[&id[..], &["add", "."]].concat());
        git(
            &trunk,
            &[&id[..], &["commit", "-q", "-m", "ahead"]].concat(),
        );
        git(&trunk, &["switch", "-q", "main"]);
    }

    /// A slot is seeded at the branch the root *integrates on*, not at whatever the
    /// bare's HEAD still says: a root that has declared a new trunk but not yet
    /// converged would otherwise warm every slot onto the branch it is leaving.
    #[test]
    fn fill_seeds_a_slot_at_the_declared_trunk() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        branch_ahead(&home, "canary");
        declare_trunk(&home, "canary");

        assert_eq!(fill(&home, "o/r").unwrap(), 1);
        assert!(
            pool(&home).join("slot-0/AHEAD").exists(),
            "slot seeded at the declared trunk's tip, not the bare's HEAD"
        );
    }

    /// A slot filled before a trunk change sits at the old tip. Promote must still
    /// branch from the trunk — git's `HEAD` fallback would branch from the stale
    /// commit the slot happens to carry.
    #[test]
    fn promote_branches_from_the_trunk_not_a_stale_slot() {
        let tmp = TempDir::new().unwrap();
        let home = home_with_root(&tmp);
        assert_eq!(fill(&home, "o/r").unwrap(), 1); // seeded at `main`
        branch_ahead(&home, "canary");
        declare_trunk(&home, "canary");

        assert_eq!(
            promote(&home, "o/r", "feat", "feature/x", None).unwrap(),
            Promotion::Promoted
        );
        assert!(
            code(&home).join("feat/AHEAD").exists(),
            "new branch started at the trunk, not at the slot's stale tip"
        );
    }
}
