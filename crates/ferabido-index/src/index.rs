// SPDX-License-Identifier: MIT

//! The in-memory index.

use std::ops::Range;

use ferabido_hash::{HashKind, ObjectId};

use crate::entry::{Entry, Mode, PathOptions, Stage, verify_path_mode};
use crate::error::{AddError, OrderError};
use crate::read::{self, ReadOptions};
use crate::write::{self, WriteOptions};
use crate::{CacheTree, Error, UntrackedCache};

/// Options for [`Index::add`].
#[derive(Clone, Copy, Debug, Default)]
pub struct AddOptions {
    /// Remove entries (of the same stage) that conflict with the new path
    /// as file and directory instead of failing
    /// (`git update-index --replace`).
    pub ok_to_replace: bool,
    /// Do not look for file/directory conflicts at all.
    pub skip_df_check: bool,
    /// Do not check the path with [`verify_path_mode`].
    pub skip_path_check: bool,
    /// The settings of the path check (`index.maxPathLen`,
    /// `core.protectNTFS`, `core.protectHFS`); git's defaults unless set.
    pub paths: PathOptions,
}

/// The index: sorted entries plus extensions.
///
/// Entries are kept in index order (path bytes, then stage) by the editing
/// methods. An index read from disk is taken as it is; use
/// [`Index::verify_order`] to check it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    pub(crate) kind: HashKind,
    pub(crate) version: u32,
    pub(crate) entries: Vec<Entry>,
    pub(crate) tree: Option<CacheTree>,
    pub(crate) resolve_undo: Option<Vec<ResolveUndo>>,
    pub(crate) untracked: Option<UntrackedCache>,
    pub(crate) split: Option<crate::split::Split>,
    pub(crate) ignored: Vec<[u8; 4]>,
    pub(crate) dropped: Vec<[u8; 4]>,
    pub(crate) checksum: Option<ObjectId>,
    /// The sparse directory entries the file held before expansion.
    pub(crate) sparse_origin: Option<Box<crate::sparse::SparseOrigin>>,
    /// A sparse index (`sdir` extension), possibly without sparse
    /// directory entries.
    pub(crate) sparse: bool,
    /// The `FSMN` token, when the index has the extension.
    pub(crate) fsmonitor: Option<Vec<u8>>,
    /// The dirty bitmap of `FSMN` until it is applied to the entries.
    pub(crate) fsmonitor_dirty: Option<Vec<usize>>,
    /// See [`Index::fsmonitor_has_run`].
    pub(crate) fsmonitor_run: bool,
}

impl Index {
    /// A copy of the index without its entries.
    pub fn clone_empty(&self) -> Index {
        self.clone_without_entries()
    }

    /// [`Index::clone_empty`] without the cache tree and the resolve undo
    /// records too: for an index built anew from entries, which has
    /// neither (the cache tree of an index with 845,000 entries took
    /// 3% of a fast-forward to copy and drop again).
    pub fn clone_empty_bare(&self) -> Index {
        Index {
            kind: self.kind,
            version: self.version,
            entries: Vec::new(),
            tree: None,
            resolve_undo: None,
            untracked: self.untracked.clone(),
            split: self.split.clone(),
            ignored: self.ignored.clone(),
            dropped: self.dropped.clone(),
            checksum: self.checksum,
            sparse_origin: self.sparse_origin.clone(),
            sparse: self.sparse,
            fsmonitor: self.fsmonitor.clone(),
            fsmonitor_dirty: self.fsmonitor_dirty.clone(),
            fsmonitor_run: self.fsmonitor_run,
        }
    }

    /// A copy of the index in which the sparse directory entries `keep`
    /// does not accept (given the path with the trailing `/`) are
    /// removed, as [`Index::remove_at`] would, in one pass.
    pub fn without_dir_entries(&self, keep: &dyn Fn(&[u8]) -> bool) -> Index {
        let mut out = self.clone_without_entries();
        let mut dropped = Vec::new();
        out.entries.reserve(self.entries.len());
        for e in &self.entries {
            if e.mode.is_dir() && !keep(&e.path) {
                dropped.push(e);
            } else {
                out.entries.push(e.clone());
            }
        }
        for e in dropped.into_iter().rev() {
            out.invalidate_path(&e.path);
            out.note_removed(e);
        }
        out
    }

