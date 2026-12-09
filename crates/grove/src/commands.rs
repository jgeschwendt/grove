//! The commands that touch state, and the single-realizer gate every one of them
//! takes.
//!
//! **Carried law 2.** Declaration is universal — the manifest is written by whoever
//! runs the command. Realization is not: it belongs to the daemon whenever one is
//! reachable, and only to the CLI when none is.
//!
//! ```text
//!            Up                     Busy                    Offline
//! add     declare + nudge        declare only           realize in-process
//! remove  delegate               REFUSE (exit 4)        remove in-process
//! doctor  POST /api/doctor       error (exit 4)         run in-process
//! sync    POST /api/roots/sync   REFUSE (exit 4)        sync in-process
//! ```
//!
//! `Busy` is the subtle arm and the reason [`Reachability`] is a tri-state rather than
//! a boolean. A daemon that accepts the connection but does not answer in time is
//! still a daemon with a realizer: declaring and stopping lets its watcher pick the
//! change up, while realizing in-process would race it into a dual clone. **Carried
//! law 3** is the destructive half of the same argument — a remove has no
//! declare-only analogue (deleting in-process races the realizer; undeclaring alone
//! leaves the bare for `adopt` to resurrect), so `Busy` refuses outright.
//!
//! Every function here takes `home` and an [`ApiClient`] as arguments rather than
//! reading the environment, so the gate is testable at *this* altitude — which is
//! where the v1 review found the acceptance missing.

use std::env;
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};

use grove_api::routes::RootView;
use grove_api::{DoctorData, RootStatus, RootStatusEntry};
use grove_ops::doctor::{checks, run as run_doctor};
use grove_ops::roots::{self, Removal};
use grove_ops::{manifest, worktrees};

use crate::api::{ApiClient, Reachability};
use crate::{CliError, render};

/// One checkout as a listing row reads it — the two sources' rows ([`grove_api`]'s
/// `WorktreeView` and `grove_ops`' `WorktreeStatus`) narrowed to what a line says, so
/// both arms render through the same code rather than through two `format!`s that
/// drift apart.
struct Checkout<'row> {
    branch: &'row str,
    declared: bool,
    name: &'row str,
    present: bool,
}

/// One entry of the workspace's `folders` array.
struct Folder {
    name: String,
    path: String,
}

/// `grove clone add <url>` — declare the repo, then realize it only if no daemon is
/// reachable.
// ※ single-realizer
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the `grove clone add` subcommand's entry; the tests give it its second caller"
    )
)]
pub fn clone_add(home: &Path, api: &ApiClient, repo: &str) -> Result<(), CliError> {
    let cwd = env::current_dir().map_err(io)?;
    let url = &roots::clone_url(repo, &cwd);
    let slug = roots::slug_from_url(url).map_err(io)?;
    let manifest_file = roots::manifest_path(home);

    match api.reachable() {
        // Declare, then trigger the daemon to realize it now — a reliable nudge, not
        // a hope that its fs watcher notices the write (which races at startup).
        Reachability::Up => {
            manifest::add_root(&manifest_file, &slug, url).map_err(io)?;
            api.reconcile()?;
            println!("declared {slug}; grove server is realizing it");
            Ok(())
        }
        Reachability::Busy => {
            manifest::add_root(&manifest_file, &slug, url).map_err(io)?;
            println!("declared {slug}; grove server is busy and will realize it shortly");
            Ok(())
        }
        // Offline: declare and realize just this root — clone only the one new bare.
        Reachability::Offline => {
            let applied = roots::add(home, &slug, url)?;
            render::applied(&applied)
        }
    }
}

/// `grove clone remove <slug> [--force]` — undeclare and delete the on-disk repo.
///
/// Guarded unless `force`: the root is surveyed for uncommitted tracked changes and
/// unpushed commits across every worktree under it, unpushed branches and a stash in
/// its bare, and code-dir entries that are no worktree of it; a find is a refusal
/// naming them. `grove tree remove` already refuses a single dirty checkout (git's own
/// guard), and the command whose blast radius is N of them must not protect less.
// ※ busy-refuses-destructive
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the `grove clone remove` subcommand's entry; the tests give it its second caller"
    )
)]
pub fn clone_remove(home: &Path, api: &ApiClient, slug: &str, force: bool) -> Result<(), CliError> {
    match api.reachable() {
        Reachability::Up => {
            api.remove_root(slug, force)?;
            println!("removing {slug}; grove server is deleting it");
            Ok(())
        }
        Reachability::Busy => Err(CliError::Daemon(
            "grove server is busy; retry `grove clone remove` in a moment".into(),
        )),
        Reachability::Offline => {
            let removal = if force {
                Removal::Forced
            } else {
                Removal::Guarded
            };
            roots::remove(home, slug, removal)?;
            println!("removed {slug}");
            Ok(())
        }
    }
}

/// `grove tree add <slug> <branch> [--base]` — the same gate as `clone add`.
///
/// The worktree's directory name is [`grove_ops::worktrees::name_for`] of the branch:
/// every checkout under a root, the trunk included, is a direct sibling (carried law
/// 7), so a `feature/x` checkout cannot nest a directory the layout does not allow.
///
/// Without `--base` the new branch starts at the **trunk** — the branch this root
/// integrates on, which is what a reader assumes "off the top of the repo" means and
/// is not the same as git's `HEAD` while a `trunk` edit is still converging. It is
/// resolved here rather than left to `worktrees::create`, so all three arms declare
/// the same base and the line printed names it. A root that isn't on disk yet
/// resolves to nothing, and the base stays unset for the daemon to fill.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the `grove tree add` subcommand's entry; the tests give it its second caller"
    )
)]
pub fn tree_add(
    home: &Path,
    api: &ApiClient,
    slug: &str,
    branch: &str,
    base: Option<&str>,
) -> Result<(), CliError> {
    let name = worktrees::name_for(branch);
    let base = base
        .map(str::to_owned)
        .or_else(|| roots::trunk(home, slug).ok().map(|trunk| trunk.branch));
    let from = base
        .as_deref()
        .map_or_else(String::new, |base| format!(" based on {base}"));
    let declare = || worktrees::declare(home, slug, &name, branch, base.as_deref());

    match api.reachable() {
        Reachability::Up => {
            declare()?;
            api.reconcile()?;
            println!("declared worktree {name}{from}; grove server is creating it");
        }
        Reachability::Busy => {
            declare()?;
            println!(
                "declared worktree {name}{from}; grove server is busy and will create it shortly"
            );
        }
        Reachability::Offline => {
            worktrees::create(home, slug, &name, branch, base.as_deref())?;
            println!("created worktree {name} ({branch}){from}");
        }
    }
    note_stale_workspace(home);
    Ok(())
}

