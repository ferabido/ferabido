// SPDX-License-Identifier: MIT

//! One- and two-way merges of trees into the index (planning) and the work
//! tree update that carries them out.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ferabido_hash::ObjectId;
use ferabido_index::{AddOptions, Entry, Index, NameHash, Stage, Stat};
use ferabido_worktree::ignore::Excludes;
use ferabido_worktree::sparse::Sparse;
use ferabido_worktree::stat::{Checker, Status, stat_at};

use crate::Error;
use crate::cache_tree::repair_cache_tree;
use crate::checkout::{self, Filter, join, lossy};
use crate::messages as msg;
use crate::objects::{Objects, TreeFile, read_blob, tree_entries, tree_files_skipping};
use crate::parallel::ParallelCheckout;
use crate::path::{PathOptions, verify_checkout_path};
use crate::submodule::{Move, Submodules};

/// The trees to merge into the index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Merge {
    /// `read-tree -m <tree>` (or `--reset <tree>`): the index becomes
    /// `tree`; entries that do not change keep their stat data.
    OneWay(ObjectId),
    /// `read-tree -m <old> <new>`: move from `old` (what the index and work
    /// tree are based on) to `new`, carrying local changes forward
    /// following the "Two Tree Merge" table of git-read-tree(1).
    TwoWay {
        /// The tree the current index is derived from (`HEAD`).
        old: ObjectId,
        /// The tree to move to.
        new: ObjectId,
    },
    /// `read-tree -m <base>... <head> <remote>`: the "3-Way Merge" of
    /// git-read-tree(1) with the trivial-merge rules of
    /// Documentation/technical/trivial-merge.adoc; paths that do not
    /// merge trivially stay as conflict stages 1-3.
    ThreeWay {
        /// The common ancestors (one or more).
        bases: Vec<ObjectId>,
        head: ObjectId,
        remote: ObjectId,
    },
}

/// The work tree the merge is checked against and written to.
#[derive(Clone, Copy, Debug)]
pub struct Worktree<'a> {
    /// Top of the work tree.
    pub root: &'a Path,
    /// Compares index entries with their files; its options give
    /// `core.symlinks` for writing.
    pub checker: &'a Checker,
    /// Receives the warnings about files and directories that could not
    /// be removed and stay (git only warns about them).
    pub sink: &'a ferabido_progress::callback::Sink,
}

/// How to merge (the `read-tree` switches).
#[derive(Debug, Default)]
pub struct Options<'a> {
    /// `--reset`: unmerged entries are dropped, and with `update` local
    /// changes and untracked files are overwritten instead of refusing.
    /// (Two-way entries that match neither tree are still refused.)
    pub reset: bool,
    /// The target is a merge result written as it is: with
    /// `core.ignoreCase` a file replacing a directory of another case does
    /// not take the index entries of that directory with it (the files
    /// leave the work tree, the entries stay).
    pub keep_folded_directory_entries: bool,
    /// Accept an index with conflicts without `reset`: every conflicted
    /// path takes the new tree's version (or goes away), overwriting its
    /// work tree file, while the other paths keep their checks
    /// (`reset --merge`, `merge --abort`; git-reset(1), DISCUSSION).
    pub discard_unmerged: bool,
    /// `-u`: plan work tree updates and refuse to overwrite untracked files.
    pub update: bool,
    /// `-i`: do not compare the index with the work tree at all.
    pub index_only: bool,
    /// Collect every problem instead of stopping at the first (porcelain
    /// commands, which print them grouped).
    pub show_all_errors: bool,
    /// The index has no entries and no file (`git clone`, a first checkout):
    /// two-way case 3 then takes the new tree.
    pub initial_checkout: bool,
    /// `--aggressive`: a three-way merge also resolves removals on one or
    /// both sides and identical additions.
    pub aggressive: bool,
    /// `core.protectNTFS`, `core.protectHFS`.
    pub paths: PathOptions,
    /// Ignored files that may be overwritten or removed (git uses the
    /// standard excludes whenever the work tree is updated).
    pub excludes: Option<&'a mut Excludes>,
    /// `--recurse-submodules`: active submodules are checked and moved
    /// along with their gitlinks (with `update`).
    pub submodules: Option<&'a dyn Submodules>,
    /// The sparse checkout patterns (`core.sparseCheckout`). With
    /// `update` the skip-worktree bits of the new index follow them: paths
    /// leaving the checkout are removed from the work tree (when up to
    /// date), paths entering it are written. Without `update` only new
    /// entries get their bit from the patterns. See [`SparseWarnings`].
    pub sparse: Option<&'a Sparse>,
    /// Paths (sorted) that stay in the work tree whatever the sparse
    /// patterns say: the conflicts of a merge result.
    pub visible: &'a [Vec<u8>],
    /// Directories (sorted, with trailing slash) that the index file held
    /// as sparse directory entries (`index.sparse`): where the new tree
    /// has a file, their entries give way to it without a word.
    pub sparse_dirs: &'a [Vec<u8>],
}

/// Why a path was left as it is despite the sparse patterns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SparseWarning {
    /// Outside the patterns, but its file has local changes.
    NotUptodate,
    /// It has conflicts, so the patterns cannot be applied to it.
    Unmerged,
    /// Entering the checkout, but a file was already there.
    AlreadyPresent,
}

/// The paths a sparse checkout update could not bring in line with the
/// patterns. These are warnings: the update still succeeds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SparseWarnings {
    items: Vec<(SparseWarning, Vec<u8>)>,
}

impl SparseWarnings {
    /// Whether there is nothing to report.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Every warning with its path, in the order found.
    pub fn items(&self) -> &[(SparseWarning, Vec<u8>)] {
        &self.items
    }

    /// Records a warning.
    pub fn push(&mut self, w: SparseWarning, path: Vec<u8>) {
        self.items.push((w, path));
    }

    /// `read-tree` style: one line per path (print each after `error: `;
    /// the command still succeeds).
    pub fn plumbing_messages(&self) -> Vec<String> {
        self.items
            .iter()
            .map(|(w, p)| {
                let p = lossy(p);
                match w {
                    SparseWarning::NotUptodate => msg::sparse_not_uptodate(&p),
                    SparseWarning::Unmerged => msg::sparse_unmerged(&p),
                    SparseWarning::AlreadyPresent => msg::sparse_already_present(&p),
                }
            })
            .collect()
    }

    /// Porcelain style: the complete text for stderr, one `warning: `
    /// block per kind followed by the hint to reapply; empty when there is
    /// nothing to report.
    pub fn porcelain_text(&self) -> String {
        let mut kinds: Vec<SparseWarning> = self.items.iter().map(|(w, _)| *w).collect();
        kinds.sort();
        kinds.dedup();
        let mut out = String::new();
        for kind in &kinds {
            out.push_str("warning: ");
            out.push_str(match kind {
                SparseWarning::NotUptodate => msg::SPARSE_NOT_UPTODATE,
                SparseWarning::Unmerged => msg::SPARSE_UNMERGED,
                SparseWarning::AlreadyPresent => msg::SPARSE_ALREADY_PRESENT,
            });
            for (w, p) in &self.items {
                if w == kind {
                    out.push('\t');
                    out.push_str(&lossy(p));
                    out.push('\n');
                }
            }
            out.push('\n');
        }
        if !kinds.is_empty() {
            out.push_str(msg::SPARSE_AFTER_FIXING);
            out.push('\n');
        }
        out
    }
}

/// Why the merge would lose local work. Ordered as git groups them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Problem {
    /// A tree path that may not be checked out (`.git`, a reserved device
    /// name on Windows, ...). Git reports every such path as it finds it,
    /// before the other problems.
    InvalidPath,
    /// The index entry matches neither tree (or a staged removal).
    WouldOverwrite,
    /// The work tree file differs from its index entry.
    NotUptodateFile,
    /// A directory to be replaced holds untracked files.
    NotUptodateDir,
    /// An untracked file is in the way of a new entry.
    UntrackedOverwritten,
    /// An untracked file stands where a file of the old tree goes away.
    UntrackedRemoved,
    /// An active submodule cannot be moved (`--recurse-submodules`).
    SubmoduleUpdate,
    /// The directory the command was started in would be removed.
    CwdRemoved,
}

/// Which porcelain command's wording to use for [`Rejection::porcelain_messages`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Porcelain {
    /// `checkout`, `switch`.
    Checkout,
    /// `merge`.
    Merge,
}

/// The problems that made the merge refuse, in the order found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rejection {
    problems: Vec<(Problem, Vec<u8>)>,
}

impl Rejection {
    /// Every problem with its path.
    pub fn problems(&self) -> &[(Problem, Vec<u8>)] {
        &self.problems
    }

    /// The same problems with `prefix` in front of every path (a merge
    /// run inside a submodule reports paths as the superproject sees them).
    #[must_use]
    pub fn with_prefix(&self, prefix: &[u8]) -> Rejection {
        let problems = self
            .problems
            .iter()
            .map(|(p, path)| {
                let mut full = prefix.to_vec();
                full.extend_from_slice(path);
                (*p, full)
            })
            .collect();
        Rejection { problems }
    }

    /// `read-tree` style: one message per problem (print each after
    /// `error: `; read-tree stops at the first, exit code 128).
    pub fn plumbing_messages(&self) -> Vec<String> {
        self.problems
            .iter()
            .map(|(p, path)| {
                let path = lossy(path);
                match p {
                    Problem::InvalidPath => msg::invalid_path(&path),
                    Problem::WouldOverwrite => msg::would_overwrite(&path),
                    Problem::NotUptodateFile => msg::not_uptodate_file(&path),
                    Problem::NotUptodateDir => msg::not_uptodate_dir(&path),
                    Problem::UntrackedOverwritten => msg::untracked_overwritten(&path),
                    Problem::UntrackedRemoved => msg::untracked_removed(&path),
                    Problem::SubmoduleUpdate => msg::submodule_new_head(&path),
                    Problem::CwdRemoved => msg::cwd_removed(&path),
                }
            })
            .collect()
    }

