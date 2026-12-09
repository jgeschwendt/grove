//! Doctor: the operator's window on a home, and the only command whose job is to
//! *look* rather than converge.
//!
//! Two halves, deliberately separate:
//!
//! - [`run`] — the share/pool half, carried from v1: converge (or merely diagnose)
//!   the declared `[env]._` shares and read pool levels beside them. It **writes**
//!   unless `dry_run`, and `--fix` is what turns a would-clobber into a backup.
//! - [`checks`] — the git-plumbing half, new in v2. Read-only, always: does the
//!   manifest parse and validate, is the install tree out from under the workspace,
//!   is each root's bare and trunk there, is each declared worktree present and on
//!   the branch it declares, what is on disk that nothing declares, and what code is
//!   sitting there with no root behind it at all.
//!
//! The second half answers what no other read can: a root whose bare survived but
//! whose trunk was deleted, or a worktree quietly sitting on the wrong branch, is
//! otherwise invisible to the one command whose whole purpose is to find it. The
//! vocabulary is contract — see `docs/api.html#doctor`. Findings are
//! **report-only** — `--fix` is scoped to shares plus the one legacy-layout
//! migration, because every other plumbing finding here is either a human's edit to
//! reconcile with (drift, a bad declaration) or a job the reconciler already owns (a
//! missing clone), and doctor silently re-cloning under an operator asking "what is
//! wrong?" is the opposite of a diagnosis.
//!
//! The migration is the exception because nothing else can make it: reconcile is
//! additive and would clone a second root beside the legacy one rather than rename
//! what is there, so a root laid down under the old layout has no other path forward.
//! It runs in [`run`] — the writing half — and the [`CheckKind::LegacyLayout`] row
//! that [`root_checks`] emits afterwards is what reports the outcome: `ok` once the
//! root is on the current layout, and the finding again, with the reason, when the
//! migration refused or failed.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};

use crate::layout::{self, Half};
use crate::{Result, env, git, manifest, pool, roots, worktrees};

/// The install/workspace split's migration (`docs/index.html` §Decisions).
///
/// Doctor is report-only, so this string *is* the fix: an operator reads it and runs
/// it. `grove doctor` closes that block and is deliberately absent here — it is the
/// verification, and it is what printed this line.
const INSTALL_MIGRATION: &str =
    "grove setup && rm -rf ~/.grove/{versions,current,previous,channel,update.lock}";

/// One plumbing finding — or one passing check, which is a finding too: an operator
/// reading a report needs to know a check *ran*.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "field order is the wire key order"
)]
#[expect(
    clippy::exhaustive_structs,
    reason = "consumers build it with a struct literal"
)]
pub struct Check {
    /// What was inspected.
    pub check: CheckKind,
    /// How the check came out.
    pub status: CheckStatus,
    /// The root the check is about; absent only for the whole-file manifest check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// The worktree name, share path, or other item inside the root.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Prose for a human: the validator's message, the branch actually checked out,
    /// the path that is missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Check {
    #[must_use]
    fn detailed(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Whether this row is something an operator has to act on. The CLI's *renderer*
    /// reads it — a passing kind collapses to one summary line, a finding prints in
    /// full — and `checks` itself never branches on it.
    ///
    /// Deliberately **not** wired to the exit code: the checks are report-only (see
    /// the module doc), and most findings here are ordinary transient drift the
    /// reconciler already owns, so exiting non-zero on them would make `grove doctor`
    /// useless as a gate. The verdict stays on the share report, exactly as v1's.
    #[inline]
    #[must_use]
    pub const fn is_finding(&self) -> bool {
        !matches!(self.status, CheckStatus::Ok)
    }

    #[must_use]
    fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    const fn new(check: CheckKind, status: CheckStatus) -> Self {
        Self {
            check,
            detail: None,
            name: None,
            slug: None,
            status,
        }
    }

    fn of(check: CheckKind, status: CheckStatus, slug: &str) -> Self {
        Self {
            slug: Some(slug.to_owned()),
            ..Self::new(check, status)
        }
    }
}

/// What was inspected. The wire spellings are contract (`check_kind` in
/// `contracts/wire-vocab.json`).
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[expect(
    clippy::exhaustive_enums,
    reason = "consumers match every kind, so a new one must break their build"
)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    /// The bare clone, under the root's own directory.
    Bare,
    /// Declared ⋈ actual: a worktree git knows about that the manifest does not.
    Drift,
    /// The install tree — `versions/`, `current` and their siblings — is not sitting
    /// under the workspace root, where it used to live before the two were split.
    InstallUnderHome,
    /// A retired layout: grove's own directories still inside the code dir — a bare at
    /// `.git` or `.bare`, a trunk checkout at `.trunk`, a warm pool at `.pool`.
    /// Report-only like every kind here, but the one whose finding names a remedy grove
    /// itself performs — `grove doctor --fix` migrates the root in place, and this row
    /// reads `ok` once it has.
    LegacyLayout,
    /// `manifest.toml` parses, and every declaration in it passes the validators.
    Manifest,
    /// A code dir holding checkouts with no root directory behind it. Whole-home, like
    /// the manifest and install rows: the slugs it names are the ones no declaration
    /// and no discovery pass will ever reach.
    OrphanCode,
    /// The root's pass as a whole. Only ever a finding: a root whose lane would not
    /// answer inside doctor's per-root budget contributes one of these instead of the
    /// rows below, so a wedged root is named rather than silently absent from a
    /// whole-home report. A root that answers never emits it.
    Root,
    /// The trunk checkout — the branch this root integrates on, and the source every
    /// share links to.
    Trunk,
    /// A declared worktree: realized in git, and on the branch it declares.
    Worktree,
}

impl CheckKind {
    /// Every kind, in the order `contracts/wire-vocab.json` pins.
    pub const ALL: [Self; 9] = [
        Self::Manifest,
        Self::InstallUnderHome,
        Self::LegacyLayout,
        Self::OrphanCode,
        Self::Root,
        Self::Bare,
        Self::Trunk,
        Self::Worktree,
        Self::Drift,
    ];
}

/// How a check came out.
///
/// Coarser than a message and finer than a boolean: a UI groups on this, and the
/// distinction that matters to an operator is *why* something is not `ok` — a
/// declaration that can never realize (`invalid`) is a different job from a checkout
/// that drifted onto another branch (`mismatch`).
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[expect(
    clippy::exhaustive_enums,
    reason = "consumers match every status, so a new one must break their build"
)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// The declaration itself is rejected by the validators, so it can never realize.
    Invalid,
    /// Present, but not what was declared — a worktree on another branch, or
    /// detached.
    Mismatch,
    /// Declared, and not on disk / not in git.
    Missing,
    /// The check ran and passed.
    Ok,
    /// The check could not run — git would not answer, or the root exceeded its
    /// budget.
    Unavailable,
    /// On disk and undeclared. Additive reconcile adopts these; until it does, they
    /// are drift worth seeing.
    Undeclared,
}

impl CheckStatus {
    /// Every status, in the order `contracts/wire-vocab.json` pins.
    pub const ALL: [Self; 6] = [
        Self::Ok,
        Self::Missing,
        Self::Mismatch,
        Self::Invalid,
        Self::Undeclared,
        Self::Unavailable,
    ];
}

/// Doctor's share/pool half, shared verbatim by the daemon's `POST /api/doctor` route
/// and the offline CLI (`grove doctor`).
///
/// Diagnose only (`dry_run`) or materialize the worktree shares (Safe, or Force under
/// `fix`), then read pool levels alongside — doctor is the operator's window on an
/// under-filled pool. Returns the `(report, pools)` pair; per-root engine `statuses`
/// are the caller's to add (the daemon adds its engines'; the offline CLI derives its
/// own from disk).
#[inline]
pub fn run(
    home: &Path,
    slug: Option<&str>,
    dry_run: bool,
    fix: bool,
) -> Result<(Vec<env::ShareOutcome>, Vec<pool::PoolStatus>)> {
    // A slug is operator input: everything below builds paths from it and renames
    // under them, so it must name a declared root before any of that runs.
    if let Some(slug) = slug {
        drop(roots::declared(home, slug)?);
    }
    // Before the share pass, and only under `--fix`: a legacy root's trunk moves out
    // from under the links, so the pass that writes them has to run after the move.
    // `dry_run` wins, as everywhere else here — a diagnosis mutates nothing.
    let mut report = if fix && !dry_run {
        migrate_legacy(home, slug)
    } else {
        Vec::new()
    };
    report.extend(if dry_run {
        env::diagnose(home, slug)?
    } else {
        let fix = if fix { env::Fix::Force } else { env::Fix::Safe };
        env::materialize(home, slug, fix)?
    });
    let pools = pool::status(home, slug)?;
    Ok((report, pools))
}

/// Retire the legacy layout on every root in scope, reporting one error row per root
/// that could not be migrated.
///
/// A row rather than an `Err`: one root grove will not touch must not blank the
/// report for every other, and the share report is where a doctor row that carries a
/// failing verdict already lives — an error there is what makes `grove doctor --fix`
/// exit non-zero. A root that was never legacy, or that migrated cleanly, contributes
/// nothing; the [`CheckKind::LegacyLayout`] row is where the operator reads that.
#[expect(
    clippy::single_call_fn,
    reason = "lazy step: only `--fix` runs it, so it stays a function"
)]
fn migrate_legacy(home: &Path, slug: Option<&str>) -> Vec<env::ShareOutcome> {
    scoped(home, slug)
        .into_iter()
        .filter_map(|target| {
            migrate_root(home, &target)
                .err()
                .map(|err| env::ShareOutcome {
                    slug: target,
                    worktree: None,
                    path: String::new(),
                    status: env::ShareStatus::Error,
                    reason: Some(format!("legacy layout: {err:#}")),
                })
        })
        .collect()
}