/// `grove tree remove <slug> <name>` — the same gate as `clone remove`.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the `grove tree remove` subcommand's entry; the tests give it its second caller"
    )
)]
pub fn tree_remove(home: &Path, api: &ApiClient, slug: &str, name: &str) -> Result<(), CliError> {
    match api.reachable() {
        Reachability::Up => {
            api.remove_tree(slug, name)?;
            println!("removing worktree {name}; grove server is deleting it");
            note_stale_workspace(home);
            Ok(())
        }
        Reachability::Busy => Err(CliError::Daemon(
            "grove server is busy; retry `grove tree remove` in a moment".into(),
        )),
        Reachability::Offline => {
            worktrees::remove(home, slug, name)?;
            println!("removed worktree {name}");
            note_stale_workspace(home);
            Ok(())
        }
    }
}

/// `grove tree list <slug>` — declared ⋈ actual worktrees of a root.
///
/// **Resolved in v2:** v1's `tree list` was the one command that never probed, always
/// reading the disk directly. That made it the only place a user could not see what
/// the daemon knew — a root mid-clone listed as if it were simply empty, and the pool
/// level and engine status (neither derivable from disk) were invisible. It now asks
/// the daemon first, and the ask is **best-effort in every direction**: this is a
/// read, so unlike the mutating commands there is no realizer to race, nothing to
/// refuse, and — the part v2's first cut got wrong — nothing that may turn an
/// unrelated listener on the bind into a failed listing.
///
/// So the snapshot decides only the header, never whether an answer is given:
///
/// - a decodable row → print its status and pool level, which no disk read can
///   recover;
/// - a row whose status is `unavailable` → the daemon is telling us its own reads did
///   not land inside their budget ([`grove_daemon`]'s `stream::view`), so its empty
///   worktree list is *no answer*, not an empty root. Fall through to the disk.
/// - no row, no envelope, a 503 from the readiness gate, a timeout, nothing
///   listening → fall through to the disk, exactly as v1 always did.
///
/// The failure mode being closed is the quiet one: rendering an `unavailable` row's
/// empty list printed `no worktrees for <slug>` at exit 0 over a root whose worktrees
/// were sitting on disk the whole time.
///
/// `--verbose` adds the root's own directory — `roots/<slug>`, where the bare and the
/// warm pool live — under the trunk row. Off by default because it is grove's
/// directory rather than the operator's: nothing is checked out there and nothing in
/// it is edited, so it belongs to the reading where something has gone wrong.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the `grove tree list` subcommand's entry; the tests give it its second caller"
    )
)]
pub fn tree_list(home: &Path, api: &ApiClient, slug: &str, verbose: bool) -> Result<(), CliError> {
    for line in listing(home, api, slug, verbose)? {
        println!("{line}");
    }
    Ok(())
}

/// The lines [`tree_list`] prints, built rather than printed so the choice of source
/// is assertable: which rows an operator sees is the whole behaviour here, and a
/// regression that silently renders the daemon's empty list is invisible to a test
/// that only checks the call returned `Ok`.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "`tree_list`'s one source of lines; the tests give it its second caller"
    )
)]
fn listing(
    home: &Path,
    api: &ApiClient,
    slug: &str,
    verbose: bool,
) -> Result<Vec<String>, CliError> {
    let mut lines = Vec::new();
    // this root's row from `GET /api/roots`, or none for every way that can fail to
    // arrive; the probe stays in front of the snapshot for a budget reason: the snapshot
    // budget is five times the probe's, so asking a stalled daemon directly would make
    // the disk fallback wait out the longer of the two on exactly the daemon with nothing
    // to add; busy and offline are both simply no row, nothing to refuse on a read; past
    // the probe a transport failure is silent, but a daemon that answered and could not
    // be understood says so on stderr: something else holding the socket, or a version
    // skew, is a real fault, and swallowing it would leave the operator wondering why the
    // status header vanished
    let row: Option<RootView> = if api.reachable() == Reachability::Up {
        match api.snapshot() {
            Ok(snapshot) => snapshot.roots.into_iter().find(|root| root.slug == slug),
            Err(CliError::Daemon(_)) => None,
            Err(error) => {
                eprintln!("grove: {error}; listing {slug} from disk instead");
                None
            }
        }
    } else {
        None
    };
    if let Some(root) = row {
        lines.push(format!(
            "root {}: {} — pool {}/{}",
            root.slug,
            root.status.as_str(),
            root.pool.observed,
            root.pool.target
        ));
        // Under the header, before the checkouts: a degraded root's reason is the
        // whole reason to read this listing, and the daemon is the only place it
        // exists — nothing on disk records why a reconcile refused.
        if let Some(error) = root.error.as_ref() {
            lines.push(format!("  {error}"));
        }
        if root.status != RootStatus::Unavailable {
            // The snapshot's own answer for which branch this root integrates on. A
            // daemon that predates `trunk_branch` sends nothing, and a row named
            // after an empty branch would say less than no row at all.
            let name = worktrees::name_for(&root.trunk_branch);
            lines.extend(checkouts(
                (!name.is_empty()).then_some((name.as_str(), root.trunk_branch.as_str())),
                // The daemon's answer, not a join of our own: it resolved this row's
                // home, and a CLI pointed at a different `GROVE_HOME` would otherwise
                // print a path the listing above does not describe.
                verbose.then_some(root.root.as_str()),
                root.worktrees
                    .iter()
                    .map(|worktree| Checkout {
                        branch: &worktree.branch,
                        declared: worktree.declared,
                        name: &worktree.name,
                        present: worktree.present,
                    })
                    .collect(),
            ));
            if root.worktrees.is_empty() {
                lines.push(format!("no worktrees for {slug}"));
            }
            return Ok(lines);
        }
    }

    let listed = worktrees::list(home, slug)?;
    // Gated on the bare being there, and best-effort past it: `git::default_branch`
    // answers `main` for a bare it cannot read — right for a fresh bare that has no
    // HEAD yet, but it would also invent a trunk row for a root with nothing on disk
    // at all.
    let trunk = roots::bare_dir(home, slug)
        .is_dir()
        .then(|| roots::trunk(home, slug).ok())
        .flatten();
    let root_dir = roots::root_dir(home, slug);
    let root_dir = root_dir.display().to_string();
    lines.extend(checkouts(
        trunk
            .as_ref()
            .map(|trunk| (trunk.name.as_str(), trunk.branch.as_str())),
        verbose.then_some(root_dir.as_str()),
        listed
            .iter()
            .map(|worktree| Checkout {
                branch: &worktree.branch,
                declared: worktree.declared,
                name: &worktree.name,
                present: worktree.present,
            })
            .collect(),
    ));
    if listed.is_empty() {
        lines.push(format!("no worktrees for {slug}"));
    }
    Ok(lines)
}