    /// Porcelain style: one block per kind of problem, each listing its
    /// paths (print each after `error: `, then [`msg::ABORTING`]).
    pub fn porcelain_messages(&self, cmd: Porcelain) -> Vec<String> {
        let mut kinds: Vec<Problem> = self.problems.iter().map(|(p, _)| *p).collect();
        kinds.sort();
        kinds.dedup();
        let mut out: Vec<String> = self
            .problems
            .iter()
            .filter(|(p, _)| *p == Problem::InvalidPath)
            .map(|(_, path)| msg::invalid_path(&lossy(path)))
            .collect();
        kinds.retain(|k| *k != Problem::InvalidPath);
        out.extend(kinds.into_iter().map(|kind| {
            let (head, tail) = match (kind, cmd) {
                (Problem::InvalidPath, _) => unreachable!(),
                (Problem::WouldOverwrite | Problem::NotUptodateFile, Porcelain::Checkout) => {
                    msg::CHECKOUT_LOCAL_CHANGES
                }
                (Problem::WouldOverwrite | Problem::NotUptodateFile, Porcelain::Merge) => {
                    msg::MERGE_LOCAL_CHANGES
                }
                (Problem::NotUptodateDir, _) => msg::DIRS_WITH_UNTRACKED,
                (Problem::UntrackedOverwritten, Porcelain::Checkout) => {
                    msg::CHECKOUT_UNTRACKED_OVERWRITTEN
                }
                (Problem::UntrackedOverwritten, Porcelain::Merge) => {
                    msg::MERGE_UNTRACKED_OVERWRITTEN
                }
                (Problem::UntrackedRemoved, Porcelain::Checkout) => msg::CHECKOUT_UNTRACKED_REMOVED,
                (Problem::UntrackedRemoved, Porcelain::Merge) => msg::MERGE_UNTRACKED_REMOVED,
                (Problem::SubmoduleUpdate, _) => msg::CANNOT_UPDATE_SUBMODULE,
                (Problem::CwdRemoved, _) => msg::CWD_IN_THE_WAY,
            };
            let mut s = head.to_string();
            for (p, path) in &self.problems {
                if *p == kind {
                    s.push('\t');
                    s.push_str(&lossy(path));
                    s.push('\n');
                }
            }
            s.push_str(tail);
            s
        }));
        out
    }

    /// Whether the porcelain commands print `Aborting` after the messages:
    /// not when only invalid paths were found.
    pub fn aborts(&self) -> bool {
        self.problems
            .iter()
            .any(|(p, _)| *p != Problem::InvalidPath)
    }
}

/// The result of [`plan`]: the new index (new entries without stat data)
/// and the work tree changes that [`Plan::apply`] makes.
#[derive(Clone, Debug)]
pub struct Plan {
    index: Index,
    remove: Vec<(Vec<u8>, bool)>,
    update: Vec<Arc<[u8]>>,
    /// Submodules to move ([`Options::submodules`]).
    moves: Vec<Move>,
    warnings: SparseWarnings,
    collisions: bool,
}

/// What [`Plan::apply`] did.
#[derive(Debug)]
pub struct Applied {
    /// The new index with fresh stat data for the written entries.
    pub index: Index,
    /// Messages (without `error: `) for entries that could not be written
    /// or removed; git reports these and fails with exit code 128 after
    /// writing the index.
    pub errors: Vec<String>,
    /// Paths left despite the sparse patterns (see [`Options::sparse`]).
    pub sparse_warnings: SparseWarnings,
    /// With [`Plan::detect_collisions`]: entries whose file already existed
    /// when they were written (another entry wrote the same file, as on a
    /// case-insensitive file system), in index order.
    pub collided: Vec<Vec<u8>>,
}

impl Plan {
    /// Paths left despite the sparse patterns.
    pub fn sparse_warnings(&self) -> &SparseWarnings {
        &self.warnings
    }

    /// The merged index (stat data of new entries not yet filled in).
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// The merged index, for callers that do not update the work tree.
    pub fn into_index(self) -> Index {
        self.index
    }

    /// Treats a file found where an entry is about to be written as a
    /// collision ([`Applied::collided`]): for an initial checkout into an
    /// empty work tree (`clone`), where nothing can be there before.
    #[must_use]
    pub fn detect_collisions(mut self) -> Plan {
        self.collisions = true;
        self
    }

    /// Paths whose work tree files will be written, in index order.
    pub fn updates(&self) -> &[Arc<[u8]>] {
        &self.update
    }

    /// Paths whose work tree files will be removed, in index order.
    pub fn removals(&self) -> impl Iterator<Item = &[u8]> {
        self.remove.iter().map(|(p, _)| p.as_slice())
    }

    /// Carries out the work tree changes: first every removal (pruning
    /// directories that become empty), then every update, in index order.
    /// Written entries get the `lstat` data of their new files.
    pub fn apply(self, odb: &dyn Objects, wt: &Worktree<'_>, filter: &dyn Filter) -> Applied {
        self.apply_with_progress(odb, wt, filter, &ferabido_progress::Meters::hidden())
    }

    /// Whether the plan moves submodules (then [`Plan::apply_submodules`]
    /// carries it out).
    pub fn moves_submodules(&self) -> bool {
        !self.moves.is_empty()
    }

    /// [`Plan::apply_with_progress`] that also moves the submodules found
    /// while planning with [`Options::submodules`]: removed ones after the
    /// files are removed and before any file is written, added and changed
    /// ones after all files are written. `force` is the merge's `reset`.
    pub fn apply_submodules(
        mut self,
        odb: &dyn Objects,
        wt: &Worktree<'_>,
        filter: &dyn Filter,
        progress: &ferabido_progress::Meters,
        submodules: &dyn Submodules,
        force: bool,
    ) -> Applied {
        let moves = std::mem::take(&mut self.moves);
        let mut errors = Vec::new();
        let (gone, stay): (Vec<Move>, Vec<Move>) = moves.into_iter().partition(|m| m.new.is_none());
        let remove = std::mem::take(&mut self.remove);
        let mut remover = checkout::Remover::new(wt.root);
        for (path, gitlink) in &remove {
            if let Err(e) = remover.remove(path, *gitlink, wt.sink) {
                errors.push(msg::unable_to_unlink(&lossy(path), &checkout::strerror(&e)));
            }
        }
        remover.finish();
        for m in &gone {
            match submodules.update(&m.path, m.old.as_ref(), None, force) {
                // The emptied directory goes, unless a file takes its place.
                Ok(()) if !self.update.iter().any(|p| **p == *m.path) => {
                    if let Err(e) = checkout::remove_entry(wt.root, &m.path, true, wt.sink) {
                        errors.push(msg::unable_to_unlink(
                            &lossy(&m.path),
                            &checkout::strerror(&e),
                        ));
                    }
                }
                Ok(()) => {}
                Err(e) => errors.push(e),
            }
        }
        let mut applied = self.apply_with_progress(odb, wt, filter, progress);
        errors.append(&mut applied.errors);
        for m in &stay {
            if let Err(e) = submodules.update(&m.path, m.old.as_ref(), m.new.as_ref(), force) {
                errors.push(e);
            }
        }
        applied.errors = errors;
        applied
    }

