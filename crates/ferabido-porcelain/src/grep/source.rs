// SPDX-License-Identifier: MIT
//! The files `git grep` searches.
//!
//! - The work tree search reads the tracked regular files (symbolic links
//!   and submodules are skipped); entries marked assume-unchanged or
//!   skip-worktree are read from the index instead, unless they are
//!   intent-to-add. `--cached` skips intent-to-add entries and conflicts.
//!   Of the stages of a conflicted path the work tree file is searched
//!   once. ([`IndexWalk`])
//! - A tree is searched in tree order, regular files only; submodule
//!   commits are reported for the caller to recurse into. ([`TreeWalk`])
//! - `--untracked` and `--no-index` list the files of a directory
//!   ([`walk_dir`]).
//! - `--max-depth` counts the directories below the pathspec item a path
//!   matched; items with wildcards do not limit the depth
//!   ([`within_depth`]).
//!
//! The walks are cursors that own no borrowed data, so a caller can keep
//! one in an iterator next to the index or the repository it reads from.

use std::path::{Path, PathBuf};

use ferabido_hash::ObjectId;
use ferabido_index::Entry;
use ferabido_object::TreeEntry;
use ferabido_pathspec::{DirInterest, Pathspec};
use ferabido_worktree::ignore::Excludes;
use ferabido_worktree::precompose::Precompose;

/// The path `rel` (relative to `root`, `/`-separated bytes) in the file
/// system.
#[must_use]
pub fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    if rel.is_empty() {
        return root.to_path_buf();
    }
    crate::diff::collect::os_path(root, rel)
}

/// The content of the regular file `rel` below `root`; `None` when it is
/// missing, not a regular file (a symbolic link, a directory) or cannot
/// be read.
#[must_use]
pub fn read_worktree_file(root: &Path, rel: &[u8]) -> Option<Vec<u8>> {
    let path = os_path(root, rel);
    #[cfg(unix)]
    {
        ferabido_fs::regular::read_regular(&path)
    }
    #[cfg(not(unix))]
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => std::fs::read(&path).ok(),
        _ => None,
    }
}

/// [`read_worktree_file`] for many files below one `root`: on unix the
/// files are opened relative to the work tree's directory, opened once.
#[derive(Debug)]
pub struct WorktreeFiles {
    #[cfg(unix)]
    files: ferabido_fs::regular::RegularFiles,
    root: PathBuf,
}

impl WorktreeFiles {
    /// The files below `root`.
    #[must_use]
    pub fn new(root: &Path) -> WorktreeFiles {
        WorktreeFiles {
            #[cfg(unix)]
            files: ferabido_fs::regular::RegularFiles::new(root),
            root: root.to_path_buf(),
        }
    }

    /// [`read_worktree_file`] of `rel`.
    #[must_use]
    pub fn read(&self, rel: &[u8]) -> Option<Vec<u8>> {
        #[cfg(unix)]
        if self.files.is_open() && !rel.is_empty() {
            return self.files.read(rel);
        }
        read_worktree_file(&self.root, rel)
    }
}

/// An index entry [`IndexWalk`] hands out.
#[derive(Debug, Clone, Copy)]
pub enum IndexItem<'e> {
    /// A submodule (not conflicted).
    Submodule(&'e Entry),
    /// A sparse directory entry (`--cached`): its tree is searched.
    SparseDir(&'e Entry),
    /// A file to search.
    File {
        /// The entry.
        entry: &'e Entry,
        /// Read the file from the work tree; else the blob of the entry.
        from_worktree: bool,
    },
}

/// The index entries to search, one at a time.
#[derive(Debug, Clone)]
pub struct IndexWalk {
    pos: usize,
    last: Option<usize>,
    worktree: bool,
}

impl IndexWalk {
    /// A walk over the index for the work tree search (`worktree`) or
    /// `--cached`.
    #[must_use]
    pub fn new(worktree: bool) -> IndexWalk {
        IndexWalk {
            pos: 0,
            last: None,
            worktree,
        }
    }

    /// The next entry of `entries` to search whose path `wanted` accepts
    /// (submodules are handed out without asking `wanted`); `wanted_dir`
    /// says whether a sparse directory (path with the trailing `/`) may
    /// hold wanted paths.
    pub fn next<'e>(
        &mut self,
        entries: &'e [Entry],
        mut wanted: impl FnMut(&[u8]) -> bool,
        mut wanted_dir: impl FnMut(&[u8]) -> bool,
    ) -> Option<IndexItem<'e>> {
        while let Some(e) = entries.get(self.pos) {
            let i = self.pos;
            self.pos += 1;
            let conflict = e.stage().is_conflict();
            if e.mode.is_gitlink() && !conflict {
                return Some(IndexItem::Submodule(e));
            }
            if e.mode.is_dir() {
                // The files of a sparse directory are searched only in
                // the index (`--cached`); the work tree has none.
                if !self.worktree && wanted_dir(e.path()) {
                    return Some(IndexItem::SparseDir(e));
                }
                continue;
            }
            if self.last.is_some_and(|l| entries[l].path() == e.path()) || !e.mode.is_file() {
                continue;
            }
            if !self.worktree && conflict {
                continue;
            }
            if !wanted(e.path()) {
                continue;
            }
            self.last = Some(i);
            let from_index = e.flags.assume_valid || e.flags.skip_worktree;
            if e.flags.intent_to_add && (!self.worktree || from_index) {
                continue;
            }
            // Outside the sparse checkout there is no file to search.
            if self.worktree && e.flags.skip_worktree && e.stage() == ferabido_index::Stage::MERGED
            {
                continue;
            }
            return Some(IndexItem::File {
                entry: e,
                from_worktree: self.worktree && !from_index,
            });
        }
        None
    }
}

