// SPDX-License-Identifier: MIT

//! Reading trees and blobs, and listing a tree as index entries.

use ferabido_hash::{HashKind, ObjectId};
use ferabido_index::{Entry, Mode, Stage};
use ferabido_object::{ObjectKind, RawObject, TreeIter};
use ferabido_odb::ObjectDatabase;

use crate::Error;

/// Where the engine reads objects from. Implemented for
/// [`ObjectDatabase`]; tests may provide their own.
pub trait Objects {
    /// The hash algorithm of the repository.
    fn hash_kind(&self) -> HashKind;
    /// An object, `Ok(None)` when it does not exist. The error is the
    /// message to print.
    fn read_raw(&self, id: &ObjectId) -> Result<Option<RawObject>, String>;
    /// Whether the object exists (used to validate cache tree nodes).
    fn has(&self, id: &ObjectId) -> bool;
    /// Blob `id` as a stream, if it is too large to be read into memory
    /// (`core.bigFileThreshold`); `None` for other objects. The default
    /// never streams.
    fn stream_big_blob(&self, id: &ObjectId) -> Option<Box<dyn std::io::Read + Send>> {
        let _ = id;
        None
    }

    /// Fetch the missing ones of `ids` in one batch (partial clone)
    /// before they are read one by one. The default does nothing.
    fn prefetch(&self, ids: &[ObjectId]) {
        let _ = ids;
    }

    /// Whether [`Objects::prefetch`] may fetch anything (a partial
    /// clone): otherwise the ids are not worth collecting.
    fn prefetches(&self) -> bool {
        false
    }

    /// The same object store, when it can be shared between threads
    /// (parallel checkout). The default says no.
    fn as_sync(&self) -> Option<&(dyn Objects + Sync)> {
        None
    }
}

impl Objects for ObjectDatabase {
    fn hash_kind(&self) -> HashKind {
        ObjectDatabase::hash_kind(self)
    }

    fn read_raw(&self, id: &ObjectId) -> Result<Option<RawObject>, String> {
        self.read(id).map_err(|e| e.to_string())
    }

    fn has(&self, id: &ObjectId) -> bool {
        self.contains(id)
    }

    fn stream_big_blob(&self, id: &ObjectId) -> Option<Box<dyn std::io::Read + Send>> {
        let h = self.header(id).ok()??;
        if h.kind != ObjectKind::Blob || !self.is_big(h.size) {
            return None;
        }
        let r = self.stream(id).ok()??;
        Some(Box::new(r))
    }

    fn prefetch(&self, ids: &[ObjectId]) {
        ObjectDatabase::prefetch(self, ids);
    }

    fn prefetches(&self) -> bool {
        self.lazy_fetch().is_some_and(|l| l.enabled())
    }

    fn as_sync(&self) -> Option<&(dyn Objects + Sync)> {
        Some(self)
    }
}

/// The content of blob `id`.
///
/// # Errors
/// [`Error::MissingBlob`] when it cannot be read.
pub fn read_blob(odb: &dyn Objects, id: &ObjectId) -> Result<Vec<u8>, Error> {
    match odb.read_raw(id) {
        Ok(Some(raw)) if raw.kind == ObjectKind::Blob => Ok(raw.data),
        _ => Err(Error::MissingBlob(*id)),
    }
}

/// All non-tree entries of tree `id`, recursively, as stage-0 index
/// entries without stat data, in index order. Modes are canonicalised as
/// git does when reading a tree.
///
/// # Errors
/// [`Error::MissingTree`] for a tree that cannot be read,
/// [`Error::MissingSubtree`] for one of its subtrees,
/// [`Error::CorruptTree`] for one that cannot be parsed.
pub fn tree_entries(odb: &dyn Objects, id: &ObjectId) -> Result<Vec<Entry>, Error> {
    tree_entries_skipping(odb, id, &|_| false)
}

/// [`tree_entries`] without the files below the directories (paths with
/// trailing `/`) for which `skip` is true: those trees are not read.
pub fn tree_entries_skipping(
    odb: &dyn Objects,
    id: &ObjectId,
    skip: &dyn Fn(&[u8]) -> bool,
) -> Result<Vec<Entry>, Error> {
    let mut out = Vec::new();
    walk(odb, id, &mut Vec::new(), skip, &mut |path, mode, id| {
        out.push(Entry::new(path, Stage::MERGED, mode, id));
    })?;
    out.sort_by(|a, b| a.path().cmp(b.path()));
    Ok(out)
}

/// A file of a tree: what a stage-0 index entry of it holds besides the
/// (empty) stat data, at half the size of an [`Entry`] (a tree of 845,000
/// files lists them in 47 MB instead of 95 MB).
#[derive(Debug, Clone)]
pub(crate) struct TreeFile {
    path: std::sync::Arc<[u8]>,
    id: ObjectId,
    mode: Mode,
}

impl TreeFile {
    pub(crate) fn path(&self) -> &[u8] {
        &self.path
    }

    /// The index entry of the file (sharing the path).
    pub(crate) fn entry(&self) -> Entry {
        Entry::new_shared(self.path.clone(), Stage::MERGED, self.mode, self.id)
    }
}

