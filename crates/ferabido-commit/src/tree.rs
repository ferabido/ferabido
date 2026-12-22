// SPDX-License-Identifier: MIT
//! Tree objects from an index (Documentation/git-write-tree.adoc).

use ferabido_hash::ObjectId;
use ferabido_index::{CacheTree, Entry, Index, TreeNode};
use ferabido_object::{EntryMode, ObjectKind, Tree, TreeEntry};
use ferabido_odb::ObjectDatabase;

/// Options of [`write_tree`].
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteTreeOptions<'a> {
    /// Do not check that the blobs the index names exist (`--missing-ok`).
    pub missing_ok: bool,
    /// Write only the tree of this directory (`--prefix=<dir>/`).
    pub prefix: Option<&'a str>,
}

/// Why no tree was written.
#[derive(Debug)]
pub enum WriteTreeError {
    /// The index has conflict entries; the paths in index order, each once.
    Unmerged(Vec<Vec<u8>>),
    /// An entry is also the leading directory of other entries (a corrupt
    /// index); each such entry once, with the first path below it.
    DirectoryFile(Vec<(Vec<u8>, Vec<u8>)>),
    /// An entry names an object that does not exist.
    MissingObject {
        mode: u32,
        id: ObjectId,
        path: Vec<u8>,
    },
    /// No entry lies below the prefix.
    PrefixNotFound(String),
    /// An entry has a mode trees cannot hold.
    BadMode,
    /// Writing an object failed.
    Odb(ferabido_odb::Error),
}

impl std::fmt::Display for WriteTreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteTreeError::Odb(e) => e.fmt(f),
            other => write!(f, "{other:?}"),
        }
    }
}

impl std::error::Error for WriteTreeError {}

/// An index entry a tree is written for (a reference: an index of
/// 845,000 entries would need 47 MB for copies of path, mode and id).
type Item<'a> = &'a Entry;