/// A tree entry [`TreeWalk`] hands out.
#[derive(Debug, Clone, Copy)]
pub struct TreeItem<'p> {
    /// The path below the start of the walk.
    pub path: &'p [u8],
    /// The blob, or the commit of a submodule.
    pub id: ObjectId,
    /// The entry is a submodule.
    pub submodule: bool,
}

/// The regular files and submodules of a tree and its subtrees, in tree
/// order, one at a time.
#[derive(Debug)]
pub struct TreeWalk {
    stack: Vec<(std::vec::IntoIter<TreeEntry>, usize)>,
    path: Vec<u8>,
    pending: Option<ObjectId>,
}

impl TreeWalk {
    /// A walk of `tree`, whose paths are `base` followed by the path in
    /// the tree (`base` is empty or ends in `/`).
    #[must_use]
    pub fn new(tree: ObjectId, base: &[u8]) -> TreeWalk {
        TreeWalk {
            stack: Vec::new(),
            path: base.to_vec(),
            pending: Some(tree),
        }
    }

    /// The next file or submodule. `read` reads the entries of a tree;
    /// `dir_wanted` says whether a directory (path without the trailing
    /// `/`) may hold wanted paths. A tree `read` cannot read is handed out
    /// as `Err(id)` and the walk goes on after it.
    pub fn next(
        &mut self,
        mut read: impl FnMut(&ObjectId) -> Option<Vec<TreeEntry>>,
        mut dir_wanted: impl FnMut(&[u8]) -> bool,
    ) -> Option<Result<TreeItem<'_>, ObjectId>> {
        loop {
            if let Some(id) = self.pending.take() {
                match read(&id) {
                    Some(entries) => self.stack.push((entries.into_iter(), self.path.len())),
                    None => return Some(Err(id)),
                }
            }
            let (iter, base) = self.stack.last_mut()?;
            let base = *base;
            let Some(e) = iter.next() else {
                self.stack.pop();
                continue;
            };
            self.path.truncate(base);
            self.path.extend_from_slice(&e.name);
            match e.mode.canonical().bits() & 0o170000 {
                0o040000 => {
                    if dir_wanted(&self.path) {
                        self.path.push(b'/');
                        self.pending = Some(e.oid);
                    }
                }
                0o160000 | 0o100000 => {
                    let submodule = e.mode.canonical().bits() & 0o170000 == 0o160000;
                    return Some(Ok(TreeItem {
                        path: &self.path,
                        id: e.oid,
                        submodule,
                    }));
                }
                _ => {}
            }
        }
    }
}

/// `--max-depth`: whether `path` lies at most `depth` directories below
/// a pathspec item without wildcards (or matches one with wildcards); a
/// negative `depth` does not limit.
#[must_use]
pub fn within_depth(pathspec: &Pathspec, path: &[u8], depth: i32) -> bool {
    let Ok(depth) = usize::try_from(depth) else {
        return true;
    };
    pathspec
        .items()
        .iter()
        .filter(|i| !i.is_exclude())
        .any(|item| {
            if item.match_path(path).is_none() {
                return false;
            }
            if item.has_wildcard() {
                return true;
            }
            let pat = item.pattern();
            let rest = path.get(pat.len()..).unwrap_or_default();
            let rest = rest.strip_prefix(b"/").unwrap_or(rest);
            rest.iter().filter(|&&b| b == b'/').count() <= depth
        })
}

/// Regular files below `dir` (relative to `root`, empty or ending in `/`)
/// into `out`, sorted, without `.git`; directories excluded by `ex` or
/// outside `pathspec` are skipped, and so are files `ex` excludes.
/// `precompose`: how names read from directories are converted.
pub fn walk_dir(
    root: &Path,
    dir: &[u8],
    precompose: Precompose,
    ex: &mut Option<Excludes>,
    pathspec: &Pathspec,
    out: &mut Vec<Vec<u8>>,
) {
    let Ok(rd) = std::fs::read_dir(os_path(root, dir)) else {
        return;
    };
    let mut entries: Vec<(Vec<u8>, std::fs::FileType)> = rd
        .flatten()
        .filter_map(|e| {
            let name = precompose.file_name(&e.file_name());
            Some((name, e.file_type().ok()?))
        })
        .filter(|(n, _)| n != b".git")
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, ft) in entries {
        let mut path = dir.to_vec();
        path.extend_from_slice(&name);
        if ft.is_dir() {
            if ex.as_mut().is_some_and(|e| e.is_excluded(&path, true)) {
                continue;
            }
            if pathspec.dir_interest(&path) == DirInterest::None {
                continue;
            }
            path.push(b'/');
            walk_dir(root, &path, precompose, ex, pathspec, out);
        } else if ft.is_file() {
            if ex.as_mut().is_some_and(|e| e.is_excluded(&path, false)) {
                continue;
            }
            out.push(path);
        }
    }
}
