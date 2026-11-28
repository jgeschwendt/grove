//! The manifest: `manifest.toml`, the durable *desired state* of which repos (roots) exist.
//!
//! Edited format-preservingly via `toml_edit` so the server's
//! writes never clobber a human's comments/formatting. Structure + spacing are
//! canonicalized (roots as standalone tables sorted by slug, sub-tables regrouped,
//! worktrees by name, one blank line between tables — see `sort_doc` + `render`) for
//! stable diffs and clean merges: on the daemon's own writes via `with_manifest_mut`, and on a
//! human's hand-edit / git-sync via `canonicalize` (the Watcher's per-save hook). Sole
//! owner of the format — the CLI edits it offline and the daemon edits it in-process.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Write as _};
use std::path::{Component, Path};
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use rustix::fd::AsFd;
use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};
use toml_edit::{Array, DocumentMut, Item, Table, Value, value};

use crate::clock::{Clock as _, SystemClock};
use crate::worktrees::is_reserved;

/// How long a writer waits for the manifest lock before giving up.
///
/// Every critical section this lock guards is an in-memory `toml_edit` edit plus an
/// atomic rename — microseconds — so a wait this long means the holder is wedged,
/// not busy. Bounded rather than blocking because the lock is global: an unbounded
/// wait turns one stuck holder into every mutation on every root hanging forever,
/// with the HTTP request never answering and the CLI printing nothing. Inside the
/// client's own op budget, so the operator gets grove's diagnosis rather than a
/// transport timeout.
const LOCK_BUDGET: Duration = Duration::from_secs(15);

/// One declaration [`audit`] rejected, and why.
///
/// `slug` is the root key **as written**, so an unsafe one is reportable without
/// ever becoming a path; `item` names the worktree or share path inside it when the
/// problem is not the root itself.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "field order is the serialized key order"
)]
#[expect(
    clippy::exhaustive_structs,
    reason = "consumers build it with a struct literal"
)]
pub struct Invalid {
    /// The root key as written in the manifest.
    pub slug: String,
    /// The worktree or share path inside the root, when the problem is not the root itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// Why the validators rejected it.
    pub reason: String,
}

/// A declared repository.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "field order is the serialized key order"
)]
#[expect(
    clippy::exhaustive_structs,
    reason = "consumers build it with a struct literal"
)]
pub struct Root {
    /// The root's key: a safe relative path such as `owner/repo`.
    pub slug: String,
    /// The remote the bare is cloned from.
    pub url: String,
    /// The branch this repo integrates on — the one whose checkout is the root's
    /// trunk, and the source every share links through. Absent is the common case
    /// and means "whatever the bare's HEAD names", i.e. the remote's default: a
    /// declaration is only needed by a repo that integrates somewhere else (`canary`
    /// while the remote's default stays `main`). Read leniently — an unusable value
    /// reads as absent, and `audit` is where it is named.
    pub trunk: Option<String>,
}

/// A declared worktree, nested under its root (`[roots."<slug>".worktrees."<name>"]`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "field order is the serialized key order"
)]
#[expect(
    clippy::exhaustive_structs,
    reason = "consumers build it with a struct literal"
)]
pub struct Worktree {
    /// The directory name under the root's code dir.
    pub name: String,
    /// The branch checked out there.
    pub branch: String,
    /// What it forked from; absent for worktrees adopted from git (unknown fork point).
    pub base: Option<String>,
}

/// A declared static share under `[roots."<slug>".env]`.
///
/// A file the root shares
/// into every worktree, as a live `_.symlink` (link to the trunk's copy) or a
/// seeded `_.copy` (an independent real file). `_.setup` (a per-worktree setup
/// command) is reserved for a later slice. See `docs/worktrees.html#environment-declaring`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "field order is the serialized key order"
)]
#[expect(
    clippy::exhaustive_structs,
    reason = "consumers build it with a struct literal"
)]
pub struct Share {
    /// The shared file's relative path inside the root.
    pub path: String,
    /// How the share is materialized into a worktree.
    pub mode: ShareMode,
}

/// How a share is materialized into a worktree.
///
/// A live `Symlink` to the trunk's
/// copy, or an independent `Copy` seeded from it (seed-once — the worktree owns
/// the copy thereafter, so it is never overwritten or GC'd).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
#[expect(
    clippy::exhaustive_enums,
    reason = "consumers match every variant exhaustively"
)]
pub enum ShareMode {
    /// An independent real file seeded from the trunk's copy.
    Copy,
    /// A live symlink to the trunk's copy.
    Symlink,
}

/// Whether a root `url` is a path git would read relative to the realizing process's cwd.
///
/// Not a URL, not scp-style (git's rule: a colon before any slash), not absolute. Such a
/// url means nothing durable: the daemon realizes from `/`.
#[inline]
#[must_use]
pub fn is_relative_path(url: &str) -> bool {
    !(url.contains("://")
        || url
            .split_once(':')
            .is_some_and(|(host, _)| !host.contains('/'))
        || url.starts_with('/'))
}

/// Reject a slug that is not a safe, canonical relative path.
///
/// A slug becomes a directory under `GROVE_HOME/code/` (the root's checkouts) and
/// another under `GROVE_HOME/roots/` (everything grove owns for it), plus a TOML key,
/// so it must be a safe relative path: non-empty, no backslash or control chars, and
/// every `/`-separated segment a real name (no `..`, `.`, or empty segment — so no
/// absolute, doubled-`/` or trailing-`/` spelling either). This is the chokepoint
/// against path traversal from a crafted clone URL or a hand-edited / git-synced
/// manifest (e.g. `../../etc`). Canonical, not merely safe: `o/r/` names `o/r`'s
/// directories but is a different manifest key and lane key, so a slug that passes is
/// the only spelling of its root. ASCII only: APFS folds case across all of Unicode
/// and ignores normalization, so `o/Ä` beside `o/ä` (or NFC beside NFD) is one
/// directory under two keys, a twin [`nests`]' ASCII folding cannot see — and a
/// remove of one deletes the other. GitHub, GitLab and Gitea paths are ASCII; another
/// host's non-ASCII path is refused, and one already declared drops out of `list`.
#[inline]
pub fn validate_slug(slug: &str) -> Result<()> {
    let safe = slug.is_ascii()
        && !slug.contains('\\')
        && !slug.bytes().any(|byte| byte.is_ascii_control())
        && slug
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..");
    if safe {
        Ok(())
    } else {
        bail!(
            "invalid slug {slug:?}: must be an ASCII relative path with no '..', '.', empty \
             or absolute parts"
        );
    }
}

/// A worktree `name` must be one safe path segment: a directory level under the root's code dir
/// and a TOML key.
///
/// Exactly one `Normal` component (stricter than a slug: no `/`), no
/// `..`/absolute/control/backslash — and never a dotted name
/// ([`crate::worktrees::is_reserved`]), the same rejection [`validate_share_path`] makes on
/// a share's first path segment.
///
/// The dotted gate is load-bearing, not tidiness. A code dir holds checkouts and only
/// checkouts, and a dotted name is one no checkout can ever carry — git refuses a ref
/// component beginning with a dot, so no branch [`crate::worktrees::name_for`] folds
/// could produce one. A declaration that spells one therefore names something that is
/// not a checkout: it persists in the manifest while the git-side `worktree add` fails
/// on whatever is actually at that path, leaving a permanent `failed` row on every
/// reconcile. Rejecting here covers both entrances at once — the API
/// (`add_worktree`) and a hand-edited/git-synced manifest (`list_worktrees`, which
/// skips names that fail this).
///
/// NFC only: git on macOS composes the paths it lists, so a checkout made under a
/// decomposed name is registered under another, and a remove keyed by its own name
/// never finds it.
#[inline]
pub fn validate_name(name: &str) -> Result<()> {
    let mut components = Path::new(name).components();
    let single_segment =
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none();
    let safe = !name.is_empty()
        && unicode_normalization::is_nfc(name)
        && !name.contains('\\')
        && !name.bytes().any(|byte| byte.is_ascii_control())
        && !is_reserved(name)
        && single_segment;
    if safe {
        Ok(())
    } else {
        bail!(
            "invalid worktree name {name:?}: must be a single path segment with no '/' or '..', \
             must be NFC, and must not begin with '.' (no checkout can be named that)"
        );
    }
}

/// A `branch`/`base` reaches `git worktree add` as a positional commit-ish. Reject
/// a value beginning with `-` so a crafted declaration can't smuggle a git flag
/// (e.g. `--orphan`). `git::worktree_add`'s `--` separator is the backstop for
/// hand-edited/git-synced manifests that bypass this; this rejects at the
/// declaration boundary, where a clear error beats a confusing git failure.
fn validate_ref_arg(kind: &str, arg: &str) -> Result<()> {
    if arg.is_empty() || arg.starts_with('-') {
        bail!("invalid {kind} {arg:?}: must be non-empty and not begin with '-'");
    }
    Ok(())
}

