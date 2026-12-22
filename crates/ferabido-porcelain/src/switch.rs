// SPDX-License-Identifier: MIT
//! Switching branches, shared by `git switch`, `git checkout` and the
//! library: what must not be in progress, and the stat refresh before the
//! two-way merge of the index and work tree (ADR 0005, step 8, #730). The
//! merge itself is `ferabido_unpack`.

use std::path::Path;

use ferabido_index::{Index, Stage};
use ferabido_refs::RefStore;
use ferabido_worktree::stat::{Checker, Status};

use crate::messages::switch as msg;
use crate::{Diagnostic, Error, Result};

/// `switch` refuses to leave a merge, rebase, am session, cherry-pick or
/// revert in progress (git-switch.adoc) in the worktree whose git
/// directory is `git_dir`; bisecting only gets a warning (returned).
///
/// # Errors
/// git's message naming the operation in progress and how to end it.
pub fn check_in_progress(git_dir: &Path, store: &dyn RefStore) -> Result<Option<Diagnostic>> {
    let pseudo = |name: &str| store.resolve_oid(name).ok().flatten().is_some();
    let refuse = |what: &str, command: &str| {
        Err(Error::fatal(msg::cannot_switch_in_progress(what, command)))
    };
    if git_dir.join("MERGE_HEAD").is_file() {
        return refuse("while merging", "merge");
    }
    if git_dir.join("rebase-apply").is_dir() {
        if git_dir.join("rebase-apply/applying").exists() {
            return refuse("in the middle of an am session", "am");
        }
        return refuse("while rebasing", "rebase");
    }
    if git_dir.join("rebase-merge").is_dir() {
        return refuse("while rebasing", "rebase");
    }
    if pseudo("CHERRY_PICK_HEAD") {
        return refuse("while cherry-picking", "cherry-pick");
    }
    if pseudo("REVERT_HEAD") {
        return refuse("while reverting", "revert");
    }
    if git_dir.join("BISECT_LOG").is_file() {
        return Ok(Some(Diagnostic::warning(msg::SWITCHING_WHILE_BISECTING)));
    }
    Ok(None)
}

/// Records fresh stat data for entries whose files were only touched, so
/// the merge does not take them for local changes (porcelain refreshes
/// before merging).
pub fn refresh_stat(index: &mut Index, checker: &Checker) {
    refresh_stat_threads(index, checker, 1);
}

/// [`refresh_stat`] for the entries at `paths` only.
pub fn refresh_stat_paths(
    index: &mut Index,
    checker: &Checker,
    paths: &std::collections::HashSet<Vec<u8>>,
) {
    for pos in 0..index.len() {
        let e = &index.entries()[pos];
        if !paths.contains(e.path())
            || e.stage() != Stage::MERGED
            || e.flags.skip_worktree
            || e.flags.assume_valid
            || e.flags.intent_to_add
            || e.mode.is_gitlink()
        {
            continue;
        }
        match checker.check(e) {
            Ok(Status::Unchanged) => {
                if let Some(entry) = index.entry_mut(pos) {
                    checker.note_uptodate(entry);
                }
            }
            Ok(Status::StatOnly) => {
                if let Ok(Some(meta)) = checker.lstat(e.path()) {
                    if let Some(entry) = index.entry_mut(pos) {
                        checker.refresh(entry, &meta);
                        checker.note_uptodate(entry);
                    }
                }
            }
            _ => {}
        }
    }
}

/// [`refresh_stat`] with the files looked at on up to `threads` threads
/// first (git's `core.preloadIndex`).
pub fn refresh_stat_threads(index: &mut Index, checker: &Checker, threads: usize) {
    let preloaded = if threads > 1 {
        let pre = checker.preload(index.entries(), threads);
        // The files whose content must be compared (racily clean ones)
        // are hashed together.
        checker.verify_ahead(index.entries(), &pre, threads);
        pre
    } else {
        Vec::new()
    };
    for pos in 0..index.len() {
        let e = &index.entries()[pos];
        if e.stage() != Stage::MERGED
            || e.flags.skip_worktree
            || e.flags.assume_valid
            || e.flags.intent_to_add
            || e.mode.is_gitlink()
        {
            continue;
        }
        match checker.check_preloaded(e, preloaded.get(pos).and_then(Option::as_ref)) {
            Ok(Status::Unchanged) => {
                if let Some(entry) = index.entry_mut(pos) {
                    checker.note_uptodate(entry);
                }
            }
            Ok(Status::StatOnly) => {
                if let Ok(Some(meta)) = checker.lstat(e.path()) {
                    if let Some(entry) = index.entry_mut(pos) {
                        checker.refresh(entry, &meta);
                        checker.note_uptodate(entry);
                    }
                }
            }
            _ => {}
        }
    }
}
