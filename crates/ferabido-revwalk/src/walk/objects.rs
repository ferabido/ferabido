// SPDX-License-Identifier: MIT
//! Listing the trees and blobs of a walk (`rev-list --objects`).
//!
//! Written from `Documentation/rev-list-options.adoc` ("Object Traversal")
//! and the observable output of `git rev-list --objects`:
//!
//! - every object is listed once, with a name: the path of a tree or blob
//!   below the commit's root tree (the root tree itself has an empty
//!   name), the tag name for a tag;
//! - a tree is listed before its entries, which follow in tree order, each
//!   subtree directly followed by its own entries;
//! - excluded objects are not listed: the trees of the excluded parents of
//!   listed commits ("edges") and excluded tree or blob arguments, with
//!   everything below them;
//! - submodule entries (gitlinks) are not followed.
//!
//! With an object filter ([`ObjectLister::set_object_filter`], see
//! `ferabido_pack::write::FilterState`) objects are shown, remembered and
//! entered as the filter decides; a tree whose entries are skipped is
//! reported to [`ObjectLister::set_skip_hook`] (git traces it).
//! A [`TreeSource`] decides what happens with missing trees and blobs
//! ([`TreeSource::tree_or_missing`], [`TreeSource::blob`]).

use ferabido_hash::{ObjectId, OidMap, OidSet};
use ferabido_pack::write::{FilterState, Verdict};

use super::seen::SeenSet;

/// The kind of a tree entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    /// A subtree.
    Tree,
    /// A blob (file or symlink).
    Blob,
    /// A gitlink (submodule commit), not followed.
    Gitlink,
}

/// One entry of a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeItem {
    /// Entry kind.
    pub kind: ItemKind,
    /// Entry name.
    pub name: Vec<u8>,
    /// Object id.
    pub id: ObjectId,
}

/// One entry of [`TreeEntries`]: its name is `data[name_start..name_end]`,
/// its id follows one byte after the name.
#[derive(Debug, Clone, Copy)]
struct Entry {
    name_start: u32,
    name_end: u32,
    kind: ItemKind,
}

/// An entry the lister has to look at.
#[derive(Debug, Clone, Copy)]
struct Todo {
    /// Which entry.
    entry: u32,
    /// The object is known to be listed already.
    seen: bool,
}

impl Entry {
    /// Where the entry starts in a tree written git's way (at its mode).
    fn start(&self) -> usize {
        let mode = if self.kind == ItemKind::Tree { 6 } else { 7 };
        self.name_start as usize - mode
    }

    /// Where the entry ends (behind its id of `id_len` bytes).
    fn end(&self, id_len: usize) -> usize {
        self.name_end as usize + 1 + id_len
    }
}

/// The entries of one tree, in tree order, kept as the bytes of the tree
/// (name, one byte, id per entry) and where each entry is in them: no
/// allocation and no copy per entry; the lister reuses these buffers.
#[derive(Debug, Clone, Default)]
pub struct TreeEntries {
    data: Vec<u8>,
    items: Vec<Entry>,
    /// The byte length of the ids.
    id_len: usize,
    /// Whether `data` is the content of a tree written git's way, as
    /// [`TreeEntries::set_canonical`] took it.
    raw: bool,
    /// The lister's buffer for the paths of the entries.
    path: Vec<u8>,
    /// The lister's buffer for the entries it has to look at.
    todo: Vec<Todo>,
}

/// How git orders the entries `a` and `b` of a tree (names with whether
/// they are trees): by name, a tree as if its name ended with a slash.
fn entry_order(a: (&[u8], bool), b: (&[u8], bool)) -> std::cmp::Ordering {
    let len = a.0.len().min(b.0.len());
    let end = |(name, tree): (&[u8], bool)| match name.get(len) {
        Some(&c) => c,
        None if tree => b'/',
        None => 0,
    };
    a.0[..len].cmp(&b.0[..len]).then(end(a).cmp(&end(b)))
}

/// The number of bytes `a` and `b` start with alike.
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let len = a.len().min(b.len());
    let (a, b) = (&a[..len], &b[..len]);
    let (wide_a, _) = a.as_chunks::<32>();
    let (wide_b, _) = b.as_chunks::<32>();
    let mut at = 32
        * wide_a
            .iter()
            .zip(wide_b)
            .take_while(|(x, y)| x == y)
            .count();
    while at < len && a[at] == b[at] {
        at += 1;
    }
    at
}

/// A tree whose entries the lister has gone through, kept to compare the
/// next tree at its path with, see [`Walked`].
#[derive(Debug, Default)]
struct Kept {
    /// The content of the tree.
    data: Vec<u8>,
    /// Its entries.
    items: Vec<Entry>,
    /// The byte length of its ids.
    id_len: usize,
}

impl Kept {
    /// The memory the tree holds.
    fn footprint(&self) -> usize {
        self.data.capacity() + size_of::<Entry>() * self.items.capacity()
    }
}

/// The tree listed last at each path, to compare the next one there with.
///
/// Successive versions of a directory differ in a few entries, and all
/// entries of a tree the lister has gone through are listed (or excluded)
/// objects. So the entries a tree shares with the one before it at its
/// path need no lookup at all, and which those are is found by comparing
/// the bytes of the two trees, which costs far less than looking up every
/// id ([`TreeEntries::changed_from`]). Only kept and used for plain
/// listings: without object filter and path limiting, where "gone
/// through" means every entry was taken or passed over as taken before.
/// The kinds of the objects named on the command line were checked on
/// the way; when one more is named, the trees are forgotten.
///
/// The path only finds a tree that is likely to be similar; any tree gone
/// through would do. The memory is bounded: past [`WALKED_LIMIT`] bytes
/// all trees are dropped and collected anew.
#[derive(Debug, Default)]
struct Walked {
    trees: std::collections::HashMap<Vec<u8>, Kept>,
    /// What the trees and their paths hold.
    bytes: usize,
}

/// The most memory [`Walked`] keeps.
const WALKED_LIMIT: usize = 48 << 20;