/// Migrate one root onto the current layout, in place — from either retired
/// generation, or from a root carrying halves of both.
///
/// Every step is idempotent, skipped when its half is absent, and ordered so that a
/// crash between any two of them resumes on the next `--fix` rather than leaving a
/// shape no reader recognizes:
///
/// 1. the bare moves out of the code dir into the root's own directory, and git
///    re-derives the gitlink each checkout holds (the checkouts have not moved, so
///    only the bare's own path changed);
/// 2. each warm slot moves out of the code dir into the root's pool, and git re-derives
///    the admin pointer back at each one — slots move, so they are named to `repair`;
///    the emptied `.pool` goes with them, since a directory left behind would read as
///    the retired layout forever;
/// 3. the trunk moves to the directory its branch names, and git re-derives the admin
///    pointer back at it — resolved only now, because the resolution reads the bare
///    that step 1 just moved;
/// 4. the bare's `HEAD` is set to the trunk branch, which is where every later reader
///    learns what this root integrates on;
/// 5. the shares materialize, repointing each `../.trunk/<p>` link onto the trunk's
///    new name — `Safe`, because a migration is the wrong moment to start backing up
///    a real file the operator put there; `run`'s own pass, which `--fix` authorized,
///    is where that is decided;
/// 6. the trunk is read as a git checkout. Nothing above proves the result works, and
///    a migration that reported success over a tree git can no longer open would be
///    worse than one that never ran.
#[expect(
    clippy::single_call_fn,
    reason = "callback of the per-root `filter_map` in `migrate_legacy`"
)]
fn migrate_root(home: &Path, slug: &str) -> anyhow::Result<()> {
    let Some(found) = layout::legacy(home, slug) else {
        return Ok(());
    };
    if let Some(why) = half_moved(home, slug) {
        bail!("{why}");
    }
    let code = roots::code_dir(home, slug);
    let bare = roots::bare_dir(home, slug);

    if let Some(half) = found.halves().iter().copied().find(|half| half.is_bare()) {
        let from = code.join(half.entry());
        // The root's own directory is new in this layout, so the destination's parent
        // may not exist yet — a rename into a missing parent is an ENOENT the operator
        // would read as a missing bare.
        let root = roots::root_dir(home, slug);
        fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
        fs::rename(&from, &bare)
            .with_context(|| format!("rename {} -> {}", from.display(), bare.display()))?;
        git::worktree_repair(&bare, &[])?;
    }
    if !bare.is_dir() {
        bail!(
            "{} has no bare at {}, so there is nothing to migrate the rest of it onto",
            slug,
            bare.display()
        );
    }

    if found.halves().contains(&Half::V2Pool) {
        migrate_pool(home, slug, &code.join(Half::V2Pool.entry()), &bare)?;
    }

    let want = roots::trunk(home, slug).with_context(|| format!("resolve the trunk for {slug}"))?;
    let legacy_trunk = code.join(Half::V1Trunk.entry());
    if found.halves().contains(&Half::V1Trunk) {
        if want.dir.exists() {
            bail!(
                "{} is already there, so {} has nowhere to move; move it aside by hand",
                want.dir.display(),
                legacy_trunk.display()
            );
        }
        fs::rename(&legacy_trunk, &want.dir).with_context(|| {
            format!(
                "rename {} -> {}",
                legacy_trunk.display(),
                want.dir.display()
            )
        })?;
        git::worktree_repair(&bare, &[want.dir.as_path()])?;
    }

    git::set_head(&bare, &want.branch)?;
    drop(
        env::materialize(home, Some(slug), env::Fix::Safe)
            .with_context(|| format!("materialize the shares of {slug}"))?,
    );
    drop(git::status(&want.dir).with_context(|| {
        format!(
            "{} does not read as a git checkout after the migration",
            want.dir.display()
        )
    })?);
    Ok(())
}