/// [`tree_entries_skipping`] as [`TreeFile`]s.
pub(crate) fn tree_files_skipping(
    odb: &dyn Objects,
    id: &ObjectId,
    skip: &dyn Fn(&[u8]) -> bool,
) -> Result<Vec<TreeFile>, Error> {
    let mut out = Vec::new();
    walk(odb, id, &mut Vec::new(), skip, &mut |path, mode, id| {
        out.push(TreeFile {
            path: path.into(),
            id,
            mode,
        });
    })?;
    out.sort_by(|a, b| a.path().cmp(b.path()));
    Ok(out)
}

/// The directories (with trailing `/`) that trees `a` and `b` have as
/// the same tree, outermost only, with that tree: the files below them
/// are the same in both. A tree that cannot be read or names an entry
/// twice is not looked into (none of its directories is listed).
pub fn equal_subtrees(odb: &dyn Objects, a: &ObjectId, b: &ObjectId) -> Vec<(Vec<u8>, ObjectId)> {
    let mut out = Vec::new();
    if a != b {
        equal_below(odb, a, b, &mut Vec::new(), &mut out);
    }
    out.sort();
    out
}

fn equal_below(
    odb: &dyn Objects,
    a: &ObjectId,
    b: &ObjectId,
    base: &mut Vec<u8>,
    out: &mut Vec<(Vec<u8>, ObjectId)>,
) {
    let subtrees = |id: &ObjectId| -> Option<std::collections::HashMap<Vec<u8>, ObjectId>> {
        let raw = match odb.read_raw(id) {
            Ok(Some(raw)) if raw.kind == ObjectKind::Tree => raw,
            _ => return None,
        };
        let mut names = std::collections::HashSet::new();
        let mut trees = std::collections::HashMap::new();
        for item in TreeIter::new(odb.hash_kind(), &raw.data) {
            let e = item.ok()?;
            if !names.insert(e.name.to_vec()) {
                return None;
            }
            if ferabido_object::EntryMode::from_bits(e.mode_bits).is_tree() {
                trees.insert(e.name.to_vec(), e.oid);
            }
        }
        Some(trees)
    };
    let (Some(ta), Some(tb)) = (subtrees(a), subtrees(b)) else {
        return;
    };
    for (name, ida) in &ta {
        let Some(idb) = tb.get(name) else { continue };
        let len = base.len();
        base.extend_from_slice(name);
        base.push(b'/');
        if ida == idb {
            out.push((base.clone(), *ida));
        } else {
            equal_below(odb, ida, idb, base, out);
        }
        base.truncate(len);
    }
}

/// The object at `path` (no trailing slash) below tree `id`, if any.
pub fn tree_lookup(odb: &dyn Objects, id: &ObjectId, path: &[u8]) -> Option<ObjectId> {
    let mut cur = *id;
    for name in path.split(|&b| b == b'/') {
        let raw = match odb.read_raw(&cur) {
            Ok(Some(raw)) if raw.kind == ObjectKind::Tree => raw,
            _ => return None,
        };
        cur = TreeIter::new(odb.hash_kind(), &raw.data)
            .filter_map(Result::ok)
            .find(|e| e.name == name)?
            .oid;
    }
    Some(cur)
}

fn walk(
    odb: &dyn Objects,
    id: &ObjectId,
    base: &mut Vec<u8>,
    skip: &dyn Fn(&[u8]) -> bool,
    out: &mut dyn FnMut(&[u8], Mode, ObjectId),
) -> Result<(), Error> {
    let raw = match odb.read_raw(id) {
        Ok(Some(raw)) if raw.kind == ObjectKind::Tree => raw,
        _ => return Err(Error::MissingTree(*id)),
    };
    // A broken tree can name an entry twice as a file (or submodule) and
    // as a directory; git's tree walk sees only the first of them. (Two
    // files of one name both reach the index, where git reports them.)
    let mut seen = std::collections::HashMap::new();
    for item in TreeIter::new(odb.hash_kind(), &raw.data) {
        let e = item.map_err(|e| Error::CorruptTree(e.to_string()))?;
        let is_tree = ferabido_object::EntryMode::from_bits(e.mode_bits).is_tree();
        if *seen.entry(e.name).or_insert(is_tree) != is_tree {
            continue;
        }
        let len = base.len();
        base.extend_from_slice(e.name);
        let mode = ferabido_object::EntryMode::from_bits(e.mode_bits).canonical();
        if mode.is_tree() {
            base.push(b'/');
            if skip(base) {
                base.truncate(len);
                continue;
            }
            walk(odb, &e.oid, base, skip, out).map_err(|err| match err {
                Error::MissingTree(id) => Error::MissingSubtree(id),
                other => other,
            })?;
        } else {
            if base.len() > ferabido_index::MAX_ENTRY_PATH_LEN {
                return Err(Error::PathTooLong(base.len()));
            }
            out(base, Mode(mode.bits()), e.oid);
        }
        base.truncate(len);
    }
    Ok(())
}