/// Reports an index entry whose object does not exist.
type MissingCheck<'a> = &'a dyn Fn(&Item<'_>) -> Option<WriteTreeError>;

/// Write the trees for `index` (or its `prefix` subdirectory) and return
/// the top tree's id. Intent-to-add entries are left out; gitlinks are not
/// checked for existence.
pub fn write_tree(
    odb: &ObjectDatabase,
    index: &Index,
    opts: &WriteTreeOptions<'_>,
) -> Result<ObjectId, WriteTreeError> {
    build_trees(odb, index, None, opts, false).map(|(id, _)| id)
}

/// [`write_tree`], also returning the cache tree (`TREE` extension) that
/// describes the written trees. There is none for a `prefix` or when the
/// index has intent-to-add entries (their directories have no valid tree).
pub fn write_tree_cached(
    odb: &ObjectDatabase,
    index: &Index,
    opts: &WriteTreeOptions<'_>,
) -> Result<(ObjectId, Option<CacheTree>), WriteTreeError> {
    build_trees(odb, index, None, opts, true)
}

/// [`write_tree_cached`] with `old` as the index's cache tree (taken out
/// of it, [`Index::take_cache_tree`]): its valid nodes move into the
/// cache tree returned instead of being copied (on winget-pkgs, 845,000
/// files, a copy is 30 MB).
pub fn write_tree_cached_from(
    odb: &ObjectDatabase,
    index: &Index,
    old: Option<CacheTree>,
    opts: &WriteTreeOptions<'_>,
) -> Result<(ObjectId, Option<CacheTree>), WriteTreeError> {
    build_trees(odb, index, Some(old), opts, true)
}

/// [`write_tree_cached`]; `old`, if given, stands for the index's cache
/// tree. Without `keep` the cache tree returned is only the top node (the
/// valid nodes reused are not copied).
fn build_trees(
    odb: &ObjectDatabase,
    index: &Index,
    old: Option<Option<CacheTree>>,
    opts: &WriteTreeOptions<'_>,
    keep: bool,
) -> Result<(ObjectId, Option<CacheTree>), WriteTreeError> {
    let has_ita = index.entries().iter().any(|e| e.flags.intent_to_add);
    let mut items: Vec<Item<'_>> = Vec::with_capacity(index.entries().len());
    let mut unmerged: Vec<Vec<u8>> = Vec::new();
    for e in index.entries() {
        if e.stage().get() != 0 {
            if unmerged.last().map(Vec::as_slice) != Some(e.path()) {
                unmerged.push(e.path().to_vec());
            }
            continue;
        }
        if e.flags.intent_to_add {
            continue;
        }
        items.push(e);
    }
    if !unmerged.is_empty() {
        return Err(WriteTreeError::Unmerged(unmerged));
    }
    let conflicts = directory_file_conflicts(index);
    if !conflicts.is_empty() {
        return Err(WriteTreeError::DirectoryFile(conflicts));
    }
    // A null object id is never valid, not even for a gitlink.
    if let Some(e) = items.iter().find(|e| e.id.is_null()) {
        return Err(WriteTreeError::MissingObject {
            mode: e.mode.0,
            id: e.id,
            path: e.path().to_vec(),
        });
    }
    // Whether an object the index names exists: the pack indexes and the
    // loose objects answer that without reading it; only then is the
    // header looked up (which may fetch it from a promisor remote).
    let exists = |id: &ObjectId| odb.contains(id) || matches!(odb.header(id), Ok(Some(_)));
    let missing = |item: &Item<'_>| -> Option<WriteTreeError> {
        let mode = item.mode.0;
        (mode & 0o170000 != 0o160000 && !exists(&item.id)).then(|| WriteTreeError::MissingObject {
            mode,
            id: item.id,
            path: item.path().to_vec(),
        })
    };
    if let Some(p) = opts.prefix {
        if !opts.missing_ok {
            if let Some(e) = items.iter().find_map(&missing) {
                return Err(e);
            }
        }
        let dir = p.trim_end_matches('/');
        if !dir.is_empty() {
            let want = format!("{dir}/");
            let sub: Vec<Item<'_>> = items
                .iter()
                .filter(|it| it.path().starts_with(want.as_bytes()))
                .copied()
                .collect();
            if sub.is_empty() {
                return Err(WriteTreeError::PrefixNotFound(p.to_owned()));
            }
            let b = Builder {
                odb,
                check: None,
                exists: &exists,
                present: Vec::new(),
                keep,
            };
            return b
                .build(&sub, want.len(), b"", None, 0)
                .map(|(id, _)| (id, None));
        }
    }
    // The valid parts of the index's cache tree stand for the trees below
    // them, as in git: those are neither checked nor written again.
    let (owned, borrowed) = match old {
        _ if has_ita => (None, None),
        Some(old) => (old.map(|c| c.root), None),
        None => (None, index.cache_tree().map(|c| &c.root)),
    };
    let cached = owned.as_ref().or(borrowed);
    let check = (!opts.missing_ok && opts.prefix.is_none()).then_some(&missing as MissingCheck<'_>);
    let present = if check.is_some() {
        let mut wanted = Vec::new();
        plan(&items, 0, cached, 0, &mut wanted);
        prefetch(odb, &items, &wanted)
    } else {
        Vec::new()
    };
    let b = Builder {
        odb,
        check,
        exists: &exists,
        present,
        keep,
    };
    let cached = match owned {
        Some(node) => Some(Cached::Own(node)),
        None => borrowed.map(Cached::Ref),
    };
    let (id, root) = b.build(&items, 0, b"", cached, 0)?;
    Ok((id, (!has_ita).then_some(CacheTree { root })))
}

/// Entries of `index` whose path is also the leading directory of another
/// entry, each paired with the first such path. The other paths need not
/// follow directly: `docs-internal/x` sorts between `docs` and `docs/x`.
fn directory_file_conflicts(index: &Index) -> Vec<(Vec<u8>, Vec<u8>)> {
    let entries = index.entries();
    let mut out = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        // Every path sorting between `e` and `e/...` starts with `e`: when
        // the next entry does not, nothing lies below `e`.
        if !entries
            .get(i + 1)
            .is_some_and(|n| n.path().starts_with(e.path()))
        {
            continue;
        }
        let mut dir = e.path().to_vec();
        dir.push(b'/');
        let rest = &entries[i + 1..];
        let at = rest.partition_point(|o| o.path() < dir.as_slice());
        if let Some(o) = rest.get(at) {
            if o.path().starts_with(&dir) {
                out.push((e.path().to_vec(), o.path().to_vec()));
            }
        }
    }
    out
}