/// Step 2 of [`migrate_root`]: the warm pool, slot by slot.
///
/// Slot by slot rather than one rename of the whole directory, because git records each
/// slot's own absolute path and `repair` has to be handed every path that moved. The
/// emptied directory is then removed — `remove_dir`, not `remove_dir_all`: anything an
/// operator left in there is theirs, and a pool that would not empty is reported by the
/// next pass rather than deleted by this one.
#[expect(
    clippy::single_call_fn,
    reason = "lazy step: only a root with a v2 pool runs it"
)]
fn migrate_pool(home: &Path, slug: &str, from: &Path, bare: &Path) -> anyhow::Result<()> {
    let to = pool::pool_dir(home, slug);
    fs::create_dir_all(&to).with_context(|| format!("create {}", to.display()))?;

    let mut moved = Vec::new();
    for entry in fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry.with_context(|| format!("read {}", from.display()))?;
        let dest = to.join(entry.file_name());
        if dest.exists() {
            bail!(
                "both {} and {} are present — a half-finished migration. Grove will not \
                 guess which one is the real slot; move or delete the wrong one by hand",
                entry.path().display(),
                dest.display()
            );
        }
        fs::rename(entry.path(), &dest)
            .with_context(|| format!("rename {} -> {}", entry.path().display(), dest.display()))?;
        if dest.is_dir() {
            moved.push(dest);
        }
    }

    let moved: Vec<&Path> = moved.iter().map(PathBuf::as_path).collect();
    git::worktree_repair(bare, &moved)?;
    fs::remove_dir(from).with_context(|| format!("remove {}", from.display()))?;
    Ok(())
}

/// The one shape `--fix` refuses: a bare in the code dir *and* a bare at the root's own
/// address, which is what a migration that died between the rename and everything after
/// it leaves. Only one of them holds the operator's history and grove cannot tell which.
///
/// One spelling for both readers — [`root_checks`] reports it, [`migrate_root`] stops
/// on it — because a report that disagreed with the refusal would send an operator
/// looking for a problem that is not there, or leave them without the one that is.
fn half_moved(home: &Path, slug: &str) -> Option<String> {
    let bare = roots::bare_dir(home, slug);
    if !bare.exists() {
        return None;
    }
    let code = roots::code_dir(home, slug);
    layout::legacy(home, slug)?
        .halves()
        .iter()
        .find(|half| half.is_bare())
        .map(|half| {
            format!(
                "both {} and {} are present — a half-finished migration. Grove will not \
                 guess which one is the real bare; move or delete the wrong one by hand",
                code.join(half.entry()).display(),
                bare.display()
            )
        })
}

/// The whole-home plumbing pass: [`home_checks`] plus every declared root's.
///
/// The daemon does **not** call this — it fans the per-root half out on each root's
/// own lane, under a budget (carried law 6: every per-root git reader is serialized
/// against that root's writers, doctor included). This is the offline composition,
/// for a CLI with no daemon to ask.
#[inline]
#[must_use]
pub fn checks(home: &Path, slug: Option<&str>) -> Vec<Check> {
    let mut out = home_checks(home, slug);
    out.extend(
        scoped(home, slug)
            .iter()
            .flat_map(|target| root_checks(home, target)),
    );
    out
}

/// The whole-home checks: the manifest, install and orphan-code rows. They read no
/// git, so the daemon runs them off any lane, and offline and daemon alike return them.
///
/// Scoping doctor to one slug narrows the *roots* it walks; the layout is one fact
/// about the home, so it answers on every invocation or an operator could scope
/// their way past the one finding that explains a lost checkout.
#[inline]
#[must_use]
pub fn home_checks(home: &Path, slug: Option<&str>) -> Vec<Check> {
    let mut out = manifest_checks(home);
    out.extend(install_checks(home));
    out.extend(orphan_code_checks(home, slug));
    out
}

/// The slugs in scope: the one named, else every declared root.
fn scoped(home: &Path, slug: Option<&str>) -> Vec<String> {
    slug.map_or_else(
        || {
            roots::list(home)
                .map(|declared| declared.into_iter().map(|root| root.slug).collect())
                .unwrap_or_default()
        },
        |only| vec![only.to_owned()],
    )
}

/// Is the install still living under the workspace root?
///
/// `versions/` and `current` are the retired self-updater's release tree; hotswap's layout
/// (`~/.local/share/hotswap/grove`, which `grove setup` brings) holds the versions now, so a
/// home that still carries them carries dead weight beside every checkout, and a careless
/// `rm -rf` of the install would take the checkouts with it.
/// One row either way, like the manifest check: an operator needs to know the layout
/// was *looked at*.
///
/// `symlink_metadata` rather than `exists`, because a `current` left dangling by a
/// half-finished move is precisely the state worth naming — `exists` follows the link
/// and reports the home clean.
///
/// `mismatch` and not `undeclared`: the home is present and is not the shape the
/// layout declares. `undeclared` promises the reader that "additive reconcile adopts
/// these", which reconcile will never do for an install tree.
#[inline]
#[must_use]
pub fn install_checks(home: &Path) -> Vec<Check> {
    let stale: Vec<&str> = ["current", "versions"]
        .into_iter()
        .filter(|entry| home.join(entry).symlink_metadata().is_ok())
        .collect();
    if stale.is_empty() {
        return vec![Check::new(CheckKind::InstallUnderHome, CheckStatus::Ok)];
    }
    vec![
        Check::new(CheckKind::InstallUnderHome, CheckStatus::Mismatch)
            .named(stale.join(", "))
            .detailed(INSTALL_MIGRATION),
    ]
}