    /// This index without its entries (everything else cloned).
    pub(crate) fn clone_without_entries(&self) -> Index {
        Index {
            kind: self.kind,
            version: self.version,
            entries: Vec::new(),
            tree: self.tree.clone(),
            resolve_undo: self.resolve_undo.clone(),
            untracked: self.untracked.clone(),
            split: self.split.clone(),
            ignored: self.ignored.clone(),
            dropped: self.dropped.clone(),
            checksum: self.checksum,
            sparse_origin: self.sparse_origin.clone(),
            sparse: self.sparse,
            fsmonitor: self.fsmonitor.clone(),
            fsmonitor_dirty: self.fsmonitor_dirty.clone(),
            fsmonitor_run: self.fsmonitor_run,
        }
    }

    /// An empty index without a format version: it is written in the
    /// version [`WriteOptions::default_version`] names (`index.version`).
    pub fn new(kind: HashKind) -> Index {
        Index {
            kind,
            version: 0,
            entries: Vec::new(),
            tree: None,
            resolve_undo: None,
            untracked: None,
            split: None,
            ignored: Vec::new(),
            dropped: Vec::new(),
            checksum: None,
            sparse_origin: None,
            sparse: false,
            fsmonitor: None,
            fsmonitor_dirty: None,
            fsmonitor_run: false,
        }
    }

    /// Parses an index file.
    pub fn from_bytes(data: &[u8], kind: HashKind, opts: &ReadOptions) -> Result<Index, Error> {
        read::parse(data, kind, opts)
    }

    /// Serializes the index (see [`Index::write_version`]).
    pub fn to_bytes(&self, opts: &WriteOptions) -> Vec<u8> {
        write::serialize(self, opts)
    }

    /// The hash algorithm of object ids and the checksum.
    pub fn hash_kind(&self) -> HashKind {
        self.kind
    }