/// Positions (in `items`) of the entries [`Builder::build`] checks for
/// existence: those outside the valid parts of the cache tree `cached`.
/// A valid node counts as reusable here; should its tree be missing, the
/// build checks the entries below it one by one.
fn plan(
    items: &[Item<'_>],
    strip: usize,
    cached: Option<&TreeNode>,
    at: usize,
    out: &mut Vec<usize>,
) {
    if let Some(node) = cached {
        if node.id().is_some() && node.entry_count().map(|c| c as usize) == Some(items.len()) {
            return;
        }
    }
    let lookup = Children::new(cached.map_or(&[], |n| &n.children));
    let mut i = 0;
    while i < items.len() {
        let rest = &items[i].path()[strip..];
        match rest.iter().position(|&c| c == b'/') {
            Some(slash) if !(slash + 1 == rest.len() && items[i].mode.0 & 0o170000 == 0o040000) => {
                let name = &rest[..=slash];
                let mut j = i + 1;
                while j < items.len() && items[j].path()[strip..].starts_with(name) {
                    j += 1;
                }
                let sub = cached.and_then(|n| {
                    lookup
                        .find(&n.children, &rest[..slash])
                        .map(|at| &n.children[at])
                });
                plan(&items[i..j], strip + slash + 1, sub, at + i, out);
                i = j;
            }
            _ => {
                if items[i].mode.0 & 0o170000 != 0o160000 {
                    out.push(at + i);
                }
                i += 1;
            }
        }
    }
}

/// The subdirectories of a cache tree node, found by name. A directory
/// with thousands of subdirectories (nixpkgs' `pkgs/by-name/*`) would
/// otherwise be searched once per subdirectory. git stores them ordered by
/// name length, then name; any other order is sorted here first.
enum Children {
    /// Few or none: searched one by one.
    Scan,
    /// Ordered by name length, then name.
    Ordered,
    /// The positions in that order (the stored order was another).
    Sorted(Vec<usize>),
}

impl Children {
    /// Below this many subdirectories a plain scan is as fast.
    const SCAN: usize = 16;

    fn new(all: &[TreeNode]) -> Self {
        if all.len() <= Self::SCAN {
            return Children::Scan;
        }
        if all.is_sorted_by(|a, b| Self::order(&a.name, &b.name).is_le()) {
            return Children::Ordered;
        }
        let mut sorted: Vec<usize> = (0..all.len()).collect();
        sorted.sort_by(|&a, &b| Self::order(&all[a].name, &all[b].name));
        Children::Sorted(sorted)
    }

    fn order(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    }

    /// The position in `all` (the nodes this was made for) of the first
    /// subdirectory `name`, as a scan finds it (the sort is stable).
    fn find(&self, all: &[TreeNode], name: &[u8]) -> Option<usize> {
        match self {
            Children::Scan => all.iter().position(|c| c.name == name),
            Children::Ordered => {
                let at = all.partition_point(|c| Self::order(&c.name, name).is_lt());
                all.get(at).filter(|c| c.name == name).map(|_| at)
            }
            Children::Sorted(sorted) => {
                let at = sorted.partition_point(|&i| Self::order(&all[i].name, name).is_lt());
                sorted.get(at).copied().filter(|&i| all[i].name == name)
            }
        }
    }
}

/// A cache tree node a tree is built with: borrowed from the index, or
/// owned ([`write_tree_cached_from`]), when its valid parts move into the
/// new cache tree.
enum Cached<'c> {
    Ref(&'c TreeNode),
    Own(TreeNode),
}

impl Cached<'_> {
    fn node(&self) -> &TreeNode {
        match self {
            Cached::Ref(n) => n,
            Cached::Own(n) => n,
        }
    }
}

/// The subdirectories of a [`Cached`] node, to be found by name.
enum Below<'c> {
    None,
    Ref(&'c [TreeNode], Children),
    Own(Vec<TreeNode>, Children),
}

impl<'c> Below<'c> {
    fn new(cached: Option<Cached<'c>>) -> Self {
        match cached {
            None => Below::None,
            Some(Cached::Ref(n)) => Below::Ref(&n.children, Children::new(&n.children)),
            Some(Cached::Own(n)) => {
                let lookup = Children::new(&n.children);
                Below::Own(n.children, lookup)
            }
        }
    }

    /// The subdirectory `name`; an owned one is taken out (an invalid node
    /// with the name is left in its place).
    fn take(&mut self, name: &[u8]) -> Option<Cached<'c>> {
        match self {
            Below::None => None,
            Below::Ref(all, lookup) => lookup.find(all, name).map(|at| Cached::Ref(&all[at])),
            Below::Own(all, lookup) => lookup.find(all, name).map(|at| {
                let slot = &mut all[at];
                let mut node = std::mem::replace(slot, TreeNode::new_invalid(Vec::new()));
                std::mem::swap(&mut node.name, &mut slot.name);
                Cached::Own(node)
            }),
        }
    }
}