/// A share `path` is a RELATIVE path of one-or-more safe segments — nested
/// (`config/app.json`) is allowed, unlike a worktree `name`.
///
/// It is `validate_slug`'s
/// twin with two added rejections: no segment may begin with `-` (anti-flag, like
/// [`validate_ref_arg`]), and a share may not be rooted at a *directory* whose name is
/// reserved ([`crate::worktrees::is_reserved`]) — it must never alias grove's own
/// entries or link into the bare. The gate is on the first segment **as a directory**,
/// so a dotfile *leaf* (`.env`, the share this exists for) passes.
/// It must also be **canonical** — no `.`/empty (`//`)/trailing-`/` segments — so
/// the stored string equals what `grove_ops::env` materializes (else the link pass
/// and GC pass, which derive paths differently, would disagree on the same share).
/// The string gate; `grove_ops::env`'s `O_NOFOLLOW` descent is the filesystem gate.
#[inline]
pub fn validate_share_path(share: &str) -> Result<()> {
    let path = Path::new(share);
    let mut segments = path.components();
    let first_reserved = match segments.next() {
        Some(Component::Normal(seg)) => {
            segments.next().is_some() && is_reserved(&seg.to_string_lossy())
        }
        _ => false,
    };
    // Every component must be a `Normal` segment that doesn't begin with `-`; any
    // `..`/absolute/`.`/prefix part fails the match.
    let all_segments_safe = path.components().all(
        |comp| matches!(comp, Component::Normal(seg) if !seg.to_string_lossy().starts_with('-')),
    );
    // Raw canonicality: `Path::components` silently drops `.`/`//`/trailing-`/`, so
    // require the literal string to have no such segments — keeps raw == normalized.
    let canonical = share
        .split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..");
    let safe = !share.is_empty()
        && !share.contains('\\')
        && !share.bytes().any(|byte| byte.is_ascii_control())
        && !first_reserved
        && canonical
        && all_segments_safe;
    if safe {
        Ok(())
    } else {
        bail!(
            "invalid share path {share:?}: must be a canonical relative path with no '..', \
             absolute parts, '.'/empty segments, leading '-', or reserved-dir prefix"
        );
    }
}

/// Every declaration in the manifest that the validators reject.
///
/// The read side is deliberately *lenient* — [`list`], [`list_worktrees`] and
/// [`list_shares`] skip what they cannot safely use, so one hand-edited traversal key
/// can never wedge the reconciler or reach the filesystem. That leniency is silent by
/// construction: a typo'd worktree name simply never converges, and nothing says so.
/// This is the loud half, and doctor's `manifest` check is its only consumer — it
/// reports, and changes nothing.
///
/// An `Err` here is the file itself failing to parse, which is a finding of its own
/// rather than a failure of the audit.
#[inline]
pub fn audit(path: &Path) -> Result<Vec<Invalid>> {
    let doc = read_doc(path)?;
    let mut out = Vec::new();
    let Some(roots) = doc.get("roots").and_then(Item::as_table) else {
        return Ok(out);
    };

    for (slug, item) in roots {
        let mut invalid = |at: Option<&str>, reason: String| {
            out.push(Invalid {
                slug: slug.to_owned(),
                item: at.map(ToOwned::to_owned),
                reason,
            });
        };
        if let Err(err) = validate_slug(slug) {
            invalid(None, format!("{err:#}"));
            // Everything below is keyed by this slug; reporting the key once is the
            // whole finding, and the entries under it are unreachable anyway.
            continue;
        }
        match item.get("url").and_then(Item::as_str) {
            None => invalid(
                None,
                "root has no `url` string; it is never realized".into(),
            ),
            Some(url) if is_relative_path(url) => invalid(
                None,
                format!(
                    "`url` {url:?} is a relative path, read from the realizer's cwd; \
                     re-declare it with `grove clone add`"
                ),
            ),
            Some(_) => {}
        }
        if let Some(trunk) = item.get("trunk") {
            match trunk.as_str() {
                None => invalid(None, "`trunk` is not a string; it names a branch".into()),
                Some(branch) => {
                    if let Err(err) = validate_ref_arg("trunk", branch) {
                        invalid(None, format!("{err:#}"));
                    }
                }
            }
        }
        for (name, worktree) in worktrees_table(&doc, slug).into_iter().flatten() {
            if let Err(err) = validate_name(name) {
                invalid(Some(name), format!("{err:#}"));
                continue;
            }
            match worktree.get("branch").and_then(Item::as_str) {
                None => invalid(
                    Some(name),
                    "worktree has no `branch` string; it is never realized".into(),
                ),
                Some(branch) => {
                    if let Err(err) = validate_ref_arg("branch", branch) {
                        invalid(Some(name), format!("{err:#}"));
                    }
                }
            }
            if let Some(base) = worktree.get("base").and_then(Item::as_str)
                && let Err(err) = validate_ref_arg("base", base)
            {
                invalid(Some(name), format!("{err:#}"));
            }
        }
        // the raw `_.symlink`/`_.copy` arrays, unvalidated: what `list_shares` drops from
        let directives = env_table(&doc, slug)
            .and_then(|env| env.get("_"))
            .and_then(Item::as_table);
        for directive in ["symlink", "copy"] {
            for share in directives
                .and_then(|dirs| dirs.get(directive))
                .and_then(Item::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if let Err(err) = validate_share_path(share) {
                    invalid(Some(share), format!("`_.{directive}`: {err:#}"));
                }
            }
        }
    }
    // A nesting pair `add_root` would have refused, named once, on the later slug: the
    // realizer refuses both and `roots::remove` either, until one is undeclared.
    let slugs: Vec<&str> = roots
        .iter()
        .map(|(slug, _)| slug)
        .filter(|slug| validate_slug(slug).is_ok())
        .collect();
    for (idx, outer) in slugs.iter().enumerate() {
        for inner in slugs
            .iter()
            .skip(idx.saturating_add(1))
            .filter(|other| nests(outer, other))
        {
            out.push(Invalid {
                slug: (*inner).to_owned(),
                item: None,
                reason: format!(
                    "nests with declared root `{outer}`: one root's directories sit inside \
                     the other's, so neither is realized or removed; undeclare one"
                ),
            });
        }
    }

    out.sort_by(|left, right| {
        left.slug
            .cmp(&right.slug)
            .then_with(|| left.item.cmp(&right.item))
    });
    Ok(out)
}

/// All declared roots, sorted by slug. Entries with an unsafe slug are skipped —
/// a hand-edited traversal key never reaches the reconciler as a filesystem path.
// ※ files-authoritative
#[inline]
pub fn list(path: &Path) -> Result<Vec<Root>> {
    let doc = read_doc(path)?;
    let mut roots = Vec::new();

    if let Some(table) = doc.get("roots").and_then(Item::as_table) {
        for (slug, item) in table {
            if validate_slug(slug).is_err() {
                continue;
            }
            if let Some(url) = item.get("url").and_then(Item::as_str) {
                roots.push(Root {
                    slug: slug.to_owned(),
                    url: url.to_owned(),
                    // lenient: a non-string or flag-shaped value reads as undeclared, so the
                    // root falls back to the bare's HEAD and converges rather than wedging on
                    // a typo; `audit` is the loud half
                    trunk: item
                        .get("trunk")
                        .and_then(Item::as_str)
                        .filter(|branch| validate_ref_arg("trunk", branch).is_ok())
                        .map(ToOwned::to_owned),
                });
            }
        }
    }

    roots.sort_by(|left, right| left.slug.cmp(&right.slug));
    Ok(roots)
}

/// Declare a root (idempotent — updates the url if the slug already exists).
#[inline]
pub fn add_root(path: &Path, slug: &str, url: &str) -> Result<()> {
    validate_slug(slug)?;
    with_manifest_mut(path, |doc| {
        let roots = doc
            .entry("roots")
            .or_insert(Item::Table(Table::new()))
            .as_table_mut()
            .context("`roots` is not a table")?;
        roots.set_implicit(true); // emit only [roots."slug"], not a bare [roots]

        // Two slugs differing only in case name one directory on a case-insensitive
        // filesystem (APFS's default), so the second would realize into the first's root;
        // a slug nested in another (`o/r/bare` beside `o/r`) names a directory inside the
        // other's, so removing one deletes the other's bare. A slug already declared is
        // updated as it stands, whatever else a hand edit put beside it.
        if !roots.contains_key(slug)
            && let Some((taken, _)) = roots.iter().find(|&(key, _)| nests(key, slug))
        {
            if taken.eq_ignore_ascii_case(slug) {
                bail!(
                    "root `{slug}` differs from declared root `{taken}` only in case, and \
                     both would name one directory; declare it as `{taken}`"
                );
            }
            bail!(
                "root `{slug}` nests with declared root `{taken}`: one root's directories \
                 would sit inside the other's"
            );
        }

        // Update url in place — don't replace the table, or nested worktrees vanish.
        let root = roots
            .entry(slug)
            .or_insert(Item::Table(Table::new()))
            .as_table_mut()
            .context("root is not a table")?;
        root["url"] = value(url);
        Ok(())
    })
}

/// Whether slugs `left` and `right` name one directory or one inside the other, compared
/// case-insensitively at segment boundaries: `o/r` nests with `O/R` and `o/r/bare`,
/// never with `o/rr`.
pub(crate) fn nests(left: &str, right: &str) -> bool {
    let (left, right) = (left.to_ascii_lowercase(), right.to_ascii_lowercase());
    left == right
        || left.starts_with(&format!("{right}/"))
        || right.starts_with(&format!("{left}/"))
}

/// Undeclare a root. No-op if absent.
#[inline]
pub fn remove_root(path: &Path, slug: &str) -> Result<()> {
    with_manifest_mut(path, |doc| {
        if let Some(roots) = doc.get_mut("roots").and_then(Item::as_table_mut) {
            drop(roots.remove(slug));
        }
        Ok(())
    })
}