    /// [`Plan::apply`] with git's delayed `Updating files` meter drawn to
    /// `progress` (hidden: no meter).
    pub fn apply_with_progress(
        self,
        odb: &dyn Objects,
        wt: &Worktree<'_>,
        filter: &dyn Filter,
        progress: &ferabido_progress::Meters,
    ) -> Applied {
        let Plan {
            mut index,
            remove,
            update,
            moves: _,
            warnings,
            collisions,
        } = self;
        let mut meter = progress.is_shown().then(|| {
            ferabido_progress::Progress::start_delayed(
                msg::PROGRESS_UPDATING_FILES,
                (remove.len() + update.len()) as u64,
                progress,
            )
        });
        let mut done = 0u64;
        let mut tick = |meter: &mut Option<ferabido_progress::Progress>| {
            done += 1;
            if let Some(m) = meter {
                m.set(done);
            }
        };
        let mut errors = Vec::new();
        let mut remover = checkout::Remover::new(wt.root);
        for (path, gitlink) in &remove {
            tick(&mut meter);
            if let Err(e) = remover.remove(path, *gitlink, wt.sink) {
                errors.push(msg::unable_to_unlink(&lossy(path), &checkout::strerror(&e)));
            }
        }
        remover.finish();
        let symlinks = wt.checker.options().symlinks;
        // A partial clone fetches the missing blobs in one batch.
        if odb.prefetches() {
            let wanted: Vec<ObjectId> = update
                .iter()
                .filter_map(|path| index.position(path, Stage::MERGED).ok())
                .map(|pos| &index.entries()[pos])
                .filter(|e| !e.mode.is_gitlink())
                .map(|e| e.id)
                .collect();
            odb.prefetch(&wanted);
        }
        let mut delayed = 0u64;
        let mut collided = Vec::new();
        let mut parallel = ParallelCheckout::new(filter.parallel_config(), wt.root, odb)
            .detect_existing(collisions);
        // Without parallel checkout the files are written in order on
        // another thread while the next blobs are read and converted.
        // A collision is noticed by the writer: the file it creates was
        // there already.
        let writer_jobs = update.len() >= WRITER_MIN_JOBS
            && !parallel.enabled()
            && std::thread::available_parallelism().map_or(1, |n| n.get()) > 1;
        // Errors of the loop by job number, merged with the writer's below.
        let mut loop_errors: Vec<(usize, String)> = Vec::new();
        // What the writer did comes back to this thread, which takes it
        // in as it goes (into the index entries): nothing piles up.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<Written>();
        let take_written = |index: &mut Index,
                            collided: &mut Vec<usize>,
                            loop_errors: &mut Vec<(usize, String)>,
                            w: Written| match w {
            Written::Stat(pos, stat, found) => {
                if found {
                    collided.push(pos);
                }
                if let Some(e) = index.entry_mut(pos) {
                    if let Some(stat) = stat {
                        e.stat = stat;
                        wt.checker.note_clean(e);
                        wt.checker.note_uptodate(e);
                    }
                }
            }
            Written::Error(job, e) => loop_errors.push((job, e)),
        };
        let writer = Writer::default();
        std::thread::scope(|scope| {
            let tx = writer_jobs.then(|| {
                let (tx, rx) = std::sync::mpsc::sync_channel::<WriteJob<'_>>(WRITER_QUEUE);
                let writer = &writer;
                let root = wt.root;
                scope.spawn(move || {
                    for job in rx {
                        let result = checkout::write_entry_found(
                            root, job.path, &job.entry, &job.data, symlinks,
                        );
                        drop(job.data);
                        let w = match result {
                            Ok((meta, found)) => Written::Stat(
                                job.pos,
                                meta.map(|meta| stat_at(root, job.path, &meta)),
                                found && job.note_found,
                            ),
                            Err(e) => Written::Error(job.job, e.to_string()),
                        };
                        let _ = done_tx.send(w);
                        writer.done();
                    }
                    drop(done_tx);
                });
                tx
            });
            for (job, path) in update.iter().enumerate() {
                tick(&mut meter);
                while let Ok(w) = done_rx.try_recv() {
                    take_written(&mut index, &mut collided, &mut loop_errors, w);
                }
                let Ok(pos) = index.position(path, Stage::MERGED) else {
                    continue;
                };
                let entry = index.entries()[pos].clone();
                // Only a symbolic link needs to know what is there before
                // it is written; for the other entries the write tells.
                let present = if collisions && entry.mode.is_symlink() {
                    fs::symlink_metadata(join(wt.root, path)).ok()
                } else {
                    None
                };
                let existed = present.is_some();
                // A symlink that meets a directory of the same name in
                // another case leaves the directory alone (also without
                // `core.symlinks`, where it would be a plain file): the tree
                // below it is the user's data, the link is the loser.
                if entry.mode.is_symlink() {
                    if let Some(meta) = present.as_ref().filter(|m| m.is_dir()) {
                        collided.push(pos);
                        if let Some(e) = index.entry_mut(pos) {
                            e.stat = stat_at(wt.root, path, meta);
                        }
                        continue;
                    }
                }
                if let Some(mut reader) = checkout::big_blob_stream(odb, filter, &entry) {
                    // A streamed file goes after the ones queued before it.
                    writer.wait_idle();
                    let existed = collisions && fs::symlink_metadata(join(wt.root, path)).is_ok();
                    let res = checkout::write_file_from(wt.root, path, &entry, &mut reader);
                    if existed {
                        collided.push(pos);
                    }
                    match res {
                        Ok(meta) => {
                            if let Some(e) = index.entry_mut(pos) {
                                e.stat = stat_at(wt.root, path, &meta);
                                wt.checker.note_clean(e);
                                wt.checker.note_uptodate(e);
                            }
                        }
                        Err(e) => loop_errors.push((job, e.to_string())),
                    }
                    continue;
                }
                if parallel.enabled() {
                    match parallel.enqueue(pos, path, &entry, filter) {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(e) => {
                            loop_errors.push((job, e.to_string()));
                            continue;
                        }
                    }
                }
                if existed {
                    collided.push(pos);
                }
                // Noticed by the write (and pushed there) unless found above.
                let note_found = collisions && !existed && !entry.mode.is_gitlink();
                let data = if entry.mode.is_gitlink() {
                    Vec::new()
                } else {
                    match read_blob(odb, &entry.id) {
                        Ok(d) if entry.mode.is_file() => {
                            match filter.to_worktree_delayable(path, &entry.id, d) {
                                Some(d) => d,
                                None => {
                                    delayed += 1;
                                    continue;
                                }
                            }
                        }
                        Ok(d) => d,
                        Err(_) => {
                            loop_errors.push((
                                job,
                                msg::unable_to_read_sha1_of(&lossy(path), &entry.id.to_hex()),
                            ));
                            continue;
                        }
                    }
                };
                if let Some(tx) = &tx {
                    writer.queued();
                    let sent = tx.send(WriteJob {
                        job,
                        pos,
                        path,
                        entry,
                        data,
                        note_found,
                    });
                    if sent.is_err() {
                        writer.done();
                    }
                    continue;
                }
                match checkout::write_entry_found(wt.root, path, &entry, &data, symlinks) {
                    Ok((meta, found)) => {
                        if found && note_found {
                            collided.push(pos);
                        }
                        if let Some(meta) = meta
                            && let Some(e) = index.entry_mut(pos)
                        {
                            e.stat = stat_at(wt.root, path, &meta);
                            wt.checker.note_clean(e);
                            wt.checker.note_uptodate(e);
                        }
                    }
                    Err(e) => loop_errors.push((job, e.to_string())),
                }
            }
        });
        for w in done_rx.try_iter() {
            take_written(&mut index, &mut collided, &mut loop_errors, w);
        }
        loop_errors.sort_by_key(|(job, _)| *job);
        errors.extend(loop_errors.into_iter().map(|(_, e)| e));
        for o in parallel.run() {
            match o.result {
                Ok(meta) => {
                    if let Some(e) = index.entry_mut(o.key) {
                        e.stat = stat_at(wt.root, e.path(), &meta);
                        wt.checker.note_clean(e);
                        wt.checker.note_uptodate(e);
                    }
                }
                Err(e) => errors.push(e.to_string()),
            }
            if o.collided {
                collided.push(o.key);
            }
        }
        collided.sort_unstable();
        let collided = collided
            .into_iter()
            .map(|pos| index.entries()[pos].path().to_vec())
            .collect();
        // Like git, the work tree meter ends before the filters deliver
        // the delayed paths.
        if let Some(m) = meter {
            m.stop();
        }
        if delayed > 0 {
            let mut filtering = progress.is_shown().then(|| {
                ferabido_progress::Progress::start_delayed(
                    msg::PROGRESS_FILTERING,
                    delayed,
                    progress,
                )
            });
            let mut filtered = 0u64;
            let mut filtered_bytes = 0u64;
            if let Some(m) = &mut filtering {
                m.throughput(0);
            }
            let mut ready = |path: &[u8], data: Vec<u8>| {
                if let Some(m) = &mut filtering {
                    filtered += 1;
                    filtered_bytes += data.len() as u64;
                    m.throughput(filtered_bytes);
                    m.set(filtered);
                }
                let Ok(pos) = index.position(path, Stage::MERGED) else {
                    return;
                };
                let entry = index.entries()[pos].clone();
                match checkout::write_entry(wt.root, path, &entry, &data, symlinks) {
                    Ok(Some(meta)) => {
                        if let Some(e) = index.entry_mut(pos) {
                            e.stat = stat_at(wt.root, path, &meta);
                            wt.checker.note_clean(e);
                            wt.checker.note_uptodate(e);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => errors.push(e.to_string()),
                }
            };
            let missing = filter.finish_delayed(&mut ready);
            if let Some(m) = filtering {
                m.stop();
            }
            errors.extend(missing);
        }
        // Links made before their targets become the right kind now.
        ferabido_fs::finish_symlinks();
        Applied {
            index,
            errors,
            sparse_warnings: warnings,
            collided,
        }
    }
}

/// Merges `merge` into `index` and checks that no local change or
/// untracked file is lost. Without `wt` (a bare repository, or `-i`) the
/// work tree is neither checked nor updated.
///
/// # Errors
/// [`Error::Unmerged`] when the index has conflicts (unless `reset`),
/// [`Error::Rejected`] with the problems found (a tree path that may not
/// be checked out is [`Problem::InvalidPath`]), and object errors.
pub fn plan(
    odb: &dyn Objects,
    index: &Index,
    merge: &Merge,
    wt: Option<&Worktree<'_>>,
    opts: &mut Options<'_>,
) -> Result<Plan, Error> {
    if !opts.reset && !opts.discard_unmerged && index.has_conflicts() {
        return Err(Error::Unmerged);
    }
    // Sparse directory entries (gitformat-index(5)) that every tree has
    // as they are stay as they are; otherwise their files are merged one
    // by one.
    let (whole, rest) = split_sparse(odb, index, merge, opts.sparse, opts.visible)?;
    let index = rest.as_ref().unwrap_or(index);
    if let Merge::ThreeWay {
        bases,
        head,
        remote,
    } = merge
    {
        return three_way(odb, index, bases, head, remote, wt, opts);
    }
    // Where both trees of a two-way merge have the same subtree, each
    // index entry below it stays as it is and a path missing from the
    // index stays missing: the subtree need not be read. (Not for a first
    // checkout, which takes the tree's files, nor with conflicts or a
    // reset, which take the other ways.)
    let same = match merge {
        Merge::TwoWay { old, new }
            if !opts.initial_checkout
                && !opts.reset
                && !opts.discard_unmerged
                && !index.has_conflicts() =>
        {
            crate::objects::equal_subtrees(odb, old, new)
        }
        _ => Vec::new(),
    };
    let skip = |dir: &[u8]| {
        whole.binary_search_by(|e| e.path().cmp(dir)).is_ok()
            || same
                .binary_search_by(|(d, _)| d.as_slice().cmp(dir))
                .is_ok()
    };
    let (old, new) = match merge {
        Merge::OneWay(t) => (None, tree_files_skipping(odb, t, &skip)?),
        Merge::TwoWay { old, new } => (
            Some(tree_files_skipping(odb, old, &skip)?),
            tree_files_skipping(odb, new, &skip)?,
        ),
        Merge::ThreeWay { .. } => unreachable!("handled above"),
    };
    let wt = if opts.index_only { None } else { wt };
    let mut u = Unpacker {
        index,
        wt,
        opts,
        // The entries below subtrees both trees share are kept from the
        // index without being in `new`: room for whichever is more.
        result: Vec::with_capacity(new.len().max(index.len())),
        update: Vec::new(),
        remove: Vec::new(),
        removed: HashSet::new(),
        consumed: HashSet::new(),
        rejection: Rejection::default(),
        moves: Vec::new(),
        present: HashSet::new(),
        warnings: SparseWarnings::default(),
        names: None,
        real_dir: Vec::new(),
        absent_dir: Vec::new(),
    };
    let groups: Vec<&[Entry]> = index
        .entries()
        .chunk_by(|a, b| a.path() == b.path())
        .collect();
    let empty: Vec<TreeFile> = Vec::new();
    let old_list = old.as_ref().unwrap_or(&empty);
    let (mut gi, mut oi, mut ni) = (0, 0, 0);
    // A file refused where a tree has a directory.
    let mut failed_dir: Option<Vec<u8>> = None;
    loop {
        let heads = [
            groups.get(gi).map(|g| g[0].path()),
            old_list.get(oi).map(TreeFile::path),
            new.get(ni).map(TreeFile::path),
        ];
        let Some(path) = heads.iter().flatten().min().map(|p| p.to_vec()) else {
            break;
        };
        let group = take(&groups, &mut gi, |g| g[0].path(), &path);
        let h = take(old_list, &mut oi, TreeFile::path, &path).map(TreeFile::entry);
        let m = take(&new, &mut ni, TreeFile::path, &path).map(TreeFile::entry);
        let (h, m) = (h.as_ref(), m.as_ref());
        if m.is_some() && is_sparse_dir(u.opts.sparse_dirs, &path) {
            // Like git, a sparse directory entry of the index where the
            // new tree has a file gives way to it without a word (its
            // files are all outside the sparse checkout).
            for e in &index.entries()[index.dir_range(&path)] {
                u.consumed.insert(e.path().to_vec());
            }
        }
        let mut unmerged = false;
        let i = match group {
            Some(g) if !u.consumed.contains(&path) => {
                let stage0 = g.iter().find(|e| e.stage() == Stage::MERGED);
                if g.iter().any(|e| e.stage().is_conflict()) {
                    unmerged = true;
                    None
                } else {
                    stage0
                }
            }
            _ => None,
        };
        if failed_dir
            .as_ref()
            .is_some_and(|d| path.starts_with(d) && path.get(d.len()) == Some(&b'/'))
        {
            // Like git, a directory whose file side was refused is not
            // looked into (its entries report nothing more).
            continue;
        }
        let ok = if old.is_some() {
            u.two_way(&path, i, h, m, unmerged)?
        } else {
            u.one_way(&path, i, m, unmerged)?
        };
        if !ok && !u.opts.show_all_errors {
            break;
        }
        if !ok && (has_dir(old_list, &path) || has_dir(&new, &path)) {
            failed_dir = Some(path);
        }
    }
    // The trees are listed in the index now: their memory goes before the
    // index is built and its cache tree computed.
    drop((groups, old, new));
    if !u.rejection.problems.is_empty() {
        return Err(Error::Rejected(u.rejection));
    }
    u.apply_sparse()?;
    u.result.extend(whole);
    // The whole directories came last: in index order the entries are
    // merged in without a set (the sort is cheap, two runs).
    u.result
        .sort_by(|a, b| (a.path(), a.stage()).cmp(&(b.path(), b.stage())));
    let mut out = index.clone_empty();
    // Like git, a result of unpacking trees has no resolve undo records.
    out.clear_resolve_undo();
    out.set_cache_tree(None);
    let add = AddOptions {
        ok_to_replace: true,
        skip_df_check: false,
        skip_path_check: true,
        ..AddOptions::default()
    };
    // The untracked cache carries over; rebuilding entry by entry must
    // not invalidate it (the work tree tells it what changed).
    let untracked = out.take_untracked_cache();
    out.add_all(u.result, add)
        .map_err(|e| Error::Io(e.to_string()))?;
    out.set_untracked_cache(untracked);
    // A directory both trees have the same keeps its index entries, and
    // with them its cache tree node where that was valid for the tree.
    let reuse = |dir: &[u8], entries: &[Entry]| {
        let mut key = dir.to_vec();
        key.push(b'/');
        let i = same
            .binary_search_by(|(d, _)| d.as_slice().cmp(&key))
            .ok()?;
        let old = index.cache_tree()?.find(dir)?;
        (old.id() == Some(&same[i].1))
            .then(|| crate::cache_tree::reuse_node(old, entries, key.len()))
            .flatten()
    };
    let tree = crate::cache_tree::repair_cache_tree_reusing(&out, odb, &reuse);
    out.set_cache_tree(Some(tree));
    Ok(Plan {
        index: out,
        remove: u.remove,
        update: u.update,
        moves: u.moves,
        warnings: u.warnings,
        collisions: false,
    })
}

/// The sparse directory entries of `index` that stay whole while
/// unpacking `merge`, and the index to unpack instead of `index`
/// (`None`: `index` itself). The entries stay whole when each lies
/// outside the cone of `sparse` and the trees of a one- or two-way merge
/// leave them as they are or replace them by another tree (then the entry
/// names it): none of their files is in the work tree. The other entries
/// are expanded.
fn split_sparse(
    odb: &dyn Objects,
    index: &Index,
    merge: &Merge,
    sparse: Option<&Sparse>,
    visible: &[Vec<u8>],
) -> Result<(Vec<Entry>, Option<Index>), Error> {
    if !index.is_sparse() {
        return Ok((Vec::new(), None));
    }
    if !index.entries().iter().any(|e| e.mode.is_dir()) {
        return Ok((Vec::new(), None));
    }
    let dirs: Vec<&Entry> = index.entries().iter().filter(|e| e.mode.is_dir()).collect();
    let is_tree = |id: &ObjectId| matches!(odb.read_raw(id), Ok(Some(raw)) if raw.kind == ferabido_object::ObjectKind::Tree);
    let mut kept: Vec<Entry> = Vec::new();
    let mut expand: HashSet<Vec<u8>> = HashSet::new();
    for e in dirs {
        let dir = e.path().strip_suffix(b"/").unwrap_or(e.path());
        // Conflicts are written wherever they are.
        let outside = e.stage() == Stage::MERGED
            && !visible.iter().any(|v| v.starts_with(e.path()))
            && e.flags.skip_worktree
            && sparse.is_some_and(|s| {
                s.dir_match(dir) == Some(ferabido_worktree::sparse::DirMatch::Excluded)
            });
        // The directory the trees have at its path: the entry stays as it
        // is when they all agree with it, and names the new tree when the
        // new tree has another where the entry agrees with the old one
        // (all its files stay outside the checkout either way).
        let target = if !outside {
            None
        } else {
            match merge {
                Merge::OneWay(t) => crate::objects::tree_lookup(odb, t, dir).filter(&is_tree),
                Merge::TwoWay { old, new } => {
                    let o = crate::objects::tree_lookup(odb, old, dir);
                    let n = crate::objects::tree_lookup(odb, new, dir);
                    match (o, n) {
                        // The index already has the new tree, or has the old
                        // one and takes the new.
                        (_, Some(n)) if n == e.id => Some(n),
                        (Some(o), Some(n)) if o == e.id && is_tree(&n) => Some(n),
                        _ => None,
                    }
                }
                Merge::ThreeWay { .. } => None,
            }
        };
        match target {
            Some(id) => {
                let mut kept_entry = e.clone();
                kept_entry.id = id;
                kept.push(kept_entry);
            }
            None => {
                expand.insert(e.path().to_vec());
            }
        }
    }
    let mut rest = index.without_dir_entries(&|p| expand.contains(p));
    if !expand.is_empty() {
        let mut read = |id: &ObjectId| match odb.read_raw(id) {
            Ok(Some(raw)) if raw.kind == ferabido_object::ObjectKind::Tree => {
                Some(raw.data.to_vec())
            }
            _ => None,
        };
        rest.expand_sparse_where(&mut read, &|p| expand.contains(p))
            .map_err(|e| Error::Io(e.to_string()))?;
        rest.set_sparse_origin(None);
    }
    Ok((kept, Some(rest)))
}

/// Brings the skip-worktree bits of `index` and the work tree in line
/// with `sparse` without merging any tree (`git sparse-checkout
/// set`/`reapply`/`disable`): files leaving the checkout are removed when
/// up to date, files entering it are written. Conflicted and modified
/// paths stay and are reported in [`Plan::sparse_warnings`].
///
/// # Errors
/// Object and I/O errors.
pub fn reapply_sparse(
    odb: &dyn Objects,
    index: &Index,
    wt: &Worktree<'_>,
    sparse: &Sparse,
) -> Result<Plan, Error> {
    let mut opts = Options {
        update: true,
        sparse: Some(sparse),
        ..Options::default()
    };
    let mut u = Unpacker {
        index,
        wt: Some(wt),
        opts: &mut opts,
        result: index.entries().to_vec(),
        update: Vec::new(),
        remove: Vec::new(),
        removed: HashSet::new(),
        consumed: HashSet::new(),
        rejection: Rejection::default(),
        moves: Vec::new(),
        present: HashSet::new(),
        warnings: SparseWarnings::default(),
        names: None,
        real_dir: Vec::new(),
        absent_dir: Vec::new(),
    };
    u.apply_sparse()?;
    // Only skip-worktree bits change; the entries stay in place.
    let _ = odb;
    let mut out = index.clone();
    for (pos, r) in std::mem::take(&mut u.result).into_iter().enumerate() {
        if let Some(e) = out.entry_mut(pos) {
            e.flags.skip_worktree = r.flags.skip_worktree;
        }
    }
    Ok(Plan {
        index: out,
        remove: u.remove,
        update: u.update,
        moves: u.moves,
        warnings: u.warnings,
        collisions: false,
    })
}

/// See [`Merge::ThreeWay`].
fn three_way(
    odb: &dyn Objects,
    index: &Index,
    bases: &[ObjectId],
    head: &ObjectId,
    remote: &ObjectId,
    wt: Option<&Worktree<'_>>,
    opts: &mut Options<'_>,
) -> Result<Plan, Error> {
    let base_lists: Vec<Vec<Entry>> = bases
        .iter()
        .map(|b| tree_entries(odb, b))
        .collect::<Result<_, _>>()?;
    let head_list = tree_entries(odb, head)?;
    let remote_list = tree_entries(odb, remote)?;
    // Directories of the head and remote trees (for the D/F check of the
    // ALT cases).
    let dirs_of = |list: &[Entry]| -> HashSet<Vec<u8>> {
        let mut out = HashSet::new();
        for e in list {
            let p = e.path();
            for (i, &b) in p.iter().enumerate() {
                if b == b'/' {
                    out.insert(p[..i].to_vec());
                }
            }
        }
        out
    };
    let files_of =
        |list: &[Entry]| -> HashSet<Vec<u8>> { list.iter().map(|e| e.path().to_vec()).collect() };
    let (head_dirs, remote_dirs) = (dirs_of(&head_list), dirs_of(&remote_list));
    let (head_files, remote_files) = (files_of(&head_list), files_of(&remote_list));
    // `path` clashes with a directory or a leading file of `list`.
    let df = |path: &[u8], dirs: &HashSet<Vec<u8>>, files: &HashSet<Vec<u8>>| {
        dirs.contains(path)
            || path
                .iter()
                .enumerate()
                .any(|(i, &b)| b == b'/' && files.contains(&path[..i]))
    };
    let wt = if opts.index_only { None } else { wt };
    let mut u = Unpacker {
        index,
        wt,
        opts,
        result: Vec::with_capacity(index.len()),
        update: Vec::new(),
        remove: Vec::new(),
        removed: HashSet::new(),
        consumed: HashSet::new(),
        rejection: Rejection::default(),
        moves: Vec::new(),
        present: HashSet::new(),
        warnings: SparseWarnings::default(),
        names: None,
        real_dir: Vec::new(),
        absent_dir: Vec::new(),
    };
    let groups: Vec<&[Entry]> = index
        .entries()
        .chunk_by(|a, b| a.path() == b.path())
        .collect();
    let mut gi = 0;
    let mut bi = vec![0; base_lists.len()];
    let (mut hi, mut ri) = (0, 0);
    loop {
        let mut heads: Vec<&[u8]> = Vec::new();
        heads.extend(groups.get(gi).map(|g| g[0].path()));
        for (k, l) in base_lists.iter().enumerate() {
            heads.extend(l.get(bi[k]).map(Entry::path));
        }
        heads.extend(head_list.get(hi).map(Entry::path));
        heads.extend(remote_list.get(ri).map(Entry::path));
        let Some(path) = heads.into_iter().min().map(<[u8]>::to_vec) else {
            break;
        };
        let group = take(&groups, &mut gi, |g| g[0].path(), &path);
        let o: Vec<Option<&Entry>> = base_lists
            .iter()
            .enumerate()
            .map(|(k, l)| take(l, &mut bi[k], Entry::path, &path))
            .collect();
        let a = take(&head_list, &mut hi, Entry::path, &path);
        let b = take(&remote_list, &mut ri, Entry::path, &path);
        let i = group.and_then(|g| g.iter().find(|e| e.stage() == Stage::MERGED));
        let eq = |x: Option<&Entry>, y: Option<&Entry>| match (x, y) {
            (Some(x), Some(y)) => same(x, y),
            (None, None) => true,
            _ => false,
        };
        let any_empty = o.iter().any(Option::is_none);
        let all_empty = o.iter().all(Option::is_none);
        let first_base = o.iter().flatten().next().copied();
        let all_same = o.windows(2).all(|w| eq(w[0], w[1]));
        let any_is = |x: Option<&Entry>| x.is_some() && o.iter().any(|e| eq(*e, x));
        // The trivial result: Some(Some(e)) takes `e`, Some(None) removes
        // the path, None leaves the stages.
        let aggressive = u.opts.aggressive;
        let result: Option<Option<&Entry>> = match (a, b) {
            (None, None) if any_empty && all_empty => Some(None),
            (None, Some(b)) if any_empty && !df(&path, &head_dirs, &head_files) => Some(Some(b)),
            (Some(a), None) if any_empty && !df(&path, &remote_dirs, &remote_files) => {
                Some(Some(a))
            }
            (Some(a), Some(b)) if same(a, b) => Some(Some(a)),
            _ if all_empty => None,
            (None, None) if aggressive => Some(None),
            (None, Some(_)) if aggressive && all_same && any_is(b) => Some(None),
            (Some(_), None) if aggressive && all_same && any_is(a) => Some(None),
            (Some(_), Some(_)) if o.len() > 1 && any_is(a) && any_is(b) => None,
            (Some(a), Some(_)) if any_is(b) => Some(Some(a)),
            (Some(_), Some(b)) if any_is(a) => Some(Some(b)),
            _ => None,
        };
        // The index must match the head (or the trivial result).
        if let Some(i) = i {
            let matches_head = a.is_some_and(|a| same(i, a));
            let matches_result = matches!(result, Some(Some(r)) if same(i, r));
            if !matches_head && !matches_result {
                u.problem(Problem::WouldOverwrite, &path);
                if !u.opts.show_all_errors {
                    break;
                }
                continue;
            }
        }
        let ok = match result {
            Some(Some(r)) => match i {
                Some(i) if same(i, r) => {
                    u.keep(i);
                    true
                }
                Some(i) => u.merged(r, Some(i))?,
                None => {
                    if a.is_some_and(|a| same(a, r)) {
                        // Kept as it is in the head (no index entry).
                        u.result.push(r.clone());
                        true
                    } else {
                        u.merged(r, None)?
                    }
                }
            },
            Some(None) => match i {
                Some(i) => u.deleted(i),
                None => true,
            },
            None => {
                let ok = i.is_none_or(|i| u.verify_uptodate(i, false));
                for (stage, e) in [
                    (Stage::BASE, first_base),
                    (Stage::OURS, a),
                    (Stage::THEIRS, b),
                ] {
                    if let Some(e) = e {
                        u.result
                            .push(Entry::new(e.path().to_vec(), stage, e.mode, e.id));
                    }
                }
                ok
            }
        };
        if !ok && !u.opts.show_all_errors {
            break;
        }
    }
    if !u.rejection.problems.is_empty() {
        return Err(Error::Rejected(u.rejection));
    }
    u.apply_sparse()?;
    let mut out = index.clone_empty();
    // Like git, a result of unpacking trees has no resolve undo records.
    out.clear_resolve_undo();
    out.set_cache_tree(None);
    let add = AddOptions {
        ok_to_replace: true,
        skip_df_check: true,
        skip_path_check: true,
        ..AddOptions::default()
    };
    // The untracked cache carries over; rebuilding entry by entry must
    // not invalidate it (the work tree tells it what changed).
    let untracked = out.take_untracked_cache();
    out.add_all(u.result, add)
        .map_err(|e| Error::Io(e.to_string()))?;
    out.set_untracked_cache(untracked);
    if !out.has_conflicts() {
        let tree = repair_cache_tree(&out, odb);
        out.set_cache_tree(Some(tree));
    }
    Ok(Plan {
        index: out,
        remove: u.remove,
        update: u.update,
        moves: u.moves,
        warnings: u.warnings,
        collisions: false,
    })
}

/// The item of `list` at `*pos` if its key is `path` (advancing `pos`).
fn take<'l, T>(
    list: &'l [T],
    pos: &mut usize,
    key: impl Fn(&T) -> &[u8],
    path: &[u8],
) -> Option<&'l T> {
    let item = list.get(*pos).filter(|x| key(x) == path)?;
    *pos += 1;
    Some(item)
}