    /// The format version as read (2, 3 or 4), or as set; 0 for a new
    /// index (`git update-index --show-index-version` prints it).
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Sets the preferred format version; returns `false` (and changes
    /// nothing) unless it is 2, 3 or 4.
    pub fn set_version(&mut self, version: u32) -> bool {
        if (2..=4).contains(&version) {
            self.version = version;
            true
        } else {
            false
        }
    }

    /// The version [`Index::to_bytes`] writes: 4 if the index is version 4
    /// (a new index: if `opts` asks for 4), otherwise 3 if any entry needs
    /// extended flags, else 2 (as git does).
    pub fn write_version(&self, opts: &WriteOptions) -> u32 {
        let version = match self.version {
            0 => opts.default_version,
            v => v,
        };
        if version == 4 {
            4
        } else if self.entries.iter().any(|e| e.flags.needs_extended()) {
            3
        } else {
            2
        }
    }

    /// The trailing checksum as read; `None` for a new index or a null
    /// trailer (`index.skipHash`).
    pub fn checksum(&self) -> Option<&ObjectId> {
        self.checksum.as_ref()
    }

    /// Unknown optional extensions skipped while reading, in file order.
    /// git prints [`crate::messages::ignoring_extension`] for each.
    pub fn ignored_extensions(&self) -> &[[u8; 4]] {
        &self.ignored
    }

    /// Known optional extensions that were read but are not kept and will
    /// not be written (`UNTR`, `FSMN`; `EOIE` and `IEOT` are written anew
    /// when [`WriteOptions`] asks for them).
    pub fn dropped_extensions(&self) -> &[[u8; 4]] {
        &self.dropped
    }

    /// All entries in index order.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True without entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Mutable access to an entry. Path and stage cannot change, so the
    /// order stays intact; call [`Index::invalidate_path`] when changing
    /// the id or mode (a pure stat refresh does not need it).
    pub fn entry_mut(&mut self, pos: usize) -> Option<&mut Entry> {
        self.entries.get_mut(pos)
    }

    /// Binary search for `path` at `stage`: `Ok(position)` if present,
    /// `Err(insert position)` otherwise.
    pub fn position(&self, path: &[u8], stage: Stage) -> Result<usize, usize> {
        self.entries.binary_search_by(|e| e.cmp_key(path, stage))
    }

    /// The entry for `path` at `stage`.
    pub fn get(&self, path: &[u8], stage: Stage) -> Option<&Entry> {
        self.position(path, stage).ok().map(|i| &self.entries[i])
    }

    /// The positions of all stages of `path`.
    pub fn path_range(&self, path: &[u8]) -> Range<usize> {
        let start = self.entries.partition_point(|e| &*e.path < path);
        let end = start + self.entries[start..].partition_point(|e| &*e.path == path);
        start..end
    }

    /// All entries (any stage) of `path`.
    pub fn entries_for_path(&self, path: &[u8]) -> &[Entry] {
        &self.entries[self.path_range(path)]
    }

    /// The positions of all entries below directory `dir` (`a/b` covers
    /// `a/b/...`, not `a/b` itself); the empty directory covers everything.
    pub fn dir_range(&self, dir: &[u8]) -> Range<usize> {
        if dir.is_empty() {
            return 0..self.entries.len();
        }
        let mut prefix = dir.to_vec();
        if prefix.last() != Some(&b'/') {
            prefix.push(b'/');
        }
        let start = self
            .entries
            .partition_point(|e| &*e.path < prefix.as_slice());
        let end = start + self.entries[start..].partition_point(|e| e.path.starts_with(&prefix));
        start..end
    }

    /// True if any entry has a stage other than 0.
    pub fn has_conflicts(&self) -> bool {
        self.entries.iter().any(|e| e.stage.is_conflict())
    }

    /// The entries of each conflicted path (all its stages, including a
    /// stage 0 entry if one exists), in index order.
    pub fn unmerged(&self) -> impl Iterator<Item = &[Entry]> {
        self.entries
            .chunk_by(|a, b| a.path == b.path)
            .filter(|group| group.iter().any(|e| e.stage.is_conflict()))
    }

    /// Adds `entry`, replacing an existing entry with the same path and
    /// stage. Other stages of the path are left alone; remove them with
    /// [`Index::remove`] when resolving a conflict.
    ///
    /// Fails if the path is invalid ([`verify_path_mode`] with
    /// [`AddOptions::paths`]), or if the path is below an existing
    /// file or is an existing directory at the same stage (unless
    /// [`AddOptions::ok_to_replace`] removes those entries).
    pub fn add(&mut self, entry: Entry, opts: AddOptions) -> Result<(), AddError> {
        if !opts.skip_path_check && !verify_path_mode(&entry.path, entry.mode, &opts.paths) {
            return Err(AddError::InvalidPath(entry.path.to_vec()));
        }
        let stage = entry.stage;
        if !opts.skip_df_check {
            // Leading directories that exist as files.
            let mut files = Vec::new();
            for (i, _) in entry.path.iter().enumerate().filter(|(_, b)| **b == b'/') {
                if let Ok(pos) = self.position(&entry.path[..i], stage) {
                    files.push(pos);
                }
            }
            // Entries below the path.
            let below: Vec<usize> = self
                .dir_range(&entry.path)
                .filter(|&i| self.entries[i].stage == stage)
                .collect();
            if !files.is_empty() || !below.is_empty() {
                if !opts.ok_to_replace {
                    return Err(AddError::FileDirectoryConflict(entry.path.to_vec()));
                }
                let mut doomed: Vec<usize> = files.into_iter().chain(below).collect();
                doomed.sort_unstable();
                for pos in doomed.into_iter().rev() {
                    self.remove_at(pos);
                }
            }
        }
        self.invalidate_path(&entry.path);
        match self.position(&entry.path, stage) {
            Ok(pos) => {
                // A replaced entry stays the shared index entry it was.
                let base = self.entries[pos].base;
                self.entries[pos] = entry;
                self.entries[pos].base = base;
            }
            Err(pos) => {
                if self.path_range(&entry.path).is_empty() {
                    self.untracked_changed(&entry.path);
                }
                self.entries.insert(pos, entry);
            }
        }
        Ok(())
    }

    /// [`Index::add`] for each of `entries` in turn, with the same result,
    /// but the new paths are merged in at once instead of one insertion
    /// each (which moves the rest of the index every time). Paths that
    /// clash with each other or with existing entries (a file where a
    /// directory is, the same path twice) take the one-by-one way.
    ///
    /// # Errors
    /// As [`Index::add`], for the first entry that fails; the entries
    /// before it are added.
    pub fn add_all(&mut self, entries: Vec<Entry>, opts: AddOptions) -> Result<(), AddError> {
        if entries.len() < 2 || !self.can_add_all(&entries, &opts) {
            for e in entries {
                self.add(e, opts)?;
            }
            return Ok(());
        }
        // Into an empty index without extensions to keep up, entries in
        // index order are the result as they are.
        if self.entries.is_empty()
            && self.tree.is_none()
            && self.untracked.is_none()
            && entries
                .windows(2)
                .all(|w| (&*w[0].path, w[0].stage) < (&*w[1].path, w[1].stage))
        {
            self.entries = entries;
            return Ok(());
        }
        let mut new = Vec::new();
        for entry in entries {
            self.invalidate_path(&entry.path);
            match self.position(&entry.path, entry.stage) {
                Ok(pos) => {
                    let base = self.entries[pos].base;
                    self.entries[pos] = entry;
                    self.entries[pos].base = base;
                }
                Err(_) => {
                    if self.path_range(&entry.path).is_empty() {
                        self.untracked_changed(&entry.path);
                    }
                    new.push(entry);
                }
            }
        }
        if new.is_empty() {
            return Ok(());
        }
        new.sort_by(|a, b| a.cmp_key(&b.path, b.stage));
        let old = std::mem::take(&mut self.entries);
        let mut merged = Vec::with_capacity(old.len() + new.len());
        let mut new = new.into_iter().peekable();
        for e in old {
            while let Some(n) = new.next_if(|n| n.cmp_key(&e.path, e.stage).is_lt()) {
                merged.push(n);
            }
            merged.push(e);
        }
        merged.extend(new);
        self.entries = merged;
        Ok(())
    }

    /// Whether [`Index::add_all`] may merge `entries` in at once: every
    /// path is valid, none is there twice, and none is a leading
    /// directory of another or of an existing entry at its stage, or has
    /// an existing entry below it.
    fn can_add_all(&self, entries: &[Entry], opts: &AddOptions) -> bool {
        // Entries in index order (the usual case) have no duplicates and
        // can be searched; otherwise a set tells.
        let sorted = entries
            .windows(2)
            .all(|w| (&*w[0].path, w[0].stage) < (&*w[1].path, w[1].stage));
        if sorted && self.entries.is_empty() {
            return self.can_add_sorted_into_empty(entries, opts);
        }
        let mut seen = std::collections::HashSet::new();
        if !sorted {
            seen.reserve(entries.len());
            if !entries.iter().all(|e| seen.insert((&*e.path, e.stage))) {
                return false;
            }
        }
        let in_entries = |dir: &[u8], stage| {
            if sorted {
                entries
                    .binary_search_by(|x| (&*x.path, x.stage).cmp(&(dir, stage)))
                    .is_ok()
            } else {
                seen.contains(&(dir, stage))
            }
        };
        // The leading directories an entry shares with the one before it
        // (at the same stage) have been looked at already.
        let mut prev: Option<&Entry> = None;
        entries.iter().all(|e| {
            let shared = match prev.replace(e) {
                Some(p) if p.stage == e.stage => p
                    .path
                    .iter()
                    .zip(e.path.iter())
                    .take_while(|(a, b)| a == b)
                    .count(),
                _ => 0,
            };
            (opts.skip_path_check || verify_path_mode(&e.path, e.mode, &opts.paths))
                && (opts.skip_df_check
                    || (e
                        .path
                        .iter()
                        .enumerate()
                        .filter(|(i, b)| **b == b'/' && *i >= shared)
                        .all(|(i, _)| {
                            let dir = &e.path[..i];
                            !in_entries(dir, e.stage) && self.position(dir, e.stage).is_err()
                        })
                        && !self
                            .dir_range(&e.path)
                            .any(|i| self.entries[i].stage == e.stage)))
        })
    }

    /// [`Index::can_add_all`] for `entries` in index order into an empty
    /// index, in one pass: a path at a stage that is a leading directory
    /// of a later one is a string prefix of every path between the two
    /// (the paths that start with it are one run in index order), so the
    /// chain of entries whose paths are prefixes of the current one holds
    /// every entry it can conflict with.
    fn can_add_sorted_into_empty(&self, entries: &[Entry], opts: &AddOptions) -> bool {
        let mut chain: Vec<&Entry> = Vec::new();
        entries.iter().all(|e| {
            if !(opts.skip_path_check || verify_path_mode(&e.path, e.mode, &opts.paths)) {
                return false;
            }
            if opts.skip_df_check {
                return true;
            }
            while chain.last().is_some_and(|p| !e.path.starts_with(&p.path)) {
                chain.pop();
            }
            let conflict = chain
                .iter()
                .any(|p| p.stage == e.stage && e.path.get(p.path.len()) == Some(&b'/'));
            chain.push(e);
            !conflict
        })
    }

    /// Convenience for [`Index::add`] with a new stage-0 entry.
    pub fn add_path(
        &mut self,
        path: impl Into<Vec<u8>>,
        mode: Mode,
        id: ObjectId,
        opts: AddOptions,
    ) -> Result<(), AddError> {
        self.add(Entry::new(path, Stage::MERGED, mode, id), opts)
    }

    /// Removes the entry at `pos`. Removing a conflict stage records it in
    /// the resolve undo extension, as every removal below does.
    pub fn remove_at(&mut self, pos: usize) -> Entry {
        let old = self.entries.remove(pos);
        self.invalidate_path(&old.path);
        self.note_removed(&old);
        old
    }

    /// Removes `path` at `stage`.
    pub fn remove(&mut self, path: &[u8], stage: Stage) -> Option<Entry> {
        let pos = self.position(path, stage).ok()?;
        Some(self.remove_at(pos))
    }

    /// Removes all stages of `path`.
    pub fn remove_path(&mut self, path: &[u8]) -> Vec<Entry> {
        let range = self.path_range(path);
        if !range.is_empty() {
            self.invalidate_path(path);
        }
        let removed: Vec<Entry> = self.entries.drain(range).collect();
        for e in &removed {
            self.note_removed(e);
        }
        removed
    }

    /// Removes all entries, keeping the version and the extensions (the
    /// cache tree is invalidated). Unlike [`Index::retain`] nothing is
    /// recorded for resolve undo: this starts an index that is rebuilt
    /// from scratch.
    pub fn clear_entries(&mut self) {
        let entries = std::mem::take(&mut self.entries);
        if let Some(tree) = &mut self.tree {
            for e in &entries {
                tree.invalidate_path(&e.path);
            }
        }
    }

    /// Removes every entry for which `keep` returns false.
    pub fn retain(&mut self, mut keep: impl FnMut(&Entry) -> bool) {
        let mut removed = Vec::new();
        self.entries.retain(|e| {
            let k = keep(e);
            if !k {
                removed.push(e.clone());
            }
            k
        });
        for e in removed {
            self.invalidate_path(&e.path);
            self.note_removed(&e);
        }
    }

    /// Checks that the entries are in index order, reporting the first
    /// problem as git does.
    pub fn verify_order(&self) -> Result<(), OrderError> {
        for pair in self.entries.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            match a.path.cmp(&b.path) {
                std::cmp::Ordering::Less => {}
                std::cmp::Ordering::Greater => return Err(OrderError::Unordered),
                std::cmp::Ordering::Equal => {
                    if a.stage == Stage::MERGED {
                        return Err(OrderError::MultipleStages(a.path.to_vec()));
                    }
                    if a.stage > b.stage {
                        return Err(OrderError::UnorderedStages(a.path.to_vec()));
                    }
                }
            }
        }
        Ok(())
    }