/// Declared worktrees under `slug`, sorted by name.
///
/// Unsafe declarations are skipped, not surfaced: an unsafe `name`, and — the same
/// posture applied to the values that become git arguments — an unsafe `branch` or
/// `base`. The write side ([`add_worktree`]) already rejects both, but a hand-edited
/// or git-synced manifest is declared input on this side, and everything read here
/// is handed to `git worktree add` by the reconciler. `doctor`'s audit is where an
/// operator sees the rejected row named.
#[inline]
pub fn list_worktrees(path: &Path, slug: &str) -> Result<Vec<Worktree>> {
    let doc = read_doc(path)?;
    let mut worktrees = Vec::new();

    if let Some(table) = worktrees_table(&doc, slug) {
        for (name, item) in table {
            if validate_name(name).is_err() {
                continue;
            }
            let base = item.get("base").and_then(Item::as_str);
            if base.is_some_and(|fork| validate_ref_arg("base", fork).is_err()) {
                continue;
            }
            if let Some(branch) = item.get("branch").and_then(Item::as_str) {
                if validate_ref_arg("branch", branch).is_err() {
                    continue;
                }
                worktrees.push(Worktree {
                    name: name.to_owned(),
                    branch: branch.to_owned(),
                    base: base.map(String::from),
                });
            }
        }
    }

    worktrees.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(worktrees)
}

/// Declare a worktree under a root (idempotent). Errors if the root isn't declared.
#[inline]
pub fn add_worktree(
    path: &Path,
    slug: &str,
    name: &str,
    branch: &str,
    base: Option<&str>,
) -> Result<()> {
    validate_slug(slug)?;
    validate_name(name)?;
    validate_ref_arg("branch", branch)?;
    if let Some(base) = base {
        validate_ref_arg("base", base)?;
    }
    with_manifest_mut(path, |doc| {
        let root = root_table_mut(doc, slug)?;

        let worktrees = root
            .entry("worktrees")
            .or_insert(Item::Table(Table::new()))
            .as_table_mut()
            .context("`worktrees` is not a table")?;
        worktrees.set_implicit(true);
        // `add_root`'s case refusal, per name: on APFS a case twin is the declared
        // worktree's directory. A non-ASCII case twin is left to `worktrees::remove`'s
        // gate — a non-ASCII branch derives a legitimate name.
        // a declared name re-declares as it stands, twin or not, as `add_root` does
        if !worktrees.contains_key(name)
            && let Some((taken, _)) = worktrees
                .iter()
                .find(|&(key, _)| key != name && key.eq_ignore_ascii_case(name))
        {
            bail!(
                "worktree `{name}` of {slug} differs only in case from declared worktree \
                 `{taken}`, and both would name one directory"
            );
        }

        // Update in place — don't replace the table, or a previously-recorded
        // `base` (and any future field) vanishes. `base` is a historical fork
        // point, not a mutable knob, and `None` means "unspecified", not "clear":
        // so re-declaring with no base preserves an earlier one. Only an explicit
        // `Some` overwrites it. This is `add_root`'s in-place fix, applied to the
        // leaf — idempotent means re-declaring preserves siblings, not wipes them.
        let entry = worktrees
            .entry(name)
            .or_insert(Item::Table(Table::new()))
            .as_table_mut()
            .context("worktree is not a table")?;
        // Idempotent for the same branch only: names are folded (`feature/x` and
        // `feature-x` both check out at `feature-x`), so a second branch landing on a
        // declared name is a collision, and overwriting would drop the first.
        if let Some(held) = entry.get("branch").and_then(Item::as_str)
            && held != branch
        {
            bail!(
                "worktree `{name}` of {slug} is already declared on branch `{held}`; \
                 remove it before declaring `{branch}` there"
            );
        }
        entry["branch"] = value(branch);
        if let Some(base) = base {
            entry["base"] = value(base);
        }
        Ok(())
    })
}

/// Undeclare a worktree. No-op if absent.
#[inline]
pub fn remove_worktree(path: &Path, slug: &str, name: &str) -> Result<()> {
    with_manifest_mut(path, |doc| {
        // No-op if the root is undeclared (`root_table_mut` errs) — a remove never
        // bails on an absent root, unlike the `add_*`/`set_*` sites.
        if let Ok(root) = root_table_mut(doc, slug)
            && let Some(worktrees) = root.get_mut("worktrees").and_then(Item::as_table_mut)
        {
            drop(worktrees.remove(name));
        }
        Ok(())
    })
}

fn worktrees_table<'doc>(doc: &'doc DocumentMut, slug: &str) -> Option<&'doc Table> {
    doc.get("roots")
        .and_then(|roots| roots.get(slug))
        .and_then(|root| root.get("worktrees"))
        .and_then(Item::as_table)
}

/// The declared warm-pool target for a root (`[roots."<slug>".pool] size = N`), or `0` when absent.
///
/// Absent is the opt-in default — no pool unless the manifest asks for one.
/// Read-side leniency mirrors `list_*`: a malformed/negative/oversized `size` reads
/// as `0` rather than erroring, so a hand-edit never wedges the engine.
#[inline]
pub fn pool_size(path: &Path, slug: &str) -> Result<u32> {
    let doc = read_doc(path)?;
    Ok(doc
        .get("roots")
        .and_then(|roots| roots.get(slug))
        .and_then(|root| root.get("pool"))
        .and_then(|pool| pool.get("size"))
        .and_then(Item::as_integer)
        .and_then(|size| u32::try_from(size).ok())
        .unwrap_or(0))
}

/// Declare a root's warm-pool target (`[roots."<slug>".pool] size = N`).
///
/// Errors if
/// the root isn't declared. Idempotent — overwrites only `size`, preserving any
/// future sibling knobs (`branch`/`base`) and the rest of the doc.
#[inline]
pub fn set_pool_size(path: &Path, slug: &str, size: u32) -> Result<()> {
    validate_slug(slug)?;
    with_manifest_mut(path, |doc| {
        let root = root_table_mut(doc, slug)?;
        root.entry("pool")
            .or_insert(Item::Table(Table::new()))
            .as_table_mut()
            .context("`pool` is not a table")?["size"] = value(i64::from(size));
        Ok(())
    })
}

/// Declared static shares under `[roots."<slug>".env]._.symlink` / `._.copy`, sorted by path.
///
/// Unsafe paths are skipped (the `list_worktrees` read-side posture
/// — a hand-edited traversal never reaches the materializer as a filesystem path).
/// Literal `KEY = value` env vars and the reserved `_.setup` directive are ignored.
///
/// **Symlink takes precedence:** a path declared as both `_.symlink` and `_.copy`
/// resolves to a single symlink share (the live link wins, deterministically), so
/// the materializer never sees two contradictory intents for one leaf.
///
/// Note: `_.symlink`/`_.copy` are TOML *dotted keys* — they nest as `env` → `_` →
/// `symlink`, not literal `"_.symlink"` keys (mise's `_` directive-namespace convention).
#[inline]
pub fn list_shares(path: &Path, slug: &str) -> Result<Vec<Share>> {
    let doc = read_doc(path)?;
    let directives = env_table(&doc, slug)
        .and_then(|env| env.get("_"))
        .and_then(Item::as_table);

    let mut out: Vec<Share> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for (directive, mode) in [("symlink", ShareMode::Symlink), ("copy", ShareMode::Copy)] {
        let Some(arr) = directives
            .and_then(|dirs| dirs.get(directive))
            .and_then(Item::as_array)
        else {
            continue;
        };
        for share in arr.iter().filter_map(Value::as_str) {
            // `seen.insert` both de-dups within a directive and enforces the
            // symlink-over-copy precedence across them.
            if validate_share_path(share).is_ok() && seen.insert(share.to_owned()) {
                out.push(Share {
                    path: share.to_owned(),
                    mode,
                });
            }
        }
    }

    out.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(out)
}

/// Declare one or more shares under a root (idempotent — merged, de-duplicated, sorted).
///
/// Errors if the root isn't declared or any path is unsafe (the mutation
/// side bails, unlike the lenient read side). `mode` is the directive name
/// (`"symlink"` or `"copy"`).
#[inline]
pub fn add_share(path: &Path, slug: &str, mode: &str, paths: &[&str]) -> Result<()> {
    validate_slug(slug)?;
    for share in paths {
        validate_share_path(share)?;
    }
    with_manifest_mut(path, |doc| {
        let root = root_table_mut(doc, slug)?;

        let env = root
            .entry("env")
            .or_insert(Item::Table(Table::new()))
            .as_table_mut()
            .context("`env` is not a table")?;
        // `_` renders as a dotted key (`_.symlink = [...]`), not a `[env._]` section.
        let directives = env
            .entry("_")
            .or_insert(Item::Table(Table::new()))
            .as_table_mut()
            .context("`_` directives is not a table")?;
        directives.set_dotted(true);

        let arr = directives
            .entry(mode)
            .or_insert(value(Array::new()))
            .as_array_mut()
            .with_context(|| format!("`_.{mode}` is not an array"))?;

        // Merge in place (rebuild the value list, dedup + sort) — siblings/comments
        // elsewhere in the doc are untouched.
        let mut merged: BTreeSet<String> = arr
            .iter()
            .filter_map(|val| val.as_str().map(String::from))
            .collect();
        merged.extend(paths.iter().map(|&share| share.to_owned()));
        *arr = merged.into_iter().collect();
        Ok(())
    })
}

/// Undeclare one share path from a root's `_.<mode>` list. No-op if absent; an empty
/// list is left in place (the next materialize GCs the orphaned worktree symlinks).
#[inline]
pub fn remove_share(path: &Path, slug: &str, mode: &str, share: &str) -> Result<()> {
    with_manifest_mut(path, |doc| {
        // No-op if the root is undeclared (`root_table_mut` errs) — a remove never
        // bails on an absent root, unlike the `add_*`/`set_*` sites.
        if let Ok(root) = root_table_mut(doc, slug)
            && let Some(arr) = root
                .get_mut("env")
                .and_then(Item::as_table_mut)
                .and_then(|env| env.get_mut("_"))
                .and_then(Item::as_table_mut)
                .and_then(|dirs| dirs.get_mut(mode))
                .and_then(Item::as_array_mut)
        {
            arr.retain(|val| val.as_str() != Some(share));
        }
        Ok(())
    })
}

