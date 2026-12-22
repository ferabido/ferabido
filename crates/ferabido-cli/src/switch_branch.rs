// SPDX-License-Identifier: MIT
//! Moving `HEAD` to another branch or commit together with the index and
//! the work tree: the part `switch` and `checkout <branch>` share
//! (Documentation/git-switch.adoc, git-checkout.adoc; output, reflog
//! entries and the resulting index checked against the `git` binary).
//!
//! The index and work tree move with a two-way merge from the old `HEAD`
//! tree to the new one (`ferabido-unpack`), which keeps local changes that do
//! not conflict and refuses with git's grouped messages otherwise; with
//! `--force`/`--discard-changes` a one-way merge with `reset` replaces
//! everything.

use crate::argv::CommandArgs as _;
use std::io::Write as _;

use ferabido_fs::LockFile;
use ferabido_hash::ObjectId;
use ferabido_index::{Entry, Index, Stage, Time};
use ferabido_object::ObjectKind;
use ferabido_refs::files::FilesStore;
use ferabido_refs::{RefStore, RefUpdate, Target as RefTarget, Transaction};
use ferabido_revwalk::walk::{CommitInfo, CommitSource, Walk, WalkOptions};
use ferabido_unpack::{Merge, Options, Porcelain, Worktree};
use ferabido_worktree::stat::{Checker, Status, smudge_racy_entries};

use crate::commands::read_tree::{lock_failed, path_options, unpack_failed};
use crate::messages::switch as msg;
use crate::messages::wt_status as wmsg;
use crate::prelude::*;
use crate::refs_support::{self, Objects, Revs, UpdateHooks};
use crate::repository::Repo;
use crate::tracking;

/// Where `HEAD` goes.
pub enum Target {
    /// A local branch (short name).
    Branch(String),
    /// A detached commit; `name` is how the user named it (for the reflog
    /// and the advice).
    Detached { name: String },
}

/// A branch created (or reset) on the way.
pub struct Create {
    /// Short name.
    pub name: String,
    /// The start point as given (`HEAD` when omitted), for the reflog.
    pub start: String,
    /// `-B`/`-C`: an existing branch is reset.
    pub reset: bool,
    /// Upstream tracking, from [`tracking::plan`].
    pub track: Option<(tracking::Plan, tracking::AutoSetup)>,
    /// A start point was given; without one the index and work tree are
    /// left alone.
    pub start_given: bool,
    /// `-l`: create the branch's reflog even when `core.logAllRefUpdates`
    /// would not.
    pub reflog: bool,
}

/// What to do.
pub struct Request {
    pub target: Target,
    /// The commit to move to.
    pub commit: ObjectId,
    pub create: Option<Create>,
    /// `-f`, `--discard-changes`.
    pub force: bool,
    pub quiet: bool,
    /// `checkout` (not `switch`, not `--detach`): advise when detaching.
    pub advise_detach: bool,
    /// `switch`: refuse while a merge, rebase, am, cherry-pick or revert
    /// is in progress (warn while bisecting).
    pub refuse_in_progress: bool,
}