    /// The cache tree, if the index has one.
    pub fn cache_tree(&self) -> Option<&CacheTree> {
        self.tree.as_ref()
    }

    /// The cache tree, mutable.
    pub fn cache_tree_mut(&mut self) -> Option<&mut CacheTree> {
        self.tree.as_mut()
    }

    /// Removes the cache tree and returns it.
    pub fn take_cache_tree(&mut self) -> Option<CacheTree> {
        self.tree.take()
    }

    /// Replaces (or with `None` removes) the cache tree.
    pub fn set_cache_tree(&mut self, tree: Option<CacheTree>) {
        self.tree = tree;
    }

    /// Invalidates the cache tree nodes of the directories containing
    /// `path`. Done automatically by the editing methods.
    pub fn invalidate_path(&mut self, path: &[u8]) {
        if let Some(tree) = &mut self.tree {
            tree.invalidate_path(path);
        }
    }

    /// True if the index has a resolve undo (`REUC`) extension, possibly
    /// an empty one (git keeps an emptied extension until it is cleared).
    pub fn has_resolve_undo(&self) -> bool {
        self.resolve_undo.is_some()
    }

    /// The records of the resolve undo extension (gitformat-index(5),
    /// "Resolve undo"): per path the mode and id of stages 1-3 (`None` for
    /// a missing stage), sorted by path.
    pub fn resolve_undo(&self) -> &[ResolveUndo] {
        self.resolve_undo.as_deref().unwrap_or_default()
    }