fn env_table<'doc>(doc: &'doc DocumentMut, slug: &str) -> Option<&'doc Table> {
    doc.get("roots")
        .and_then(|roots| roots.get(slug))
        .and_then(|root| root.get("env"))
        .and_then(Item::as_table)
}

/// The one read-modify-write seam every mutator runs through — it owns the manifest
/// mutation invariant so no mutator re-spells it:
///
/// 1. **Lock.** Acquire an exclusive advisory flock on a *sibling* `.lock` file (never
///    the manifest itself — see [`with_lock`]), serializing every writer: two CLI
///    invocations, or the CLI and a running daemon. The lock spans the whole RMW, so
///    two writers can't both load v1 and lose an edit.
/// 2. **Read.** Parse the current doc; an empty/missing file yields a fresh
///    `DocumentMut` (`read_doc`'s default), so the first mutation bootstraps the file.
/// 3. **Edit.** Run `edit` against the mutable doc.
/// 4. **Write — only on `Ok`.** Publish via `sort_doc`'s canonicalizing sort and `replace`'s
///    atomic temp-file + rename. On `Err`, `edit`'s error propagates *before* any write: a failed
///    mutation releases the lock and writes nothing (the manifest is left untouched).
///
/// Reads (`list`) need no lock: the atomic temp+rename means a reader always sees a
/// whole file (old-or-new), never a torn half-write.
fn with_manifest_mut<T>(
    path: &Path,
    edit: impl FnOnce(&mut DocumentMut) -> Result<T>,
) -> Result<T> {
    with_lock(path, || {
        let mut doc = read_doc(path)?;
        let out = edit(&mut doc)?;
        sort_doc(&mut doc);
        replace(path, &render(&doc))?;
        Ok(out)
    })
}

/// The mutable `[roots."<slug>"]` table, or the `root {slug} is not declared` error the
/// `add_*`/`set_*` mutators surface when a caller edits a root that was never declared.
/// The five root-scoped mutators navigate through this instead of re-spelling the
/// `doc["roots"][slug]` chain; the `remove_*` sites call it under `if let Ok(..)` to
/// keep their "no-op if absent" behavior rather than bailing.
fn root_table_mut<'doc>(doc: &'doc mut DocumentMut, slug: &str) -> Result<&'doc mut Table> {
    doc.get_mut("roots")
        .and_then(Item::as_table_mut)
        .and_then(|roots| roots.get_mut(slug))
        .and_then(Item::as_table_mut)
        .with_context(|| format!("root {slug} is not declared"))
}

/// The flock primitive [`with_manifest_mut`] and [`canonicalize`] build on: an exclusive
/// advisory lock on a sibling `.lock` file, so concurrent writers — two CLI invocations,
/// or the CLI and a running daemon — can't lose each other's edits. The lock is
/// per-open-file-description, so it serializes threads too, and releases when the handle
/// is dropped (RAII — a bail mid-edit or a panic never wedges the next writer).
fn with_lock<T>(manifest_path: &Path, body: impl FnOnce() -> Result<T>) -> Result<T> {
    let lock_path = manifest_path.with_extension("toml.lock");
    // The manifest's directory too: `replace` publishes beside this lock and relies on it.
    fs::create_dir_all(lock_path.with_file_name("")).context("create manifest dir")?;
    // O_NOFOLLOW: refuse a symlinked lock path so a pre-placed symlink can't
    // redirect us into truncating an arbitrary file.
    //
    // O_CLOEXEC is load-bearing, not hygiene: the lock lives on the open file
    // *description*, which every `Command::spawn` in this process inherits. Grove now
    // holds this lock in the same process that spawns git — a `roots::remove` on one
    // thread, a `git clone` on another — and git's own children (ssh ControlPersist,
    // credential helpers) outlive the command that started them. Without it, `drop(lock)`
    // below releases nothing while such a grandchild lives, and every later manifest
    // write wedges — in this process and in every CLI invocation — with no diagnostic.
    // (`rustix::fs::open` passes exactly the flags given; `std` adds O_CLOEXEC for you.)
    // Pinned by `the_manifest_lock_does_not_leak_into_a_spawned_child`.
    let lock = open(
        &lock_path,
        OFlags::CLOEXEC | OFlags::CREATE | OFlags::WRONLY | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
    )
    .with_context(|| format!("open manifest lock {}", lock_path.display()))?;
    acquire(&lock, &lock_path, LOCK_BUDGET)?;
    let result = body();
    drop(lock); // releases the advisory lock
    result
}

/// Take the exclusive lock, bounded by `budget` ([`LOCK_BUDGET`] in production).
///
/// Non-blocking + retry rather than a blocking `flock`: there is no way to bound the
/// blocking form, and `alarm`/`SIGALRM` is not a thing a library may install in a
/// process it does not own. The poll interval is short enough to be invisible at the
/// scale of a real critical section.
#[cfg_attr(
    not(test),
    expect(clippy::single_call_fn, reason = "a test drives it with a zero budget")
)]
fn acquire(lock: &impl AsFd, lock_path: &Path, budget: Duration) -> Result<()> {
    let clock = SystemClock;
    let deadline = clock.deadline(budget);
    loop {
        match flock(lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(()),
            Err(Errno::WOULDBLOCK | Errno::INTR) => {
                if deadline.expired(&clock) {
                    bail!(
                        "manifest lock {} is held by another process (waited {}s)",
                        lock_path.display(),
                        budget.as_secs()
                    );
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(err) => return Err(err).context("lock manifest"),
        }
    }
}

fn read_doc(path: &Path) -> Result<DocumentMut> {
    match fs::read_to_string(path) {
        Ok(text) => text.parse::<DocumentMut>().context("parse manifest"),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(DocumentMut::new()),
        Err(err) => Err(err).context("read manifest"),
    }
}

/// Swap `text` in as the manifest, atomically and durably: the temp file is synced
/// before the rename, so a crash cannot leave the new name over unwritten blocks, and
/// the directory after it, so the rename itself survives one — best-effort, as
/// `update`'s `fsync_dir` is: some filesystems refuse a directory sync, and the
/// rename has already landed by then.
fn replace(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("toml.tmp");
    let mut file = File::create(&tmp).context("write manifest")?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .context("write manifest")?;
    fs::rename(&tmp, path).context("atomic rename manifest")?;
    drop(File::open(path.with_file_name("")).and_then(|dir| dir.sync_all()));
    Ok(())
}

/// The canonical on-disk text for a (sorted) document: `toml_edit`'s render with
/// spacing normalized. Used by both [`with_manifest_mut`] and [`canonicalize`] so a grove
/// write and a hand-edit's re-sort land byte-identical output (the loop-safety the
/// Watcher relies on).
fn render(doc: &DocumentMut) -> String {
    normalize_blank_lines(&doc.to_string())
}

/// Normalize vertical spacing: collapse any run of blank lines to a single one, and
/// guarantee exactly one blank line before each table header `[…]` (except at the top
/// of the file). So a save lands consistent spacing however the hand-edit was spaced.
/// String/comment/bracket state is tracked *across* lines so a `[`-leading line inside
/// a multi-line array **or a `"""…"""`/`'''…'''` string value** is never mistaken for a
/// header (and blank lines *inside* such a string are preserved verbatim, never
/// collapsed — collapsing them would corrupt the value). Idempotent: re-normalizing
/// normalized text is a no-op.
#[cfg_attr(
    not(test),
    expect(clippy::single_call_fn, reason = "tests drive it directly")
)]
fn normalize_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_blank = false;
    let mut depth: i32 = 0;
    let mut in_ml: Option<char> = None; // open multi-line string delimiter (`"`/`'`)
    for line in text.lines() {
        // A line that BEGINS inside a multi-line string is verbatim content: never a
        // header, never blank-collapsed. Still scan it — the string may close here
        // and real TOML (brackets, the next header) resume on the same line.
        if in_ml.is_some() {
            scan_line(line, &mut depth, &mut in_ml);
            depth = depth.max(0);
            out.push_str(line);
            out.push('\n');
            pending_blank = false;
            continue;
        }
        if line.trim().is_empty() {
            pending_blank = true;
            continue;
        }
        let is_header = depth == 0 && line.trim_start().starts_with('[');
        if !out.is_empty() && (pending_blank || is_header) {
            out.push('\n'); // exactly one blank line
        }
        out.push_str(line);
        out.push('\n');
        pending_blank = false;
        scan_line(line, &mut depth, &mut in_ml);
        depth = depth.max(0);
    }
    out
}

/// Scan one line, updating the cross-line `depth` (net unclosed `[`/`{`, brackets
/// inside strings/comments ignored) and `in_ml` (the open multi-line string delimiter,
/// `"` for `"""` or `'` for `'''`, carried to the next line). Single-line `"…"`/`'…'`
/// strings and `#` comments are consumed within the line. This is what lets
/// `normalize_blank_lines` tell a table header from a `[`-leading line inside a value.
fn scan_line(line: &str, depth: &mut i32, in_ml: &mut Option<char>) {
    let mut rest = line;
    let mut single: Option<char> = None; // open single-line string delimiter
    while let Some(ch) = rest.chars().next() {
        rest = if let Some(quote) = *in_ml {
            // Inside a multi-line string (opened here or on a prior line): consume to its
            // triple-close. A basic (`"`) string honors `\` escapes; a literal (`'`) doesn't.
            if ch == quote && starts_triple(rest, quote) {
                *in_ml = None;
                skip_chars(rest, 3)
            } else if quote == '"' && ch == '\\' {
                skip_chars(rest, 2)
            } else {
                skip_chars(rest, 1)
            }
        } else if let Some(quote) = single {
            if quote == '"' && ch == '\\' {
                skip_chars(rest, 2)
            } else {
                if ch == quote {
                    single = None;
                }
                skip_chars(rest, 1)
            }
        } else {
            match ch {
                '"' | '\'' => {
                    if starts_triple(rest, ch) {
                        *in_ml = Some(ch);
                        skip_chars(rest, 3)
                    } else {
                        single = Some(ch);
                        skip_chars(rest, 1)
                    }
                }
                '#' => break, // comment runs to end of line
                '[' | '{' => {
                    *depth = depth.saturating_add(1);
                    skip_chars(rest, 1)
                }
                ']' | '}' => {
                    *depth = depth.saturating_sub(1);
                    skip_chars(rest, 1)
                }
                _ => skip_chars(rest, 1),
            }
        };
    }
}