/// The smallest tree (in entries) [`Walked`] is used for.
const WALKED_MIN_ENTRIES: usize = 32;

impl Walked {
    /// Drop all trees.
    fn forget(&mut self) {
        self.trees.clear();
        self.bytes = 0;
    }

    /// Remember `tree`, gone through at `path`, in place of the one
    /// before it. Its entry buffers stay with `tree`.
    fn keep(&mut self, path: &[u8], tree: &mut TreeEntries) {
        if !tree.raw || tree.data.len() > WALKED_LIMIT / 16 {
            return;
        }
        if self.bytes > WALKED_LIMIT {
            self.forget();
        }
        let kept = match self.trees.get_mut(path) {
            Some(kept) => {
                self.bytes -= kept.footprint();
                kept
            }
            None => {
                self.bytes += path.len() + 64;
                self.trees.entry(path.to_vec()).or_default()
            }
        };
        kept.data = std::mem::take(&mut tree.data);
        kept.items.clear();
        kept.items.extend_from_slice(&tree.items);
        kept.id_len = tree.id_len;
        self.bytes += kept.footprint();
    }
}

/// The position of the first NUL in `bytes`. Entry names are short: eight
/// bytes at a time without a call beat a vectorised search.
#[inline]
fn find_nul(bytes: &[u8]) -> Option<usize> {
    const LOW: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let (chunks, tail) = bytes.as_chunks::<8>();
    for (i, chunk) in chunks.iter().enumerate() {
        let word = u64::from_le_bytes(*chunk);
        let zeros = word.wrapping_sub(LOW) & !word & HIGH;
        if zeros != 0 {
            return Some(8 * i + (zeros.trailing_zeros() / 8) as usize);
        }
    }
    tail.iter()
        .position(|&b| b == 0)
        .map(|i| 8 * chunks.len() + i)
}

/// The kind of the entry whose mode starts `bytes` and the length of the
/// mode with its space, for the modes git writes.
#[inline]
fn canonical_mode(bytes: &[u8]) -> Option<(ItemKind, usize)> {
    /// The first `N` bytes of a word read in little-endian order.
    const fn word<const N: usize>(text: &[u8; N]) -> u64 {
        let mut w = 0;
        let mut i = 0;
        while i < N {
            w |= (text[i] as u64) << (8 * i);
            i += 1;
        }
        w
    }
    const SEVEN: u64 = (1 << 56) - 1;
    const SIX: u64 = (1 << 48) - 1;
    // An entry has at least a mode, a name, a NUL and an id.
    let first: [u8; 8] = bytes.get(..8)?.try_into().ok()?;
    let w = u64::from_le_bytes(first);
    let seven = w & SEVEN;
    if seven == word(b"100644 ") || seven == word(b"100755 ") || seven == word(b"120000 ") {
        Some((ItemKind::Blob, 7))
    } else if w & SIX == word(b"40000 ") {
        Some((ItemKind::Tree, 6))
    } else if seven == word(b"160000 ") {
        Some((ItemKind::Gitlink, 7))
    } else {
        None
    }
}

impl TreeEntries {
    /// Remove all entries.
    pub fn clear(&mut self) {
        self.data.clear();
        self.items.clear();
        self.raw = false;
    }

    /// Append an entry.
    pub fn push(&mut self, kind: ItemKind, name: &[u8], id: ObjectId) {
        let name_start = self.data.len() as u32;
        self.data.extend_from_slice(name);
        let name_end = self.data.len() as u32;
        self.data.push(0);
        self.data.extend_from_slice(id.as_bytes());
        self.id_len = id.as_bytes().len();
        self.items.push(Entry {
            name_start,
            name_end,
            kind,
        });
    }

    /// Replace the entries with those of the tree `data` if it is written
    /// the way git writes trees: every mode one of `100644`, `100755`,
    /// `120000`, `40000` and `160000`, every name non-empty, every id
    /// complete. Any other tree is handed back (`Err`, entries undefined):
    /// the caller then parses it in full to report what is wrong.
    pub fn set_canonical(
        &mut self,
        hash: ferabido_hash::HashKind,
        data: Vec<u8>,
    ) -> Result<(), Vec<u8>> {
        self.items.clear();
        self.raw = false;
        let id_len = hash.byte_len();
        if u32::try_from(data.len()).is_err() {
            return Err(data);
        }
        let mut pos = 0;
        while pos < data.len() {
            let Some((kind, skip)) = canonical_mode(&data[pos..]) else {
                return Err(data);
            };
            let name_start = pos + skip;
            let Some(nul) = find_nul(&data[name_start..]) else {
                return Err(data);
            };
            let name_end = name_start + nul;
            if nul == 0 || data.len() - name_end - 1 < id_len {
                return Err(data);
            }
            self.items.push(Entry {
                name_start: name_start as u32,
                name_end: name_end as u32,
                kind,
            });
            pos = name_end + 1 + id_len;
        }
        self.id_len = id_len;
        self.data = data;
        self.raw = true;
        Ok(())
    }

    /// The entries that are not, byte for byte, entries of `old` as well
    /// (all of them without an `old`), into `todo`.
    ///
    /// The two trees are gone through side by side. From the start of an
    /// entry in each, the bytes are compared as far as they are alike:
    /// the entries that end within that stretch are entries of both trees
    /// (both are parsed alike from there). The entry behind them differs:
    /// it is one to look at, unless it is an entry only `old` has, as the
    /// order of the names tells. A tree that is not sorted is compared
    /// badly, not wrongly.
    fn changed_from(&self, old: Option<&Kept>, todo: &mut Vec<Todo>) {
        todo.clear();
        let look_at = |i: usize| Todo {
            entry: i as u32,
            seen: false,
        };
        let mut i = 0;
        if let Some(old) = old.filter(|old| self.raw && old.id_len == self.id_len) {
            let (new, was) = (self.data.as_slice(), old.data.as_slice());
            let mut j = 0;
            while let (Some(e), Some(o)) = (self.items.get(i), old.items.get(j)) {
                let start = e.start();
                let alike = start + common_prefix(&new[start..], &was[o.start()..]);
                if e.end(self.id_len) <= alike {
                    let same = self.items[i..].partition_point(|x| x.end(self.id_len) <= alike);
                    i += same;
                    j += same;
                    continue;
                }
                let order = entry_order(
                    (
                        &new[e.name_start as usize..e.name_end as usize],
                        e.kind == ItemKind::Tree,
                    ),
                    (
                        &was[o.name_start as usize..o.name_end as usize],
                        o.kind == ItemKind::Tree,
                    ),
                );
                if order != std::cmp::Ordering::Greater {
                    todo.push(look_at(i));
                    i += 1;
                }
                if order != std::cmp::Ordering::Less {
                    j += 1;
                }
            }
        }
        todo.extend((i..self.items.len()).map(look_at));
    }