/// Which of the `wanted` items (positions in `items`) are known to exist:
/// the pack indexes and loose objects are asked ahead of the build, on
/// several threads for a large index. Only presence is recorded; an
/// object not found is left to the build's own check (which reports it,
/// or fetches it from a promisor remote).
fn prefetch(odb: &ObjectDatabase, items: &[Item<'_>], wanted: &[usize]) -> Vec<bool> {
    // Below this many lookups threads do not pay off.
    const PER_THREAD: usize = 1024;
    let mut present = vec![false; items.len()];
    // (Asking for the number of CPUs reads files: only when it matters.)
    let wanted_threads = 8.min(wanted.len() / PER_THREAD);
    let threads = if wanted_threads > 1 {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(wanted_threads)
    } else {
        1
    };
    if threads == 1 {
        for &p in wanted {
            present[p] = odb.contains(&items[p].id);
        }
        return present;
    }
    // Filled in place: memory first allocated on a thread costs that
    // thread pages of its own.
    let mut hits = vec![false; wanted.len()];
    let chunk = wanted.len().div_ceil(threads);
    std::thread::scope(|s| {
        for (part, out) in wanted.chunks(chunk).zip(hits.chunks_mut(chunk)) {
            s.spawn(move || {
                for (&p, hit) in part.iter().zip(out) {
                    *hit = odb.contains(&items[p].id);
                }
            });
        }
    });
    for (&p, hit) in wanted.iter().zip(hits) {
        present[p] = hit;
    }
    present
}

/// Writes trees for [`write_tree_cached`].
struct Builder<'a> {
    odb: &'a ObjectDatabase,
    /// Reports a blob (or sparse directory tree) that does not exist.
    check: Option<MissingCheck<'a>>,
    exists: &'a dyn Fn(&ObjectId) -> bool,
    /// Per position in the items of the whole build: known to exist
    /// ([`prefetch`]); empty when nothing was looked up ahead.
    present: Vec<bool>,
    /// Whether the cache tree nodes are wanted: without, a reused node is
    /// returned without its subdirectories (copying them costs time and
    /// memory for nothing).
    keep: bool,
}