/// `text` without its first `count` characters.
fn skip_chars(text: &str, count: usize) -> &str {
    text.char_indices()
        .nth(count)
        .map_or("", |(idx, _)| text.get(idx..).unwrap_or_default())
}

/// Do the next three characters of `text` all equal `quote` — the open/close of a
/// `"""`/`'''` string?
fn starts_triple(text: &str, quote: char) -> bool {
    text.chars().take(3).eq([quote; 3])
}

/// Sort the manifest in place, rewriting **only when that changes the bytes**.
///
/// The hook a watcher calls on every manifest *save* (a hand-edit / git-sync), where
/// no other mutation runs to trigger [`with_manifest_mut`]'s sort. Returns whether it rewrote.
///
/// **Loop-safe by construction.** The Watcher re-runs this on the file-change event
/// our own write produces, so we must only ever write a string that re-sorts to
/// *itself* — otherwise: write → event → write → … forever. `sort_doc` is byte-stable
/// on a clean manifest but can take a pass or two to settle a messy hand-edit (mixed
/// dotted-key/standalone roots), so iterate to a fixpoint first and write only that.
/// If it won't settle within a small bound, leave the file untouched: an unsorted
/// manifest is strictly better than a write loop. A missing file is a no-op; a
/// malformed one errors (can't sort what won't parse).
#[inline]
pub fn canonicalize(path: &Path) -> Result<bool> {
    with_lock(path, || {
        let original = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err).context("read manifest"),
        };

        let mut current = original.clone();
        let mut settled = false;
        for _ in 0..8 {
            let mut doc: DocumentMut = current.parse().context("parse manifest")?;
            sort_doc(&mut doc);
            let next = render(&doc);
            if next == current {
                settled = true; // re-rendering `current` yields `current` — a fixpoint
                break;
            }
            current = next;
        }
        // Only write a verified fixpoint: the Watcher's re-run on it is a guaranteed
        // no-op. A non-settling messy edit is left as the user saved it.
        if !settled || current == original {
            return Ok(false);
        }
        replace(path, &current)?;
        Ok(true)
    })
}

/// Canonicalize structure on every save so diffs are stable and a git-synced manifest
/// merges cleanly: every root rendered as a standalone `[roots."slug"]` table (dotted
/// `"slug".url = …` entries normalized away), roots sorted by slug with each root's
/// sub-tables (`pool`/`env`/`hooks`/`worktrees`) regrouped contiguously beneath it, and
/// worktrees sorted by name. A root's scalar keys keep their order, and share arrays
/// (`_.symlink`/`_.copy`) are already sorted at declaration. Spacing is normalized
/// separately in [`render`]. Comments/decor travel with their item. Not always a
/// single-pass fixpoint on a messy hand-edit — [`canonicalize`] iterates it to settle.
fn sort_doc(doc: &mut DocumentMut) {
    let Some(roots) = doc.get_mut("roots").and_then(Item::as_table_mut) else {
        return;
    };
    // Normalize representation so every root is a standalone `[roots."slug"]` table,
    // never a dotted `"slug".url = …` entry under a bare `[roots]`. Only once they are
    // all sub-tables can they be globally slug-sorted — TOML requires a table's dotted
    // keys to precede its sub-table headers, which otherwise pins a dotted root above a
    // standalone one regardless of slug.
    roots.set_implicit(true);
    for (_slug, root) in roots.iter_mut() {
        if let Some(table) = root.as_table_mut() {
            table.set_dotted(false);
        }
    }

    // Render order is driven by each standalone table's `doc_position`. Reassigning
    // only the roots' positions can't pull a root's *scattered* sub-tables back under
    // it, so walk the now-key-sorted tree depth-first and hand out fresh, dense,
    // increasing positions — making every root's subtree contiguous and the roots
    // globally slug-sorted. Anchor at the roots' current minimum position so any
    // non-`roots` top-level table keeps its place around the block.
    let base = roots
        .iter()
        .filter_map(|(_, item)| item.as_table().and_then(Table::position))
        .min()
        .unwrap_or(0);
    let mut pos = base;
    position_subtables(roots, &mut pos);
}