/// A root's checkouts as lines, the trunk first: the one an operator opens most, then
/// the worktrees kept beside it.
///
/// `trunk` is that checkout's `(name, branch)`, or `None` when the source could not
/// say. It is rendered from the resolved trunk rather than found among `worktrees`
/// because neither source lists it: the trunk is the checkout the root owns, and
/// adopting it into `worktrees.<name>` is what would let a `tree remove` delete it.
/// The marker is what names it at all — since a trunk is named by its branch like
/// every other checkout, nothing in the row says which one is grove's own. A trunk
/// that *is* in the list anyway (a root mid-migration, whose manifest still declares
/// a worktree on the branch grove integrates on) is marked in place, never printed a
/// second time.
///
/// `root` is the root's own directory under `--verbose`, indented under the trunk row
/// like a degraded root's reason is indented under its header: it explains the
/// checkout above it rather than standing beside the checkouts as a peer. It follows
/// the trunk wherever the trunk lands — first, or marked in place — because the two
/// are the root's own pair and a line about the root sitting under someone's feature
/// branch would read as that branch's.
fn checkouts(
    trunk: Option<(&str, &str)>,
    root: Option<&str>,
    listed: Vec<Checkout<'_>>,
) -> Vec<String> {
    let mut at = None;
    let mut rows: Vec<String> = listed
        .into_iter()
        .enumerate()
        .map(|(index, worktree)| {
            let marker = if trunk.is_some_and(|(name, _)| name == worktree.name) {
                at = Some(index);
                " (trunk)"
            } else {
                ""
            };
            // the drift a listing flags: in git but undeclared, or declared but unrealized
            let drift = match (worktree.present, worktree.declared) {
                (true, false) => " (undeclared)",
                (false, true) => " (missing)",
                _ => "",
            };
            format!("{}  {}{drift}{marker}", worktree.name, worktree.branch)
        })
        .collect();
    if let Some((name, branch)) = trunk.filter(|_| at.is_none()) {
        rows.insert(0, format!("{name}  {branch} (trunk)"));
        at = Some(0);
    }
    if let Some(root) = root {
        // No trunk row to hang it under — a root with nothing on disk yet — so it
        // leads instead of vanishing: `--verbose` was asked for, and the directory
        // that has not been created is exactly what is being looked for.
        rows.insert(
            at.map_or(0, |index: usize| index.saturating_add(1)),
            format!("  root {root}"),
        );
    }
    rows
}

/// `grove workspace [--out <path>]` — a VS Code `.code-workspace` over every checkout
/// grove holds.
///
/// Offline by construction, alone among the commands here: the answer is the manifest
/// joined with the disk, and no part of it lives in the daemon. There is nothing to
/// declare and nothing to realize, so there is no realizer to gate on — a running
/// daemon and a cold home produce the same file.
///
/// Written on demand rather than kept converged, because the file is the operator's
/// once it exists: an editor rewrites it when folders are dragged, and a grove that
/// silently overwrote that would be a second writer in someone else's document.
/// [`tree_add`] and [`tree_remove`] only say the file has gone stale.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the `grove workspace` subcommand's entry; the tests give it its second caller"
    )
)]
pub fn workspace(home: &Path, out: Option<&Path>) -> Result<(), CliError> {
    let path = out.map_or_else(|| workspace_path(home), Path::to_path_buf);
    let doc = serde_json::json!({
        "folders": folders(home)?
            .into_iter()
            .map(|entry| serde_json::json!({"name": entry.name, "path": entry.path}))
            .collect::<Vec<_>>(),
    });
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(io)?;
    }
    // Trailing newline: this is a text file an editor and a `git diff` both read.
    let mut text = serde_json::to_string_pretty(&doc).map_err(io)?;
    text.push('\n');
    fs::write(&path, text).map_err(io)?;
    println!("{}", path.display());
    Ok(())
}

/// The workspace file `grove workspace` writes without `--out`, and the one whose
/// presence makes [`tree_add`] and [`tree_remove`] say it went stale. Beside the
/// manifest it is derived from, so the home carries its own editor view.
fn workspace_path(home: &Path) -> PathBuf {
    home.join("grove.code-workspace")
}

/// Every checkout of every declared root, as folders — the manifest joined with the
/// disk, which is the only join that answers the question an editor is asking.
///
/// A declared-but-unrealized checkout is left out: a workspace folder pointing at a
/// directory that is not there is an error row in the explorer, and the manifest alone
/// cannot tell a root mid-clone from one that is ready. The trunk is added separately
/// because [`grove_ops::worktrees::list`] deliberately excludes it — it is the root's
/// own checkout rather than a declared worktree.
///
/// Sorted by name, so the file is stable across runs: the folder order is what an
/// editor draws the sidebar in, and a `HashMap`-shaped shuffle would be a diff every
/// time.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "`workspace`'s one source of folders; the tests give it its second caller"
    )
)]
fn folders(home: &Path) -> Result<Vec<Folder>, CliError> {
    let mut folders = Vec::new();
    for root in roots::list(home)? {
        let code = roots::code_dir(home, &root.slug);
        if let Ok(trunk) = roots::trunk(home, &root.slug)
            && trunk.dir.is_dir()
        {
            folders.push(folder(&root.slug, &trunk.branch, &trunk.dir));
        }
        for worktree in worktrees::list(home, &root.slug)? {
            if worktree.present {
                folders.push(folder(
                    &root.slug,
                    &worktree.branch,
                    &code.join(&worktree.name),
                ));
            }
        }
    }
    folders.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(folders)
}

/// `<owner>/<repo> · <branch>` over the checkout's absolute path.
///
/// The branch rather than the directory name, which is [`grove_ops::worktrees::name_for`]
/// of it: `feature/x` checks out under `feature-x`, and a sidebar labelled with the
/// folded name would be the one place an operator reads a branch that does not exist.
/// The slug leads because a workspace spans roots, and two roots' `main` are otherwise
/// the same row twice.
fn folder(slug: &str, branch: &str, path: &Path) -> Folder {
    Folder {
        name: format!("{slug} · {branch}"),
        path: path.display().to_string(),
    }
}