    /// A copy of [`Index::resolve_undo`], for callers that edit the index
    /// while walking the records.
    pub fn resolve_undo_records(&self) -> Vec<ResolveUndo> {
        self.resolve_undo().to_vec()
    }

    /// Records the conflict stages 1-3 of `path` in the resolve undo
    /// extension, replacing an older record of the path.
    pub fn record_resolve_undo(&mut self, path: &[u8], stages: [Option<(u32, ObjectId)>; 3]) {
        let records = self.resolve_undo.get_or_insert_with(Vec::new);
        match records.binary_search_by(|r| r.path.as_slice().cmp(path)) {
            Ok(i) => records[i].stages = stages,
            Err(i) => records.insert(
                i,
                ResolveUndo {
                    path: path.to_vec(),
                    stages,
                },
            ),
        }
    }

    /// Notes a removed entry: a conflict stage goes into the slot of its
    /// stage in the record of its path (other slots of an existing record
    /// stay), as git does whenever an unmerged entry leaves the index.
    pub(crate) fn note_removed(&mut self, e: &Entry) {
        if self.untracked.is_some() && self.path_range(&e.path).is_empty() {
            self.untracked_changed(&e.path);
        }
        let slot = match e.stage.get() {
            0 => return,
            s => usize::from(s) - 1,
        };
        let records = self.resolve_undo.get_or_insert_with(Vec::new);
        let i = match records.binary_search_by(|r| r.path.as_slice().cmp(&e.path)) {
            Ok(i) => i,
            Err(i) => {
                records.insert(
                    i,
                    ResolveUndo {
                        path: e.path.to_vec(),
                        stages: [None; 3],
                    },
                );
                i
            }
        };
        records[i].stages[slot] = Some((e.mode.0, e.id));
    }