/// Show the `Updating files` meter (`--progress`, or standard error is a
/// terminal and not `--quiet`).
static PROGRESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Decide about the work tree meter of the running `switch` / `checkout`:
/// `option` is `--[no-]progress` (-1 when not given).
pub fn set_progress(option: i32, quiet: bool) {
    let on = match option {
        -1 => !quiet && crate::callbacks::stderr_is_terminal(),
        n => n != 0,
    };
    PROGRESS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the work tree meter is on (see [`set_progress`]).
pub fn progress() -> bool {
    PROGRESS.load(std::sync::atomic::Ordering::Relaxed)
}

/// `-m`/`--merge` of the running `switch` / `checkout`: the environment
/// of the child `stash` processes that carry the local changes over.
static MERGE_MODE: std::sync::Mutex<Option<MergeMode>> = std::sync::Mutex::new(None);

/// What `-m` needs to run the child `stash` commands.
#[derive(Clone)]
pub struct MergeMode {
    pub env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    /// `--conflict=<style>`.
    pub style: Option<String>,
}

/// Makes [`switch`] carry local changes that block the switch over with
/// an autostash (`checkout -m`, `switch -m`); `env` is the environment of
/// the child `stash` commands.
pub fn set_merge_mode(mode: Option<MergeMode>) {
    if let Ok(mut m) = MERGE_MODE.lock() {
        *m = mode;
    }
}

fn merge_mode() -> Option<MergeMode> {
    MERGE_MODE.lock().ok().and_then(|m| m.clone())
}

/// Runs `ferabido <args>` with `env`: (exit code, standard output, standard
/// error).
fn run_stash(mode: &MergeMode, args: &[&str]) -> Result<(i32, Vec<u8>, Vec<u8>), Die> {
    let _ = ferabido_fs::stdio::stdout().flush();
    let exe = ferabido_fs::spawn::self_exe().map_err(|e| Die::from_error(&e))?;
    let mut cmd = std::process::Command::new(exe);
    if let Some(style) = &mode.style {
        cmd.raw_arg("-c")
            .raw_arg(format!("merge.conflictStyle={style}"));
    }
    let out = cmd
        .raw_args(args)
        .envs(mode.env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| Die::from_error(&e))?;
    Ok((out.status.code().unwrap_or(128), out.stdout, out.stderr))
}

/// `--ignore-other-worktrees` of the running `switch` / `checkout`.
static IGNORE_OTHER_WORKTREES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Lets [`switch`] check out a branch another worktree has checked out
/// (`--ignore-other-worktrees`).
pub fn set_ignore_other_worktrees(on: bool) {
    IGNORE_OTHER_WORKTREES.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Refuses to check out `branch` when another worktree has it checked
/// out (or is rebasing or bisecting it).
fn check_other_worktrees(repo: &Repo, branch: &str) -> Result<(), Die> {
    if IGNORE_OTHER_WORKTREES.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    let full = format!("refs/heads/{branch}");
    match crate::worktrees::checked_out_elsewhere(&repo.setup, &repo.config, &full) {
        Some(path) => Err(Die::Fatal(crate::messages::worktree::already_used_by(
            branch,
            &path.display().to_string(),
        ))),
        None => Ok(()),
    }
}

/// `switch` refuses to leave a merge, rebase, am session, cherry-pick or
/// revert in progress (git-switch.adoc); bisecting only gets a warning.
pub fn check_in_progress(repo: &Repo) -> Result<(), Die> {
    let store = refs_support::ref_store(&repo.setup, &repo.config);
    let warning = ferabido_porcelain::switch::check_in_progress(&repo.setup.git_dir, &store)
        .map_err(crate::repo_objects::die)?;
    if let Some(w) = warning {
        eprintln!("{w}");
    }
    Ok(())
}

/// The `tree` of commit `id`.
pub fn commit_tree(repo: &Repo, id: &ObjectId) -> Option<ObjectId> {
    match repo.read_object(id)? {
        ferabido_object::Object::Commit(c) => c.tree().ok(),
        _ => None,
    }
}

/// The subject of commit `id`: the first paragraph of its message, lines
/// joined with spaces.
pub fn subject(objects: &Objects, id: &ObjectId) -> String {
    let Some((_, data)) = objects.read(id) else {
        return String::new();
    };
    let text = ferabido_bstr::from_bytes(&data);
    let body = text.split_once("\n\n").map(|(_, b)| b).unwrap_or("");
    body.lines()
        .skip_while(|l| l.trim().is_empty())
        .take_while(|l| !l.trim().is_empty())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
}

/// [`subject`] as bytes in the output encoding `output`
/// (`i18n.logOutputEncoding`): the commit is converted from its
/// `encoding` header first, as `reset --hard` shows it.
pub fn subject_in(objects: &Objects, id: &ObjectId, output: &[u8]) -> Vec<u8> {
    let Some((_, data)) = objects.read(id) else {
        return Vec::new();
    };
    let data = crate::history::recode::for_grep(&data, output);
    let body = data
        .windows(2)
        .position(|w| w == b"\n\n")
        .map_or(&[][..], |p| &data[p + 2..]);
    let trim = |l: &[u8]| -> Vec<u8> { l.trim_ascii().to_vec() };
    body.split(|&b| b == b'\n')
        .skip_while(|l| l.trim_ascii().is_empty())
        .take_while(|l| !l.trim_ascii().is_empty())
        .map(trim)
        .collect::<Vec<_>>()
        .join(&b' ')
}

/// Records fresh stat data for entries whose files were only touched, so
/// the merge does not take them for local changes (porcelain refreshes
/// before merging).
pub fn refresh_stat(index: &mut Index, checker: &Checker) {
    ferabido_porcelain::switch::refresh_stat(index, checker);
}

/// [`refresh_stat`] on several threads unless `core.preloadIndex` is off.
pub fn refresh_stat_repo(repo: &Repo, index: &mut Index, checker: &Checker) {
    let threads = crate::commands::status::preload_threads(repo);
    if threads > 1 {
        crate::small_pages_from_now();
    }
    ferabido_porcelain::switch::refresh_stat_threads(index, checker, threads);
}

/// Writes `index`, which a checkout just built from the index read when
/// the file had mtime `mtime`, after smudging its racily clean entries
/// ([`ferabido_worktree::stat::smudge_racy_entries`]). The repository's
/// converter reads `index` from now on, as after
/// [`ferabido_porcelain::worktree_content::Converter::use_index`]: shared
/// while the racy files are compared, then the written file.
pub fn smudge_and_write_index(
    repo: &Repo,
    index: Index,
    mtime: Option<Time>,
    checker: &Checker,
    lock: LockFile,
) -> Result<(), Die> {
    let conv = repo.converter()?;
    let index = std::rc::Rc::new(index);
    conv.share_index(std::rc::Rc::clone(&index));
    let smudge = mtime
        .and_then(|reference| {
            ferabido_worktree::stat::racy_entries_to_smudge(&index, reference, checker, |_| {}).ok()
        })
        .unwrap_or_default();
    // Nothing reads the index through the converter before the write.
    conv.reload_index_with(crate::convert::index_loader(repo));
    let mut index = std::rc::Rc::try_unwrap(index).unwrap_or_else(|i| (*i).clone());
    ferabido_worktree::stat::smudge_entries(&mut index, &smudge);
    write_index(repo, &index, lock)?;
    drop_aside(index);
    Ok(())
}

/// Drops `index` on another thread: freeing the entries of a large index
/// one by one is time the command would spend just before it ends (two
/// indexes of 845,000 entries took 40 ms at the end of a fast-forward of
/// winget-pkgs).
pub fn drop_aside(index: Index) {
    if index.len() < 100_000 {
        return;
    }
    // Without a thread the index goes here, with the closure.
    let _ = std::thread::Builder::new()
        .name("ferabido-drop".into())
        .spawn(move || drop(index));
}

/// Writes `index` into the held `index.lock` and commits it.
pub fn write_index(repo: &Repo, index: &Index, lock: LockFile) -> Result<(), Die> {
    write_index_with(repo, index, lock, false)
}

/// Writes `index` through the transform of the configuration (sparse
/// directories collapsed, split index, ...) and commits the lock.
///
/// Invariants: the index read before is never served after a write (the
/// cached one is dropped first, also when the write fails); with `keep`
/// the index the transform produced (what a read of the file returns) is
/// remembered for the next read, after the commit and only when the write
/// succeeded; a write that left errors, stopped at conflicts or ran hooks
/// that may change the file is not kept by its caller.
fn write_index_with(repo: &Repo, index: &Index, mut lock: LockFile, keep: bool) -> Result<(), Die> {
    let opts = crate::index_config::write_options(&repo.config, index)?;
    let fail = || Die::Fatal(crate::messages::read_tree::UNABLE_TO_WRITE_INDEX.into());
    crate::repository::forget_cached_index();
    let written = crate::sparse_index::write_locked_transformed(index, &mut lock, &opts)
        .map_err(|_| fail())?;
    lock.commit().map_err(|_| fail())?;
    crate::sparse_index::notify_written(&repo.setup.cwd.join(repo.index_path()));
    if keep {
        crate::repository::remember_written_index(repo, written.as_ref().unwrap_or(index));
    }
    Ok(())
}

/// [`write_index`] that keeps the index for the next read of the file
/// (the caller holds it in the form a read returns).
pub fn write_index_kept(repo: &Repo, index: &Index, lock: LockFile) -> Result<(), Die> {
    write_index_with(repo, index, lock, true)
}

/// The outcome of [`move_index`].
pub struct Moved {
    /// `<letter>\t<path>` lines of local changes carried over (diff of the
    /// new tree against the index and work tree).
    pub changes: Vec<u8>,
    /// Files could not be written: git lists the changes after the switch.
    pub late: bool,
}

/// Moves the index and work tree from `old` to `new` (trees); with
/// `force` a one-way reset to `new`. Prints git's refusal and returns
/// `Die::Exit(1)` when local work would be lost.
pub fn move_index(repo: &Repo, old: ObjectId, new: ObjectId, force: bool) -> Result<Moved, Die> {
    move_index_with(repo, old, new, force, Porcelain::Checkout)
}

/// [`move_index`] with the wording of `cmd`.
pub fn move_index_with(
    repo: &Repo,
    old: ObjectId,
    new: ObjectId,
    force: bool,
    cmd: Porcelain,
) -> Result<Moved, Die> {
    move_index_inner(repo, old, new, force, cmd, true, true)?.ok_or(Die::Exit(1))
}

/// [`move_index`] without working out the local changes
/// ([`Moved::changes`] stays empty), for a quiet switch.
fn move_index_unlisted(
    repo: &Repo,
    old: ObjectId,
    new: ObjectId,
    force: bool,
) -> Result<Moved, Die> {
    move_index_inner(repo, old, new, force, Porcelain::Checkout, true, false)?.ok_or(Die::Exit(1))
}

/// [`move_index`] that answers `None`, without a message, when local
/// changes would be overwritten.
fn try_move_index(
    repo: &Repo,
    old: ObjectId,
    new: ObjectId,
    list: bool,
) -> Result<Option<Moved>, Die> {
    move_index_inner(repo, old, new, false, Porcelain::Checkout, false, list)
}

fn move_index_inner(
    repo: &Repo,
    old: ObjectId,
    new: ObjectId,
    force: bool,
    cmd: Porcelain,
    report: bool,
    list: bool,
) -> Result<Option<Moved>, Die> {
    let work_tree = repo.work_tree()?;
    let index_path = repo.setup.cwd.join(repo.index_path());
    let lock = LockFile::acquire(&index_path, &repo.index_lock_options()).map_err(lock_failed)?;
    // Unpacking keeps sparse directory entries the trees agree with.
    let (mut index, mtime) = repo.read_index_sparse()?;
    let checker = repo.checker(mtime)?;
    refresh_stat_repo(repo, &mut index, &checker);
    let mut excludes = crate::commands::add::build_excludes(repo, &work_tree);
    let wt = Worktree {
        root: &work_tree,
        checker: &checker,
        sink: &crate::callbacks::stderr_sink(),
    };
    let merge = if force {
        Merge::OneWay(new)
    } else {
        Merge::TwoWay { old, new }
    };
    let updater = if crate::recurse_submodules::enabled(repo) {
        crate::recurse_submodules::Updater::new(repo, None)
    } else {
        None
    };
    let sparse = crate::sparse::load(repo);
    let sparse_dirs = crate::sparse_index::sparse_dirs();
    let mut opts = Options {
        sparse: sparse.as_ref(),
        sparse_dirs: &sparse_dirs,
        reset: force,
        update: true,
        show_all_errors: true,
        initial_checkout: index.is_empty() && mtime.is_none(),
        paths: path_options(repo),
        excludes: Some(&mut excludes),
        submodules: updater
            .as_ref()
            .map(|u| u as &dyn ferabido_unpack::Submodules),
        ..Options::default()
    };
    let plan = match ferabido_unpack::plan(repo.odb(), &index, &merge, Some(&wt), &mut opts) {
        Ok(p) => p,
        Err(ferabido_unpack::Error::Rejected(r)) => {
            if !report {
                return Ok(None);
            }
            if force {
                // A forced move only fails for submodules (plumbing wording).
                for m in r.plumbing_messages() {
                    eprintln!("error: {m}");
                }
                return Err(Die::Exit(1));
            }
            for m in r.porcelain_messages(cmd) {
                eprintln!("error: {m}");
            }
            if r.aborts() {
                eprintln!("{}", ferabido_unpack::messages::ABORTING);
            }
            return Err(Die::Exit(1));
        }
        Err(e) => return Err(unpack_failed(e)),
    };
    crate::sparse_index::unpacked();
    let conv = crate::convert::Converter::checkout(repo, plan.index())?;
    let progress = crate::callbacks::meters(PROGRESS.load(std::sync::atomic::Ordering::Relaxed));
    let applied = match &updater {
        Some(u) => plan.apply_submodules(repo.odb(), &wt, &conv, &progress, u, force),
        None => plan.apply_with_progress(repo.odb(), &wt, &conv, &progress),
    };
    crate::sparse::print_warnings(&applied.sparse_warnings, true);
    let mut index = applied.index;
    repo.converter()?.use_index(&index);
    if let Some(reference) = mtime {
        let _ = smudge_racy_entries(&mut index, reference, &checker);
    }
    let changes = if force || !list {
        Vec::new()
    } else {
        local_changes(repo, &index, new, &checker)?
    };
    crate::hooks::index_changes(crate::hooks::IndexChange::Workdir);
    write_index(repo, &index, lock)?;
    if !applied.errors.is_empty() {
        // Git reports the files it could not write and goes on with the
        // switch; only a forced one then ends with status 1.
        for e in &applied.errors {
            eprintln!("error: {e}");
        }
        if force {
            crate::global::exit_with_failure_at_end();
        }
    }
    Ok(Some(Moved {
        changes,
        late: !applied.errors.is_empty(),
    }))
}

/// Whether the checked-out submodule at `path` differs from `recorded`
/// (other commit, or content as far as its `ignore` setting counts it).
fn submodule_changed(
    repo: &Repo,
    index: &Index,
    rules: &mut Option<crate::submodules::IgnoreRules>,
    path: &[u8],
    recorded: &ObjectId,
) -> Result<bool, Die> {
    let Some(wt) = repo.setup.work_tree.as_ref() else {
        return Ok(false);
    };
    let dir = crate::diff::collect::os_path(&repo.setup.cwd.join(wt), path);
    if !ferabido_submodule::gitdir::is_populated(&dir) {
        return Ok(false);
    }
    if rules.is_none() {
        *rules = Some(crate::submodules::IgnoreRules::load(
            repo,
            Some(index),
            None,
            true,
            ferabido_submodule::Ignore::None,
        )?);
    }
    let ignore = rules
        .as_ref()
        .map_or(ferabido_submodule::Ignore::None, |r| r.for_path(path));
    Ok(crate::submodules::worktree_state(&dir, recorded, repo.hash, ignore, true).changed())
}

/// `git diff-index --name-status <tree>` of the index and work tree: the
/// local changes `checkout` lists after switching.
fn local_changes(
    repo: &Repo,
    index: &Index,
    tree: ObjectId,
    checker: &Checker,
) -> Result<Vec<u8>, Die> {
    // Sparse directory entries of the index hold what `tree` has there
    // (unpacking kept them only then): both sides skip them.
    let sparse_dir = |dir: &[u8]| {
        index
            .get(dir, Stage::MERGED)
            .is_some_and(|e| e.mode.is_dir())
    };
    let tree = ferabido_unpack::tree_entries_skipping(repo.odb(), &tree, &sparse_dir)
        .map_err(unpack_failed)?;
    let quote = repo.quote_path();
    let mut rules = None;
    let mut out = Vec::new();
    let mut line = |letter: u8, path: &[u8]| {
        out.push(letter);
        out.push(b'\t');
        crate::quote::write_quoted(&mut out, path, quote);
        out.push(b'\n');
    };
    let groups: Vec<&[Entry]> = index
        .entries()
        .chunk_by(|a, b| a.path() == b.path())
        .filter(|g| !g[0].mode.is_dir())
        .collect();
    let (mut gi, mut ti) = (0, 0);
    loop {
        let g = groups.get(gi);
        let t = tree.get(ti);
        let order = match (g, t) {
            (None, None) => break,
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(g), Some(t)) => g[0].path().cmp(t.path()),
        };
        match order {
            std::cmp::Ordering::Greater => {
                line(b'D', t.expect("tree entry").path());
                ti += 1;
            }
            std::cmp::Ordering::Less => {
                let g = g.expect("index entry");
                gi += 1;
                if g.iter().any(|e| e.stage().is_conflict()) {
                    line(b'U', g[0].path());
                } else if g[0].flags.skip_worktree
                    || checker.lstat(g[0].path()).ok().flatten().is_some()
                {
                    // Skip-worktree entries count as present.
                    line(b'A', g[0].path());
                }
            }
            std::cmp::Ordering::Equal => {
                let g = g.expect("index entry");
                let t = t.expect("tree entry");
                gi += 1;
                ti += 1;
                if g.iter().any(|e| e.stage().is_conflict()) {
                    line(b'U', g[0].path());
                    continue;
                }
                let e = &g[0];
                if e.mode.is_gitlink() {
                    if e.id != t.id || submodule_changed(repo, index, &mut rules, e.path(), &t.id)?
                    {
                        line(b'M', e.path());
                    }
                    continue;
                }
                let st = if e.flags.skip_worktree {
                    Status::Unchanged
                } else {
                    checker.check(e).map_err(|err| Die::from_error(&err))?
                };
                match st {
                    Status::Deleted => line(b'D', e.path()),
                    Status::TypeChanged => line(b'T', e.path()),
                    _ if (e.mode.0 & 0o170000) != (t.mode.0 & 0o170000) => line(b'T', e.path()),
                    Status::Modified => line(b'M', e.path()),
                    _ if e.mode != t.mode || e.id != t.id || e.flags.intent_to_add => {
                        line(b'M', e.path())
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(out)
}

/// Carries out `req`: index and work tree, branch creation, `HEAD` and
/// its reflog, and the messages.
pub fn switch(repo: &Repo, revs: &Revs, req: Request) -> CmdResult {
    let store = refs_support::ref_store(&repo.setup, &repo.config);
    let objects = Objects::open(&repo.setup);
    let mut hooks = UpdateHooks::new(&repo.setup, &repo.config, &objects);
    let hash = repo.hash;
    if req.refuse_in_progress {
        check_in_progress(repo)?;
    }

    let head_raw = store.read_raw("HEAD").ok().flatten();
    let old_branch: Option<String> = match &head_raw {
        Some(RefTarget::Symbolic(r)) => Some(r.clone()),
        _ => None,
    };
    if let Target::Branch(name) = &req.target {
        if old_branch.as_deref() != Some(format!("refs/heads/{name}").as_str()) {
            check_other_worktrees(repo, name)?;
        }
    }
    let old_oid = store.resolve_oid("HEAD").ok().flatten();
    let new_oid = req.commit;

    let empty = ObjectId::empty_tree(hash);
    let old_tree = match old_oid {
        Some(id) => commit_tree(repo, &id).unwrap_or(empty),
        None => empty,
    };
    let new_tree = commit_tree(repo, &new_oid)
        .ok_or_else(|| Die::Fatal(msg::unable_to_read_tree(&new_oid.to_hex())))?;

    // `checkout -b <new>` and `switch -c`/`-C <new>` without a start
    // point leave the index alone (`checkout -B` goes through the merge
    // and rewrites it: `start_given`).
    let skip_merge = !req.force
        && req.create.as_ref().is_some_and(|c| !c.start_given)
        && old_oid == Some(new_oid);
    // Local changes were carried over with an autostash (`-m`).
    let mut carried = false;
    let moved = if skip_merge {
        None
    } else {
        let refname = match &req.target {
            Target::Branch(name) => Some(format!("refs/heads/{name}")),
            _ => None,
        };
        crate::convert::set_checkout_meta(refname, Some(&new_oid));
        let env = merge_mode().filter(|_| !req.force);
        let moved = match &env {
            Some(env) => match try_move_index(repo, old_tree, new_tree, !req.quiet) {
                Ok(Some(m)) => Ok(m),
                Ok(None) => {
                    carried = true;
                    let names = (old_branch.as_deref(), &req.target);
                    carry_over(repo, env, old_tree, new_tree, names, req.quiet)
                }
                Err(e) => Err(e),
            },
            None if req.quiet => move_index_unlisted(repo, old_tree, new_tree, req.force),
            None => move_index(repo, old_tree, new_tree, req.force),
        };
        crate::convert::set_checkout_meta(None, None);
        Some(moved?)
    };
    // After an autostash the local changes are listed after the switch.
    let merging = carried;
    if let Some(m) = &moved {
        if !req.quiet && !m.changes.is_empty() && !merging && !m.late {
            let mut o = ferabido_fs::stdio::stdout().lock();
            let _ = o.write_all(&m.changes);
            let _ = o.flush();
        }
    }

    let run = |u: RefUpdate, hooks: &mut UpdateHooks<'_>| -> Result<(), Die> {
        let mut tx = Transaction::new(&store);
        tx.push(u)
            .and_then(|()| tx.commit(hooks))
            .map_err(|e| Die::from_error(&e))
    };

    let mut existed = false;
    if let Some(c) = &req.create {
        let full = format!("refs/heads/{}", c.name);
        let old = store.resolve_oid(&full).ok().flatten();
        existed = old.is_some();
        let reason = if existed {
            msg::reset_to(&c.start)
        } else {
            msg::created_from(&c.start)
        };
        let update = match old {
            Some(o) => RefUpdate::update(full.as_str(), new_oid, Some(o)),
            None => RefUpdate::update(full.as_str(), new_oid, Some(ObjectId::null(hash))),
        };
        run(
            update.message(reason.as_str()).create_reflog(c.reflog),
            &mut hooks,
        )?;
        if let Some((plan, auto)) = &c.track {
            let trepo = tracking::Repo {
                setup: &repo.setup,
                config: &repo.config,
                shared: repo.shared(),
                store: &store,
                revs,
            };
            crate::tracking::apply(plan, &trepo, &c.name, auto, req.quiet)?;
        }
    }

    // Like git, leaving for another commit or branch ends a merge,
    // cherry-pick or revert in progress.
    let cancelled = crate::commands::reset::remove_branch_state(&repo.setup.git_dir, hash);

    let from = match &old_branch {
        Some(r) => r.strip_prefix("refs/heads/").unwrap_or(r).to_owned(),
        None => old_oid.map(|o| o.to_hex()).unwrap_or_default(),
    };
    let say = |s: &str| {
        if !req.quiet {
            eprintln!("{s}");
        }
    };
    let old_detached = old_branch.is_none();
    let abbrev_len = repo.default_abbrev();
    let previous = || -> Result<(), Die> {
        match old_oid {
            Some(o) if old_detached && o != new_oid && !req.quiet => {
                report_old_head(repo, &store, &objects, o, Some(new_oid))
            }
            _ => Ok(()),
        }
    };

    match &req.target {
        Target::Detached { name } => {
            let reason = msg::reflog_moving(&from, name);
            run(
                RefUpdate::update("HEAD", new_oid, None)
                    .no_deref(true)
                    .message(reason.as_str()),
                &mut hooks,
            )?;
            previous()?;
            let advice = advisor(repo)?
                .enabled(Advice::DetachedHead)
                .map_err(Die::Fatal)?;
            if req.advise_detach && !old_detached && advice && !req.quiet {
                eprintln!("{}", msg::detached_advice(name));
            }
            say(&msg::head_now_at(
                &head_abbrev(&objects, &new_oid, abbrev_len),
                &subject(&objects, &new_oid),
            ));
        }
        Target::Branch(name) => {
            let full = format!("refs/heads/{name}");
            let reason = msg::reflog_moving(&from, name);
            hooks.mark_symbolic("HEAD");
            run(
                RefUpdate::symref_update("HEAD", full.as_str(), None)
                    .no_deref(true)
                    .message(reason.as_str()),
                &mut hooks,
            )?;
            prefer_symlink_head(repo, &store, &full);
            previous()?;
            let same = old_branch.as_deref() == Some(full.as_str());
            match &req.create {
                Some(c) if c.reset && existed => {
                    if same {
                        say(&msg::reset_branch(name));
                    } else {
                        say(&msg::switched_and_reset(name));
                    }
                }
                Some(_) => say(&msg::switched_new(name)),
                None if same => say(&msg::already_on(name)),
                None => say(&msg::switched(name)),
            }
            if !req.quiet {
                print_tracking(repo, name, new_oid);
            }
        }
    }
    warn_cancelled(cancelled, req.quiet);
    if let Some(m) = moved.as_ref().filter(|m| m.late && !merging && !req.quiet) {
        let mut o = ferabido_fs::stdio::stdout().lock();
        let _ = o.write_all(&m.changes);
        let _ = o.flush();
    }
    if merging && !req.quiet {
        // The changes as they are after the autostash was applied.
        let (index, mtime) = repo.read_index()?;
        let checker = repo.checker(mtime)?;
        let mut changes = local_changes(repo, &index, new_tree, &checker)?;
        // Paths the autostash left conflicted count as modified here.
        let mut at_line_start = true;
        for b in &mut changes {
            if at_line_start && *b == b'U' {
                *b = b'M';
            }
            at_line_start = *b == b'\n';
        }
        if !changes.is_empty() {
            let mut o = ferabido_fs::stdio::stdout().lock();
            let _ = writeln!(o, "{}", msg::LOCAL_CHANGES_HEADER);
            let _ = o.write_all(&changes);
            let _ = o.flush();
        }
    }
    let code = crate::hooks::post_checkout(repo, old_oid, Some(new_oid), true)?;
    Ok(i32::from(code != 0))
}

/// `-m` when local changes block the switch: they are stashed, the index
/// and work tree move to `new`, and the stash is applied there with the
/// labels of the branches (`local` for the changes). A stash that does not
/// apply cleanly is kept in the stash list (observed with the `git`
/// binary).
fn carry_over(
    repo: &Repo,
    env: &MergeMode,
    old_tree: ObjectId,
    new_tree: ObjectId,
    (old_branch, target): (Option<&str>, &Target),
    quiet: bool,
) -> Result<Moved, Die> {
    let target_name = match target {
        Target::Branch(name) | Target::Detached { name } => name.clone(),
    };
    let message = msg::autostash_switching(&target_name);
    let (code, out, _) = run_stash(env, &["stash", "create", &message])?;
    let hex = String::from_utf8_lossy(&out).trim().to_owned();
    if code != 0 || hex.is_empty() {
        return Err(Die::Fatal(crate::messages::sequencer::could_not_read(
            "stash",
        )));
    }
    move_index(repo, old_tree, old_tree, true)?;
    // Like git's autostash, a plain `stash apply` (no `--index`).
    let apply = |labels: &[String]| -> Result<i32, Die> {
        let mut args = vec!["stash", "apply", "-q"];
        args.extend(labels.iter().map(String::as_str));
        args.push(&hex);
        Ok(run_stash(env, &args)?.0)
    };
    let moved = match move_index(repo, old_tree, new_tree, false) {
        Ok(m) => m,
        Err(e) => {
            // The switch failed: the changes go back where they were.
            if apply(&[])? == 0 {
                eprintln!("{}", crate::messages::rebase::APPLIED_AUTOSTASH);
            }
            return Err(e);
        }
    };
    let old_name = old_branch
        .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b).to_owned())
        .unwrap_or_else(|| "HEAD".to_owned());
    let labels = [
        format!("--label-ours={target_name}"),
        "--label-theirs=local".to_owned(),
        format!("--label-base={old_name}"),
    ];
    if apply(&labels)? == 0 {
        eprintln!("{}", crate::messages::rebase::APPLIED_AUTOSTASH);
    } else {
        run_stash(env, &["stash", "store", "-q", "-m", &message, &hex])?;
        eprintln!(
            "{}",
            crate::messages::rebase::AUTOSTASH_APPLIED_WITH_CONFLICTS
        );
        if !quiet {
            eprintln!();
        }
    }
    Ok(moved)
}

/// "warning: cancelling a ... in progress" after [`remove_branch_state`]
/// ended a cherry-pick or revert.
///
/// [`remove_branch_state`]: crate::commands::reset::remove_branch_state
pub fn warn_cancelled(cancelled: Option<&str>, quiet: bool) {
    if let Some(what) = cancelled.filter(|_| !quiet) {
        eprintln!("warning: {}", msg::cancelling(what));
    }
}

/// `id` abbreviated for "HEAD is now at" and "Previous HEAD position
/// was", followed by "..." when `GIT_PRINT_SHA1_ELLIPSIS` is `yes` (any
/// case).
fn head_abbrev(objects: &Objects, id: &ObjectId, len: usize) -> String {
    let mut s = objects.abbrev(id, len);
    if std::env::var("GIT_PRINT_SHA1_ELLIPSIS").is_ok_and(|v| v.eq_ignore_ascii_case("yes")) {
        s.push_str("...");
    }
    s
}

/// Leaving the detached `HEAD` at `old` for `new`: "Previous HEAD position
/// was ...", or the warning about commits no ref reaches any more (with
/// the `detachedHead` advice on how to keep them).
pub fn report_old_head(
    repo: &Repo,
    store: &FilesStore,
    objects: &Objects,
    old: ObjectId,
    new: Option<ObjectId>,
) -> Result<(), Die> {
    let abbrev_len = repo.default_abbrev();
    let lost = lost_commits(store, objects, old, new);
    if lost.is_empty() {
        eprintln!(
            "{}",
            msg::previous_head(
                &head_abbrev(objects, &old, abbrev_len),
                &subject(objects, &old)
            )
        );
        return Ok(());
    }
    let mut out = msg::leaving_behind(lost.len());
    out.push('\n');
    // Up to five commits; more than that shows four and a count.
    let shown = if lost.len() > 5 { 4 } else { lost.len() };
    for id in &lost[..shown] {
        out.push_str(&msg::leaving_behind_commit(
            &objects.abbrev(id, abbrev_len),
            &subject(objects, id),
        ));
        out.push('\n');
    }
    if shown < lost.len() {
        out.push_str(&msg::leaving_behind_more(lost.len() - shown));
        out.push('\n');
    }
    out.push('\n');
    if advisor(repo)?
        .enabled(Advice::DetachedHead)
        .map_err(Die::Fatal)?
    {
        out.push_str(&msg::leaving_behind_advice(
            lost.len(),
            &objects.abbrev(&old, abbrev_len),
        ));
        out.push('\n');
    }
    eprint!("{out}");
    Ok(())
}

/// Commits reachable from `old` but neither from `new` (if any) nor from
/// any ref,
/// newest first.
fn lost_commits(
    store: &FilesStore,
    objects: &Objects,
    old: ObjectId,
    new: Option<ObjectId>,
) -> Vec<ObjectId> {
    let mut walk = Walk::new(CommitReader(objects), WalkOptions::default());
    if walk.push(&old, false).is_err() {
        return Vec::new();
    }
    if let Some(new) = new {
        let _ = walk.push(&new, true);
    }
    let refs = store
        .iter(&ferabido_refs::IterOptions::prefix(""))
        .unwrap_or_default();
    for item in refs {
        if let ferabido_refs::IterItem::Ref(r) = item {
            if let Some(c) = r.oid.and_then(|id| peel_commit(objects, &id)) {
                let _ = walk.push(&c, true);
            }
        }
    }
    walk.collect_all().unwrap_or_default()
}

/// Commits for the walk, read from the object database.
pub(crate) struct CommitReader<'a>(pub(crate) &'a Objects);

impl CommitSource for CommitReader<'_> {
    type Error = ();
    fn load(&mut self, id: &ObjectId) -> Result<CommitInfo, ()> {
        let (kind, data) = self.0.read(id).ok_or(())?;
        if kind != ObjectKind::Commit {
            return Err(());
        }
        let commit = ferabido_object::Commit::parse(self.0.hash(), &data).map_err(|_| ())?;
        Ok(CommitInfo {
            parents: commit.parents().map_err(|_| ())?,
            time: commit
                .committer()
                .and_then(|s| s.time())
                .map_or(0, |t| t.seconds),
        })
    }
}

/// "Your branch is ..." for `branch` at `head`, on stdout: the
/// comparisons of `status.compareBranches`, separated by blank lines.
pub fn print_tracking(repo: &Repo, branch: &str, head: ObjectId) {
    let t = crate::wt_status::tracking(repo, branch, Some(head));
    let items = crate::compare_branches::plan(
        repo,
        branch,
        Some(head),
        t.as_ref().map(|t| t.full.as_str()),
        true,
    );
    let hints = advisor(repo)
        .ok()
        .and_then(|a| a.enabled(Advice::StatusHints).ok())
        .unwrap_or(true);
    let push_shown = crate::compare_branches::has_push(&items);
    let mut blocks: Vec<Vec<String>> = Vec::new();
    for item in &items {
        let mut lines: Vec<String> = Vec::new();
        match item {
            crate::compare_branches::Item::Upstream => {
                let Some(t) = &t else {
                    continue;
                };
                match t.counts {
                    None => {
                        lines.push(wmsg::gone(&t.name));
                        if hints {
                            lines.push(wmsg::HINT_UNSET_UPSTREAM.into());
                        }
                    }
                    Some((0, 0)) => lines.push(wmsg::up_to_date(&t.name)),
                    Some((a, 0)) => {
                        lines.push(wmsg::ahead(&t.name, a));
                        if hints && !push_shown {
                            lines.push(wmsg::HINT_PUSH.into());
                        }
                    }
                    Some((0, b)) => {
                        lines.push(wmsg::behind(&t.name, b));
                        if hints {
                            lines.push(wmsg::HINT_PULL_FF.into());
                        }
                    }
                    Some((a, b)) => {
                        lines.extend(wmsg::diverged(&t.name, a, b));
                        if hints {
                            lines.push(msg::HINT_PULL_DIVERGED.into());
                        }
                    }
                }
            }
            crate::compare_branches::Item::PushMissing => continue,
            crate::compare_branches::Item::Push(p) => {
                for (text, advice) in crate::compare_branches::push_lines(p) {
                    if !advice {
                        lines.push(text);
                    } else if hints {
                        lines.push(format!("  ({text})"));
                    }
                }
            }
        }
        blocks.push(lines);
    }
    // Branch names that are not UTF-8 are printed as their bytes.
    let mut o = crate::argv::stdout();
    for (i, block) in blocks.iter().enumerate() {
        if i > 0 {
            let _ = writeln!(o);
        }
        for l in block {
            let _ = writeln!(o, "{l}");
        }
    }
    let _ = o.flush();
}

/// `-` / `@{-1}`: the branch (or commit name) checked out before.
pub fn previous_checkout(repo: &Repo, n: usize) -> Option<String> {
    let logs = ferabido_refs::reflog::FilesReflog::new(
        repo.setup.git_dir.clone(),
        repo.setup.common_dir.clone(),
        repo.hash,
    );
    let head = logs.read("HEAD").ok().flatten()?;
    ferabido_refs::reflog::nth_prior_checkout(&head, n)
        .map(|b| ferabido_bstr::from_bytes(b).into_owned())
}

/// Validates a new branch name like git (`fatal:` plus the ref-syntax
/// hint).
pub fn check_new_branch_name(repo: &Repo, name: &str) -> Result<(), Die> {
    let ok = name != "HEAD"
        && !name.starts_with('-')
        && ferabido_refs::name::check_branch_name(name.as_bytes()).is_ok();
    if ok {
        return Ok(());
    }
    eprintln!("fatal: {}", msg::not_valid_branch_name(name));
    advisor(repo)?
        .advise(Advice::RefSyntax, crate::messages::branch::HINT_REF_SYNTAX)
        .map_err(Die::Fatal)?;
    Err(Die::Exit(128))
}

/// The advice settings of `repo` (`--no-advice` is known process-wide).
fn advisor(repo: &Repo) -> Result<ferabido_messages::Advisor, Die> {
    crate::global::advisor(&repo.config).map_err(Die::Fatal)
}

/// `--orphan <name>`: `HEAD` becomes the unborn branch `name`; with
/// `clear` (`switch`) the tracked files are removed first. `reflog`
/// (`-l`): create the branch's (empty) reflog now.
pub fn orphan(repo: &Repo, name: &str, clear: bool, quiet: bool, reflog: bool) -> CmdResult {
    check_new_branch_name(repo, name)?;
    let store = refs_support::ref_store(&repo.setup, &repo.config);
    let full = format!("refs/heads/{name}");
    if store.resolve_oid(&full).ok().flatten().is_some() {
        return Err(Die::Fatal(msg::branch_exists(name)));
    }
    if clear {
        check_in_progress(repo)?;
    }
    let detached_at = match store.read_raw("HEAD") {
        Ok(Some(RefTarget::Object(id))) => Some(id),
        _ => None,
    };
    let old_head = store.resolve_oid("HEAD").ok().flatten();
    if clear {
        let old = old_head;
        let empty = ObjectId::empty_tree(repo.hash);
        let old_tree = old.and_then(|o| commit_tree(repo, &o)).unwrap_or(empty);
        move_index(repo, old_tree, empty, false)?;
    } else if let Some(old) = old_head {
        // Without an index file (`clone --no-checkout`) the orphan branch
        // starts from the checkout of the old commit.
        let index_path = repo.setup.cwd.join(repo.index_path());
        if !index_path.exists() {
            if let Some(tree) = commit_tree(repo, &old) {
                move_index_unlisted(repo, tree, tree, false)?;
            }
        }
    }
    let objects = Objects::open(&repo.setup);
    let mut hooks = UpdateHooks::new(&repo.setup, &repo.config, &objects);
    hooks.mark_symbolic("HEAD");
    let mut tx = Transaction::new(&store);
    tx.push(RefUpdate::symref_update("HEAD", full.as_str(), None).no_deref(true))
        .and_then(|()| tx.commit(&mut hooks))
        .map_err(|e| Die::from_error(&e))?;
    prefer_symlink_head(repo, &store, &full);
    let cancelled = crate::commands::reset::remove_branch_state(&repo.setup.git_dir, repo.hash);
    if reflog {
        let logs = ferabido_refs::reflog::FilesReflog::new(
            repo.setup.git_dir.clone(),
            repo.setup.common_dir.clone(),
            repo.hash,
        )
        .with_shared(repo.shared());
        logs.create(&full).map_err(|e| Die::from_error(&e))?;
    }
    if !quiet {
        // `checkout --orphan` keeps the index and work tree and says
        // nothing about the old `HEAD`.
        if let Some(old) = detached_at.filter(|_| clear) {
            report_old_head(repo, &store, &objects, old, None)?;
        }
        eprintln!("{}", msg::switched_new(name));
    }
    warn_cancelled(cancelled, quiet);
    // `switch --orphan` empties the work tree; `checkout --orphan` keeps
    // it at the old commit. Nothing to report from one unborn branch to
    // another.
    let old = old_head;
    let new = if clear { None } else { old_head };
    if old.is_none() && new.is_none() {
        return Ok(0);
    }
    let code = crate::hooks::post_checkout(repo, old, new, true)?;
    Ok(i32::from(code != 0))
}

/// Peels `id` to a commit.
pub fn peel_commit(objects: &Objects, id: &ObjectId) -> Option<ObjectId> {
    objects
        .peel(id)
        .filter(|p| objects.kind(p) == Some(ObjectKind::Commit))
}

/// `core.preferSymlinkRefs`: `HEAD` just written as a symbolic reference
/// becomes a symbolic link (with git's deprecation warning).
fn prefer_symlink_head(repo: &Repo, store: &ferabido_refs::files::FilesStore, target: &str) {
    if matches!(repo.config.bool("core.prefersymlinkrefs"), Ok(Some(true))) {
        crate::commands::update_ref::symrefs_as_symlinks(
            store,
            vec![("HEAD".to_owned(), target.to_owned())],
        );
    }
}