/// The one line [`tree_add`] and [`tree_remove`] say about the workspace file: it
/// exists, the checkouts it lists just changed, and regenerating it is one command.
///
/// Said rather than done. Rewriting the file from under an editor that has it open —
/// and that the operator may have rearranged — is a mutation neither command was asked
/// for, and a `tree add` that silently reordered someone's sidebar is a worse surprise
/// than a stale file. Nothing is printed when the file does not exist: an operator who
/// has never run `grove workspace` is not being told about a feature mid-task.
fn note_stale_workspace(home: &Path) {
    if workspace_path(home).exists() {
        println!("workspace file is stale: run grove workspace");
    }
}

/// `grove sync <slug>` — fetch the root and fast-forward its trunk checkout.
///
/// The three-way gate is doctor's, not `clone add`'s, and the difference is worth
/// stating: a sync is a **git write on the root** (fetch, fast-forward, prune stranded
/// warm slots), so there is nothing to merely declare. Either the realizer that owns
/// this root's lane does it, or — with no realizer — this process does.
///
/// - `Up` → POST and print the ack. The daemon's sync is accept-only, so there is no
///   report to render here; what it did is read from `grove tree list` (the snapshot
///   carries `syncing` and the resulting `sync_note`) or from a UI on
///   `GET /api/events`. Printing a report the CLI did not observe would be a fiction.
/// - `Busy` → refuse, exit 4. Carried law 3's argument, applied to a writer rather
///   than a destroyer: a daemon that connects but does not answer is still the
///   realizer, and fetching in-process beside it puts two writers in one root's git.
///   Unlike an add there is no declare-only half to fall back on — a sync is not a
///   declaration — so the honest answer is "not now".
/// - `Offline` → run `roots::sync` here and print the [`SyncReport`] the daemon's arm
///   cannot give: fetched, the trunk's outcome, the tip, and what the prune recycled.
///
/// **Exit 0 on a `diverged` or `dirty` trunk.** Carried law 9 makes those a *report*,
/// not a failure — the sync did exactly what it promised, which is to fetch and never
/// force. Exiting non-zero would also make the two realizing arms disagree about the
/// same state, since the `Up` arm cannot see the outcome at all.
///
/// [`SyncReport`]: grove_ops::roots::SyncReport
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the `grove sync` subcommand's entry; the tests give it its second caller"
    )
)]
pub fn sync(home: &Path, api: &ApiClient, slug: &str) -> Result<(), CliError> {
    match api.reachable() {
        Reachability::Up => {
            api.sync(slug).map(drop)?;
            println!("sync accepted for {slug}; grove server is fetching it");
            Ok(())
        }
        Reachability::Busy => Err(CliError::Daemon(
            "grove server is busy; retry `grove sync` in a moment".into(),
        )),
        Reachability::Offline => {
            let report = roots::sync(home, slug)?;
            print!("{}", render::sync_report(slug, &report));
            Ok(())
        }
    }
}

/// `grove apply` — realize the whole manifest **locally, always**.
///
/// The one command with no gate. It is the offline realizer by definition: adopt
/// undeclared on-disk bares, then reconcile every declared root — and an operator
/// reaching for `apply` is reaching for the local one.
///
/// **It is ungated, not safe.** Every other realizing command asks `GET /api/health`
/// who owns realization; this one does not, so with a daemon up it runs
/// `roots::reconcile_one` off any lane while that root's engine may be inside the same
/// call. `grove-ops` holds no per-root mutex (hazard `lane-is-callers`), so the two race
/// git's index and worktree locks. Carried as a hazard on this crate rather than
/// papered over: on a box with a daemon, the gated path to the same convergence is
/// `grove clone add` / `POST /api/roots/reconcile`.
// ※ apply-is-ungated
#[expect(
    clippy::single_call_fn,
    reason = "the `grove apply` subcommand's entry"
)]
pub fn apply(home: &Path) -> Result<(), CliError> {
    let applied = grove_ops::apply(home)?;
    render::applied(&applied)
}

/// `grove doctor [slug] [--dry-run] [--fix]`.
///
/// `Busy` errors rather than declaring or realizing: doctor needs a *synchronous
/// answer*, a busy daemon cannot give one, and converging in-process would race it.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "the `grove doctor` subcommand's entry; the tests give it its second caller"
    )
)]
pub fn doctor(
    home: &Path,
    api: &ApiClient,
    slug: Option<&str>,
    dry_run: bool,
    fix: bool,
) -> Result<(), CliError> {
    let data = match api.reachable() {
        Reachability::Up => api.doctor(slug, dry_run, fix)?,
        Reachability::Busy => {
            return Err(CliError::Daemon(
                "grove server is busy; retry `grove doctor` in a moment".into(),
            ));
        }
        Reachability::Offline => {
            let (report, pools) = run_doctor(home, slug, dry_run, fix)?;
            DoctorData {
                report,
                pools,
                statuses: offline_statuses(home, slug),
                checks: checks(home, slug),
            }
        }
    };

    print!("{}", render::doctor(&data));
    render::fail_on_unresolved(&data.report)
}

/// Offline there are no engines, so `cloning`/`degraded` are not observable — derive
/// `ready`/`missing` from disk per declared root (bare + trunk present ⇒ ready).
///
/// A manifest that will not read yields no statuses rather than an error: doctor's own
/// manifest check is what reports that, and blanking the whole report over it would
/// hide every other finding.
#[cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "`doctor`'s one offline derivation; the tests give it its second caller"
    )
)]
fn offline_statuses(home: &Path, slug: Option<&str>) -> Vec<RootStatusEntry> {
    roots::list(home)
        .unwrap_or_default()
        .into_iter()
        .filter(|root| slug.is_none_or(|wanted| wanted == root.slug))
        .map(|root| {
            let status = if roots::bare_dir(home, &root.slug).is_dir()
                && roots::trunk_dir(home, &root.slug).is_dir()
            {
                RootStatus::Ready
            } else {
                RootStatus::Missing
            };
            RootStatusEntry {
                slug: root.slug,
                status,
                // Nothing on disk records why a reconcile failed, and the two
                // statuses derivable here are never the one that carries a reason.
                error: None,
            }
        })
        .collect()
}