    /// Drops the resolve undo record of `path`; returns it if there was
    /// one. The extension stays, possibly empty.
    pub fn remove_resolve_undo(&mut self, path: &[u8]) -> Option<ResolveUndo> {
        let records = self.resolve_undo.as_mut()?;
        let i = records
            .binary_search_by(|r| r.path.as_slice().cmp(path))
            .ok()?;
        Some(records.remove(i))
    }

    /// The untracked cache (`UNTR`), if the index has one.
    pub fn untracked_cache(&self) -> Option<&UntrackedCache> {
        self.untracked.as_ref()
    }

    /// The untracked cache, mutable.
    pub fn untracked_cache_mut(&mut self) -> Option<&mut UntrackedCache> {
        self.untracked.as_mut()
    }

    /// Replaces (or with `None` removes) the untracked cache.
    pub fn set_untracked_cache(&mut self, cache: Option<UntrackedCache>) {
        self.untracked = cache;
    }

    /// Takes the untracked cache out, e.g. while the entries are rebuilt
    /// from trees (which must not invalidate it entry by entry).
    pub fn take_untracked_cache(&mut self) -> Option<UntrackedCache> {
        self.untracked.take()
    }

    /// A path appeared in or vanished from the index: the untracked cache
    /// no longer knows the directories leading to it.
    fn untracked_changed(&mut self, path: &[u8]) {
        if let Some(uc) = &mut self.untracked {
            uc.invalidate_path(path);
        }
    }