/// Whether `dir` is one of the sparse directories `dirs`.
fn is_sparse_dir(dirs: &[Vec<u8>], dir: &[u8]) -> bool {
    !dirs.is_empty() && {
        let mut d = dir.to_vec();
        d.push(b'/');
        dirs.binary_search(&d).is_ok()
    }
}

/// Whether the sorted `list` has entries below the directory `dir`.
fn has_dir(list: &[TreeFile], dir: &[u8]) -> bool {
    let start = list.partition_point(|e| e.path() <= dir);
    list[start..]
        .iter()
        .take_while(|e| e.path().starts_with(dir))
        .any(|e| e.path().get(dir.len()) == Some(&b'/'))
}

fn same(a: &Entry, b: &Entry) -> bool {
    a.mode == b.mode && a.id == b.id
}

struct Unpacker<'u, 'o, 'w> {
    index: &'u Index,
    wt: Option<&'u Worktree<'w>>,
    opts: &'u mut Options<'o>,
    result: Vec<Entry>,
    update: Vec<Arc<[u8]>>,
    remove: Vec<(Vec<u8>, bool)>,
    /// Index paths removed so far (a file there may give way to a directory).
    removed: HashSet<Vec<u8>>,
    /// Index paths already handled while clearing a directory.
    consumed: HashSet<Vec<u8>>,
    rejection: Rejection,
    /// Submodules to move.
    moves: Vec<Move>,
    /// New entries whose path already has a file (sparse checkout: decided
    /// after the merge, see [`Unpacker::apply_sparse`]).
    present: HashSet<Vec<u8>>,
    warnings: SparseWarnings,
    /// The index paths by folded name (`core.ignoreCase`), built on first use.
    names: Option<NameHash>,
    /// The directory [`Unpacker::verify_absent`] last found to be one,
    /// with all its leading directories (no trailing `/`; empty: none yet).
    real_dir: Vec<u8>,
    /// The leading directory [`Unpacker::verify_absent`] last found
    /// missing, below directories that are there (empty: none yet).
    absent_dir: Vec<u8>,
}