    /// The number of entries.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether there are no entries.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Entry `i`: kind, name and id.
    ///
    /// # Panics
    /// If `i >= len()`.
    pub fn get(&self, i: usize) -> (ItemKind, &[u8], ObjectId) {
        let e = self.items[i];
        let id = &self.data[e.name_end as usize + 1..][..self.id_len];
        (
            e.kind,
            &self.data[e.name_start as usize..e.name_end as usize],
            ObjectId::from_bytes_any(id).expect("an id was stored"),
        )
    }
}

/// Supplies trees to the lister.
pub trait TreeSource {
    /// Error for missing or unreadable trees.
    type Error;
    /// The entries of tree `id`, in tree order.
    fn tree(&mut self, id: &ObjectId) -> Result<Vec<TreeItem>, Self::Error>;

    /// The entries of tree `id` found at `path` while listing; `Ok(None)`
    /// for a missing tree that is to be passed over. The default reads
    /// [`TreeSource::tree`].
    fn tree_or_missing(
        &mut self,
        id: &ObjectId,
        path: &[u8],
    ) -> Result<Option<Vec<TreeItem>>, Self::Error> {
        let _ = path;
        self.tree(id).map(Some)
    }

    /// [`TreeSource::tree_or_missing`] into `out` (cleared first):
    /// `Ok(false)` for a missing tree that is to be passed over. The
    /// default copies the entries of `tree_or_missing`; a source that
    /// parses trees itself can fill `out` without allocating per entry.
    fn tree_entries(
        &mut self,
        id: &ObjectId,
        path: &[u8],
        out: &mut TreeEntries,
    ) -> Result<bool, Self::Error> {
        out.clear();
        let Some(items) = self.tree_or_missing(id, path)? else {
            return Ok(false);
        };
        for item in items {
            out.push(item.kind, &item.name, item.id);
        }
        Ok(true)
    }

    /// The next [`TreeSource::tree_entries`] reads a tree the walk does
    /// not list (the filter left it out): a missing one is not reported.
    fn set_unlisted(&mut self, unlisted: bool) {
        let _ = unlisted;
    }

    /// The next [`TreeSource::tree_entries`] reads a tree named as a start
    /// of the walk (on the command line or by a tag).
    fn set_tip(&mut self, tip: bool) {
        let _ = tip;
    }

    /// Whether blob `id` is here, without side effects: `Some(size)`
    /// (the size if known), `None` when it is missing. The default takes
    /// every blob to be there.
    fn peek_blob(&mut self, id: &ObjectId) -> Option<Option<u64>> {
        let _ = id;
        Some(None)
    }

    /// Whether blob `id` is here, when its size is not needed (no object
    /// filter). The default asks [`TreeSource::peek_blob`].
    fn has_blob(&mut self, id: &ObjectId) -> bool {
        self.peek_blob(id).is_some()
    }

    /// A blob [`TreeSource::peek_blob`] found missing is to be listed at
    /// `path`: `Ok(Some(size))` when it could be had after all (fetched),
    /// `Ok(None)` for a missing blob that is to be passed over. The
    /// default takes every blob to be there.
    fn blob(
        &mut self,
        id: &ObjectId,
        path: &[u8],
        listed: bool,
    ) -> Result<Option<Option<u64>>, Self::Error> {
        let _ = (id, path, listed);
        Ok(Some(None))
    }

    /// The tree or blob `id` named on the command line as `named` turns
    /// up as a `wanted` instead: as the root tree of a commit (`entry` is
    /// `None`) or as the entry `name` of `tree`. `Some(error)` stops the
    /// listing; the default (`None`) passes over it.
    fn unexpected_kind(
        &mut self,
        id: &ObjectId,
        named: ItemKind,
        wanted: ItemKind,
        entry: Option<(&ObjectId, &[u8])>,
    ) -> Option<Self::Error> {
        let _ = (id, named, wanted, entry);
        None
    }
}

impl<S: TreeSource + ?Sized> TreeSource for &mut S {
    type Error = S::Error;
    fn tree(&mut self, id: &ObjectId) -> Result<Vec<TreeItem>, Self::Error> {
        (**self).tree(id)
    }
    fn tree_or_missing(
        &mut self,
        id: &ObjectId,
        path: &[u8],
    ) -> Result<Option<Vec<TreeItem>>, Self::Error> {
        (**self).tree_or_missing(id, path)
    }
    fn tree_entries(
        &mut self,
        id: &ObjectId,
        path: &[u8],
        out: &mut TreeEntries,
    ) -> Result<bool, Self::Error> {
        (**self).tree_entries(id, path, out)
    }

    fn set_tip(&mut self, tip: bool) {
        (**self).set_tip(tip)
    }