    /// The checksum of the shared index this index was read with, if it
    /// is a split index (null for a split index without shared index).
    pub fn shared_index(&self) -> Option<&ObjectId> {
        self.split.as_ref().map(|s| &s.base_id)
    }

    /// Drops the resolve undo extension.
    pub fn clear_resolve_undo(&mut self) {
        self.resolve_undo = None;
    }

    /// Recreates the conflict of `path` from its resolve undo record
    /// (`git update-index --unresolve`): the stage-0 entry is removed, the
    /// recorded stages are added and the record is dropped. Returns false
    /// (and changes nothing) without a record.
    pub fn unresolve(&mut self, path: &[u8]) -> bool {
        let Some(record) = self.remove_resolve_undo(path) else {
            return false;
        };
        let range = self.path_range(path);
        if !range.is_empty() {
            self.invalidate_path(path);
        }
        // Stage 0 goes; recorded stages replace what is there.
        self.entries.drain(range.clone()).for_each(drop);
        let mut pos = range.start;
        for (k, s) in record.stages.iter().enumerate() {
            if let Some((mode, id)) = s {
                let stage = Stage::new(k as u8 + 1).expect("stage 1-3");
                self.entries
                    .insert(pos, Entry::new(path.to_vec(), stage, Mode(*mode), *id));
                pos += 1;
            }
        }
        true
    }
}

/// One record of the resolve undo extension, see
/// [`Index::resolve_undo_records`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveUndo {
    pub path: Vec<u8>,
    /// Mode and id of stages 1, 2 and 3.
    pub stages: [Option<(u32, ObjectId)>; 3],
}

/// Parses a `REUC` extension: per path the NUL-terminated name, three
/// NUL-terminated octal modes and one object name per non-zero mode. A
/// damaged record ends the list.
pub(crate) fn parse_resolve_undo(mut data: &[u8], kind: HashKind) -> Vec<ResolveUndo> {
    let n = kind.byte_len();
    let mut records = Vec::new();
    let take = |data: &mut &[u8]| -> Option<Vec<u8>> {
        let nul = data.iter().position(|&b| b == 0)?;
        let s = data[..nul].to_vec();
        *data = &data[nul + 1..];
        Some(s)
    };
    'parse: while !data.is_empty() {
        let Some(path) = take(&mut data) else { break };
        let mut modes = [0u32; 3];
        for m in &mut modes {
            let Some(v) = take(&mut data)
                .and_then(|s| String::from_utf8(s).ok())
                .and_then(|s| u32::from_str_radix(&s, 8).ok())
            else {
                break 'parse;
            };
            *m = v;
        }
        let mut stages = [None; 3];
        for (k, m) in modes.into_iter().enumerate() {
            if m != 0 {
                let Some(id) = data
                    .get(..n)
                    .and_then(|b| ObjectId::from_bytes(kind, b).ok())
                else {
                    break 'parse;
                };
                stages[k] = Some((m, id));
                data = &data[n..];
            }
        }
        records.push(ResolveUndo { path, stages });
    }
    // Lookups rely on the order git writes the records in.
    records.sort_by(|a, b| a.path.cmp(&b.path));
    records
}

/// Serializes resolve undo records (see [`parse_resolve_undo`]).
pub(crate) fn write_resolve_undo(records: &[ResolveUndo], out: &mut Vec<u8>) {
    for r in records {
        out.extend_from_slice(&r.path);
        out.push(0);
        for s in &r.stages {
            out.extend_from_slice(format!("{:o}", s.map_or(0, |s| s.0)).as_bytes());
            out.push(0);
        }
        for (_, id) in r.stages.iter().flatten() {
            out.extend_from_slice(id.as_bytes());
        }
    }
}