/// A manifest-layer failure. `grove-ops`' manifest and URL helpers are the two that
/// still hand back an untyped `anyhow` error, so there is no category to map — the
/// alternate spelling carries the whole context chain the way v1's `{e:#}` did.
fn io(error: impl Display) -> CliError {
    CliError::Api(format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use std::{fs, thread};

    use grove_api::RootStatus;
    use grove_ops::{manifest, roots, testfix, worktrees};
    use tempfile::TempDir;

    use super::{
        clone_add, clone_remove, doctor, listing, offline_statuses, sync, tree_add, tree_list,
        tree_remove, workspace, workspace_path,
    };
    use crate::api::ApiClient;

    const SLUG: &str = "o/r";

    /// The probe budget for stubs that must answer. Only a failing test ever spends
    /// it, so it is sized for a loaded machine: at 2 s a parallel build starved a stub
    /// past it, the probe read `Busy`, and the listing fell back to disk.
    const BUDGET: Duration = Duration::from_secs(30);

    /// A daemon that takes the connection and never responds — the `Busy` shape. The
    /// listener never accepts: the kernel's backlog takes the connection, and the
    /// leak keeps the socket held for the life of the test process.
    fn busy() -> ApiClient {
        let path = socket();
        let _: &mut UnixListener = Box::leak(Box::new(UnixListener::bind(&path).unwrap()));
        ApiClient::at(path, Duration::from_millis(200))
    }

    /// A daemon answering every request with a 200 success envelope — enough for
    /// `reachable()` and for the remove routes to decode a success. Loops, because a
    /// remove dispatch probes health *then* POSTs.
    fn up() -> ApiClient {
        ApiClient::at(envelope_server(r#"{"ok":true,"data":{}}"#), BUDGET)
    }

    fn envelope_server(body: &'static str) -> PathBuf {
        status_server("200 OK", body)
    }

    /// A fresh socket path nothing listens on yet, in a directory kept for the life
    /// of the test process.
    fn socket() -> PathBuf {
        TempDir::new().unwrap().keep().join("grove.sock")
    }

    /// The same listener at an arbitrary status — a draining daemon answers the
    /// non-whitelisted routes 503 with an error envelope.
    fn status_server(status: &'static str, body: &'static str) -> PathBuf {
        let path = socket();
        let listener = UnixListener::bind(&path).unwrap();
        drop(thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                drop(stream.read(&mut [0u8; 4096]));
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                             content-length: {}\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .unwrap_or_default();
            }
        }));
        path
    }

    /// Bind-then-drop: the stale socket refuses connections → `Offline`.
    fn offline() -> ApiClient {
        let path = socket();
        drop(UnixListener::bind(&path).unwrap());
        ApiClient::at(path, Duration::from_millis(200))
    }

    fn manifest_of(home: &Path) -> String {
        fs::read_to_string(roots::manifest_path(home)).unwrap()
    }

    // ─── the declare-only arm (carried law 2) ────────────────────────────────

    /// The acceptance the v1 review found missing, at the dispatch altitude: a
    /// hanging daemon sends `clone add` down the declare-only arm — manifest written,
    /// NOTHING realized in-process. A regression collapsing `Busy` into `Offline`
    /// would clone here and fail this test.
    #[test]
    fn clone_add_busy_declares_only_never_realizes_in_process() {
        let home = TempDir::new().unwrap();
        clone_add(home.path(), &busy(), "https://github.com/o/r.git").unwrap();

        assert!(
            manifest_of(home.path()).contains(r#"[roots."o/r"]"#),
            "declared"
        );
        assert!(
            !home.path().join("code/o/r").exists(),
            "no in-process realization while the server is busy (dual-clone race)"
        );
    }

    #[test]
    fn tree_add_busy_declares_only_never_creates_in_process() {
        let home = TempDir::new().unwrap();
        manifest::add_root(
            &roots::manifest_path(home.path()),
            SLUG,
            "https://github.com/o/r.git",
        )
        .unwrap();

        tree_add(home.path(), &busy(), SLUG, "feature/x", Some("main")).unwrap();

        assert!(manifest_of(home.path()).contains("feature/x"), "declared");
        assert!(
            !home.path().join("code/o/r/feature-x").exists(),
            "no in-process create while the server is busy"
        );
        // `feature-x` folds onto the same directory: refused, not overwritten.
        let err = tree_add(home.path(), &busy(), SLUG, "feature-x", None).unwrap_err();
        assert!(
            err.to_string()
                .contains("already declared on branch `feature/x`")
        );
    }

    /// The contrast case proving the dispatch actually branches: `Offline` (refused
    /// connection) DOES realize in-process.
    #[test]
    fn clone_add_offline_realizes_in_process() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        // The last two path segments are the slug `clone add` derives, so the source
        // has to *be* an `o/r` for the assertion below to name the right directory.
        let src = tmp.path().join("src/o/r");
        testfix::fixture_repo(&src);

        clone_add(&home, &offline(), src.to_str().unwrap()).unwrap();

        assert!(
            roots::bare_dir(&home, "o/r").is_dir(),
            "offline dispatch clones the declared root in-process"
        );
    }

    /// And `Up` declares without realizing: the daemon's own realizer does the work,
    /// which is the whole point of the nudge.
    #[test]
    fn clone_add_up_declares_and_nudges_without_realizing() {
        let home = TempDir::new().unwrap();
        // The `owner/name` shorthand lands as a URL, never as a relative local path.
        clone_add(home.path(), &up(), "o/r").unwrap();

        let manifest = manifest_of(home.path());
        assert!(manifest.contains(r#"[roots."o/r"]"#));
        assert!(
            manifest.contains(r#""git@github.com:o/r.git""#),
            "{manifest}"
        );
        assert!(
            !home.path().join("code/o/r").exists(),
            "the server realizes it"
        );
    }

    // ─── the destructive arm (carried law 3) ─────────────────────────────────

    #[test]
    fn clone_remove_busy_refuses_and_deletes_nothing() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);

        let err = clone_remove(&home, &busy(), SLUG, false).unwrap_err();

        assert_eq!(err.exit_code(), 4, "Busy refuses with Daemon");
        assert!(
            roots::bare_dir(&home, "o/r").is_dir(),
            "a busy server must not delete on-disk state (would race the realizer)"
        );
        assert!(
            manifest_of(&home).contains(r#"[roots."o/r"]"#),
            "still declared"
        );
    }

    /// Offline, the CLI is the remover: guarded, it refuses a root holding unsaved
    /// work and deletes nothing; `--force` removes it anyway.
    #[test]
    fn clone_remove_offline_removes_in_process() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        fs::write(testfix::trunk_dir(&home, SLUG).join("README.md"), "edited").unwrap();

        drop(clone_remove(&home, &offline(), SLUG, false).unwrap_err());
        assert!(roots::bare_dir(&home, SLUG).is_dir(), "guarded refuses");

        clone_remove(&home, &offline(), SLUG, true).unwrap();

        assert!(!home.join("code/o/r").exists(), "offline removes the root");
        assert!(
            !manifest_of(&home).contains(r#"[roots."o/r"]"#),
            "undeclared"
        );
    }

    #[test]
    fn clone_remove_up_delegates_without_touching_disk() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);

        clone_remove(&home, &up(), SLUG, false).unwrap();

        assert!(
            roots::bare_dir(&home, "o/r").is_dir(),
            "Up delegates to the server; the CLI must not delete in-process"
        );
        assert!(
            manifest_of(&home).contains(r#"[roots."o/r"]"#),
            "still declared (the server owns the undeclare)"
        );
    }

    #[test]
    fn tree_remove_busy_refuses_and_deletes_nothing() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root_and_worktree(&tmp);

        let err = tree_remove(&home, &busy(), SLUG, "feat").unwrap_err();

        assert_eq!(err.exit_code(), 4, "Busy refuses with Daemon");
        assert!(
            home.join("code/o/r/feat").is_dir(),
            "a busy server must not delete the worktree (would race the realizer)"
        );
    }

    #[test]
    fn tree_remove_offline_removes_in_process() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root_and_worktree(&tmp);

        tree_remove(&home, &offline(), SLUG, "feat").unwrap();

        assert!(!home.join("code/o/r/feat").exists(), "offline removes it");
        let listed = worktrees::list(&home, SLUG).unwrap();
        assert!(
            !listed.iter().any(|worktree| worktree.name == "feat"),
            "undeclared"
        );
    }

    #[test]
    fn tree_remove_up_delegates_without_touching_disk() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root_and_worktree(&tmp);

        tree_remove(&home, &up(), SLUG, "feat").unwrap();

        assert!(
            home.join("code/o/r/feat").is_dir(),
            "Up delegates to the server; the CLI must not delete in-process"
        );
    }

    // ─── doctor ──────────────────────────────────────────────────────────────

    /// Doctor needs a synchronous answer and the daemon owns the mutation, so `Busy`
    /// is exit 4 — not a declare, not an in-process converge.
    #[test]
    fn doctor_busy_refuses() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        let err = doctor(&home, &busy(), Some(SLUG), true, false).unwrap_err();
        assert_eq!(err.exit_code(), 4);
    }

    /// Offline, doctor runs in-process and derives what it can from disk: a realized
    /// root reads `ready`, and the plumbing checks run — the pass v1 never shipped.
    #[test]
    fn doctor_offline_runs_in_process_with_disk_derived_statuses() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);

        doctor(&home, &offline(), Some(SLUG), true, false).unwrap();

        let statuses = offline_statuses(&home, Some(SLUG));
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].status, RootStatus::Ready);

        // A declared root with nothing on disk is `missing`, the only other verdict
        // a filesystem can support.
        manifest::add_root(
            &roots::manifest_path(&home),
            "o/absent",
            "https://example.invalid/o/absent.git",
        )
        .unwrap();
        let absent = offline_statuses(&home, Some("o/absent"));
        assert_eq!(absent[0].status, RootStatus::Missing);
    }

    // ─── sync ────────────────────────────────────────────────────────────────

    /// Move the source repo one commit ahead of everything cloned from it, so a sync
    /// has something to fast-forward onto. The fixture's `src` lives in the caller's
    /// own scratch, so committing into it touches nothing outside this test.
    fn commit_ahead(tmp: &TempDir, file: &str) {
        let src = tmp.path().join("src");
        fs::write(src.join(file), "ahead").unwrap();
        let id = ["-c", "user.email=t@grove", "-c", "user.name=grove"];
        testfix::git(&src, &[&id[..], &["add", "."]].concat());
        testfix::git(&src, &[&id[..], &["commit", "-q", "-m", "ahead"]].concat());
    }

    /// Offline there is no realizer, so the CLI is one: the fetch and the
    /// fast-forward happen in this process and the trunk lands on the remote tip.
    ///
    /// `slow_` because it runs a real fetch over a real fixture clone.
    #[test]
    fn slow_sync_offline_fast_forwards_the_trunk_in_process() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        commit_ahead(&tmp, "AHEAD.md");
        let trunk = roots::trunk_dir(&home, SLUG);
        assert!(!trunk.join("AHEAD.md").exists(), "behind to begin with");

        sync(&home, &offline(), SLUG).unwrap();

        assert!(
            trunk.join("AHEAD.md").exists(),
            "the offline arm realizes the sync itself"
        );
    }

    /// A busy daemon is still this root's realizer. Refusing is the *safe* answer —
    /// fetching here would put a second writer in the same root's git while the
    /// daemon's own lane may be inside a reconcile — and unlike an add there is no
    /// declare-only half to fall back on, because a sync is not a declaration.
    #[test]
    fn sync_busy_refuses_and_fetches_nothing() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        commit_ahead(&tmp, "AHEAD.md");

        let err = sync(&home, &busy(), SLUG).unwrap_err();

        assert_eq!(err.exit_code(), 4, "Busy refuses with Daemon");
        assert!(
            !roots::trunk_dir(&home, SLUG).join("AHEAD.md").exists(),
            "a busy server must not be raced into the same root's git"
        );
    }

    /// `Up` delegates: the POST is the whole of the CLI's work, and the trunk is left
    /// exactly where it was for the daemon's own engine to move.
    #[test]
    fn sync_up_delegates_without_fetching_in_process() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        commit_ahead(&tmp, "AHEAD.md");
        let api = ApiClient::at(
            envelope_server(r#"{"ok":true,"data":{"sync":"accepted"}}"#),
            BUDGET,
        );

        sync(&home, &api, SLUG).unwrap();

        assert!(
            !roots::trunk_dir(&home, SLUG).join("AHEAD.md").exists(),
            "Up delegates; the server's engine owns the fetch"
        );
    }

    /// The daemon's 404 reaches the operator rather than being retried locally: an
    /// undeclared root has no sync, and falling back to the in-process arm on a
    /// refusal is exactly the dual-realizer the gate exists to prevent.
    #[test]
    fn sync_up_surfaces_an_undeclared_slug_rather_than_realizing() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        let api = ApiClient::at(
            status_server(
                "404 Not Found",
                r#"{"ok":false,"error":{"code":"not_found","message":"root not declared","data":{"slug":"no/such"}}}"#,
            ),
            BUDGET,
        );

        let err = sync(&home, &api, "no/such").unwrap_err();

        assert_eq!(err.exit_code(), 1);
        assert!(err.to_string().contains("not_found"), "{err}");
    }

    /// Offline, an undeclared root is the ops layer's `not_ready` — exit 5, through
    /// the carried `grove_ops::Error → CliError` map, not a blanket exit 1.
    #[test]
    fn sync_offline_reports_a_root_that_is_not_ready() {
        let tmp = TempDir::new().unwrap();
        let err = sync(tmp.path(), &offline(), SLUG).unwrap_err();
        assert_eq!(err.exit_code(), 5);
    }

    // ─── tree list: the resolved inconsistency ───────────────────────────────

    /// A snapshot row with a real status: the engine status and pool level — neither
    /// of which any disk read can recover — reach the operator, the trunk leads the
    /// checkouts under its own branch's name, and the daemon's worktrees follow, each
    /// flagged with its drift.
    #[test]
    fn tree_list_up_renders_the_daemon_snapshot() {
        let body = r#"{"ok":true,"data":{"roots":[{
            "slug":"o/r","url":"file:///src","status":"cloning",
            "pool":{"observed":0,"target":2},"syncing":false,
            "root":"/h/roots/o/r","trunk":"/h/code/o/r/release-2","trunk_branch":"release/2","worktrees":[
              {"name":"feat","branch":"feature/x","declared":true,"present":false,
               "path":"/h/code/o/r/feat"},
              {"name":"stray","branch":"stray","declared":false,"present":true,
               "path":"/h/code/o/r/stray"}]}],"logs":[]}}"#;
        let api = ApiClient::at(envelope_server(body), BUDGET);
        let tmp = TempDir::new().unwrap();

        // The home is empty — a local read would error `not declared`, so reaching
        // these lines at all proves the snapshot arm ran.
        let lines = listing(tmp.path(), &api, SLUG, false).unwrap();
        assert_eq!(lines[0], "root o/r: cloning — pool 0/2");
        assert_eq!(lines[1], "release-2  release/2 (trunk)", "{lines:?}");
        assert_eq!(lines[2], "feat  feature/x (missing)", "{lines:?}");
        assert_eq!(lines[3], "stray  stray (undeclared)", "{lines:?}");
    }

    /// A `degraded` root's reason is on the wire and nowhere else: reconcile refuses a
    /// legacy or occupied root without writing a thing, so the listing is the only
    /// place an operator learns which of those it is — and which command clears it.
    #[test]
    fn tree_list_prints_why_a_degraded_root_degraded() {
        let body = r#"{"ok":true,"data":{"roots":[{
            "slug":"o/r","url":"file:///src","status":"degraded",
            "error":"root is in the legacy layout (.git is a bare repo): run `grove doctor --fix` to migrate it in place",
            "pool":{"observed":0,"target":0},"syncing":false,
            "root":"/h/roots/o/r","trunk":"/h/code/o/r/main","trunk_branch":"main","worktrees":[]}],"logs":[]}}"#;
        let api = ApiClient::at(envelope_server(body), BUDGET);
        let tmp = TempDir::new().unwrap();

        let lines = listing(tmp.path(), &api, SLUG, false).unwrap();

        assert_eq!(lines[0], "root o/r: degraded — pool 0/0", "{lines:?}");
        assert!(lines[1].contains("grove doctor --fix"), "{lines:?}");
    }

    /// The trunk is a checkout no worktree list carries — adopting it is what would
    /// let a `tree remove` delete grove's own — so `tree list` renders it from the
    /// resolved trunk, marked. Without the marker the row is a plain sibling: the
    /// trunk is named by its branch exactly as `feat` is, and an operator reading the
    /// list has nothing to tell them which checkout the root integrates on.
    #[test]
    fn tree_list_marks_the_trunk_row_read_from_disk() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root_and_worktree(&tmp);

        let lines = listing(&home, &offline(), SLUG, false).unwrap();

        assert_eq!(lines[0], "main  main (trunk)", "{lines:?}");
        assert!(lines[1].starts_with("feat  feature/x"), "{lines:?}");
    }

    /// Nothing on disk, nothing to call a trunk: `git::default_branch` answers `main`
    /// for a bare it cannot read — deliberate, for a fresh bare with no HEAD — so
    /// without the gate a root that was never cloned would list a trunk it does not
    /// have.
    #[test]
    fn a_root_with_no_bare_on_disk_gets_no_trunk_row() {
        let tmp = TempDir::new().unwrap();

        let lines = listing(tmp.path(), &offline(), SLUG, false).unwrap();

        assert_eq!(lines, vec![format!("no worktrees for {SLUG}")], "{lines:?}");
    }

    /// A root mid-migration can still declare a worktree on the branch grove
    /// integrates on. That row *is* the trunk, so it is marked where it stands —
    /// printing a second trunk row above it would claim two checkouts of one branch.
    #[test]
    fn a_trunk_already_in_the_list_is_marked_in_place_rather_than_repeated() {
        let body = r#"{"ok":true,"data":{"roots":[{
            "slug":"o/r","url":"file:///src","status":"ready",
            "pool":{"observed":1,"target":1},"syncing":false,
            "root":"/h/roots/o/r","trunk":"/h/code/o/r/main","trunk_branch":"main","worktrees":[
              {"name":"main","branch":"main","declared":true,"present":true,
               "path":"/h/code/o/r/main"}]}],"logs":[]}}"#;
        let api = ApiClient::at(envelope_server(body), BUDGET);
        let tmp = TempDir::new().unwrap();

        let lines = listing(tmp.path(), &api, SLUG, false).unwrap();

        assert_eq!(lines[1], "main  main (trunk)", "{lines:?}");
        assert_eq!(
            lines.iter().filter(|line| line.contains("(trunk)")).count(),
            1,
            "{lines:?}"
        );
    }

    /// `Busy` and `Offline` fall back to the local read rather than refusing: a list
    /// is a read, and there is no realizer for it to race.
    #[test]
    fn tree_list_falls_back_to_the_local_read_when_no_daemon_answers() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root_and_worktree(&tmp);

        // The public entry point over the same path, so the printing wrapper is not
        // the one thing no test walks.
        tree_list(&home, &offline(), SLUG, false).unwrap();

        for api in [offline(), busy()] {
            let lines = listing(&home, &api, SLUG, false).unwrap();
            assert!(
                lines.iter().any(|line| line.starts_with("feat ")),
                "the on-disk worktree is the answer: {lines:?}"
            );
        }
    }

    /// **The blocker.** `unavailable` is the daemon's word for "this root's reads did
    /// not land inside their budget" — it ships an EMPTY worktree list on purpose,
    /// because "ready beside an empty list is a lie a client cannot detect". Rendering
    /// that list printed `no worktrees for o/r` at exit 0 over a root whose worktrees
    /// were on disk the whole time — a silent wrong answer, in the exact state
    /// (a busy root, mid-clone) an operator reaches for `tree list` to inspect.
    #[test]
    fn tree_list_reads_the_disk_when_the_daemon_marks_the_row_unavailable() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root_and_worktree(&tmp);
        let body = r#"{"ok":true,"data":{"roots":[{
            "slug":"o/r","url":"file:///src","status":"unavailable",
            "pool":{"observed":0,"target":0},"syncing":false,
            "root":"/h/roots/o/r","trunk":"/h/code/o/r/main","worktrees":[]}],"logs":[]}}"#;
        let api = ApiClient::at(envelope_server(body), BUDGET);

        let lines = listing(&home, &api, SLUG, false).unwrap();

        assert_eq!(
            lines[0], "root o/r: unavailable — pool 0/0",
            "the header still carries what the probe was added for"
        );
        assert!(
            lines.iter().any(|line| line.starts_with("feat ")),
            "the worktree on disk must still be listed: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("no worktrees")),
            "an unavailable row is no answer, never an empty one: {lines:?}"
        );
    }

    /// A read must never be the command that fails because something unrelated holds
    /// the socket, or because the daemon is draining. `Up` is *any* HTTP answer, so
    /// both shapes reach the decoder — and both fall through to the disk, which is
    /// where v1 always read from and always exited 0.
    #[test]
    fn tree_list_reads_the_disk_when_the_daemon_answer_does_not_decode() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root_and_worktree(&tmp);

        // A stranger on the socket: a 200 that is not an envelope at all.
        let stranger = ApiClient::at(envelope_server("<html>hello</html>"), BUDGET);
        // And the daemon's own readiness gate: `/api/roots` is not whitelisted, so a
        // draining or degraded daemon answers 503 with an error envelope.
        let draining = ApiClient::at(
            status_server(
                "503 Service Unavailable",
                r#"{"ok":false,"error":{"code":"unavailable","message":"server stopping"}}"#,
            ),
            BUDGET,
        );

        for api in [stranger, draining] {
            let lines = listing(&home, &api, SLUG, false).unwrap();
            assert!(
                lines.iter().any(|line| line.starts_with("feat ")),
                "a read answers from the disk rather than failing: {lines:?}"
            );
        }
    }

    #[test]
    fn a_branch_folds_to_a_sibling_directory_name() {
        assert_eq!(worktrees::name_for("feature/x"), "feature-x");
        assert_eq!(worktrees::name_for("a/b/c"), "a-b-c");
        assert_eq!(worktrees::name_for("main"), "main");
    }

    /// The root's own directory is a `--verbose` line and nothing else: the default
    /// listing is the operator's checkouts, and `roots/<slug>` is grove's.
    #[test]
    fn verbose_prints_the_root_directory_under_the_trunk() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root_and_worktree(&tmp);
        let root = testfix::root_dir(&home, SLUG).display().to_string();

        let quiet = listing(&home, &offline(), SLUG, false).unwrap();
        assert!(!quiet.iter().any(|line| line.contains(&root)), "{quiet:?}");

        let loud = listing(&home, &offline(), SLUG, true).unwrap();
        assert!(loud[0].ends_with("(trunk)"), "{loud:?}");
        assert_eq!(loud[1], format!("  root {root}"), "{loud:?}");
    }

    /// With a daemon up the path comes off the wire rather than from a join of our
    /// own — the daemon resolved the home this row describes.
    #[test]
    fn verbose_prints_the_root_the_daemon_named() {
        let body = r#"{"ok":true,"data":{"roots":[{
            "slug":"o/r","url":"file:///src","status":"ready",
            "pool":{"observed":1,"target":1},"syncing":false,
            "root":"/h/roots/o/r","trunk":"/h/code/o/r/main","trunk_branch":"main",
            "worktrees":[{"name":"feat","branch":"feature/x","declared":true,
              "present":true,"path":"/h/code/o/r/feat"}]}],"logs":[]}}"#;
        let api = ApiClient::at(envelope_server(body), BUDGET);
        let tmp = TempDir::new().unwrap();

        let lines = listing(tmp.path(), &api, SLUG, true).unwrap();

        assert_eq!(lines[1], "main  main (trunk)", "{lines:?}");
        assert_eq!(lines[2], "  root /h/roots/o/r", "{lines:?}");
    }

    // ─── workspace ───────────────────────────────────────────────────────────

    /// Every checkout of every declared root, once, named `<slug> · <branch>` and
    /// pointed at by absolute path — the file an editor opens.
    #[test]
    fn workspace_writes_a_folder_per_checkout_across_roots() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root_and_worktree(&tmp);
        // A second declared root over the same fixture source, so the workspace spans
        // more than one repo — which is the whole reason the folder name carries a slug.
        let src = tmp.path().join("src");
        drop(roots::add(&home, "o2/r2", src.to_str().unwrap()).unwrap());
        let out = tmp.path().join("nested/w.code-workspace");

        workspace(&home, Some(&out)).unwrap();

        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
        let entries = doc["folders"].as_array().unwrap();
        let code = testfix::code_dir(&home, SLUG);
        let code2 = testfix::code_dir(&home, "o2/r2");
        assert_eq!(
            entries
                .iter()
                .map(|entry| (
                    entry["name"].as_str().unwrap(),
                    Path::new(entry["path"].as_str().unwrap())
                ))
                .collect::<Vec<_>>(),
            vec![
                ("o/r · feature/x", code.join("feat").as_path()),
                ("o/r · main", testfix::trunk_dir(&home, SLUG).as_path()),
                ("o2/r2 · main", code2.join("main").as_path()),
            ],
            "sorted by name, branch-named rather than directory-named: {doc:#}"
        );
    }

    /// No `--out`: the file lands beside the manifest it is derived from, which is the
    /// path `tree add` and `tree remove` watch for to call it stale. An `--out` with no
    /// parent to create is the write's own failure, exit 1.
    #[test]
    fn workspace_defaults_beside_the_manifest() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);

        workspace(&home, None).unwrap();

        assert!(workspace_path(&home).exists());
        assert_eq!(home.join("grove.code-workspace"), workspace_path(&home));
        let err = workspace(&home, Some(Path::new(""))).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err}");
    }

    /// A declared-but-unrealized checkout is not a folder: an explorer row pointing at
    /// a directory that is not there is an error the operator cannot act on, and a
    /// root mid-clone declares plenty of them.
    #[test]
    fn workspace_lists_only_what_is_on_disk() {
        let tmp = TempDir::new().unwrap();
        let home = testfix::home_with_root(&tmp);
        manifest::add_worktree(
            &roots::manifest_path(&home),
            SLUG,
            "ghost",
            "ghost/x",
            Some("main"),
        )
        .unwrap();

        let names: Vec<String> = super::folders(&home)
            .unwrap()
            .into_iter()
            .map(|entry| entry.name)
            .collect();

        assert_eq!(names, vec!["o/r · main".to_owned()], "{names:?}");
    }
}