/// Sort a table's sub-tables by key and assign each (depth-first) the next sequential
/// `doc_position` from `*pos`, so a parent and its sub-tables render as one contiguous,
/// key-ordered block. Dotted sub-tables (a `_` directive group) are skipped — they
/// render inline as `_.symlink = …`, and giving them a position would split them into
/// a standalone `[…._]` header.
fn position_subtables(table: &mut Table, pos: &mut isize) {
    table.sort_values();
    for (_, item) in table.iter_mut() {
        if let Some(sub) = item.as_table_mut() {
            if sub.is_dotted() {
                continue;
            }
            sub.set_position(Some(*pos));
            *pos = pos.saturating_add(1);
            position_subtables(sub, pos);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn manifest(dir: &TempDir) -> PathBuf {
        dir.path().join("manifest.toml")
    }

    #[test]
    fn validate_name_requires_a_single_safe_segment() {
        for ok in ["my-feature", "wt1", "release-1.2", "caf\u{e9}"] {
            assert!(validate_name(ok).is_ok(), "{ok:?} should be ok");
        }
        // A dotted name names nothing a checkout can be: git will not carry a ref
        // component that begins with a dot, so a declaration spelling one wedges every
        // reconcile on a `worktree add` that cannot succeed. `..foo` is rejected by the
        // same rule, and loses nothing.
        for bad in [
            "",
            "a/b",
            "..",
            ".",
            "/abs",
            "a\\b",
            ".git",
            ".hidden",
            "..foo",
            "cafe\u{301}",
        ] {
            assert!(validate_name(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn worktree_add_list_remove_roundtrips() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();

        add_worktree(&path, "o/r", "feat", "feature/x", Some("main")).unwrap();
        assert_eq!(
            list_worktrees(&path, "o/r").unwrap(),
            vec![Worktree {
                name: "feat".into(),
                branch: "feature/x".into(),
                base: Some("main".into())
            }]
        );

        remove_worktree(&path, "o/r", "feat").unwrap();
        assert_eq!(list_worktrees(&path, "o/r").unwrap(), vec![]);
    }

    #[test]
    fn add_root_preserves_nested_worktrees() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u1").unwrap();
        add_worktree(&path, "o/r", "feat", "feature/x", None).unwrap();

        // Re-declaring the root (e.g. a url update) must NOT wipe its worktrees.
        add_root(&path, "o/r", "u2").unwrap();
        assert_eq!(list(&path).unwrap()[0].url, "u2");
        assert_eq!(list_worktrees(&path, "o/r").unwrap().len(), 1);
    }

    #[test]
    fn add_worktree_is_idempotent_and_preserves_base() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        add_worktree(&path, "o/r", "feat", "feature/x", Some("main")).unwrap();

        // Re-declaring with no base must not wipe the recorded fork point...
        add_worktree(&path, "o/r", "feat", "feature/x", None).unwrap();
        let wts = list_worktrees(&path, "o/r").unwrap();
        assert_eq!(wts.len(), 1, "no duplicate entry");
        assert_eq!(
            wts[0].base.as_deref(),
            Some("main"),
            "base survived re-declare"
        );

        // ...but an explicit base still overwrites.
        add_worktree(&path, "o/r", "feat", "feature/x", Some("dev")).unwrap();
        assert_eq!(
            list_worktrees(&path, "o/r").unwrap()[0].base.as_deref(),
            Some("dev")
        );
    }

    /// `feature/x` and `feature-x` fold to one directory, as do `feature-x` and
    /// `Feature-X` on APFS: the second declaration is refused, not written over the first.
    #[test]
    fn add_worktree_refuses_a_name_another_branch_holds() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        add_worktree(&path, "o/r", "feature-x", "feature/x", Some("main")).unwrap();
        let err = add_worktree(&path, "o/r", "feature-x", "feature-x", None).unwrap_err();
        assert!(format!("{err:#}").contains("already declared on branch `feature/x`"));
        let case_err = add_worktree(&path, "o/r", "Feature-X", "y", None).unwrap_err();
        assert!(
            format!("{case_err:#}").contains("only in case from declared worktree `feature-x`")
        );
        assert_eq!(list_worktrees(&path, "o/r").unwrap()[0].branch, "feature/x");
        // a twin already beside it (hand-edited) leaves the declared name re-declarable
        let mut both = fs::read_to_string(&path).unwrap();
        both.push_str("[roots.\"o/r\".worktrees.Feature-X]\nbranch = \"y\"\n");
        fs::write(&path, both).unwrap();
        add_worktree(&path, "o/r", "feature-x", "feature/x", Some("main")).unwrap();
    }

    #[test]
    fn add_worktree_requires_a_declared_root_and_validates() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        assert!(
            add_worktree(&path, "o/r", "feat", "b", None).is_err(),
            "no root"
        );
        add_root(&path, "o/r", "u").unwrap();
        assert!(
            add_worktree(&path, "o/r", "../escape", "b", None).is_err(),
            "bad name"
        );
    }

    #[test]
    fn add_worktree_rejects_flag_shaped_branch_and_base() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        // A branch/base beginning with `-` could be parsed as a `git` flag.
        assert!(add_worktree(&path, "o/r", "feat", "--orphan", None).is_err());
        assert!(add_worktree(&path, "o/r", "feat", "ok", Some("--no-checkout")).is_err());
        // Nothing got written for the rejected declarations.
        assert_eq!(list_worktrees(&path, "o/r").unwrap(), vec![]);
    }

    /// The READ side rejects them too. A hand-edited manifest is declared input, and
    /// what the reconciler reads here goes straight to `git worktree add` — where
    /// `branch = "-D"` with a base reaches `git branch -D <base>` and force-deletes
    /// it from the bare. Skipped, like an unsafe name or a row with no `branch` to
    /// realize: doctor's audit is where the operator sees each one named.
    #[test]
    fn list_worktrees_skips_a_flag_shaped_or_missing_branch_or_base_and_audit_names_each() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        fs::write(
            &path,
            "[roots.\"o/r\"]\nurl = \"u\"\n\
             [roots.\"o/r\".worktrees.evil]\nbranch = \"-D\"\nbase = \"main\"\n\
             [roots.\"o/r\".worktrees.alsoevil]\nbranch = \"feat\"\nbase = \"-D\"\n\
             [roots.\"o/r\".worktrees.nobranch]\nbase = \"main\"\n\
             [roots.\"o/r\".worktrees.fine]\nbranch = \"feature/x\"\n",
        )
        .unwrap();

        let names: Vec<String> = list_worktrees(&path, "o/r")
            .unwrap()
            .into_iter()
            .map(|w| w.name)
            .collect();
        assert_eq!(names, vec!["fine".to_owned()]);
        let flagged: Vec<_> = audit(&path)
            .unwrap()
            .into_iter()
            .filter_map(|i| i.item)
            .collect();
        assert_eq!(flagged, ["alsoevil", "evil", "nobranch"]);
    }

    #[test]
    fn add_then_list_roundtrips() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);

        assert_eq!(list(&path).unwrap(), vec![]);
        add_root(&path, "owner/repo", "https://x/owner/repo.git").unwrap();

        assert_eq!(
            list(&path).unwrap(),
            vec![Root {
                slug: "owner/repo".into(),
                url: "https://x/owner/repo.git".into(),
                trunk: None,
            }]
        );
    }

    /// The `trunk` key is the one thing a root may say about *which* branch it
    /// integrates on. It reads back as declared, and — the property every grove
    /// mutator depends on — a read-modify-write of some other key leaves it alone.
    #[test]
    fn trunk_reads_back_and_survives_a_read_modify_write() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        fs::write(&path, "[roots.\"o/r\"]\nurl = \"u\"\ntrunk = \"canary\"\n").unwrap();

        assert_eq!(list(&path).unwrap()[0].trunk.as_deref(), Some("canary"));
        add_worktree(&path, "o/r", "feat", "feature/x", None).unwrap();
        assert_eq!(
            list(&path).unwrap()[0].trunk.as_deref(),
            Some("canary"),
            "an unrelated mutation round-trips the declaration untouched"
        );
    }

    /// Absent is the common case, and must stay absent: a root that never declared a
    /// trunk follows the bare's HEAD, and a write must not mint a key that pins it.
    #[test]
    fn an_undeclared_trunk_stays_absent_through_a_write() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        add_worktree(&path, "o/r", "feat", "feature/x", None).unwrap();

        assert_eq!(list(&path).unwrap()[0].trunk, None);
        assert!(!fs::read_to_string(&path).unwrap().contains("trunk"));
    }

    /// `trunk` reaches `git worktree add` as a commit-ish, so it is validated like
    /// `branch`/`base`: the read side drops an unusable value (the root still
    /// converges on its bare's HEAD) and `audit` is where the operator sees it named —
    /// a flag-shaped name and a non-string value alike.
    #[test]
    fn an_invalid_trunk_is_dropped_on_read_and_reported_by_audit() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        for trunk in ["\"--orphan\"", "1"] {
            fs::write(
                &path,
                format!("[roots.\"o/r\"]\nurl = \"u\"\ntrunk = {trunk}\n"),
            )
            .unwrap();

            assert_eq!(
                list(&path).unwrap()[0].trunk,
                None,
                "unusable reads as absent"
            );
            let audited = audit(&path).unwrap();
            assert!(
                audited
                    .iter()
                    .any(|i| i.slug == "o/r" && i.item.is_none() && i.reason.contains("trunk")),
                "{audited:?}"
            );
        }
    }

    #[test]
    fn remove_drops_the_root() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "a/b", "u1").unwrap();
        add_root(&path, "c/d", "u2").unwrap();

        remove_root(&path, "a/b").unwrap();

        let slugs: Vec<_> = list(&path)
            .unwrap()
            .into_iter()
            .map(|root| root.slug)
            .collect();
        assert_eq!(slugs, vec!["c/d"]);
    }

    #[test]
    fn add_is_idempotent_and_updates_url() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "a/b", "u1").unwrap();
        add_root(&path, "a/b", "u2").unwrap();

        let roots = list(&path).unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].url, "u2");
    }

    #[test]
    fn add_root_rejects_traversal_and_non_canonical_slugs() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        let unsafe_slugs = ["../escape", "a/../../b", "/abs", "..", "", "a\\b"];
        // APFS twins of `o/Ä` and NFC `o/é` that ASCII folding cannot see
        let twins = ["o/\u{c4}", "o/\u{e4}", "o/\u{e9}", "o/e\u{301}"];
        for bad in unsafe_slugs
            .into_iter()
            .chain(["o/r/", "o//r", "./o/r", "o/./r"])
            .chain(twins)
        {
            assert!(add_root(&path, bad, "u").is_err(), "should reject {bad:?}");
        }
        // a literal dotted name is fine (not traversal)
        add_root(&path, "a/..foo", "u").unwrap();

        // One directory on a case-insensitive filesystem, so one key: a re-declare in
        // the same case updates it, another case is refused naming the declared one.
        add_root(&path, "Foo/bar", "u").unwrap();
        add_root(&path, "Foo/bar", "u2").unwrap();
        let err = add_root(&path, "foo/bar", "u").unwrap_err().to_string();
        assert!(err.contains("`Foo/bar`"), "{err}");
        let mut both = fs::read_to_string(&path).unwrap();
        both.push_str("[roots.\"foo/bar\"]\nurl = \"u\"\n");
        fs::write(&path, both).unwrap();
        add_root(&path, "foo/bar", "u3").unwrap();
    }

    /// A nested slug realizes inside another root's directories — `o/r/bare` is
    /// `o/r`'s bare — so a remove of one deletes the other. Refused at segment
    /// boundaries in either direction and either case; a sibling prefix is not nesting.
    #[test]
    fn add_root_refuses_a_slug_nesting_with_a_declared_one() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        for bad in ["o/r/bare", "o", "O/R/x"] {
            let err = add_root(&path, bad, "u").unwrap_err().to_string();
            assert!(
                err.contains("nests with declared root `o/r`"),
                "{bad}: {err}"
            );
        }
        add_root(&path, "o/rr", "u").unwrap();
        add_root(&path, "o/r", "u2").unwrap();
        let urls: Vec<_> = list(&path)
            .unwrap()
            .into_iter()
            .map(|root| root.url)
            .collect();
        assert_eq!(urls, ["u2", "u"], "re-declare updates, sibling declared");
    }

    #[test]
    fn list_skips_unsafe_hand_edited_slugs() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        // Hand-edit a manifest with a traversal key alongside a good one.
        fs::write(
            &path,
            "[roots.\"../../evil\"]\nurl = \"u1\"\n[roots.\"o/r\"]\nurl = \"u2\"\n",
        )
        .unwrap();
        let slugs: Vec<_> = list(&path)
            .unwrap()
            .into_iter()
            .map(|root| root.slug)
            .collect();
        assert_eq!(slugs, vec!["o/r"], "traversal key filtered out");
    }

    #[test]
    fn concurrent_add_root_loses_no_writes() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);

        let handles: Vec<_> = (0..20)
            .map(|i| {
                let target = path.clone();
                thread::spawn(move || add_root(&target, &format!("o/r{i:02}"), "u").unwrap())
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        // Without the lock, the read-modify-write races would drop some entries.
        assert_eq!(
            list(&path).unwrap().len(),
            20,
            "no lost updates under contention"
        );
    }

    #[test]
    fn concurrent_mixed_mutations_lose_no_writes() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();

        // A worktree-add and a pool-resize, racing on one root's nested tables —
        // the flock must serialize the load→edit→write so neither clobbers the other.
        let handles: Vec<_> = (0..20u32)
            .map(|i| {
                let target = path.clone();
                thread::spawn(move || {
                    if i.is_multiple_of(2) {
                        add_worktree(&target, "o/r", &format!("w{i:02}"), "b", None).unwrap();
                    } else {
                        set_pool_size(&target, "o/r", i).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(
            list_worktrees(&path, "o/r").unwrap().len(),
            10,
            "every add_worktree landed — no resize clobbered a worktree write"
        );
    }

    #[test]
    fn reads_never_tear_under_concurrent_writes() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (target, stop) = (path.clone(), Arc::clone(&stop));
            thread::spawn(move || {
                let mut i = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    add_worktree(&target, "o/r", &format!("w{i:03}"), "b", None).unwrap();
                    i = i.wrapping_add(1);
                }
            })
        };

        // A reader racing the writer must always parse a whole manifest (atomic
        // temp+rename means it sees old-or-new, never a torn half-write).
        for _ in 0..500 {
            drop(list_worktrees(&path, "o/r").expect("reader saw a complete, parseable manifest"));
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    }

    #[test]
    fn a_failed_mutation_releases_the_lock() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        // No declared root → add_worktree bails *inside* the lock scope.
        assert!(add_worktree(&path, "o/r", "feat", "b", None).is_err());
        // A subsequent mutation must not deadlock — the dropped File released the flock.
        add_root(&path, "o/r", "u").unwrap();
        add_worktree(&path, "o/r", "feat", "b", None).unwrap();
        assert_eq!(list_worktrees(&path, "o/r").unwrap().len(), 1);
    }

    #[test]
    fn lock_uses_a_sibling_file_not_the_manifest() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        let lock = path.with_extension("toml.lock");
        assert!(!lock.exists(), "no lockfile before any mutation");

        add_root(&path, "o/r", "u").unwrap();
        assert!(lock.exists(), "lockfile created on first mutation");
        assert_ne!(lock, path, "the lock is a sibling, not the manifest itself");

        // Reused (not recreated) on the next mutation — and the manifest still parses.
        add_root(&path, "c/d", "u").unwrap();
        assert!(lock.exists());
        assert_eq!(list(&path).unwrap().len(), 2);
    }

    #[test]
    fn add_preserves_existing_comments() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        fs::write(&path, "# my repos\n[roots.\"a/b\"]\nurl = \"u1\"\n").unwrap();

        add_root(&path, "c/d", "u2").unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# my repos"), "comment survived the edit");
        assert!(text.contains("c/d"));
        assert_eq!(list(&path).unwrap().len(), 2);
    }

    #[test]
    fn write_sorts_roots_by_slug_and_worktrees_by_name() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        // Declare out of order; the canonicalizing save orders them.
        add_root(&path, "z/last", "u").unwrap();
        add_root(&path, "a/first", "u").unwrap();
        add_root(&path, "m/mid", "u").unwrap();
        add_worktree(&path, "m/mid", "wt-z", "branch/z", None).unwrap();
        add_worktree(&path, "m/mid", "wt-a", "branch/a", None).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let (first, mid, last) = (
            text.find("a/first").unwrap(),
            text.find("m/mid").unwrap(),
            text.find("z/last").unwrap(),
        );
        assert!(first < mid && mid < last, "roots sorted by slug:\n{text}");
        assert!(
            text.find("wt-a").unwrap() < text.find("wt-z").unwrap(),
            "worktrees sorted by name:\n{text}"
        );
    }

    #[test]
    fn canonicalize_sorts_a_hand_edit_then_is_a_noop() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        // A user hand-saves an out-of-order manifest.
        fs::write(
            &path,
            "[roots.\"z/z\"]\nurl = \"u\"\n\n[roots.\"a/a\"]\nurl = \"u\"\n",
        )
        .unwrap();

        assert!(canonicalize(&path).unwrap(), "reordered ⇒ rewritten");
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.find("a/a").unwrap() < text.find("z/z").unwrap(),
            "sorted:\n{text}"
        );
        // The self-triggered re-run reads an already-sorted file ⇒ no write (the
        // watcher loop-breaker).
        assert!(!canonicalize(&path).unwrap(), "already sorted ⇒ no rewrite");
    }

    #[test]
    fn canonicalize_preserves_non_roots_tables() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        // A top-level table that is NOT under [roots] (scratch / future global config).
        fs::write(
            &path,
            "[\"scratch/thing\"]\nfoo = \"bar\"\n\n[roots.\"b/b\"]\nurl = \"u\"\n\n[roots.\"a/a\"]\nurl = \"u\"\n",
        )
        .unwrap();

        assert!(canonicalize(&path).unwrap(), "reordered ⇒ rewritten");
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[\"scratch/thing\"]") && text.contains("foo = \"bar\""),
            "non-roots table byte-preserved:\n{text}"
        );
        assert!(
            text.find("a/a").unwrap() < text.find("b/b").unwrap(),
            "roots sorted"
        );
    }

    #[test]
    fn canonicalize_missing_file_is_a_noop_and_an_unreadable_one_errs() {
        let tmp = TempDir::new().unwrap();
        assert!(!canonicalize(&manifest(&tmp)).unwrap());
        fs::create_dir_all(manifest(&tmp)).unwrap();
        let err = canonicalize(&manifest(&tmp)).unwrap_err();
        assert_eq!(err.to_string(), "read manifest");
    }

    /// A writer that cannot take the lock inside its budget gives up naming the lock,
    /// rather than hanging every mutation behind a wedged holder.
    #[test]
    fn a_lock_held_past_the_budget_is_a_named_error() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        let lock_path = path.with_extension("toml.lock");
        let err = with_lock(&path, || {
            let other = open(&lock_path, OFlags::WRONLY, Mode::empty())?;
            acquire(&other, &lock_path, Duration::ZERO)
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "manifest lock {} is held by another process (waited 0s)",
                lock_path.display()
            )
        );
    }

    #[test]
    fn canonicalize_reaches_a_fixpoint_on_a_messy_mixed_manifest() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        // Mixed dotted-key + standalone tables, out of order — the shape a hand-edit
        // can leave. The invariant under test (the watcher's loop-safety): whatever
        // canonicalize writes must re-sort to itself, so a second pass writes nothing.
        fs::write(
            &path,
            "[roots]\n\"o/b\".url = \"u\"\n\"o/a\".pool.size = 2\n\"o/a\".url = \"u\"\n\n\
             [roots.\"o/a\".worktrees.w]\nbranch = \"x\"\n\n[roots.\"n/z\"]\nurl = \"u\"\n",
        )
        .unwrap();

        // Must terminate (the bug was an unbounded write loop on exactly this shape).
        assert!(canonicalize(&path).unwrap(), "the messy shape is rewritten");
        assert!(
            !canonicalize(&path).unwrap(),
            "post-canonicalize file is a byte-fixpoint — the watcher's re-run is a no-op"
        );
        // And the data is intact + still parses to the same root set.
        let mut slugs: Vec<String> = list(&path)
            .unwrap()
            .into_iter()
            .map(|root| root.slug)
            .collect();
        slugs.sort();
        assert_eq!(slugs, ["n/z", "o/a", "o/b"]);
    }

    #[test]
    fn canonicalize_normalizes_spacing() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        // No blank between the env block and the next root; three blank lines before
        // the last. Want: exactly one blank line before every table header.
        fs::write(
            &path,
            "[roots.\"a/a\"]\nurl = \"u\"\n[roots.\"a/a\".env]\n_.symlink = [\".env\"]\n\n\n\n[roots.\"b/b\"]\nurl = \"u\"\n",
        )
        .unwrap();

        assert!(canonicalize(&path).unwrap(), "spacing is rewritten");
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("\n\n\n"),
            "no run of 2+ blank lines:\n{text}"
        );
        assert!(
            text.contains("_.symlink = [\".env\"]\n\n[roots.\"b/b\"]"),
            "exactly one blank line before each header:\n{text}"
        );
        assert!(!canonicalize(&path).unwrap(), "spacing is a fixpoint");
    }

    #[test]
    fn canonicalize_regroups_and_sorts_scattered_dotted_roots() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        // The hard shape: dotted `[roots]` url entries + standalone sub-tables, a root's
        // pieces scattered and interleaved with another root, all out of slug order.
        fs::write(
            &path,
            "[roots]\n\"o/jlg\".url = \"b\"\n\n[roots.\"o/jlg\".env]\n_.symlink = [\".env\"]\n\
             [roots.\"a/cc\"]\nurl = \"d\"\n\n[roots.\"o/jlg\".hooks]\nsetup = \"s\"\n",
        )
        .unwrap();

        assert!(
            canonicalize(&path).unwrap(),
            "the scattered shape is rewritten"
        );
        let text = fs::read_to_string(&path).unwrap();
        // Globally slug-sorted, and jlg's scattered sub-tables regrouped under it.
        let cc = text.find("[roots.\"a/cc\"]").unwrap();
        let jlg = text.find("[roots.\"o/jlg\"]").unwrap();
        let env = text.find("[roots.\"o/jlg\".env]").unwrap();
        let hooks = text.find("[roots.\"o/jlg\".hooks]").unwrap();
        assert!(cc < jlg, "a/cc sorts before o/jlg:\n{text}");
        assert!(
            jlg < env && env < hooks,
            "jlg's sub-tables regrouped under it:\n{text}"
        );
        assert!(
            !text.contains("[roots]\n"),
            "dotted entries normalized to standalone:\n{text}"
        );
        assert!(!canonicalize(&path).unwrap(), "reaches a fixpoint");
    }

    #[test]
    fn normalize_blank_lines_leaves_multiline_array_brackets_alone() {
        // A `[`-leading line inside a multi-line array is array data, not a header —
        // it must not get a blank line forced before it.
        let input = "[roots.\"o/r\".setup]\nlink = [\n  \"a\",\n  \"b\",\n]\n";
        assert_eq!(
            normalize_blank_lines(input),
            input,
            "multi-line array untouched"
        );
    }

    #[test]
    fn normalize_blank_lines_leaves_a_multiline_string_intact() {
        // A `"""…"""` value whose content has a `[`-leading line AND an internal blank
        // line: the `[` line must not get a blank forced before it (it isn't a header),
        // and the blank INSIDE the string must be preserved (collapsing it would
        // corrupt the value). The whole thing round-trips unchanged and is idempotent.
        let input =
            "[roots.\"o/r\".hooks]\nsetup = \"\"\"\nfirst\n[not-a-header]\n\nafter\n\"\"\"\n";
        let out = normalize_blank_lines(input);
        assert!(
            !out.contains("\n\n[not-a-header]"),
            "no blank injected before a bracket line inside the string:\n{out}"
        );
        assert!(
            out.contains("[not-a-header]\n\nafter"),
            "internal blank line preserved:\n{out}"
        );
        assert_eq!(out, input, "the value is untouched");
        assert_eq!(normalize_blank_lines(&out), out, "idempotent");
    }

    /// A `\`-escaped quote neither closes a string nor ends a `"""` one: what follows
    /// it is still string content, so a bracket there opens nothing and a `[` line
    /// after it is still inside the value.
    #[test]
    fn normalize_blank_lines_honors_backslash_escapes_in_basic_strings() {
        let input = "a = \"\\\"[\"\n[t]\n";
        assert_eq!(normalize_blank_lines(input), "a = \"\\\"[\"\n\n[t]\n");
        let triple = "s = \"\"\"\n\\\"\"\"\n[not-a-header]\n\"\"\"\n";
        assert_eq!(normalize_blank_lines(triple), triple);
    }

    #[test]
    fn sort_on_save_is_stable() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "a/x", "u").unwrap();
        add_root(&path, "b/y", "u").unwrap();
        let once = fs::read_to_string(&path).unwrap();

        // A no-op-shaped edit (re-add the same url) re-saves; an already-sorted
        // document must round-trip byte-identical.
        add_root(&path, "a/x", "u").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), once, "stable re-save");
    }

    // --- shares (`[env]._.symlink`) ----------------------------------------

    #[test]
    fn validate_share_path_accepts_safe_relative_and_dotfile_paths() {
        for ok in [
            ".env",
            ".env.secrets",
            "tsconfig.base.json",
            "config/app.json",
            "a/b/c.toml",
            "a/..foo",
        ] {
            assert!(validate_share_path(ok).is_ok(), "{ok:?} should be ok");
        }
    }

    #[test]
    fn validate_share_path_rejects_traversal_absolute_control_backslash() {
        for bad in [
            "",
            "..",
            "a/../../b",
            "../escape",
            "/etc/passwd",
            "a\\b",
            "a\x01b",
            ".",
        ] {
            assert!(
                validate_share_path(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn validate_share_path_rejects_noncanonical_segments() {
        // `.`/`//`/trailing-`/` would make the stored string differ from what env.rs
        // materializes (link pass vs GC pass would disagree → link-then-GC).
        for bad in ["a/.", "a/./b", "x//y", "a/", "./a", "."] {
            assert!(
                validate_share_path(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn validate_share_path_rejects_leading_dash_segments() {
        for bad in ["-rf", "--force", "config/--force"] {
            assert!(
                validate_share_path(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn validate_share_path_rejects_reserved_dir_first_segment() {
        for bad in [".git/config", ".hidden/y", ".cache/z"] {
            assert!(
                validate_share_path(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
        // The reserved check is on the first SEGMENT as a dir, not dotfile leaves.
        validate_share_path(".env").unwrap();
        assert!(
            validate_share_path("sub/.hidden").is_ok(),
            "a dotted name below the first segment is a leaf, not grove's dir"
        );
    }

    #[test]
    fn list_shares_parses_symlink_directive() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        add_share(&path, "o/r", "symlink", &["tsconfig.base.json", ".env"]).unwrap();

        assert_eq!(
            list_shares(&path, "o/r").unwrap(),
            vec![
                Share {
                    path: ".env".into(),
                    mode: ShareMode::Symlink
                },
                Share {
                    path: "tsconfig.base.json".into(),
                    mode: ShareMode::Symlink
                },
            ],
            "sorted, both parsed from the `_.symlink` dotted key"
        );
    }

    #[test]
    fn list_shares_parses_copy_directive_and_mixes_modes() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        add_share(&path, "o/r", "symlink", &[".env"]).unwrap();
        add_share(&path, "o/r", "copy", &["seed.toml"]).unwrap();

        assert_eq!(
            list_shares(&path, "o/r").unwrap(),
            vec![
                Share {
                    path: ".env".into(),
                    mode: ShareMode::Symlink
                },
                Share {
                    path: "seed.toml".into(),
                    mode: ShareMode::Copy
                },
            ],
            "both directives parsed, each with its mode"
        );
    }

    #[test]
    fn list_shares_resolves_a_dual_declared_path_to_symlink() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        // The same path declared in both directives (hand-edit / git-sync) — symlink wins.
        add_share(&path, "o/r", "symlink", &[".env"]).unwrap();
        add_share(&path, "o/r", "copy", &[".env"]).unwrap();

        assert_eq!(
            list_shares(&path, "o/r").unwrap(),
            vec![Share {
                path: ".env".into(),
                mode: ShareMode::Symlink
            }],
            "a path in both `_.symlink` and `_.copy` resolves to a single symlink share"
        );
    }

    #[test]
    fn list_shares_skips_unsafe_hand_edited_paths() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        // Hand-edit a traversal share alongside a good one.
        fs::write(
            &path,
            "[roots.\"o/r\"]\nurl = \"u\"\n[roots.\"o/r\".env]\n_.symlink = [\"../../evil\", \".env\"]\n",
        )
        .unwrap();
        assert_eq!(
            list_shares(&path, "o/r").unwrap(),
            vec![Share {
                path: ".env".into(),
                mode: ShareMode::Symlink
            }],
            "traversal share filtered out"
        );
    }

    #[test]
    fn add_then_remove_share_roundtrips_and_preserves_siblings() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        add_worktree(&path, "o/r", "feat", "feature/x", None).unwrap();

        add_share(&path, "o/r", "symlink", &[".env", "tsconfig.base.json"]).unwrap();
        // Re-adding is idempotent (merge + dedup); removing from a directive never
        // declared is a no-op.
        add_share(&path, "o/r", "symlink", &[".env"]).unwrap();
        remove_share(&path, "o/r", "copy", ".env").unwrap();
        assert_eq!(list_shares(&path, "o/r").unwrap().len(), 2);

        remove_share(&path, "o/r", "symlink", ".env").unwrap();
        assert_eq!(
            list_shares(&path, "o/r").unwrap(),
            vec![Share {
                path: "tsconfig.base.json".into(),
                mode: ShareMode::Symlink
            }]
        );
        // The unrelated worktree + url survived the env edits.
        assert_eq!(list(&path).unwrap()[0].url, "u");
        assert_eq!(list_worktrees(&path, "o/r").unwrap().len(), 1);
    }

    #[test]
    fn add_share_rejects_unsafe_path() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        assert!(add_share(&path, "o/r", "symlink", &["../escape"]).is_err());
        assert!(
            list_shares(&path, "o/r").unwrap().is_empty(),
            "nothing written"
        );
    }

    // --- pool (`[pool] size`) ----------------------------------------------

    #[test]
    fn pool_size_defaults_to_zero_when_absent() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        assert_eq!(pool_size(&path, "o/r").unwrap(), 0, "opt-in default");
        assert_eq!(pool_size(&path, "missing").unwrap(), 0, "absent root → 0");
    }

    #[test]
    fn set_pool_size_roundtrips_and_preserves_siblings() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        add_root(&path, "o/r", "u").unwrap();
        add_worktree(&path, "o/r", "feat", "feature/x", None).unwrap();

        set_pool_size(&path, "o/r", 3).unwrap();
        assert_eq!(pool_size(&path, "o/r").unwrap(), 3);

        // Overwrite in place; the table form renders, the worktree/url survive.
        set_pool_size(&path, "o/r", 1).unwrap();
        assert_eq!(pool_size(&path, "o/r").unwrap(), 1);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("[roots.\"o/r\".pool]"), "table form: {text}");
        assert_eq!(list(&path).unwrap()[0].url, "u");
        assert_eq!(list_worktrees(&path, "o/r").unwrap().len(), 1);
    }

    #[test]
    fn set_pool_size_requires_a_declared_root() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        assert!(set_pool_size(&path, "o/r", 2).is_err(), "no root");
    }

    /// Carried law 6's globally-serialized manifest must fail *open* after the writer
    /// is done. The lock lives on the open file description, so a child spawned while
    /// it is held keeps holding it — and the daemon holds this lock in the same process
    /// it spawns git from. Without `O_CLOEXEC` the second acquisition below blocks
    /// until `/bin/sleep` exits, which in the real failure is a long-lived ssh
    /// `ControlPersist` or credential helper: the manifest wedges permanently, process-
    /// wide and cross-process, with no diagnostic.
    #[test]
    fn the_manifest_lock_does_not_leak_into_a_spawned_child() {
        use std::process::Command;
        use std::sync::mpsc;
        use std::time::Duration;

        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);

        let mut child = with_lock(&path, || {
            Command::new("/bin/sleep")
                .arg("30")
                .spawn()
                .context("spawn the fd-inheriting child")
        })
        .unwrap();

        // The lock is released; only the child could still be holding it. Off-thread
        // with a deadline, because the failure mode is an unbounded block, not an error.
        let (tx, rx) = mpsc::channel();
        drop(thread::spawn(move || {
            drop(tx.send(with_lock(&path, || Ok(()))));
        }));
        let reacquired = rx.recv_timeout(Duration::from_secs(10));

        drop(child.kill());
        drop(child.wait());
        assert!(
            reacquired.is_ok_and(|acquired| acquired.is_ok()),
            "the lock is still held by the spawned child — the open lacks O_CLOEXEC"
        );
    }

    #[test]
    fn pool_size_reads_zero_for_a_malformed_hand_edit() {
        let tmp = TempDir::new().unwrap();
        let path = manifest(&tmp);
        fs::write(
            &path,
            "[roots.\"o/r\"]\nurl = \"u\"\n[roots.\"o/r\".pool]\nsize = -4\n",
        )
        .unwrap();
        assert_eq!(
            pool_size(&path, "o/r").unwrap(),
            0,
            "negative → 0, not a panic"
        );
    }
}