/// Does `manifest.toml` parse, and does every declaration in it validate?
///
/// One `ok` row when it does; one `invalid` row per rejected declaration when it does
/// not, and a single `invalid` row naming the parse error when the file itself will
/// not read. Never per-root — the manifest is one file, and a caller scoping doctor to
/// one slug still wants to know the file it read is sound.
#[inline]
#[must_use]
pub fn manifest_checks(home: &Path) -> Vec<Check> {
    let path = roots::manifest_path(home);
    match manifest::audit(&path) {
        Err(err) => vec![
            Check::new(CheckKind::Manifest, CheckStatus::Invalid)
                .detailed(format!("{} does not parse: {err:#}", path.display())),
        ],
        Ok(invalid) if invalid.is_empty() => vec![Check::new(CheckKind::Manifest, CheckStatus::Ok)],
        Ok(invalid) => invalid
            .into_iter()
            .map(|bad| {
                let check = Check::of(CheckKind::Manifest, CheckStatus::Invalid, &bad.slug)
                    .detailed(bad.reason);
                match bad.item {
                    Some(item) => check.named(item),
                    None => check,
                }
            })
            .collect(),
    }
}

/// One root's git plumbing: the layout it is on, bare, trunk, every declared
/// worktree, and the undeclared ones git knows about.
///
/// **Runs git**, so the daemon calls it on the root's lane. Infallible by
/// construction — a read that fails is itself a finding (`unavailable`), never an
/// error that blanks the rest of the report.
///
/// The layout row comes first, because it explains the two rows below it: a root still
/// on a retired layout has no bare where this layout keeps one and no branch-named
/// trunk, so both would otherwise read as `missing` with nothing saying why. It is
/// one row per root, `ok` when the root is current — `--fix` rewrites directory names
/// under an operator, and a report silent about a root about to be rewritten would
/// withhold what they most need before running it. Report-only like every check here:
/// the migration runs in [`run`], so the row read after a `--fix` is this check
/// re-run against the result.
#[inline]
#[must_use]
pub fn root_checks(home: &Path, slug: &str) -> Vec<Check> {
    let legacy = {
        let finding = |detail: String| {
            Check::of(CheckKind::LegacyLayout, CheckStatus::Mismatch, slug).detailed(detail)
        };
        half_moved(home, slug).map_or_else(
            || {
                layout::legacy(home, slug).map_or_else(
                    || Check::of(CheckKind::LegacyLayout, CheckStatus::Ok, slug),
                    |found| {
                        finding(format!(
                            "{found} under {} — a retired layout; `grove doctor --fix` migrates this \
                             root in place",
                            roots::code_dir(home, slug).display()
                        ))
                    },
                )
            },
            &finding,
        )
    };
    let mut out = vec![legacy];

    let bare = roots::bare_dir(home, slug);
    let has_bare = bare.is_dir();
    out.push(presence(CheckKind::Bare, slug, has_bare, &bare));
    let trunk = roots::trunk_dir(home, slug);
    out.push(presence(CheckKind::Trunk, slug, trunk.is_dir(), &trunk));

    // With no bare there is no git to ask, and a row per declared worktree saying
    // "could not read" would bury the one finding that explains them all.
    if !has_bare {
        return out;
    }

    match worktrees::list(home, slug) {
        Err(err) => out.push(
            Check::of(CheckKind::Worktree, CheckStatus::Unavailable, slug)
                .detailed(format!("could not list worktrees: {err}")),
        ),
        Ok(trees) => out.extend(trees.into_iter().map(|wt| worktree_check(slug, &wt))),
    }
    out
}