impl<'o> Unpacker<'_, 'o, '_> {
    /// Records a problem; returns false.
    fn problem(&mut self, p: Problem, path: &[u8]) -> bool {
        if !self
            .rejection
            .problems
            .iter()
            .any(|(q, x)| *q == p && x == path)
        {
            self.rejection.problems.push((p, path.to_vec()));
        }
        false
    }

    /// With `core.ignoreCase`: the index has `path` in some case, so the
    /// file found at `path` is a tracked file under another spelling.
    fn tracked_icase(&mut self, path: &[u8]) -> bool {
        if !self.opts.paths.ignore_case {
            return false;
        }
        let index = self.index;
        self.names
            .get_or_insert_with(|| NameHash::new(index))
            .has_file(path)
    }

    /// With `core.ignoreCase`: the file found at `path` is a tracked file
    /// under another spelling, that is, the index has `path` in some case
    /// and that entry's stat data is the file's (on a file system that
    /// keeps both spellings apart, the other file is not the tracked one).
    fn same_file_icase(&mut self, path: &[u8], meta: &fs::Metadata) -> bool {
        if !self.tracked_icase(path) {
            return false;
        }
        let (Some(wt), Some(names)) = (self.wt, self.names.as_ref()) else {
            return false;
        };
        names.spellings(path).any(|spelled| {
            self.index
                .get(spelled, Stage::MERGED)
                .is_some_and(|e| matches!(wt.checker.check_with(e, meta), Ok(Status::Unchanged)))
        })
    }