    fn set_unlisted(&mut self, unlisted: bool) {
        (**self).set_unlisted(unlisted)
    }
    fn blob(
        &mut self,
        id: &ObjectId,
        path: &[u8],
        listed: bool,
    ) -> Result<Option<Option<u64>>, Self::Error> {
        (**self).blob(id, path, listed)
    }
    fn peek_blob(&mut self, id: &ObjectId) -> Option<Option<u64>> {
        (**self).peek_blob(id)
    }
    fn has_blob(&mut self, id: &ObjectId) -> bool {
        (**self).has_blob(id)
    }
    fn unexpected_kind(
        &mut self,
        id: &ObjectId,
        named: ItemKind,
        wanted: ItemKind,
        entry: Option<(&ObjectId, &[u8])>,
    ) -> Option<Self::Error> {
        (**self).unexpected_kind(id, named, wanted, entry)
    }
}

/// Decides whether a path (and whether it is a tree) of a commit's tree
/// is listed (path limiting).
pub type PathFilter = Box<dyn Fn(&[u8], bool) -> bool>;

/// Called with the path of a tree whose entries a filter skips.
pub type SkipHook = Box<dyn FnMut(&[u8])>;

/// Lists objects once each, skipping excluded ones.
pub struct ObjectLister<S: TreeSource> {
    source: S,
    seen: SeenSet,
    /// Excluded objects: everything below the trees of the excluded tips,
    /// which in a connectivity check of a fetch is every tree and blob of
    /// the repository's tip (845,000 blobs in winget-pkgs: as a general
    /// set of ids 106 MB at the peak of its growth, as a [`SeenSet`] 63).
    excluded: SeenSet,
    filter: Option<PathFilter>,
    objects: Option<FilterState<'static>>,
    /// Objects reached through a tree (or the root trees of commits): the
    /// filter applies to them even when they are named on the command
    /// line too.
    not_given: OidSet,
    /// Trees the filter wants to see again (see `FilterState::end_tree`).
    revisit: OidSet,
    on_skip: Option<SkipHook>,
    /// The kinds of the trees and blobs named on the command line.
    named: OidMap<ItemKind>,
    /// How deep below a root trees may be entered, and the error when one
    /// is deeper (`core.maxTreeDepth`).
    depth_limit: Option<DepthLimit<S::Error>>,
    /// How deep below its root the tree being listed is.
    nesting: i64,
    /// Entry buffers for the trees being listed, reused.
    buffers: Vec<TreeEntries>,
    /// The trees gone through last, by path.
    walked: Walked,
}

/// The deepest level of trees listed and the error for a deeper one.
type DepthLimit<E> = (i64, Box<dyn Fn() -> E>);

impl<S: TreeSource> std::fmt::Debug for ObjectLister<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectLister")
            .field("seen", &self.seen.len())
            .field("excluded", &self.excluded.len())
            .field("filtered", &self.filter.is_some())
            .finish_non_exhaustive()
    }
}

impl<S: TreeSource> ObjectLister<S> {
    /// A lister reading trees from `source`.
    pub fn new(source: S) -> Self {
        ObjectLister {
            source,
            seen: SeenSet::default(),
            excluded: SeenSet::default(),
            filter: None,
            objects: None,
            not_given: OidSet::default(),
            revisit: OidSet::default(),
            on_skip: None,
            named: OidMap::default(),
            depth_limit: None,
            nesting: 0,
            buffers: Vec::new(),
            walked: Walked::default(),
        }
    }

    /// Fail with `error()` on a tree more than `max` levels below the
    /// root it was found from (`core.maxTreeDepth`).
    pub fn set_depth_limit(&mut self, max: i64, error: Box<dyn Fn() -> S::Error>) {
        self.depth_limit = Some((max, error));
    }

    /// Filter the listed trees and blobs (`--filter`).
    pub fn set_object_filter(&mut self, filter: FilterState<'static>) {
        self.objects = Some(filter);
    }