impl Builder<'_> {
    /// The valid node of `cached` that covers exactly `items`, when its
    /// tree exists.
    fn reusable(&self, node: &TreeNode, items: usize) -> bool {
        node.id().is_some_and(|id| {
            node.entry_count().map(|c| c as usize) == Some(items) && (self.exists)(id)
        })
    }

    /// Whether the object of the item at position `at` must be checked.
    fn unverified(&self, at: usize) -> bool {
        !self.present.get(at).copied().unwrap_or(false)
    }

    /// Build the tree for `items` (in index order), whose paths all share
    /// the first `strip` bytes; `cached` is the cache tree node of this
    /// directory, if any; `at` the position of `items[0]` in the whole build.
    fn build(
        &self,
        items: &[Item<'_>],
        strip: usize,
        name: &[u8],
        cached: Option<Cached<'_>>,
        at: usize,
    ) -> Result<(ObjectId, TreeNode), WriteTreeError> {
        if let Some(c) = cached
            .as_ref()
            .filter(|c| self.reusable(c.node(), items.len()))
        {
            let n = c.node();
            let id = *n.id().expect("valid node");
            let mut node = match cached {
                Some(Cached::Own(n)) if self.keep => n,
                Some(Cached::Ref(n)) if self.keep => n.clone(),
                _ => TreeNode::new_valid(Vec::new(), n.entry_count().expect("valid node"), id),
            };
            node.name = name.to_vec();
            return Ok((id, node));
        }
        let mut lookup = Below::new(cached);
        let mut tree = Tree::new();
        let mut children = Vec::new();
        let mut i = 0;
        while i < items.len() {
            let rest = &items[i].path()[strip..];
            match rest.iter().position(|&c| c == b'/') {
                None => {
                    if let Some(e) = self
                        .check
                        .filter(|_| self.unverified(at + i))
                        .and_then(|c| c(&items[i]))
                    {
                        return Err(e);
                    }
                    let mode = EntryMode::from_bits(items[i].mode.0);
                    tree.entries.push(TreeEntry::new(mode, rest, items[i].id));
                    i += 1;
                }
                // A sparse directory entry (gitformat-index(5)): the tree as
                // it is, a cache tree leaf covering this one entry.
                Some(slash)
                    if slash + 1 == rest.len() && items[i].mode.0 & 0o170000 == 0o040000 =>
                {
                    if let Some(e) = self
                        .check
                        .filter(|_| self.unverified(at + i))
                        .and_then(|c| c(&items[i]))
                    {
                        return Err(e);
                    }
                    let dir = &rest[..slash];
                    let mode = EntryMode::from_bits(0o40000);
                    tree.entries.push(TreeEntry::new(mode, dir, items[i].id));
                    children.push(TreeNode::new_valid(dir.to_vec(), 1, items[i].id));
                    i += 1;
                }
                Some(slash) => {
                    let name = &rest[..=slash];
                    let mut j = i + 1;
                    while j < items.len() && items[j].path()[strip..].starts_with(name) {
                        j += 1;
                    }
                    let dir = &rest[..slash];
                    let sub = lookup.take(dir);
                    let (oid, node) =
                        self.build(&items[i..j], strip + slash + 1, dir, sub, at + i)?;
                    children.push(node);
                    let mode = EntryMode::from_bits(0o40000);
                    tree.entries.push(TreeEntry::new(mode, dir, oid));
                    i = j;
                }
            }
        }
        tree.entries.sort_by(TreeEntry::cmp_tree_order);
        let id = self
            .odb
            .write(ObjectKind::Tree, &tree.serialize())
            .map_err(WriteTreeError::Odb)?;
        // Subtrees are kept ordered by name length, then name.
        children.sort_by(|a, b| a.name.len().cmp(&b.name.len()).then(a.name.cmp(&b.name)));
        let count = u32::try_from(items.len()).unwrap_or(u32::MAX);
        let mut node = TreeNode::new_valid(name.to_vec(), count, id);
        node.children = children;
        Ok((id, node))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(children: &[&str]) -> TreeNode {
        let mut n = TreeNode::new_invalid("");
        n.children = children.iter().map(|c| TreeNode::new_invalid(*c)).collect();
        n
    }

    fn names(count: usize) -> Vec<String> {
        (0..count).map(|i| format!("d{}", i * 7 % count)).collect()
    }

    #[test]
    fn children_found_in_any_order() {
        for count in [0, 3, Children::SCAN, Children::SCAN + 1, 200] {
            let all = names(count);
            let refs: Vec<&str> = all.iter().map(String::as_str).collect();
            // As stored by git (length, then name), and in another order.
            let mut ordered = refs.clone();
            ordered.sort_by(|a, b| Children::order(a.as_bytes(), b.as_bytes()));
            for n in [node(&ordered), node(&refs)] {
                let lookup = Children::new(&n.children);
                for name in &refs {
                    let at = lookup.find(&n.children, name.as_bytes()).expect("present");
                    assert_eq!(n.children[at].name, name.as_bytes());
                }
                assert!(lookup.find(&n.children, b"missing").is_none());
                assert!(lookup.find(&n.children, b"d").is_none());
            }
        }
    }

    #[test]
    fn children_first_of_equal_names() {
        let mut names: Vec<String> = (0..40).map(|i| format!("x{i:02}")).collect();
        names.reverse();
        names.push("x05".into());
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut n = node(&refs);
        let last = n.children.len() - 1;
        n.children[last] =
            TreeNode::new_valid("x05", 1, ObjectId::null(ferabido_hash::HashKind::Sha1));
        let lookup = Children::new(&n.children);
        // The scan would find the first (invalid) one.
        let at = lookup.find(&n.children, b"x05").expect("present");
        assert!(!n.children[at].is_valid());
    }

    #[test]
    fn owned_children_are_taken_once() {
        let all = names(40);
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let mut n = node(&refs);
        n.children[3] =
            TreeNode::new_valid(refs[3], 2, ObjectId::null(ferabido_hash::HashKind::Sha1));
        let mut below = Below::new(Some(Cached::Own(n)));
        let taken = below.take(refs[3].as_bytes()).expect("present");
        assert!(taken.node().is_valid());
        assert_eq!(taken.node().entry_count(), Some(2));
        // What is left in its place still has the name, but is invalid.
        let again = below.take(refs[3].as_bytes()).expect("present");
        assert!(!again.node().is_valid());
        assert!(below.take(b"missing").is_none());
    }
}