    fn checks_worktree(&self) -> bool {
        self.wt.is_some() && !self.opts.reset
    }

    /// The submodule hooks when the gitlink at `path` is an active
    /// submodule whose work tree is updated.
    fn submodule(&self, path: &[u8]) -> Option<&'o dyn Submodules> {
        let s = self.opts.submodules?;
        (self.opts.update && self.wt.is_some() && s.active(path)).then_some(s)
    }

    /// Checks moving the active submodule at `path` from `old` to `new`
    /// (unless `check` is false) and records the move; false (and a
    /// problem) when it cannot move.
    fn move_submodule(
        &mut self,
        s: &dyn Submodules,
        path: &[u8],
        old: Option<&ObjectId>,
        new: Option<&ObjectId>,
        check: bool,
    ) -> bool {
        // Nothing to check for a submodule that appears or stays.
        if check && old.is_some() && old != new && !s.check(path, old, new, self.opts.reset) {
            return self.problem(Problem::SubmoduleUpdate, path);
        }
        self.moves.push(Move {
            path: path.to_vec(),
            old: old.copied(),
            new: new.copied(),
        });
        true
    }

    fn one_way(
        &mut self,
        path: &[u8],
        i: Option<&Entry>,
        t: Option<&Entry>,
        unmerged: bool,
    ) -> Result<bool, Error> {
        if unmerged {
            return self.discard_conflict(path, t);
        }
        match (i, t) {
            (None, None) => {
                if unmerged && self.opts.update && self.wt.is_some() {
                    self.remove.push((path.to_vec(), false));
                }
                Ok(true)
            }
            (Some(i), None) => Ok(self.deleted(i)),
            (Some(i), Some(t)) if same(i, t) => {
                let mut update = false;
                if self.opts.reset && self.opts.update {
                    if let Some(wt) = self.wt {
                        let st = wt.checker.check(i).map_err(|e| Error::Io(e.to_string()))?;
                        update = st != Status::Unchanged && !i.mode.is_gitlink();
                    }
                }
                self.keep(i);
                if update {
                    self.update.push(i.shared_path());
                }
                if self.opts.reset && i.mode.is_gitlink() {
                    if let Some(s) = self.submodule(path) {
                        // A forced checkout also resets the submodule.
                        return Ok(self.move_submodule(s, path, Some(&i.id), Some(&i.id), false));
                    }
                }
                Ok(true)
            }
            (i, Some(t)) => self.merged(t, i),
        }
    }

    fn two_way(
        &mut self,
        path: &[u8],
        i: Option<&Entry>,
        h: Option<&Entry>,
        m: Option<&Entry>,
        unmerged: bool,
    ) -> Result<bool, Error> {
        if unmerged {
            // Only with `reset` or `discard_unmerged`: the conflict is
            // discarded for the new tree.
            return self.discard_conflict(path, m);
        }
        let Some(i) = i else {
            return match (h, m) {
                // Gone from the index already: nothing untracked may be
                // lost where the old tree's file goes away.
                (Some(h), None) if !h.mode.is_gitlink() => self.verify_absent_removed(path),
                (_, None) => Ok(true),
                (Some(h), Some(m)) if !self.opts.initial_checkout => {
                    if same(h, m) {
                        Ok(true)
                    } else {
                        Ok(self.problem(Problem::WouldOverwrite, path))
                    }
                }
                (_, Some(m)) => self.merged(m, None),
            };
        };
        let hm_same = match (h, m) {
            (None, None) => true,
            (Some(h), Some(m)) => same(h, m),
            _ => false,
        };
        if hm_same || m.is_some_and(|m| same(i, m)) {
            self.keep(i);
            return Ok(true);
        }
        if h.is_some_and(|h| same(i, h)) {
            return match m {
                None => Ok(self.deleted(i)),
                Some(m) => self.merged(m, Some(i)),
            };
        }
        Ok(self.problem(Problem::WouldOverwrite, path))
    }

    /// A conflicted path takes `t` (or goes away); its work tree file is
    /// overwritten without checks.
    fn discard_conflict(&mut self, path: &[u8], t: Option<&Entry>) -> Result<bool, Error> {
        let update = self.opts.update && self.wt.is_some();
        match t {
            Some(t) => {
                if !verify_checkout_path(t.path(), t.mode, self.opts.paths) {
                    return Ok(self.problem(Problem::InvalidPath, t.path()));
                }
                self.result.push(t.clone());
                if update {
                    self.update.push(Arc::from(path));
                }
            }
            None => {
                if update {
                    self.remove.push((path.to_vec(), false));
                }
            }
        }
        Ok(true)
    }

    fn keep(&mut self, i: &Entry) {
        self.result.push(i.clone());
    }

    /// The index entry `i` goes away.
    fn deleted(&mut self, i: &Entry) -> bool {
        if !self.verify_uptodate(i, true) {
            return false;
        }
        self.removed.insert(i.path().to_vec());
        if i.mode.is_gitlink() {
            if let Some(s) = self.submodule(i.path()) {
                return self.move_submodule(s, i.path(), Some(&i.id), None, true);
            }
        }
        if self.opts.update && self.wt.is_some() {
            self.remove.push((i.path().to_vec(), i.mode.is_gitlink()));
        }
        true
    }

    /// The tree entry `t` replaces `old` (or is new).
    fn merged(&mut self, t: &Entry, old: Option<&Entry>) -> Result<bool, Error> {
        let mut ok = match old {
            Some(old) => self.verify_uptodate(old, false),
            None if self.file_in_the_way(t.path()) => {
                // Whether it matters depends on the sparse patterns.
                self.present.insert(t.path().to_vec());
                true
            }
            None => self.verify_absent(t.path(), t.mode.is_gitlink())?,
        };
        // A submodule that moves to another commit: its staged changes
        // count as local changes (and the move is checked all the same).
        if let Some(old) = old.filter(|o| o.mode.is_gitlink() && t.mode.is_gitlink()) {
            if self.checks_worktree() {
                if let Some(s) = self.submodule(old.path()) {
                    if !s.index_clean(old.path()) {
                        ok = self.problem(Problem::NotUptodateFile, old.path());
                        let _ = self.move_submodule(s, t.path(), Some(&old.id), Some(&t.id), true);
                    }
                }
            }
        }
        if !ok {
            return Ok(false);
        }
        if !verify_checkout_path(t.path(), t.mode, self.opts.paths) {
            return Ok(self.problem(Problem::InvalidPath, t.path()));
        }
        let old_sub = old.filter(|o| o.mode.is_gitlink()).map(|o| o.id);
        let new_sub = t.mode.is_gitlink().then_some(t.id);
        if old_sub.is_some() || new_sub.is_some() {
            if let Some(s) = self.submodule(t.path()) {
                // Like git, a submodule replaced by a file is not checked.
                let check = new_sub.is_some();
                if !self.move_submodule(s, t.path(), old_sub.as_ref(), new_sub.as_ref(), check) {
                    return Ok(false);
                }
            }
        }
        self.result.push(t.clone());
        if self.opts.update && self.wt.is_some() {
            self.update.push(t.shared_path());
        }
        Ok(true)
    }

    /// The work tree file of `e` holds nothing that `e` does not; `removing`
    /// when `e` goes away (rather than being replaced by another file).
    fn verify_uptodate(&mut self, e: &Entry, removing: bool) -> bool {
        if !self.checks_worktree() || e.mode.is_gitlink() {
            return true;
        }
        let Some(wt) = self.wt else {
            return true;
        };
        // An assume-unchanged entry that has to change is checked for real:
        // its local changes must not be lost either. So is a skip-worktree
        // entry whose file is there after all.
        let status = if e.flags.assume_valid || e.flags.skip_worktree {
            match wt.checker.lstat(e.path()) {
                Ok(Some(meta)) => wt.checker.check_with(e, &meta),
                Ok(None) if e.flags.skip_worktree => Ok(Status::Unchanged),
                Ok(None) => Ok(Status::Deleted),
                Err(err) => Err(err),
            }
        } else {
            wt.checker.check(e)
        };
        match status {
            // Like git's plumbing, only the cached stat data counts: a file
            // touched but unchanged is "not uptodate" until the index is
            // refreshed (porcelain refreshes before merging).
            Ok(Status::Modified | Status::TypeChanged | Status::StatOnly) => {
                self.problem(Problem::NotUptodateFile, e.path())
            }
            Ok(Status::Deleted) if !e.flags.skip_worktree => {
                // A directory where the file was, or a file where one of
                // its leading directories was, is a change too. A
                // directory with untracked files in it that is to go away
                // is reported as such (with `update`).
                match fs::symlink_metadata(join(wt.root, e.path())) {
                    Ok(m) if m.is_dir() => {
                        if removing && self.opts.update && self.has_untracked(e.path()) {
                            self.problem(Problem::NotUptodateDir, e.path())
                        } else {
                            self.problem(Problem::NotUptodateFile, e.path())
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => {
                        self.problem(Problem::NotUptodateFile, e.path())
                    }
                    // Windows reports a file in the place of a leading
                    // directory as "not found".
                    Err(err)
                        if cfg!(windows)
                            && err.kind() == std::io::ErrorKind::NotFound
                            && leading_file(wt.root, e.path()) =>
                    {
                        self.problem(Problem::NotUptodateFile, e.path())
                    }
                    _ => true,
                }
            }
            _ => true,
        }
    }

    /// Sparse checkout with work tree checks: an untracked file (not a
    /// directory) stands at `path`.
    fn file_in_the_way(&self, path: &[u8]) -> bool {
        if self.opts.sparse.is_none() || !self.opts.update || !self.checks_worktree() {
            return false;
        }
        let Some(wt) = self.wt else {
            return false;
        };
        if !self.index.entries_for_path(path).is_empty() {
            return false;
        }
        fs::symlink_metadata(join(wt.root, path)).is_ok_and(|m| !m.is_dir())
    }

    /// Whether the file of the visible entry `e` may be removed when it
    /// leaves the sparse checkout.
    fn sparse_uptodate(&self, e: &Entry) -> bool {
        let Some(wt) = self.wt else {
            return true;
        };
        matches!(
            wt.checker.check(e),
            // Like the merge checks, only the cached stat data counts.
            Ok(Status::Unchanged | Status::Deleted)
        )
    }

    /// Sets the skip-worktree bits of the merge result from the sparse
    /// patterns and adjusts the work tree changes (see
    /// [`Options::sparse`]).
    fn apply_sparse(&mut self) -> Result<(), Error> {
        let Some(sparse) = self.opts.sparse else {
            return Ok(());
        };
        let update = self.opts.update && self.wt.is_some();
        let mut writes: HashSet<Arc<[u8]>> = self.update.iter().cloned().collect();
        let mut removes = Vec::new();
        let result = std::mem::take(&mut self.result);
        let mut out = Vec::with_capacity(result.len());
        let mut last_unmerged: Option<Vec<u8>> = None;
        let mut cursor = 0;
        let cone = sparse.dir_match(b"").is_some();
        let mut dir_included: Option<(Vec<u8>, bool)> = None;
        for mut r in result {
            let path = r.path().to_vec();
            if r.stage() != Stage::MERGED {
                // A conflict cannot be brought in line with the patterns
                // (even when they include it).
                if update
                    && last_unmerged.as_deref() != Some(path.as_slice())
                    && self
                        .index
                        .entries_for_path(&path)
                        .iter()
                        .any(|e| e.stage().is_conflict())
                {
                    self.warnings.push(SparseWarning::Unmerged, path.clone());
                    last_unmerged = Some(path);
                }
                out.push(r);
                continue;
            }
            // In cone mode only the directory decides, and the results
            // come in path order: the answer for the last one holds.
            let dir_end = path.iter().rposition(|&c| c == b'/').unwrap_or(0);
            let included = match &mut dir_included {
                Some((dir, answer)) if dir.as_slice() == &path[..dir_end] => *answer,
                slot => {
                    let answer = sparse.includes(&path);
                    if cone {
                        *slot = Some((path[..dir_end].to_vec(), answer));
                    }
                    answer
                }
            };
            let want_skip = !included && self.opts.visible.binary_search(&path).is_err();
            let old = {
                // The results come in path order, as the entries do: go
                // on from where the last one was found.
                let ents = self.index.entries();
                if cursor > 0 && cursor <= ents.len() && ents[cursor - 1].path() >= path.as_slice()
                {
                    cursor = ents.partition_point(|e| e.path() < path.as_slice());
                }
                while cursor < ents.len() && ents[cursor].path() < path.as_slice() {
                    cursor += 1;
                }
                ents[cursor..]
                    .iter()
                    .take_while(|e| e.path() == path.as_slice())
                    .find(|e| e.stage() == Stage::MERGED)
            };
            if !update {
                r.flags.skip_worktree = match old {
                    Some(o) => o.flags.skip_worktree,
                    None => want_skip,
                };
                out.push(r);
                continue;
            }
            let was_conflicted = old.is_none()
                && self
                    .index
                    .entries_for_path(&path)
                    .iter()
                    .any(|e| e.stage().is_conflict());
            match old {
                // A discarded conflict outside the checkout: its file goes.
                None if was_conflicted => {
                    r.flags.skip_worktree = want_skip;
                    if want_skip {
                        writes.remove(path.as_slice());
                        removes.push((path.clone(), false));
                    }
                }
                None => {
                    if self.present.contains(&path) {
                        r.flags.skip_worktree = false;
                        if want_skip {
                            writes.remove(path.as_slice());
                        } else {
                            self.warnings
                                .push(SparseWarning::AlreadyPresent, path.clone());
                        }
                    } else {
                        // An entry the merge takes without writing it (a
                        // three-way merge keeping "head", which is not in
                        // the index) stays visible, missing from the work
                        // tree, as git leaves it.
                        r.flags.skip_worktree = want_skip && writes.contains(path.as_slice());
                        if want_skip {
                            writes.remove(path.as_slice());
                        }
                    }
                }
                Some(o) if o.flags.skip_worktree => {
                    r.flags.skip_worktree = want_skip;
                    if want_skip {
                        writes.remove(path.as_slice());
                    } else if !r.mode.is_gitlink() {
                        writes.insert(Arc::from(path.as_slice()));
                    }
                }
                Some(o) => {
                    if !want_skip {
                        r.flags.skip_worktree = false;
                    } else if r.mode.is_gitlink() {
                        // A checked out submodule stays.
                        r.flags.skip_worktree = true;
                        writes.remove(path.as_slice());
                    } else if writes.contains(path.as_slice())
                        || self.opts.reset
                        || self.sparse_uptodate(o)
                    {
                        r.flags.skip_worktree = true;
                        writes.remove(path.as_slice());
                        removes.push((path.clone(), false));
                    } else {
                        self.warnings.push(SparseWarning::NotUptodate, path.clone());
                        r.flags.skip_worktree = false;
                    }
                }
            }
            out.push(r);
        }
        self.result = out;
        if update {
            let mut upd: Vec<Arc<[u8]>> = writes.into_iter().collect();
            upd.sort();
            self.update = upd;
            self.remove.extend(removes);
        }
        Ok(())
    }

    fn excluded(&mut self, path: &[u8], is_dir: bool) -> bool {
        match self.opts.excludes.as_mut() {
            Some(ex) => ex
                .match_with_leading_dirs(path, is_dir)
                .is_some_and(|m| m.is_excluded()),
            None => false,
        }
    }

    /// Nothing untracked may be lost by creating `path`.
    fn verify_absent(&mut self, path: &[u8], gitlink: bool) -> Result<bool, Error> {
        if let Some(ok) = self.cwd_in_the_way(path) {
            return Ok(ok);
        }
        if !self.checks_worktree() || !self.opts.update {
            return Ok(true);
        }
        let Some(wt) = self.wt else {
            return Ok(true);
        };
        let root = wt.root;
        // What the leading directories were found to be for an earlier
        // path holds for this one (the plan changes nothing in the work
        // tree): below a directory that is not there, nothing is.
        if !self.absent_dir.is_empty()
            && path.len() > self.absent_dir.len()
            && leads_to(&self.absent_dir, path)
        {
            return Ok(true);
        }
        for (pos, &b) in path.iter().enumerate() {
            if b != b'/' {
                continue;
            }
            let dir = &path[..pos];
            if leads_to(dir, &self.real_dir) {
                continue;
            }
            match fs::symlink_metadata(join(root, dir)) {
                Err(_) => {
                    self.absent_dir.clear();
                    self.absent_dir.extend_from_slice(dir);
                    return Ok(true);
                }
                Ok(m) if m.is_dir() => {
                    self.real_dir.clear();
                    self.real_dir.extend_from_slice(dir);
                }
                Ok(m) => {
                    if self.removed.contains(dir)
                        || self.same_file_icase(dir, &m)
                        || self.excluded(dir, false)
                    {
                        return Ok(true);
                    }
                    return Ok(self.problem(Problem::UntrackedOverwritten, dir));
                }
            }
        }
        match fs::symlink_metadata(join(root, path)) {
            Err(_) => Ok(true),
            Ok(m) if m.is_dir() => {
                if gitlink {
                    Ok(true)
                } else {
                    Ok(self.verify_clean_subdirectory(path))
                }
            }
            Ok(m) => {
                if self.index.get(path, Stage::MERGED).is_some() {
                    // Tracked: kept (not ours to judge, D/F within the
                    // index), or removed after its own up-to-date check.
                    return Ok(true);
                }
                if self.same_file_icase(path, &m) {
                    // The same file under another spelling (a rename that
                    // changes only the case, or two colliding paths).
                    return Ok(true);
                }
                if self.excluded(path, false) {
                    Ok(true)
                } else {
                    Ok(self.problem(Problem::UntrackedOverwritten, path))
                }
            }
        }
    }

    /// A directory at `path`, which has to make way, is the one the command
    /// was started in: reported (in every mode, `reset` too) instead of
    /// removed. `None` when it is not.
    fn cwd_in_the_way(&mut self, path: &[u8]) -> Option<bool> {
        if !self.opts.update || self.consumed.contains(path) {
            return None;
        }
        let wt = self.wt?;
        ferabido_fs::cwd::is_startup_dir(&join(wt.root, path))
            .then(|| self.problem(Problem::CwdRemoved, path))
    }

    /// The old tree's file at `path` goes away and the index has no entry
    /// for it: an untracked file there would be lost, and a directory there
    /// is checked as for a file replacing it.
    fn verify_absent_removed(&mut self, path: &[u8]) -> Result<bool, Error> {
        if let Some(ok) = self.cwd_in_the_way(path) {
            return Ok(ok);
        }
        // Already removed with a directory that a file replaced.
        if !self.checks_worktree() || !self.opts.update || self.consumed.contains(path) {
            return Ok(true);
        }
        let Some(wt) = self.wt else {
            return Ok(true);
        };
        match fs::symlink_metadata(join(wt.root, path)) {
            Err(_) => Ok(true),
            Ok(m) if m.is_dir() => Ok(self.verify_clean_subdirectory(path)),
            Ok(_) => {
                if self.excluded(path, false) {
                    Ok(true)
                } else {
                    Ok(self.problem(Problem::UntrackedRemoved, path))
                }
            }
        }
    }

    /// A directory at `dir` is replaced by a file (or a file at `dir` goes
    /// away): its tracked files must be up to date (they go away with it)
    /// and it may hold no untracked files that are not ignored.
    ///
    /// Like git, only the index entries that directly follow where `dir`
    /// itself would sort count as the directory's tracked files: when other
    /// paths sort in between (`dir-`, `dir.x`), the entries below `dir/`
    /// stay and are merged on their own.
    fn verify_clean_subdirectory(&mut self, dir: &[u8]) -> bool {
        let mut ok = true;
        let index = self.index;
        let start = match index.position(dir, Stage::MERGED) {
            Ok(p) | Err(p) => p,
        };
        let below =
            |e: &&Entry| e.path().starts_with(dir) && e.path().get(dir.len()) == Some(&b'/');
        let mut range: Vec<&Entry> = index.entries()[start..]
            .iter()
            .skip_while(|e| e.path() == dir)
            .take_while(below)
            .collect();
        // With core.ignoreCase the directory also holds the entries that
        // spell it differently; they are not contiguous in the index.
        if self.opts.paths.ignore_case && !self.opts.keep_folded_directory_entries {
            range.extend(index.entries().iter().filter(|e| {
                e.path().len() > dir.len()
                    && e.path()[dir.len()] == b'/'
                    && e.path()[..dir.len()].eq_ignore_ascii_case(dir)
                    && !e.path().starts_with(dir)
            }));
        }
        for e in range {
            if self.consumed.contains(e.path()) {
                continue;
            }
            if e.stage() == Stage::MERGED {
                // Like git, the first local change ends the check (even
                // when all errors are shown).
                if !self.verify_uptodate(e, true) {
                    return false;
                }
                self.removed.insert(e.path().to_vec());
                if e.mode.is_gitlink() {
                    if let Some(s) = self.submodule(e.path()) {
                        self.consumed.insert(e.path().to_vec());
                        if !self.move_submodule(s, e.path(), Some(&e.id), None, true) {
                            return false;
                        }
                        continue;
                    }
                }
                if self.opts.update {
                    self.remove.push((e.path().to_vec(), e.mode.is_gitlink()));
                }
            }
            self.consumed.insert(e.path().to_vec());
        }
        if self.has_untracked(dir) {
            ok = self.problem(Problem::NotUptodateDir, dir);
        }
        ok
    }

    fn has_untracked(&mut self, dir: &[u8]) -> bool {
        let Some(wt) = self.wt else {
            return false;
        };
        // The directory listing never shows a directory named `.git` (only
        // its literal name, not `git~1`).
        let base = dir.rsplit(|&b| b == b'/').next().unwrap_or(dir);
        if base == b".git" || (self.opts.paths.ignore_case && base.eq_ignore_ascii_case(b".git")) {
            return false;
        }
        let Ok(read) = fs::read_dir(join(wt.root, dir)) else {
            return false;
        };
        let mut names: Vec<Vec<u8>> = read
            .flatten()
            .map(|e| wt.checker.precompose().file_name(&e.file_name()))
            .collect();
        names.sort();
        for name in names {
            let mut rel = dir.to_vec();
            rel.push(b'/');
            rel.extend_from_slice(&name);
            let is_dir = fs::symlink_metadata(join(wt.root, &rel)).is_ok_and(|m| m.is_dir());
            if is_dir {
                if self.excluded(&rel, true) {
                    continue;
                }
                if self.has_untracked(&rel) {
                    return true;
                }
            } else if self.index.entries_for_path(&rel).is_empty()
                && !self.tracked_icase(&rel)
                && !self.excluded(&rel, false)
            {
                return true;
            }
        }
        false
    }
}

/// Whether `dir` is `known` or one of its leading directories (neither
/// with a trailing `/`).
fn leads_to(dir: &[u8], known: &[u8]) -> bool {
    known.starts_with(dir) && (known.len() == dir.len() || known[dir.len()] == b'/')
}

/// Whether a leading directory of `path` below `root` is a file.
fn leading_file(root: &Path, path: &[u8]) -> bool {
    path.iter()
        .enumerate()
        .filter(|&(_, &b)| b == b'/')
        .any(|(i, _)| fs::symlink_metadata(join(root, &path[..i])).is_ok_and(|m| !m.is_dir()))
}

#[cfg(test)]
mod tests {
    use super::*;

    mod collisions {
        use std::collections::HashMap;

        use ferabido_hash::HashKind;
        use ferabido_object::{ObjectKind, RawObject};

        use super::*;
        use crate::checkout::Identity;

        struct Mem(HashMap<ObjectId, RawObject>);

        impl Objects for Mem {
            fn hash_kind(&self) -> HashKind {
                HashKind::Sha1
            }
            fn read_raw(&self, id: &ObjectId) -> Result<Option<RawObject>, String> {
                Ok(self.0.get(id).cloned())
            }
            fn has(&self, id: &ObjectId) -> bool {
                self.0.contains_key(id)
            }
        }

        fn put(odb: &mut Mem, kind: ObjectKind, data: Vec<u8>) -> ObjectId {
            let id = ferabido_hash::hash_object(HashKind::Sha1, kind.as_str(), &data).unwrap();
            odb.0.insert(id, RawObject { kind, data });
            id
        }

        /// A clone's checkout of `n` files into a work tree where one of
        /// them, `f005`, is there already: it is reported as collided,
        /// whether the files are written on the writer thread (many) or
        /// by the loop itself (few), and gets the content of its entry.
        fn checkout_with_one_file_there(n: usize) {
            let dir = tempfile::tempdir().unwrap();
            let mut odb = Mem(HashMap::new());
            let mut tree = Vec::new();
            for i in 0..n {
                let blob = put(&mut odb, ObjectKind::Blob, format!("{i}\n").into_bytes());
                tree.extend_from_slice(format!("100644 f{i:03}\0").as_bytes());
                tree.extend_from_slice(blob.as_bytes());
            }
            let tree = put(&mut odb, ObjectKind::Tree, tree);
            fs::write(dir.path().join("f005"), b"in the way\n").unwrap();
            let checker = Checker::new(
                dir.path(),
                HashKind::Sha1,
                ferabido_worktree::stat::StatOptions::default(),
                None,
            )
            .without_marks();
            let sink = ferabido_progress::callback::Sink::discard();
            let wt = Worktree {
                root: dir.path(),
                checker: &checker,
                sink: &sink,
            };
            let mut opts = Options {
                reset: true,
                update: true,
                initial_checkout: true,
                ..Options::default()
            };
            let index = Index::new(HashKind::Sha1);
            let plan = plan(&odb, &index, &Merge::OneWay(tree), Some(&wt), &mut opts).unwrap();
            let applied = plan.detect_collisions().apply(&odb, &wt, &Identity);
            assert!(applied.errors.is_empty(), "{:?}", applied.errors);
            assert_eq!(applied.collided, [b"f005".to_vec()]);
            assert_eq!(fs::read(dir.path().join("f005")).unwrap(), b"5\n");
            assert_eq!(applied.index.len(), n);
            assert!(applied.index.entries().iter().all(|e| e.stat.size > 0));
        }

        #[test]
        fn found_by_the_writer_thread() {
            checkout_with_one_file_there(WRITER_MIN_JOBS + 10);
        }

        #[test]
        fn found_by_the_loop() {
            checkout_with_one_file_there(8);
        }
    }

    #[test]
    fn porcelain_grouping() {
        let r = Rejection {
            problems: vec![
                (Problem::NotUptodateFile, b"b".to_vec()),
                (Problem::UntrackedOverwritten, b"e".to_vec()),
                (Problem::WouldOverwrite, b"a".to_vec()),
                (Problem::NotUptodateDir, b"d".to_vec()),
                (Problem::NotUptodateFile, b"c".to_vec()),
            ],
        };
        // As `git switch` prints them (each after "error: ").
        assert_eq!(
            r.porcelain_messages(Porcelain::Checkout),
            [
                "Your local changes to the following files would be overwritten by checkout:\n\ta\nPlease commit your changes or stash them before you switch branches.",
                "Your local changes to the following files would be overwritten by checkout:\n\tb\n\tc\nPlease commit your changes or stash them before you switch branches.",
                "Updating the following directories would lose untracked files in them:\n\td\n",
                "The following untracked working tree files would be overwritten by checkout:\n\te\nPlease move or remove them before you switch branches.",
            ]
        );
        assert_eq!(
            r.plumbing_messages()[0],
            "Entry 'b' not uptodate. Cannot merge."
        );
    }

    #[test]
    fn submodule_problems() {
        let r = Rejection {
            problems: vec![
                (Problem::SubmoduleUpdate, b"sub".to_vec()),
                (Problem::NotUptodateFile, b"sub".to_vec()),
            ],
        };
        // As `git checkout --recurse-submodules` prints them.
        assert_eq!(
            r.porcelain_messages(Porcelain::Checkout),
            [
                "Your local changes to the following files would be overwritten by checkout:\n\tsub\nPlease commit your changes or stash them before you switch branches.",
                "Cannot update submodule:\n\tsub\n",
            ]
        );
        // Inside a submodule, paths as the superproject sees them.
        assert_eq!(
            r.with_prefix(b"top/").plumbing_messages(),
            [
                "Submodule 'top/sub' cannot checkout new HEAD.",
                "Entry 'top/sub' not uptodate. Cannot merge.",
            ]
        );
    }
}

/// Updates from this many files on, the files are written on a thread of
/// their own ([`Plan::apply_with_progress`]).
const WRITER_MIN_JOBS: usize = 64;
/// Files read and converted ahead of the writer, at most.
const WRITER_QUEUE: usize = 32;

/// What the writer thread did with a [`WriteJob`].
enum Written {
    /// The entry at index position `.0` was written: its new stat data
    /// (`None` for a gitlink) and whether a file was there already
    /// ([`WriteJob::note_found`]).
    Stat(usize, Option<Stat>, bool),
    /// The error of job `.0`.
    Error(usize, String),
}

/// A file for the writer thread.
struct WriteJob<'p> {
    job: usize,
    pos: usize,
    path: &'p [u8],
    entry: Entry,
    data: Vec<u8>,
    /// Report whether the file was there already (a collision).
    note_found: bool,
}

/// Counts the files handed to the writer thread and not yet written.
#[derive(Default)]
struct Writer {
    pending: Mutex<usize>,
    idle: std::sync::Condvar,
}

impl Writer {
    fn queued(&self) {
        *self.pending.lock().unwrap_or_else(|p| p.into_inner()) += 1;
    }

    fn done(&self) {
        let mut n = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        *n = n.saturating_sub(1);
        if *n == 0 {
            self.idle.notify_all();
        }
    }

    /// Waits until every queued file is written.
    fn wait_idle(&self) {
        let mut n = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        while *n > 0 {
            n = self.idle.wait(n).unwrap_or_else(|p| p.into_inner());
        }
    }
}