    /// The object filter, if any.
    pub fn object_filter(&self) -> Option<&FilterState<'static>> {
        self.objects.as_ref()
    }

    /// The object filter, if any, for objects listed outside of trees.
    pub fn object_filter_mut(&mut self) -> Option<&mut FilterState<'static>> {
        self.objects.as_mut()
    }

    /// Called with the path of every tree whose entries the filter skips
    /// (`<path>/` for a subtree, empty for a root tree).
    pub fn set_skip_hook(&mut self, hook: SkipHook) {
        self.on_skip = Some(hook);
    }

    /// The filter applies to `id` even if it is named on the command line
    /// (it is the root tree of a listed commit, or was reached through a
    /// tree).
    pub fn mark_not_given(&mut self, id: &ObjectId) {
        if self.objects.is_some() {
            self.not_given.insert(*id);
        }
    }

    /// The source of the trees.
    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }

    /// The objects the filter left out and did not show elsewhere, in the
    /// order git prints them.
    pub fn omitted(&self) -> Vec<ObjectId> {
        self.objects
            .as_ref()
            .map(FilterState::omitted)
            .unwrap_or_default()
    }

    /// Path limiting for [`ObjectLister::list_commit_tree`]: only entries
    /// the filter accepts (directories leading to accepted paths) are
    /// listed.
    pub fn set_filter(&mut self, filter: PathFilter) {
        self.filter = Some(filter);
    }

    /// List the root tree `id` of a commit, honouring the path filter.
    pub fn list_commit_tree(
        &mut self,
        id: &ObjectId,
        out: &mut dyn FnMut(&ObjectId, &[u8]),
    ) -> Result<(), S::Error> {
        self.check_named(id, ItemKind::Tree, None)?;
        self.list(id, b"", out, true, false)
    }

    /// An object named on the command line as another kind than `wanted`
    /// is an error when the source says so.
    fn check_named(
        &mut self,
        id: &ObjectId,
        wanted: ItemKind,
        entry: Option<(&ObjectId, &[u8])>,
    ) -> Result<(), S::Error> {
        if let Some(&named) = self.named.get(id)
            && named != wanted
            && let Some(e) = self.source.unexpected_kind(id, named, wanted, entry)
        {
            return Err(e);
        }
        Ok(())
    }

    /// The object `id` is named on the command line as a `kind`.
    fn name(&mut self, id: &ObjectId, kind: ItemKind) {
        if let std::collections::hash_map::Entry::Vacant(v) = self.named.entry(*id) {
            v.insert(kind);
            // The entries of the trees gone through were checked without
            // this name.
            self.walked.forget();
        }
    }

    /// The filter is done with the entries of tree `id`.
    fn end_tree_of(&mut self, id: &ObjectId) {
        if let Some(f) = self.objects.as_mut()
            && f.end_tree()
        {
            self.revisit.insert(*id);
        }
    }

    fn not_given_insert(&mut self, id: &ObjectId) {
        if self.objects.is_some() {
            self.not_given.insert(*id);
        }
    }

    /// Exclude a single object (a blob or a tag).
    pub fn exclude(&mut self, id: &ObjectId) {
        self.excluded.insert(*id);
    }

    /// Exclude tree `id` and everything below it.
    pub fn exclude_tree(&mut self, id: &ObjectId) -> Result<(), S::Error> {
        let mut stack = vec![*id];
        while let Some(t) = stack.pop() {
            if !self.excluded.insert(t) {
                continue;
            }
            for item in self.source.tree(&t)? {
                match item.kind {
                    ItemKind::Tree => stack.push(item.id),
                    ItemKind::Blob => {
                        self.excluded.insert(item.id);
                    }
                    ItemKind::Gitlink => {}
                }
            }
        }
        Ok(())
    }

    /// Whether `id` is excluded.
    pub fn is_excluded(&self, id: &ObjectId) -> bool {
        self.excluded.contains(id)
    }

    /// Take a single object (blob, tag or commit) once: `true` when it is
    /// neither excluded nor listed yet, and from now on listed.
    pub fn take(&mut self, id: &ObjectId) -> bool {
        !self.excluded.contains(id) && self.seen.insert(*id)
    }

    /// List tree `id` named `name` and everything below it that is not
    /// listed or excluded yet, calling `out` for each object.
    pub fn list_tree(
        &mut self,
        id: &ObjectId,
        name: &[u8],
        out: &mut dyn FnMut(&ObjectId, &[u8]),
    ) -> Result<(), S::Error> {
        self.list(id, name, out, false, false)
    }

    /// [`ObjectLister::list_tree`] for a tree named on the command line:
    /// with `provided`, it is shown whatever the object filter says about
    /// it (its entries are filtered).
    pub fn list_provided_tree(
        &mut self,
        id: &ObjectId,
        name: &[u8],
        out: &mut dyn FnMut(&ObjectId, &[u8]),
        provided: bool,
    ) -> Result<(), S::Error> {
        self.name(id, ItemKind::Tree);
        let given = provided && !self.not_given.contains(id);
        self.source.set_tip(true);
        let done = self.list(id, name, out, false, given);
        self.source.set_tip(false);
        done
    }

    /// A blob named on the command line: listed unless `filter_it` and
    /// the object filter leaves it out.
    pub fn list_provided_blob(
        &mut self,
        id: &ObjectId,
        name: &[u8],
        out: &mut dyn FnMut(&ObjectId, &[u8]),
        filter_it: bool,
    ) -> Result<(), S::Error> {
        self.name(id, ItemKind::Blob);
        if self.objects.is_some() && (filter_it || self.not_given.contains(id)) {
            return self.list_blob(id, name, out);
        }
        if self.take(id) {
            out(id, name);
        }
        Ok(())
    }

    /// List the blob `id` found at `path`.
    fn list_blob(
        &mut self,
        id: &ObjectId,
        path: &[u8],
        out: &mut dyn FnMut(&ObjectId, &[u8]),
    ) -> Result<(), S::Error> {
        if self.excluded.contains(id) {
            return Ok(());
        }
        let Some(f) = self.objects.as_mut() else {
            // One lookup: listed now unless listed before.
            if !self.seen.insert(*id) {
                return Ok(());
            }
            if self.source.has_blob(id) || self.source.blob(id, path, true)?.is_some() {
                out(id, path);
            }
            return Ok(());
        };
        if self.seen.contains(id) {
            return Ok(());
        }
        let peek = self.source.peek_blob(id);
        // A missing blob the filter leaves out is not missed.
        let v = f.blob(id, path, peek.flatten());
        if v.mark_seen {
            self.seen.insert(*id);
        }
        if v.show {
            if peek.is_none() && self.source.blob(id, path, true)?.is_none() {
                self.seen.insert(*id);
                return Ok(());
            }
            out(id, path);
        }
        Ok(())
    }

    fn list(
        &mut self,
        id: &ObjectId,
        name: &[u8],
        out: &mut dyn FnMut(&ObjectId, &[u8]),
        filtered: bool,
        provided: bool,
    ) -> Result<(), S::Error> {
        let mut entered = false;
        let show;
        if let Some(f) = self.objects.as_mut() {
            if self.excluded.contains(id) || (self.seen.contains(id) && !self.revisit.contains(id))
            {
                return Ok(());
            }
            // A tree named on the command line is listed; only its
            // entries are filtered (and count from depth 0).
            let v = if provided {
                Verdict {
                    show: true,
                    mark_seen: true,
                    skip: false,
                }
            } else {
                entered = true;
                f.begin_tree(id, name)
            };
            if v.mark_seen {
                self.seen.insert(*id);
                self.revisit.remove(id);
            }
            if v.skip {
                if v.show {
                    out(id, name);
                }
                if let Some(hook) = &mut self.on_skip {
                    let mut p = name.to_vec();
                    if !p.is_empty() {
                        p.push(b'/');
                    }
                    hook(&p);
                }
                // The tree is read all the same: a missing one is an error
                // unless missing objects are tolerated.
                let mut items = self.buffers.pop().unwrap_or_default();
                self.source.set_unlisted(!v.show);
                let read = self.source.tree_entries(id, name, &mut items);
                self.source.set_unlisted(false);
                self.buffers.push(items);
                if entered {
                    self.end_tree_of(id);
                }
                read?;
                return Ok(());
            }
            show = v.show;
        } else {
            if !self.take(id) {
                return Ok(());
            }
            show = true;
        }
        if let Some((max, error)) = &self.depth_limit
            && self.nesting > *max
        {
            return Err(error());
        }
        // A missing tree is not listed.
        let mut items = self.buffers.pop().unwrap_or_default();
        self.source.set_unlisted(!show);
        let read = self.source.tree_entries(id, name, &mut items);
        self.source.set_unlisted(false);
        if !read? {
            self.buffers.push(items);
            if entered {
                self.end_tree_of(id);
            }
            return Ok(());
        }
        if show {
            out(id, name);
        }
        // Without an object filter, an entry listed or excluded already
        // needs nothing more, not even its path (unless it was named on
        // the command line: its kind is checked).
        let quick_skip = self.objects.is_none();
        // A plain listing: every entry of a tree gone through is a listed
        // or excluded object afterwards (and of the kind the command line
        // says, if it names the object), so the entries this tree shares
        // with the one gone through last at its path need no look.
        // Not worth it for a small tree: finding and keeping the tree to
        // compare with costs more than looking up a few ids.
        let plain = quick_skip
            && !(filtered && self.filter.is_some())
            && items.items.len() >= WALKED_MIN_ENTRIES;
        let mut todo = std::mem::take(&mut items.todo);
        let old = if plain {
            self.walked.trees.get(name)
        } else {
            None
        };
        items.changed_from(old, &mut todo);
        if quick_skip {
            // Whether they are listed already is asked for all entries
            // before the first one is entered (`SeenSet::mark_home`).
            self.seen.mark_home(
                &items.data,
                items.id_len,
                &mut todo,
                |t| items.items[t.entry as usize].name_end as usize + 1,
                |t, seen| t.seen = seen,
            );
        }
        let id_len = items.id_len;
        let mut path = std::mem::take(&mut items.path);
        path.clear();
        if !name.is_empty() {
            path.extend_from_slice(name);
            path.push(b'/');
        }
        let dir_len = path.len();
        for &Todo { entry, seen } in &todo {
            let e = items.items[entry as usize];
            let id_bytes = &items.data[e.name_end as usize + 1..][..id_len];
            let skip_known = quick_skip && e.kind != ItemKind::Gitlink;
            let listed = skip_known && (seen || self.seen.contains_bytes(id_bytes));
            if listed && self.named.is_empty() {
                continue;
            }
            let item_id = ObjectId::from_bytes_any(id_bytes).expect("an id was stored");
            if skip_known
                && (listed || self.excluded.contains(&item_id))
                && !self.named.contains_key(&item_id)
            {
                continue;
            }
            let item_name = &items.data[e.name_start as usize..e.name_end as usize];
            path.truncate(dir_len);
            path.extend_from_slice(item_name);
            if filtered
                && let Some(f) = &self.filter
                && !f(&path, e.kind == ItemKind::Tree)
            {
                continue;
            }
            if e.kind != ItemKind::Gitlink && !self.named.is_empty() {
                self.check_named(&item_id, e.kind, Some((id, item_name)))?;
            }
            match e.kind {
                ItemKind::Tree => {
                    self.nesting += 1;
                    self.not_given_insert(&item_id);
                    let r = self.list(&item_id, &path, out, filtered, false);
                    self.nesting -= 1;
                    r?;
                }
                ItemKind::Blob => {
                    self.not_given_insert(&item_id);
                    self.list_blob(&item_id, &path, out)?
                }
                ItemKind::Gitlink => {}
            }
        }
        items.path = path;
        items.todo = todo;
        if plain {
            self.walked.keep(name, &mut items);
        }
        self.buffers.push(items);
        if entered {
            self.end_tree_of(id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use ferabido_hash::HashKind;

    use super::*;

    fn id(n: u8) -> ObjectId {
        ObjectId::from_bytes(HashKind::Sha1, &[n; 20]).unwrap()
    }

    struct Trees(HashMap<ObjectId, Vec<TreeItem>>);

    impl TreeSource for Trees {
        type Error = ObjectId;
        fn tree(&mut self, t: &ObjectId) -> Result<Vec<TreeItem>, ObjectId> {
            self.0.get(t).cloned().ok_or(*t)
        }
    }

    fn item(kind: ItemKind, name: &str, n: u8) -> TreeItem {
        TreeItem {
            kind,
            name: name.as_bytes().to_vec(),
            id: id(n),
        }
    }

    #[test]
    fn lists_once_in_tree_order_and_skips_excluded() {
        let mut t = HashMap::new();
        t.insert(
            id(1),
            vec![
                item(ItemKind::Blob, "a", 10),
                item(ItemKind::Tree, "d", 2),
                item(ItemKind::Gitlink, "sub", 99),
                item(ItemKind::Blob, "z", 11),
            ],
        );
        t.insert(id(2), vec![item(ItemKind::Blob, "b", 12)]);
        t.insert(id(3), vec![item(ItemKind::Blob, "old", 11)]);
        let mut l = ObjectLister::new(Trees(t));
        l.exclude_tree(&id(3)).unwrap();
        let mut got = Vec::new();
        l.list_tree(&id(1), b"", &mut |i, n| {
            got.push((i.as_bytes()[0], n.to_vec()))
        })
        .unwrap();
        l.list_tree(&id(1), b"", &mut |i, n| {
            got.push((i.as_bytes()[0], n.to_vec()))
        })
        .unwrap();
        let want: Vec<(u8, Vec<u8>)> = vec![
            (1, b"".to_vec()),
            (10, b"a".to_vec()),
            (2, b"d".to_vec()),
            (12, b"d/b".to_vec()),
        ];
        assert_eq!(got, want);
        assert!(l.is_excluded(&id(11)));
    }

    /// Twenty well-mixed bytes from a number (splitmix64 steps).
    fn mixed(n: u64) -> ObjectId {
        let mut bytes = [0u8; 20];
        let mut x = n;
        for chunk in bytes.chunks_mut(8) {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            chunk.copy_from_slice(&z.to_be_bytes()[..chunk.len()]);
        }
        ObjectId::from_bytes(HashKind::Sha1, &bytes).unwrap()
    }

    /// A stand-in for the id of the tree `data`.
    fn tree_id(data: &[u8]) -> ObjectId {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for &b in data {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        mixed(h)
    }

    fn entry(mode: &str, name: &str, id: &ObjectId) -> Vec<u8> {
        let mut out = format!("{mode} {name}\0").into_bytes();
        out.extend_from_slice(id.as_bytes());
        out
    }

    #[test]
    fn canonical_trees_are_taken_as_they_are() {
        let mut data = Vec::new();
        data.extend(entry("100644", "a", &id(1)));
        data.extend(entry("100755", "a long name with spaces", &id(2)));
        data.extend(entry("120000", "link", &id(3)));
        data.extend(entry("160000", "sub", &id(4)));
        data.extend(entry("40000", "tree", &id(5)));
        let mut t = TreeEntries::default();
        t.set_canonical(HashKind::Sha1, data.clone()).unwrap();
        let got: Vec<_> = (0..t.len()).map(|i| t.get(i)).collect();
        assert_eq!(
            got,
            vec![
                (ItemKind::Blob, &b"a"[..], id(1)),
                (ItemKind::Blob, &b"a long name with spaces"[..], id(2)),
                (ItemKind::Blob, &b"link"[..], id(3)),
                (ItemKind::Gitlink, &b"sub"[..], id(4)),
                (ItemKind::Tree, &b"tree"[..], id(5)),
            ]
        );
        assert!(t.set_canonical(HashKind::Sha1, Vec::new()).is_ok());
        assert!(t.is_empty());
        // Anything else is handed back.
        for bad in [
            entry("100664", "a", &id(1)),
            entry("040000", "a", &id(1)),
            entry("100644", "", &id(1)),
            entry("100644", "a", &id(1))[..20].to_vec(),
            b"100644 a".to_vec(),
            b"100".to_vec(),
        ] {
            let mut with_good = entry("100644", "0", &id(9));
            with_good.extend_from_slice(&bad);
            assert_eq!(
                t.set_canonical(HashKind::Sha1, with_good.clone()),
                Err(with_good)
            );
        }
        // The other way to fill the entries.
        t.clear();
        t.push(ItemKind::Tree, b"d", id(7));
        t.push(ItemKind::Blob, b"f", id(8));
        assert_eq!(t.get(0), (ItemKind::Tree, &b"d"[..], id(7)));
        assert_eq!(t.get(1), (ItemKind::Blob, &b"f"[..], id(8)));
    }

    #[test]
    fn entries_two_trees_share() {
        let names: Vec<String> = (0..40).map(|i| format!("file-{i:02}")).collect();
        let tree = |ids: &[(usize, u64)]| {
            let mut data = Vec::new();
            for (i, n) in ids {
                data.extend(entry("100644", &names[*i], &mixed(*n)));
            }
            let mut t = TreeEntries::default();
            t.set_canonical(HashKind::Sha1, data).unwrap();
            t
        };
        let kept = |t: &TreeEntries| Kept {
            data: t.data.clone(),
            items: t.items.clone(),
            id_len: t.id_len,
        };
        let changed = |new: &TreeEntries, old: &TreeEntries| {
            let mut todo = Vec::new();
            new.changed_from(Some(&kept(old)), &mut todo);
            todo.iter().map(|t| t.entry as usize).collect::<Vec<_>>()
        };
        let all: Vec<(usize, u64)> = (0..40).map(|i| (i, i as u64)).collect();
        let old = tree(&all);
        // Without a tree to compare with, and with the same tree.
        let mut todo = Vec::new();
        old.changed_from(None, &mut todo);
        assert_eq!(todo.len(), 40);
        assert_eq!(changed(&tree(&all), &old), Vec::<usize>::new());
        // One id changed, one entry removed, one added, at several places.
        for at in [0, 1, 17, 38, 39] {
            let mut other = all.clone();
            other[at].1 = 1000;
            assert_eq!(changed(&tree(&other), &old), [at]);
            let mut removed = all.clone();
            removed.remove(at);
            assert_eq!(changed(&tree(&removed), &old), Vec::<usize>::new());
            assert_eq!(changed(&old, &tree(&removed)), [at]);
        }
        // Changes all over the tree: only they are looked at.
        let mut some = all.clone();
        some[5].1 = 1000;
        some[30].1 = 1001;
        some.remove(20);
        some.remove(10);
        assert_eq!(changed(&tree(&some), &old), [5, 28]);
        assert_eq!(changed(&old, &tree(&some)), [5, 10, 20, 30]);
        // Nothing in common, and an empty tree on either side.
        let other: Vec<(usize, u64)> = (0..40).map(|i| (i, 500 + i as u64)).collect();
        assert_eq!(changed(&tree(&other), &old).len(), 40);
        assert_eq!(changed(&tree(&[]), &old), Vec::<usize>::new());
        assert_eq!(changed(&old, &tree(&[])).len(), 40);
        // A directory in place of a file, and trees that are not sorted.
        let mut was = entry("100644", "a", &mixed(1));
        was.extend(entry("100644", "b", &mixed(2)));
        was.extend(entry("100644", "c", &mixed(3)));
        let mut now = entry("100644", "a", &mixed(1));
        now.extend(entry("40000", "b", &mixed(2)));
        now.extend(entry("100644", "c", &mixed(3)));
        let mut unsorted = entry("100644", "c", &mixed(3));
        unsorted.extend(entry("100644", "a", &mixed(1)));
        unsorted.extend(entry("100644", "z", &mixed(7)));
        let parsed = |data: &[u8]| {
            let mut t = TreeEntries::default();
            t.set_canonical(HashKind::Sha1, data.to_vec()).unwrap();
            t
        };
        assert_eq!(changed(&parsed(&now), &parsed(&was)), [1]);
        let got = changed(&parsed(&unsorted), &parsed(&was));
        assert!(got.contains(&2), "{got:?}");
        let got = changed(&parsed(&was), &parsed(&unsorted));
        assert!(got.contains(&1), "{got:?}");
    }

    #[test]
    fn entries_in_the_order_of_git() {
        use std::cmp::Ordering::*;
        assert_eq!(entry_order((b"a", false), (b"b", false)), Less);
        assert_eq!(entry_order((b"a", false), (b"a", false)), Equal);
        assert_eq!(entry_order((b"a", true), (b"a", false)), Greater);
        // "a/" sorts behind "a.c" and "a-b", before "a0".
        assert_eq!(entry_order((b"a", true), (b"a.c", false)), Greater);
        assert_eq!(entry_order((b"a", true), (b"a-b", false)), Greater);
        assert_eq!(entry_order((b"a", true), (b"a0", false)), Less);
        assert_eq!(entry_order((b"a", false), (b"a.c", false)), Less);
        assert_eq!(entry_order((b"ab", false), (b"a", true)), Greater);
    }

    /// Trees written git's way, by id.
    struct Raw(HashMap<ObjectId, Vec<u8>>);

    impl TreeSource for Raw {
        type Error = ObjectId;
        fn tree(&mut self, t: &ObjectId) -> Result<Vec<TreeItem>, ObjectId> {
            Err(*t)
        }
        fn tree_entries(
            &mut self,
            id: &ObjectId,
            _path: &[u8],
            out: &mut TreeEntries,
        ) -> Result<bool, ObjectId> {
            let data = self.0.get(id).cloned().ok_or(*id)?;
            out.set_canonical(HashKind::Sha1, data).map_err(|_| *id)?;
            Ok(true)
        }
    }

    /// A directory of a made-up history.
    #[derive(Clone, Default)]
    struct Dir(std::collections::BTreeMap<String, Node>);

    #[derive(Clone)]
    enum Node {
        Blob(u64),
        Link(u64),
        Dir(Dir),
    }

    impl Dir {
        /// Write the tree and all below it into `trees`; its id.
        fn write(&self, trees: &mut HashMap<ObjectId, Vec<u8>>) -> ObjectId {
            let mut data = Vec::new();
            for (name, node) in &self.0 {
                match node {
                    Node::Blob(n) => data.extend(entry("100644", name, &mixed(*n))),
                    Node::Link(n) => data.extend(entry("160000", name, &mixed(*n))),
                    Node::Dir(d) => {
                        let id = d.write(trees);
                        data.extend(entry("40000", name, &id));
                    }
                }
            }
            let id = tree_id(&data);
            trees.insert(id, data);
            id
        }

        /// Change something at a place chosen by `rng`.
        fn change(&mut self, rng: &mut impl FnMut(u64) -> u64, depth: u32) {
            let name = format!("n{:02}", rng(90));
            let down = depth < 3 && rng(3) > 0;
            match self.0.get_mut(&name) {
                Some(Node::Dir(d)) if down => d.change(rng, depth + 1),
                Some(_) if rng(4) == 0 => {
                    self.0.remove(&name);
                }
                _ => {
                    let node = match rng(8) {
                        0 => Node::Link(rng(50)),
                        1 | 2 if depth < 3 => {
                            let mut d = Dir::default();
                            d.change(rng, depth + 1);
                            Node::Dir(d)
                        }
                        // Few distinct blobs: many come back.
                        _ => Node::Blob(rng(400)),
                    };
                    self.0.insert(name, node);
                }
            }
        }
    }

    /// What listing `root` adds to `seen`, the plain way.
    fn list_plainly(
        trees: &HashMap<ObjectId, Vec<u8>>,
        seen: &mut std::collections::HashSet<ObjectId>,
        id: ObjectId,
        path: &[u8],
        out: &mut Vec<(ObjectId, Vec<u8>)>,
    ) {
        if !seen.insert(id) {
            return;
        }
        out.push((id, path.to_vec()));
        let mut t = TreeEntries::default();
        t.set_canonical(HashKind::Sha1, trees[&id].clone()).unwrap();
        for i in 0..t.len() {
            let (kind, name, item) = t.get(i);
            let mut sub = path.to_vec();
            if !sub.is_empty() {
                sub.push(b'/');
            }
            sub.extend_from_slice(name);
            match kind {
                ItemKind::Tree => list_plainly(trees, seen, item, &sub, out),
                ItemKind::Blob => {
                    if seen.insert(item) {
                        out.push((item, sub));
                    }
                }
                ItemKind::Gitlink => {}
            }
        }
    }

    #[test]
    fn a_history_of_similar_trees_lists_like_one_lookup_per_entry() {
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut rng = |below: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % below
        };
        // Three lines of history, listed in turns.
        let mut lines = vec![Dir::default(); 3];
        let mut trees = HashMap::new();
        let mut roots = Vec::new();
        for _ in 0..900 {
            let line = rng(3) as usize;
            for _ in 0..=rng(3) {
                lines[line].change(&mut rng, 0);
            }
            if rng(40) == 0 {
                lines[line] = lines[(line + 1) % 3].clone();
            }
            roots.push(lines[line].write(&mut trees));
        }
        let mut want = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for root in &roots {
            list_plainly(&trees, &mut seen, *root, b"", &mut want);
        }
        let mut lister = ObjectLister::new(Raw(trees));
        let mut got = Vec::new();
        for root in &roots {
            lister
                .list_commit_tree(root, &mut |id, name| got.push((*id, name.to_vec())))
                .unwrap();
        }
        assert!(want.len() > 1000, "{}", want.len());
        // Most of the trees at the top are large enough to be compared
        // with the ones before them.
        let large = roots
            .iter()
            .filter(|root| {
                let mut t = TreeEntries::default();
                let data = lister.source_mut().0[*root].clone();
                t.set_canonical(HashKind::Sha1, data).unwrap();
                t.len() >= WALKED_MIN_ENTRIES
            })
            .count();
        assert!(large > roots.len() / 2, "{large}");
        assert!(!lister.walked.trees.is_empty());
        assert_eq!(got.len(), want.len());
        assert_eq!(got, want);
    }
}