/// Code with no root behind it: a code dir holding checkouts while `roots/<slug>` — the
/// directory that holds everything grove owns for that root — is absent.
///
/// A finding rather than a discovery, because nothing else will ever pick it up:
/// [`roots::adopt`] walks `roots/` and cannot see a code dir, and reconcile refuses to
/// clone into an occupied one. Whatever is in there — a retired layout, a root whose
/// `roots/<slug>` was deleted, a directory tree someone laid down by hand — it is the
/// operator's to resolve, and this row is the only place it is named.
///
/// `mismatch`, not `undeclared`: `undeclared` promises the reader that additive
/// reconcile adopts these, and it never will.
#[inline]
#[must_use]
pub fn orphan_code_checks(home: &Path, slug: Option<&str>) -> Vec<Check> {
    // every slug whose code dir holds something and whose root directory is absent:
    // `code/` walked at the same depth and by the same rules as `roots::adopt` walks
    // `roots/` — two levels, dotted directories skipped, non-UTF-8 names passed over
    // (they can never form a slug, so nothing could be declared for them anyway)
    let mut orphans: Vec<String> = fs::read_dir(home.join("code"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|org| utf8_dir(&org).map(|org_name| (org_name, org)))
        .flat_map(|(org_name, org)| {
            fs::read_dir(org.path())
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(move |repo| {
                    let candidate = format!("{org_name}/{}", utf8_dir(&repo)?);
                    // `foreign_entries`, so "holds something" means exactly what the
                    // realizer's occupancy refusal means by it — a lone `.DS_Store` is
                    // not a checkout, and a code dir holding only that is not code with
                    // no root behind it
                    (!roots::root_dir(home, &candidate).is_dir()
                        && !roots::foreign_entries(&repo.path()).is_empty())
                    .then_some(candidate)
                })
        })
        .filter(|found| slug.is_none_or(|only| only == found))
        .collect();
    orphans.sort();
    if orphans.is_empty() {
        return vec![Check::new(CheckKind::OrphanCode, CheckStatus::Ok)];
    }
    orphans
        .into_iter()
        .map(|orphan| {
            let detail = format!(
                "{} holds checkouts and {} does not exist; declare the root, or move the \
                 directory aside",
                roots::code_dir(home, &orphan).display(),
                roots::root_dir(home, &orphan).display()
            );
            Check::of(CheckKind::OrphanCode, CheckStatus::Mismatch, &orphan).detailed(detail)
        })
        .collect()
}

/// A directory entry's name when it is an undotted, UTF-8 directory — the shape a slug
/// segment can be made of.
fn utf8_dir(entry: &fs::DirEntry) -> Option<String> {
    let name = entry.file_name().to_str()?.to_owned();
    (!name.starts_with('.') && entry.file_type().is_ok_and(|kind| kind.is_dir())).then_some(name)
}

/// The bare/trunk presence rows, which differ only in which path they name.
fn presence(kind: CheckKind, slug: &str, present: bool, path: &Path) -> Check {
    if present {
        Check::of(kind, CheckStatus::Ok, slug)
    } else {
        Check::of(kind, CheckStatus::Missing, slug)
            .detailed(format!("{} is absent", path.display()))
    }
}

/// One worktree row: declared-and-realized-on-its-branch, or the way it differs.
#[expect(
    clippy::single_call_fn,
    reason = "callback of the per-worktree `map` in `root_checks`"
)]
fn worktree_check(slug: &str, wt: &worktrees::WorktreeStatus) -> Check {
    let check = |status| Check::of(CheckKind::Worktree, status, slug).named(&wt.name);
    if !wt.declared {
        return Check::of(CheckKind::Drift, CheckStatus::Undeclared, slug)
            .named(&wt.name)
            .detailed(format!(
                "on disk at `{}` and undeclared; the next reconcile adopts it",
                wt.name
            ));
    }
    if !wt.present {
        return check(CheckStatus::Missing).detailed(format!(
            "declared on `{}` and not realized in git",
            wt.branch
        ));
    }
    // `status` is `None` only when the `git status` read itself failed — the list
    // swallows that to keep one wedged checkout from blanking the whole dashboard,
    // and here it is the finding.
    let Some(status) = wt.status.as_ref() else {
        return check(CheckStatus::Unavailable).detailed("git would not report its status");
    };
    match status.branch.as_deref() {
        Some(branch) if branch == wt.branch => check(CheckStatus::Ok),
        Some(branch) => check(CheckStatus::Mismatch).detailed(format!(
            "checked out on `{branch}`, declared `{}`",
            wt.branch
        )),
        None => check(CheckStatus::Mismatch)
            .detailed(format!("detached HEAD, declared `{}`", wt.branch)),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CheckKind, CheckStatus, checks, install_checks, manifest_checks, orphan_code_checks,
        root_checks, run,
    };
    use crate::layout::{self, Half};
    use crate::{git, manifest, pool, roots, testfix};
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    /// Every kind and status has one wire spelling, and it is the `snake_case` one the
    /// fixture pins.
    #[test]
    fn the_check_vocabularies_serialize_as_declared() {
        assert_eq!(
            serde_json::to_value(CheckKind::Manifest).unwrap(),
            "manifest"
        );
        assert_eq!(
            serde_json::to_value(CheckStatus::Undeclared).unwrap(),
            "undeclared"
        );
        assert_eq!(
            serde_json::to_value(CheckKind::OrphanCode).unwrap(),
            "orphan_code"
        );
        assert_eq!(CheckKind::ALL.len(), 9);
        assert_eq!(CheckStatus::ALL.len(), 6);
    }

    /// A home with nothing in it is not a home with something wrong in it: an absent
    /// manifest parses as an empty document, so the check passes.
    #[test]
    fn an_empty_home_passes_the_manifest_check() {
        let tmp = TempDir::new().unwrap();
        let out = manifest_checks(tmp.path());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, CheckStatus::Ok);
        assert!(!out[0].is_finding());
    }

    /// The whole point of the audit: the lenient read side skips these silently, so
    /// doctor is the only place they are ever named.
    #[test]
    fn an_unrealizable_declaration_is_reported_rather_than_skipped() {
        let tmp = TempDir::new().unwrap();
        let manifest = roots::manifest_path(tmp.path());
        fs::create_dir_all(tmp.path()).unwrap();
        fs::write(
            &manifest,
            r#"
[roots."../escape"]
url = "git@github.com:o/r.git"

[roots."a/b"]
url = "a/b"

[roots."o/r"]

[roots."o/r".worktrees.".hidden"]
branch = "main"

[roots."o/r".worktrees."ok"]
branch = "-flag"

[roots."o/r".env._]
symlink = ["../../etc/passwd"]
"#,
        )
        .unwrap();

        let out = manifest_checks(tmp.path());
        let findings: Vec<(&str, Option<&str>)> = out
            .iter()
            .map(|row| (row.slug.as_deref().unwrap_or(""), row.name.as_deref()))
            .collect();

        assert!(out.iter().all(|row| row.status == CheckStatus::Invalid));
        assert!(
            findings.contains(&("../escape", None)),
            "the traversal key is named as written, never as a path: {findings:?}"
        );
        assert!(
            findings.contains(&("o/r", None)),
            "a root with no url can never realize: {findings:?}"
        );
        assert!(
            findings.contains(&("a/b", None)),
            "a relative url realizes from the daemon's cwd: {findings:?}"
        );
        assert!(findings.contains(&("o/r", Some(".hidden"))), "{findings:?}");
        assert!(findings.contains(&("o/r", Some("ok"))), "{findings:?}");
        assert!(
            findings.contains(&("o/r", Some("../../etc/passwd"))),
            "{findings:?}"
        );
    }

    /// A nesting pair is two valid declarations that are invalid together — the
    /// realizer refuses both — so it is named once, on the later slug, naming the
    /// other; a sibling sharing only a prefix (`o/rr`) is not a pair.
    #[test]
    fn a_nested_slug_pair_is_named_once() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            roots::manifest_path(tmp.path()),
            "[roots.\"o/r\"]\nurl = \"/u\"\n[roots.\"o/r/bare\"]\nurl = \"/u\"\n\
             [roots.\"o/rr\"]\nurl = \"/u\"\n",
        )
        .unwrap();
        let out = manifest_checks(tmp.path());
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].status, CheckStatus::Invalid);
        assert_eq!(out[0].slug.as_deref(), Some("o/r/bare"));
        assert!(out[0].detail.as_ref().unwrap().contains("`o/r`"), "{out:?}");
    }

    /// A file that will not parse is one finding, not an error the caller has to
    /// handle: doctor's job is to say what is wrong with a home.
    #[test]
    fn an_unparseable_manifest_is_a_finding() {
        let tmp = TempDir::new().unwrap();
        fs::write(roots::manifest_path(tmp.path()), "this is not = = toml").unwrap();
        let out = manifest_checks(tmp.path());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].check, CheckKind::Manifest);
        assert_eq!(out[0].status, CheckStatus::Invalid);
        assert!(out[0].detail.as_ref().unwrap().contains("does not parse"));
    }

    /// A half-finished move leaves `current` pointing at nothing, and that is the
    /// worst moment to be told the home is fine: `exists` follows the link and reports
    /// clean, so the check reads the link itself.
    #[test]
    fn a_dangling_current_symlink_is_still_an_install_under_the_home() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        symlink(home.join("versions/0.0.0"), home.join("current")).unwrap();
        assert!(!home.join("current").exists(), "the link dangles");

        let out = checks(&home, None);
        let found: Vec<&super::Check> = out
            .iter()
            .filter(|row| row.check == CheckKind::InstallUnderHome)
            .collect();
        assert_eq!(found.len(), 1, "one row about the home, not one per root");
        assert_eq!(found[0].status, CheckStatus::Mismatch);
        assert_eq!(found[0].name.as_deref(), Some("current"));
        let detail = found[0].detail.as_ref().unwrap();
        for line in [
            "grove setup",
            "rm -rf ~/.grove/{versions,current,previous,channel,update.lock}",
        ] {
            assert!(detail.contains(line), "{line} missing from {detail}");
        }

        assert_eq!(
            checks(&home, Some(testfix::SLUG))
                .iter()
                .filter(|row| row.check == CheckKind::InstallUnderHome)
                .count(),
            1,
            "the layout is one fact about the home — scoping to a root cannot hide it"
        );
    }

    /// The passing side, and the reason it is a row rather than a silence: a home with
    /// only its manifest carries no install, and an operator reading the report needs
    /// to see the layout was looked at.
    #[test]
    fn a_workspace_only_home_passes_the_install_check() {
        let tmp = TempDir::new().unwrap();
        fs::write(roots::manifest_path(tmp.path()), "").unwrap();

        let out = install_checks(tmp.path());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].check, CheckKind::InstallUnderHome);
        assert_eq!(out[0].status, CheckStatus::Ok);
        assert!(!out[0].is_finding());
        assert!(out[0].detail.is_none(), "a pass carries no migration");
    }

    /// The v1 gap, closed: a root whose bare survived but whose trunk was deleted
    /// out from under it was invisible to doctor.
    #[test]
    fn a_vanished_trunk_is_reported_while_the_bare_stands() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        assert!(
            root_checks(&home, testfix::SLUG)
                .iter()
                .all(|row| row.status == CheckStatus::Ok),
            "a realized root passes every plumbing check"
        );

        fs::remove_dir_all(roots::trunk_dir(&home, testfix::SLUG)).unwrap();
        let out = root_checks(&home, testfix::SLUG);
        let trunk = out
            .iter()
            .find(|row| row.check == CheckKind::Trunk)
            .unwrap();
        assert_eq!(trunk.status, CheckStatus::Missing);
        assert_eq!(
            out.iter()
                .find(|row| row.check == CheckKind::Bare)
                .unwrap()
                .status,
            CheckStatus::Ok,
            "the bare is still there — that asymmetry is the finding"
        );
    }

    /// A declared root that was never cloned reports its bare and trunk and stops:
    /// there is no git to ask about worktrees, and a row per declared one saying so
    /// would bury the finding that explains them all.
    #[test]
    fn an_unrealized_root_reports_two_findings_and_no_worktree_noise() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().to_path_buf();
        manifest::add_root(&roots::manifest_path(&home), "o/r", "git@example:o/r.git").unwrap();
        manifest::add_worktree(
            &roots::manifest_path(&home),
            "o/r",
            "feat",
            "feature/x",
            None,
        )
        .unwrap();

        let out = checks(&home, None);
        assert_eq!(
            out.iter()
                .filter(|row| row.status == CheckStatus::Missing)
                .count(),
            2,
            "exactly the bare and the trunk: {out:?}"
        );
        assert!(out.iter().all(|row| row.check != CheckKind::Worktree));
        assert!(
            out.iter()
                .any(|row| row.check == CheckKind::Manifest && row.status == CheckStatus::Ok),
            "the declaration itself is sound; it is merely unrealized"
        );
    }

    /// The other half of the spec'd gap: a worktree that is present but sitting on a
    /// branch nobody declared, or on none — and one git will not read at all.
    #[test]
    fn a_worktree_off_its_declared_branch_is_a_finding() {
        for (args, status, said) in [
            (
                &["switch", "-q", "-c", "somewhere-else"][..],
                CheckStatus::Mismatch,
                "somewhere-else",
            ),
            (
                &["switch", "-q", "--detach"],
                CheckStatus::Mismatch,
                "detached HEAD",
            ),
            (&[], CheckStatus::Unavailable, "would not report"),
        ] {
            let tmp = TempDir::new().unwrap();
            let home = testfix::home_with_root_and_worktree(&tmp);
            let worktree = testfix::code_dir(&home, testfix::SLUG).join("feat");
            if args.is_empty() {
                fs::write(worktree.join(".git"), "gitdir: /nowhere\n").unwrap();
            } else {
                testfix::git(&worktree, args);
            }

            let out = root_checks(&home, testfix::SLUG);
            let wt = out
                .iter()
                .find(|row| row.check == CheckKind::Worktree && row.name.as_deref() == Some("feat"))
                .unwrap();
            assert_eq!(wt.status, status);
            let detail = wt.detail.as_ref().unwrap();
            assert!(detail.contains(said), "{detail}");
        }
    }

    /// Declared-vs-actual drift, the direction reconcile closes by adopting.
    #[test]
    fn an_undeclared_worktree_on_disk_is_drift() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        testfix::git(
            &roots::trunk_dir(&home, testfix::SLUG),
            &["worktree", "add", "-q", "-b", "stray", "../stray"],
        );

        let out = root_checks(&home, testfix::SLUG);
        let drift = out
            .iter()
            .find(|row| row.check == CheckKind::Drift)
            .unwrap();
        assert_eq!(drift.status, CheckStatus::Undeclared);
        assert_eq!(drift.name.as_deref(), Some("stray"));
    }

    /// A declared worktree whose directory was deleted out of band.
    #[test]
    fn a_declared_but_unrealized_worktree_is_missing() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        manifest::add_worktree(
            &roots::manifest_path(&home),
            testfix::SLUG,
            "feat",
            "feature/x",
            None,
        )
        .unwrap();

        let out = root_checks(&home, testfix::SLUG);
        let wt = out
            .iter()
            .find(|row| row.check == CheckKind::Worktree)
            .expect("the declared worktree is checked");
        assert_eq!(wt.status, CheckStatus::Missing);
        assert_eq!(wt.name.as_deref(), Some("feat"));
    }

    // ─── the retired layouts ────────────────────────────────────────────────────

    /// A home holding one root on the named retired layout, with a declared worktree
    /// and a declared share beside the trunk:
    ///
    /// - **v1**, before the trunk was named by its branch: the bare at `.git`, the
    ///   trunk checkout at `.trunk`, and the share linked through `../.trunk`.
    /// - **v2**, before a root got a directory of its own: the bare at `.bare`, a warm
    ///   slot at `.pool/slot-0`, the trunk already named `main`, and the share linked
    ///   through `../main`.
    ///
    /// Built by hand rather than through `testfix`, whose fixtures build the layout
    /// that exists *now*. The shapes this migration retires are written nowhere else in
    /// the tree, and ones produced by grove's own writers would be fixtures that
    /// cannot regress with them.
    fn legacy_home(tmp: &TempDir, generation: &str) -> PathBuf {
        let src = tmp.path().join("src");
        testfix::fixture_repo(&src);

        let home = tmp.path().join("home");
        let code = roots::code_dir(&home, testfix::SLUG);
        fs::create_dir_all(&code).unwrap();
        fs::write(
            roots::manifest_path(&home),
            format!(
                "[roots.\"o/r\"]\nurl = \"{}\"\n\n\
                 [roots.\"o/r\".worktrees.feat]\nbranch = \"feature/x\"\n\n\
                 [roots.\"o/r\".env._]\nsymlink = [\".env\"]\n",
                src.display()
            ),
        )
        .unwrap();

        let v1 = generation == "v1";
        let bare = code.join((if v1 { Half::V1Bare } else { Half::V2Bare }).entry());
        let trunk = code.join(if v1 { Half::V1Trunk.entry() } else { "main" });
        let feat = code.join("feat");
        testfix::git(&home, &["clone", "-q", "--bare", path(&src), path(&bare)]);
        testfix::git(&bare, &["worktree", "add", "-q", path(&trunk), "main"]);
        testfix::git(
            &bare,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature/x",
                path(&feat),
                "main",
            ],
        );
        if !v1 {
            let slot = code.join(Half::V2Pool.entry()).join("slot-0");
            testfix::git(
                &bare,
                &["worktree", "add", "-q", "--detach", path(&slot), "main"],
            );
        }

        fs::write(trunk.join(".env"), "K=v\n").unwrap();
        let through = if v1 { "../.trunk/.env" } else { "../main/.env" };
        symlink(through, feat.join(".env")).unwrap();
        home
    }

    fn path(target: &Path) -> &str {
        target.to_str().expect("fixture paths are utf-8")
    }

    /// What a migrated root must look like whichever generation it came from: grove's
    /// own directories under the root's own directory, none of them left in the code
    /// dir, git opening every checkout where it now stands, and the share still linked
    /// through the trunk's name.
    fn assert_migrated(home: &Path, pooled: bool) {
        let code = roots::code_dir(home, testfix::SLUG);
        assert!(roots::bare_dir(home, testfix::SLUG).is_dir());
        for half in Half::ALL {
            assert!(
                !code.join(half.entry()).exists(),
                "{half:?} is still in the code dir"
            );
        }

        let trunk = roots::trunk(home, testfix::SLUG).unwrap();
        assert_eq!(trunk.name, "main", "the fixture integrates on `main`");
        assert!(trunk.dir.join("README.md").is_file());
        drop(git::status(&trunk.dir).expect("the trunk reads as a checkout"));
        drop(git::status(&code.join("feat")).expect("the worktree reads as a checkout"));
        assert_eq!(
            fs::read_link(code.join("feat").join(".env")).unwrap(),
            Path::new("../main/.env"),
            "the share follows the trunk to its name"
        );

        let slots = pool::slots(home, testfix::SLUG).unwrap();
        if pooled {
            assert_eq!(slots.len(), 1, "the slot moved with the pool: {slots:?}");
            drop(git::status(&slots[0]).expect("the slot reads as a checkout"));
        } else {
            assert!(slots.is_empty(), "{slots:?}");
        }

        let out = root_checks(home, testfix::SLUG);
        assert!(
            out.iter().all(|row| row.status == CheckStatus::Ok),
            "a migrated root passes every plumbing check: {out:?}"
        );
    }

    /// Report-only, and the report names the generation *and* the remedy: an operator
    /// who runs plain `grove doctor` learns how old the root is and what will fix it,
    /// and nothing on disk moves until they ask.
    #[test]
    fn a_retired_layout_is_reported_by_generation_with_the_command_that_migrates_it() {
        for (generation, halves) in [
            ("v1", [Half::V1Bare, Half::V1Trunk]),
            ("v2", [Half::V2Bare, Half::V2Pool]),
        ] {
            let tmp = TempDir::new().unwrap();
            let home = legacy_home(&tmp, generation);
            let code = roots::code_dir(&home, testfix::SLUG);

            let out = root_checks(&home, testfix::SLUG);
            let legacy = out
                .iter()
                .find(|row| row.check == CheckKind::LegacyLayout)
                .expect("the layout is checked");
            assert_eq!(legacy.status, CheckStatus::Mismatch);
            let detail = legacy.detail.as_deref().unwrap();
            assert!(detail.starts_with(generation), "{detail}");
            assert!(detail.contains("grove doctor --fix"), "{detail}");
            for half in halves {
                assert!(detail.contains(half.entry()), "{detail}");
                assert!(code.join(half.entry()).is_dir(), "the check is a read");
            }
        }
    }

    /// The migration, end to end, from either generation: grove's own directories move
    /// under the root's own, git still opens every checkout, the share link follows the
    /// trunk, and the check that reported it now passes. Run twice — the second time
    /// across the whole home — because a migration an operator re-runs after a crash
    /// must be a no-op the second time.
    #[test]
    fn fix_migrates_a_retired_root_onto_the_current_layout_and_is_idempotent() {
        for generation in ["v1", "v2"] {
            let tmp = TempDir::new().unwrap();
            let home = legacy_home(&tmp, generation);
            let code = roots::code_dir(&home, testfix::SLUG);

            let (report, _) = run(&home, Some(testfix::SLUG), false, true).unwrap();
            assert!(
                report.iter().all(|row| !row.status.is_error()),
                "{generation}: {report:?}"
            );
            assert_migrated(&home, generation == "v2");

            let (again, _) = run(&home, None, false, true).unwrap();
            assert!(
                again.iter().all(|row| !row.status.is_error()),
                "{generation}: {again:?}"
            );
            assert!(code.join("feat").join(".env").is_symlink());
            assert_migrated(&home, generation == "v2");
        }
    }

    /// A slug is operator input, so one that names no declared root is refused before
    /// any path is built from it: a foreign checkout named by absolute path keeps its
    /// `.git` under `--fix`, and `o/r/` — `o/r` as tab-completion spells it — GCs none
    /// of `o/r`'s links on a lane the engine's `o/r` would not serialize against.
    #[test]
    fn a_slug_naming_no_declared_root_is_refused_before_any_path_is_built() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root_and_worktree(&tmp);
        let shares = roots::manifest_path(&home);
        manifest::add_share(&shares, testfix::SLUG, "symlink", &[".env"]).unwrap();
        drop(run(&home, Some(testfix::SLUG), false, false).unwrap());
        let foreign = tmp.path().join("src");
        for slug in [foreign.to_str().unwrap(), "o/r/", "o//r", "o/x"] {
            assert!(run(&home, Some(slug), false, true).is_err(), "{slug}");
        }
        assert!(foreign.join(".git").is_dir());
        assert!(
            roots::code_dir(&home, testfix::SLUG)
                .join("feat/.env")
                .is_symlink()
        );
    }

    /// `--fix` stops on a root it cannot migrate whole, and its error row says why: a
    /// migration that died between the rename and everything after it leaves two bares
    /// (or two slots), only one of which holds the operator's history; a trunk with a
    /// directory already at its new name; no bare anywhere to migrate onto; and a trunk
    /// git will not read once everything has moved. The two bares rename nothing, and
    /// the layout row names them too.
    #[test]
    fn fix_refuses_a_migration_it_cannot_finish_and_says_why() {
        type Case = (&'static str, &'static str, fn(&Path));
        let bare_beside: fn(&Path) = |home| {
            let bare = roots::bare_dir(home, testfix::SLUG);
            fs::create_dir_all(&bare).unwrap();
            fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        };
        let cases: [Case; 6] = [
            ("v1", "real bare", bare_beside),
            ("v2", "real bare", bare_beside),
            ("v2", "real slot", |home| {
                fs::create_dir_all(pool::pool_dir(home, testfix::SLUG).join("slot-0")).unwrap();
            }),
            ("v1", "nowhere to move", |home| {
                fs::create_dir_all(roots::code_dir(home, testfix::SLUG).join("main")).unwrap();
            }),
            ("v1", "nothing to migrate", |home| {
                fs::remove_dir_all(roots::code_dir(home, testfix::SLUG).join(".git")).unwrap();
            }),
            ("v2", "does not read as a git checkout", |home| {
                let index = ".bare/worktrees/main/index";
                fs::write(roots::code_dir(home, testfix::SLUG).join(index), "junk").unwrap();
            }),
        ];
        for (generation, why, break_it) in cases {
            let tmp = TempDir::new().unwrap();
            let home = legacy_home(&tmp, generation);
            let before = layout::legacy(&home, testfix::SLUG);
            break_it(&home);

            let (report, _) = run(&home, Some(testfix::SLUG), false, true).unwrap();
            assert!(
                report.iter().any(|row| row.status.is_error()
                    && row.reason.as_deref().is_some_and(|text| text.contains(why))),
                "{generation} {why}: {report:?}"
            );
            if why == "real bare" {
                assert_eq!(layout::legacy(&home, testfix::SLUG), before);
                let out = root_checks(&home, testfix::SLUG);
                let legacy = out
                    .iter()
                    .find(|row| row.check == CheckKind::LegacyLayout)
                    .unwrap();
                assert_eq!(legacy.status, CheckStatus::Mismatch);
                assert!(
                    legacy.detail.as_deref().unwrap().contains(why),
                    "{legacy:?}"
                );
            }
        }
    }

    // ─── code with no root behind it ────────────────────────────────────────────

    /// The gap discovery leaves behind: `adopt` reads `roots/`, so a code dir with no
    /// root directory is reachable by nothing else — not adoption, which cannot see it,
    /// and not reconcile, which refuses to clone into an occupied one.
    #[test]
    fn a_code_dir_with_no_root_directory_is_orphan_code() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);

        let sound = orphan_code_checks(&home, None);
        assert_eq!(
            sound.len(),
            1,
            "a realized root has a root directory: {sound:?}"
        );
        assert_eq!(sound[0].status, CheckStatus::Ok);
        assert!(sound[0].slug.is_none(), "one row about the home");

        // A Finder artefact is not a checkout, and a directory holding only one is not
        // code with no root behind it.
        let orphan = home.join("code/x/y");
        fs::create_dir_all(&orphan).unwrap();
        fs::write(orphan.join(".DS_Store"), "").unwrap();
        // Nor is anything a slug segment cannot be made of — a dotted org or repo — or
        // an org grove cannot read.
        for skipped in ["code/.cache/y/main", "code/x/.y/main", "code/z/y/main"] {
            fs::create_dir_all(home.join(skipped)).unwrap();
        }
        let chmod = |mode| fs::set_permissions(home.join("code/z"), Permissions::from_mode(mode));
        chmod(0).unwrap();
        let hidden = orphan_code_checks(&home, None);
        chmod(0o755).unwrap();
        fs::remove_dir_all(home.join("code/z")).unwrap();
        assert_eq!(hidden[0].status, CheckStatus::Ok, "{hidden:?}");

        fs::create_dir_all(orphan.join("main")).unwrap();
        let found = orphan_code_checks(&home, None);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].check, CheckKind::OrphanCode);
        assert_eq!(found[0].status, CheckStatus::Mismatch);
        assert_eq!(found[0].slug.as_deref(), Some("x/y"));
        let detail = found[0].detail.as_deref().unwrap();
        assert!(detail.contains("holds checkouts"), "{detail}");
        assert!(detail.contains("roots/x/y"), "{detail}");

        assert!(
            checks(&home, None)
                .iter()
                .any(|row| row.check == CheckKind::OrphanCode && row.is_finding()),
            "the whole-home pass carries it"
        );
        assert_eq!(
            orphan_code_checks(&home, Some(testfix::SLUG))[0].status,
            CheckStatus::Ok,
            "scoping to a sound root scopes the finding out"
        );
    }

    /// A root on a retired layout keeps its checkouts in the code dir and everything
    /// grove owns beside them, so it is orphan code too — and stops being it the moment
    /// `--fix` gives it a root directory.
    #[test]
    fn a_retired_root_stops_being_orphan_code_once_it_is_migrated() {
        let tmp = TempDir::new().unwrap();
        let home = legacy_home(&tmp, "v2");

        let out = orphan_code_checks(&home, None);
        assert_eq!(out[0].status, CheckStatus::Mismatch, "{out:?}");
        assert_eq!(out[0].slug.as_deref(), Some(testfix::SLUG));

        drop(run(&home, Some(testfix::SLUG), false, true).unwrap());
        assert_eq!(orphan_code_checks(&home, None)[0].status, CheckStatus::Ok);
    }
}
