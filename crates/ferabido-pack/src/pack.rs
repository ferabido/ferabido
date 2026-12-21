// SPDX-License-Identifier: MIT

//! A pack: its index plus the lazily opened `.pack` data.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use ferabido_hash::{HashKind, ObjectId, hash_object};

use crate::data::{EntryHeader, EntryKind, PackData};
use crate::delta::{apply_delta, delta_sizes};
use crate::{DeltaBaseCache, Error, Object, ObjectKind, PackIndex};

static NEXT_UID: AtomicU64 = AtomicU64::new(1);

/// Resolver for delta bases that are not in the pack itself (thin packs)
/// or whose copy in the pack is unreadable. Returns the base object, or
/// `None` if it is not available.
pub type ExternalBase<'a> = &'a mut dyn FnMut(&ObjectId) -> Option<Object>;

/// The object types of delta entries [`Pack::object_info`] found, by
/// offset: one slot per entry of the pack (rounded up to a power of two),
/// chosen by a hash of the offset. A slot holds `offset << 3 | type`
/// (0: empty); an entry whose slot another entry took is looked up again.
struct DeltaKinds {
    /// The slots in blocks of [`DeltaKinds::BLOCK`], each made on first
    /// use: a pack of millions of objects has a table of many megabytes,
    /// of which a command that reads a few objects touches a few pages.
    blocks: Box<[OnceLock<Box<[AtomicU64; DeltaKinds::BLOCK]>>]>,
    shift: u32,
}

impl DeltaKinds {
    /// Slots per block: one page.
    const BLOCK: usize = 512;

    fn new(entries: u32) -> DeltaKinds {
        let len = (entries as usize).max(1024).next_power_of_two();
        DeltaKinds {
            blocks: (0..len / Self::BLOCK).map(|_| OnceLock::new()).collect(),
            shift: 64 - len.trailing_zeros(),
        }
    }

    fn position(&self, offset: u64) -> (usize, usize) {
        let i = (offset.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> self.shift) as usize;
        (i / Self::BLOCK, i % Self::BLOCK)
    }

    fn get(&self, offset: u64) -> Option<ObjectKind> {
        let (block, at) = self.position(offset);
        let slots = self.blocks[block].get()?;
        let v = slots[at].load(Ordering::Relaxed);
        if v >> 3 != offset {
            return None;
        }
        match v & 7 {
            1 => Some(ObjectKind::Blob),
            2 => Some(ObjectKind::Tree),
            3 => Some(ObjectKind::Commit),
            4 => Some(ObjectKind::Tag),
            _ => None,
        }
    }

    fn insert(&self, offset: u64, kind: ObjectKind) {
        let code = match kind {
            ObjectKind::Blob => 1,
            ObjectKind::Tree => 2,
            ObjectKind::Commit => 3,
            ObjectKind::Tag => 4,
        };
        let (block, at) = self.position(offset);
        let slots =
            self.blocks[block].get_or_init(|| Box::new(std::array::from_fn(|_| AtomicU64::new(0))));
        slots[at].store(offset << 3 | code, Ordering::Relaxed);
    }
}

/// One pack: `pack-<hash>.idx` and `pack-<hash>.pack`.
///
/// The index is read when the pack is opened. The `.pack` file is opened on
/// first access and checked against the index then (header, object count,
/// trailing checksum); if that fails every read reports the same error.
///
/// `Pack` is `Send + Sync`; reads take `&self` and a per-caller
/// [`DeltaBaseCache`].
pub struct Pack {
    index: PackIndex,
    pack_path: PathBuf,
    data: OnceLock<Result<PackData, Error>>,
    /// (offset, index position), sorted by offset.
    revindex: OnceLock<Vec<(u64, u32)>>,
    /// The `.rev` file, mapped on first use (`None`: absent or not usable).
    rev_file: OnceLock<Option<crate::mmap::FileData>>,
    /// Object types of delta entries found by [`Pack::object_info`], by
    /// offset: the chains of neighbouring deltas share their ends.
    delta_kinds: OnceLock<DeltaKinds>,
    /// The `.mtimes` file, read on first use (`None`: absent or bad).
    mtimes: OnceLock<Option<crate::mtimes::Mtimes>>,
    uid: u64,
    keep: bool,
    promisor: bool,
    /// The `.pack` file's modification time was updated by this process.
    freshened: AtomicBool,
}

impl Pack {
    /// Open the pack whose index is `idx_path`; the `.pack` is expected
    /// next to it. `.keep` and `.promisor` files next to it set the flags.
    pub fn open(idx_path: impl AsRef<Path>, kind: HashKind) -> Result<Pack, Error> {
        let index = PackIndex::open(idx_path.as_ref(), kind)?;
        let pack_path = index.pack_path();
        let keep = idx_path.as_ref().with_extension("keep").exists();
        let promisor = idx_path.as_ref().with_extension("promisor").exists();
        Ok(Pack::new(index, pack_path, None, keep, promisor))
    }

    /// A pack held in memory. `name` is the `.pack` path used in messages.
    pub fn from_bytes(
        idx: Vec<u8>,
        pack: Vec<u8>,
        name: impl Into<PathBuf>,
        kind: HashKind,
    ) -> Result<Pack, Error> {
        let pack_path: PathBuf = name.into();
        let index = PackIndex::from_bytes(idx, pack_path.with_extension("idx"), kind)?;
        let data = PackData::from_bytes(pack, &pack_path, kind);
        Ok(Pack::new(index, pack_path, Some(data), false, false))
    }

    /// A pack whose index is held in memory (`idx`) and whose data is the
    /// file `pack_path` (mapped on first use), for example a pack that was
    /// just received under a temporary name.
    pub fn with_index(
        idx: Vec<u8>,
        pack_path: impl Into<PathBuf>,
        kind: HashKind,
    ) -> Result<Pack, Error> {
        let pack_path: PathBuf = pack_path.into();
        let index = PackIndex::from_bytes(idx, pack_path.with_extension("idx"), kind)?;
        Ok(Pack::new(index, pack_path, None, false, false))
    }

    fn new(
        index: PackIndex,
        pack_path: PathBuf,
        data: Option<Result<PackData, Error>>,
        keep: bool,
        promisor: bool,
    ) -> Pack {
        let pack = Pack {
            index,
            pack_path,
            data: OnceLock::new(),
            revindex: OnceLock::new(),
            rev_file: OnceLock::new(),
            delta_kinds: OnceLock::new(),
            mtimes: OnceLock::new(),
            uid: NEXT_UID.fetch_add(1, Ordering::Relaxed),
            keep,
            promisor,
            freshened: AtomicBool::new(false),
        };
        if let Some(d) = data {
            let d = d.and_then(|d| pack.check(d));
            let _ = pack.data.set(d);
        }
        pack
    }

    /// Updates the `.pack` file's modification time, once per process
    /// (that marks it recent; doing it for every object found in it only
    /// costs system calls).
    pub fn freshen_file(&self) {
        if !self.freshened.swap(true, Ordering::Relaxed) {
            let _ = ferabido_fs::set_modified(&self.pack_path, std::time::SystemTime::now());
        }
    }

    /// Let go of the pages of the mapped `.pack` file this process has
    /// read so far; they are read again from the page cache when needed.
    /// For long passes over a large pack: it keeps the resident size from
    /// growing by the size of the pack. (The `.idx`, smaller and looked
    /// up all over, stays.)
    pub fn release_pages(&self) {
        if let Some(Ok(d)) = self.data.get() {
            d.release_pages();
        }
    }

    /// [`Pack::release_pages`] for the whole pages within the bytes
    /// `start..end` of the `.pack` file: for a pass that is done with a
    /// part of the pack.
    pub fn release_range(&self, start: u64, end: u64) {
        if let Some(Ok(d)) = self.data.get() {
            d.release_range(start, end);
        }
    }

    /// The index.
    pub fn index(&self) -> &PackIndex {
        &self.index
    }

    /// Path of the `.pack` file.
    pub fn path(&self) -> &Path {
        &self.pack_path
    }

    /// Whether a `.keep` file exists for this pack.
    pub fn is_keep(&self) -> bool {
        self.keep
    }

    /// Whether a `.promisor` file exists for this pack.
    pub fn is_promisor(&self) -> bool {
        self.promisor
    }

    /// Whether this is a cruft pack: a `.mtimes` file exists next to it
    /// (checked on every call, as `repack` may add one to an existing
    /// pack).
    pub fn is_cruft(&self) -> bool {
        self.pack_path.with_extension("mtimes").exists()
    }

    /// The `.mtimes` file of a cruft pack (`None` when there is none or it
    /// cannot be read).
    pub fn mtimes(&self) -> Option<&crate::mtimes::Mtimes> {
        self.mtimes
            .get_or_init(|| {
                crate::mtimes::Mtimes::open(
                    &self.pack_path.with_extension("mtimes"),
                    self.index.hash_kind(),
                    self.index.len(),
                )
                .ok()
            })
            .as_ref()
    }

    /// The modification time a cruft pack records for `id`.
    pub fn object_mtime(&self, id: &ObjectId) -> Option<u32> {
        let pos = self.index.lookup(id)?;
        self.mtimes()?.get(pos)
    }

    /// Whether the index lists `id`.
    pub fn contains(&self, id: &ObjectId) -> bool {
        self.index.lookup(id).is_some()
    }

    /// Process-unique number of this pack (the delta base cache key).
    pub fn uid(&self) -> u64 {
        self.uid
    }

    /// The `.pack` data, opened and checked against the index on first use.
    pub fn data(&self) -> Result<&PackData, Error> {
        self.data
            .get_or_init(|| {
                PackData::open(&self.pack_path, self.index.hash_kind()).and_then(|d| self.check(d))
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn check(&self, d: PackData) -> Result<PackData, Error> {
        if d.num_objects() != self.index.len() {
            return Err(Error::CountMismatch {
                path: self.pack_path.clone(),
                pack_count: d.num_objects(),
                index_count: self.index.len(),
            });
        }
        if d.checksum() != self.index.pack_checksum() {
            return Err(Error::DoesNotMatchIndex {
                path: self.pack_path.clone(),
            });
        }
        Ok(d)
    }

    /// (offset, index position) pairs sorted by offset; entries whose
    /// offset cannot be read are left out.
    fn revindex(&self) -> &[(u64, u32)] {
        self.revindex.get_or_init(|| {
            // Exact capacity: growing by doubling would hold up to three
            // times as much while it is copied.
            let mut v: Vec<(u64, u32)> = Vec::with_capacity(self.index.len() as usize);
            v.extend(
                (0..self.index.len()).filter_map(|p| self.index.offset_at(p).ok().map(|o| (o, p))),
            );
            v.sort_unstable();
            v
        })
    }

    /// The mapped `.rev` file next to the pack, when it has the header
    /// and the size that go with the index. Looking an offset up in it
    /// reads a few pages; the in-memory [`Pack::revindex`] holds 16 bytes
    /// per object and reads the whole index to build.
    fn rev_file(&self) -> Option<&[u8]> {
        self.rev_file
            .get_or_init(|| {
                let kind = self.index.hash_kind();
                let n = self.index.len() as usize;
                let data =
                    crate::mmap::FileData::open(&self.pack_path.with_extension("rev")).ok()?;
                let b = data.as_slice();
                let word = |at: usize| u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
                let ok = b.len() == 12 + 4 * n + 2 * kind.byte_len()
                    && &b[..4] == b"RIDX"
                    && word(4) == 1
                    && word(8) == crate::revindex::hash_id(kind)
                    && b[b.len() - 2 * kind.byte_len()..b.len() - kind.byte_len()]
                        == *self.index.pack_checksum();
                ok.then_some(data)
            })
            .as_ref()
            .map(crate::mmap::FileData::as_slice)
    }

    /// The `i`-th entry in pack order according to the `.rev` file `rev`:
    /// its offset and index position.
    fn rev_file_entry(&self, rev: &[u8], i: usize) -> Option<(u64, u32)> {
        let at = 12 + 4 * i;
        let pos = u32::from_be_bytes(rev.get(at..at + 4)?.try_into().ok()?);
        if pos >= self.index.len() {
            return None;
        }
        Some((self.index.offset_at(pos).ok()?, pos))
    }

    /// Where the entry at `offset` is among the `.rev` file's entries,
    /// with the offset where it ends. `None` when there is no usable
    /// `.rev` file or it does not list `offset` (the in-memory index
    /// then decides).
    fn rev_file_find(&self, offset: u64) -> Option<(usize, u32, Option<u64>)> {
        let rev = self.rev_file()?;
        let n = self.index.len() as usize;
        let (mut lo, mut hi) = (0, n);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (off, pos) = self.rev_file_entry(rev, mid)?;
            match off.cmp(&offset) {
                std::cmp::Ordering::Equal => {
                    let end = if mid + 1 < n {
                        Some(self.rev_file_entry(rev, mid + 1)?.0)
                    } else {
                        None
                    };
                    return Some((mid, pos, end));
                }
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        None
    }

    /// The offsets of the entries in pack order, each with its position
    /// in the index.
    pub fn entries_by_offset(&self) -> &[(u64, u32)] {
        self.revindex()
    }

    /// The ids of the pack's objects and the offsets of their entries,
    /// in the order of the entries.
    pub fn objects_in_pack_order(&self) -> impl Iterator<Item = (ObjectId, u64)> + '_ {
        self.revindex()
            .iter()
            .map(|&(off, pos)| (self.index.id_at(pos), off))
    }

    /// Id of the object whose entry starts at `offset`.
    pub fn id_at_offset(&self, offset: u64) -> Option<ObjectId> {
        if let Some((_, pos, _)) = self.rev_file_find(offset) {
            return Some(self.index.id_at(pos));
        }
        let r = self.revindex();
        r.binary_search_by_key(&offset, |e| e.0)
            .ok()
            .map(|i| self.index.id_at(r[i].1))
    }

    /// The position of the entry at `offset` among the entries in offset
    /// order (for [`Pack::rev_entry`]).
    pub fn rev_position(&self, offset: u64) -> Option<u32> {
        self.revindex()
            .binary_search_by_key(&offset, |e| e.0)
            .ok()
            .map(|i| i as u32)
    }

    /// The `rev`-th entry in offset order: its offset, where it ends (the
    /// next entry or the trailer) and its position in the index.
    pub fn rev_entry(&self, rev: u32) -> Option<(u64, u64, u32)> {
        let r = self.revindex();
        let &(offset, pos) = r.get(rev as usize)?;
        let end = match r.get(rev as usize + 1) {
            Some(e) => e.0,
            None => self.data().ok()?.entries_end(),
        };
        Some((offset, end, pos))
    }

    /// Offset where the entry at `offset` ends (the next entry or the
    /// trailer).
    pub fn entry_end(&self, offset: u64) -> Result<u64, Error> {
        let data = self.data()?;
        if let Some((_, _, end)) = self.rev_file_find(offset) {
            let end = end.unwrap_or_else(|| data.entries_end());
            if end > offset {
                return Ok(end);
            }
        }
        let r = self.revindex();
        let i = r
            .binary_search_by_key(&offset, |e| e.0)
            .map_err(|_| Error::BadRevindexOffset)?;
        Ok(r.get(i + 1).map_or(data.entries_end(), |e| e.0))
    }

    /// Read object `id`, or `None` if the pack does not list it.
    pub fn read(&self, id: &ObjectId, cache: &mut DeltaBaseCache) -> Result<Option<Object>, Error> {
        let Some(pos) = self.index.lookup(id) else {
            return Ok(None);
        };
        let offset = self.index.offset_at(pos)?;
        self.read_at(offset, cache, &mut |_| None).map(Some)
    }

    /// Read the object whose entry starts at `offset`, resolving delta
    /// chains of any depth without recursion. `REF_DELTA` bases that are
    /// not in this pack are requested from `external`.
    pub fn read_at(
        &self,
        offset: u64,
        cache: &mut DeltaBaseCache,
        external: ExternalBase<'_>,
    ) -> Result<Object, Error> {
        let data = self.data()?;
        if let Some((kind, bytes)) = cache.get(self.uid, offset) {
            return Ok(Object {
                kind,
                data: bytes.to_vec(),
            });
        }
        if let Some(obj) = self.read_chain_fast(data, offset, cache, &mut *external) {
            return Ok(obj);
        }
        self.read_chain(data, offset, cache, external)
    }

    /// [`Pack::read_at`] for an intact chain: no object ids are looked up,
    /// so the reverse index (a sort of every offset in the pack) is not
    /// built. Gives up with `None` on the first problem; the careful
    /// [`Pack::read_chain`] then reads the entry again and recovers or
    /// reports it.
    fn read_chain_fast(
        &self,
        data: &PackData,
        offset: u64,
        cache: &mut DeltaBaseCache,
        external: ExternalBase<'_>,
    ) -> Option<Object> {
        let mut chain: Vec<EntryHeader> = Vec::new();
        let mut cur = offset;
        let max_depth = self.index.len() as usize + 1;
        let (kind, mut base, from_cache): (ObjectKind, Arc<Vec<u8>>, bool) = loop {
            if !chain.is_empty() {
                if let Some((k, b)) = cache.get(self.uid, cur) {
                    break (k, b, true);
                }
            }
            let h = data.entry_header(cur).ok()?;
            match h.kind {
                EntryKind::Base(k) => {
                    let (bytes, _) = data.inflate(&h).ok()?;
                    if chain.is_empty() {
                        // Not a delta: hand the buffer over as it is.
                        return Some(Object {
                            kind: k,
                            data: bytes,
                        });
                    }
                    break (k, bytes.into(), false);
                }
                EntryKind::OfsDelta { base_offset } => {
                    chain.push(h);
                    cur = base_offset;
                }
                EntryKind::RefDelta { base: base_id } => {
                    chain.push(h);
                    match self.index.lookup(&base_id) {
                        Some(pos) => cur = self.index.offset_at(pos).ok()?,
                        None => {
                            let obj = external(&base_id)?;
                            break (obj.kind, obj.data.into(), true);
                        }
                    }
                }
            }
            if chain.len() > max_depth {
                return None;
            }
        };
        if chain.is_empty() {
            return Some(Object {
                kind,
                data: base.to_vec(),
            });
        }
        if !from_cache {
            cache.insert(self.uid, cur, kind, base.clone());
        }
        for i in (0..chain.len()).rev() {
            let h = &chain[i];
            let (delta, _) = data.inflate(h).ok()?;
            let result = apply_delta(&base, &delta).ok()?;
            if i == 0 {
                return Some(Object { kind, data: result });
            }
            base = result.into();
            cache.insert_intermediate(self.uid, h.offset, kind, base.clone());
        }
        unreachable!("chain is not empty")
    }

    /// The careful walk behind [`Pack::read_at`]: checks every delta base
    /// offset against the reverse index and falls back to other copies of
    /// unreadable objects.
    fn read_chain(
        &self,
        data: &PackData,
        offset: u64,
        cache: &mut DeltaBaseCache,
        external: ExternalBase<'_>,
    ) -> Result<Object, Error> {
        // Walk down to a whole object (or a cached base), remembering the
        // deltas on the way.
        let mut chain: Vec<EntryHeader> = Vec::new();
        let mut cur = offset;
        let mut cur_id: Option<ObjectId> = None;
        let max_depth = self.index.len() as usize + 1;
        let (kind, mut base, from_cache): (ObjectKind, Arc<Vec<u8>>, bool) = loop {
            if !chain.is_empty() {
                if let Some((k, b)) = cache.get(self.uid, cur) {
                    break (k, b, true);
                }
            }
            let h = match data.entry_header(cur) {
                Ok(h) => h,
                Err(e) => match self.base_elsewhere(&mut chain, cur_id, external) {
                    Some(obj) => break (obj.kind, obj.data.into(), true),
                    None => return Err(self.wrap_base(e, &chain, cur, cur_id)),
                },
            };
            match h.kind {
                EntryKind::Base(k) => {
                    let bytes = match data.inflate(&h) {
                        Ok((bytes, _)) => bytes,
                        Err(e) => match self.base_elsewhere(&mut chain, cur_id, external) {
                            Some(obj) => break (obj.kind, obj.data.into(), true),
                            None => return Err(self.wrap_base(e, &chain, cur, cur_id)),
                        },
                    };
                    break (k, bytes.into(), false);
                }
                EntryKind::OfsDelta { base_offset } => {
                    let Some(base_id) = self.id_at_offset(base_offset) else {
                        // A broken base offset: another copy of an object
                        // further up the chain may still help.
                        chain.push(h);
                        match self.base_elsewhere(&mut chain, None, external) {
                            Some(obj) => break (obj.kind, obj.data.into(), true),
                            None => return Err(Error::BadRevindexOffset),
                        }
                    };
                    chain.push(h);
                    cur = base_offset;
                    cur_id = Some(base_id);
                }
                EntryKind::RefDelta { base: base_id } => {
                    chain.push(h);
                    match self.index.lookup(&base_id) {
                        Some(pos) => {
                            cur = self.index.offset_at(pos)?;
                            cur_id = Some(base_id);
                        }
                        None => match external(&base_id) {
                            Some(obj) => break (obj.kind, obj.data.into(), true),
                            None => match self.base_elsewhere(&mut chain, None, external) {
                                Some(obj) => break (obj.kind, obj.data.into(), true),
                                None => {
                                    return Err(Error::MissingBase {
                                        base: base_id,
                                        offset: h.offset,
                                    });
                                }
                            },
                        },
                    }
                }
            }
            if chain.len() > max_depth {
                return Err(Error::DeltaLoop {
                    offset: cur,
                    path: self.pack_path.clone(),
                });
            }
        };
        if chain.is_empty() {
            return Ok(Object {
                kind,
                data: base.to_vec(),
            });
        }
        if !from_cache {
            cache.insert(self.uid, cur, kind, base.clone());
        }
        // Apply the deltas from the innermost outwards. Entry `i` (i > 0)
        // is itself the base of entry `i - 1`.
        for i in (0..chain.len()).rev() {
            let h = &chain[i];
            let applied = data.inflate(h).and_then(|(delta, _)| {
                apply_delta(&base, &delta).map_err(|reason| Error::BadDelta {
                    offset: h.offset,
                    reason,
                })
            });
            if i == 0 {
                return applied.map(|data| Object { kind, data });
            }
            let id = self.id_at_offset(h.offset);
            let result = match applied {
                Ok(result) => result,
                // This intermediate object cannot be rebuilt here: use
                // another copy of it, as git does.
                Err(e) => match id.and_then(|id| external(&id)) {
                    Some(obj) if obj.kind == kind => obj.data,
                    _ => {
                        return Err(Error::DeltaBase {
                            base: id.unwrap_or(self.index.hash_kind().null()),
                            offset: h.offset,
                            path: self.pack_path.clone(),
                            source: Box::new(e),
                        });
                    }
                },
            };
            base = result.into();
            cache.insert_intermediate(self.uid, h.offset, kind, base.clone());
        }
        unreachable!("chain is not empty")
    }

    /// A delta base whose entry in this pack is unreadable: like git, ask
    /// for another copy of it by id (another pack, a loose object). When
    /// there is none, try the objects further up the chain, innermost
    /// first; on success the chain is cut so that the found object is the
    /// base of the remaining deltas. The target itself (`chain[0]`) is not
    /// requested: the caller's other stores are asked for it anyway.
    fn base_elsewhere(
        &self,
        chain: &mut Vec<EntryHeader>,
        cur_id: Option<ObjectId>,
        external: ExternalBase<'_>,
    ) -> Option<Object> {
        if chain.is_empty() {
            return None;
        }
        if let Some(obj) = cur_id.and_then(|id| external(&id)) {
            return Some(obj);
        }
        for j in (1..chain.len()).rev() {
            let Some(id) = self.id_at_offset(chain[j].offset) else {
                continue;
            };
            if let Some(obj) = external(&id) {
                chain.truncate(j);
                return Some(obj);
            }
        }
        None
    }

    /// Wrap an error from reading the entry at `cur`: when `cur` is a
    /// delta base (the chain is not empty), name the base object.
    fn wrap_base(
        &self,
        e: Error,
        chain: &[EntryHeader],
        cur: u64,
        cur_id: Option<ObjectId>,
    ) -> Error {
        if chain.is_empty() {
            return e;
        }
        Error::DeltaBase {
            base: cur_id.unwrap_or(self.index.hash_kind().null()),
            offset: cur,
            path: self.pack_path.clone(),
            source: Box::new(e),
        }
    }

    /// Type and size of the object at `offset` without reconstructing it:
    /// the type comes from the end of the delta chain, the size from the
    /// header of the delta.
    pub fn object_info(&self, offset: u64) -> Result<(ObjectKind, u64), Error> {
        let data = self.data()?;
        let top = data.entry_header(offset)?;
        let size = match top.kind {
            EntryKind::Base(k) => return Ok((k, top.size)),
            _ => {
                // The two leading sizes take at most 2 * 10 bytes.
                let head = data
                    .inflate_prefix(&top, 20)
                    .map_err(|_| Error::DeltaUnpackInitial)?;
                delta_sizes(&head).ok_or(Error::DeltaUnpackInitial)?.1
            }
        };
        let kinds = self
            .delta_kinds
            .get_or_init(|| DeltaKinds::new(self.index.len()));
        if let Some(k) = kinds.get(offset) {
            return Ok((k, size));
        }
        // The deltas on the way down; they all get the type of the base.
        let mut chain = vec![offset];
        let mut h = top;
        let max_depth = self.index.len() as usize + 1;
        for _ in 0..=max_depth {
            let next = match h.kind {
                EntryKind::Base(k) => {
                    for o in chain {
                        kinds.insert(o, k);
                    }
                    return Ok((k, size));
                }
                EntryKind::OfsDelta { base_offset } => base_offset,
                EntryKind::RefDelta { base } => match self.index.lookup(&base) {
                    Some(pos) => self.index.offset_at(pos)?,
                    None => {
                        return Err(Error::MissingBase {
                            base,
                            offset: h.offset,
                        });
                    }
                },
            };
            if let Some(k) = kinds.get(next) {
                for o in chain {
                    kinds.insert(o, k);
                }
                return Ok((k, size));
            }
            h = data.entry_header(next)?;
            if !matches!(h.kind, EntryKind::Base(_)) {
                chain.push(next);
            }
        }
        Err(Error::DeltaLoop {
            offset,
            path: self.pack_path.clone(),
        })
    }

    /// The delta base of the object at `offset`, if it is stored as a delta.
    pub fn delta_base(&self, offset: u64) -> Result<Option<ObjectId>, Error> {
        let h = self.data()?.entry_header(offset)?;
        match h.kind {
            EntryKind::Base(_) => Ok(None),
            EntryKind::RefDelta { base } => Ok(Some(base)),
            EntryKind::OfsDelta { base_offset } => self
                .id_at_offset(base_offset)
                .map(Some)
                .ok_or(Error::BadRevindexOffset),
        }
    }

    /// Check everything: both trailing checksums, the CRC32 of every entry
    /// (index v2), and that every object hashes to its id.
    pub fn verify(&self, cache: &mut DeltaBaseCache) -> Result<(), Error> {
        let data = self.data()?;
        self.index.verify_checksum()?;
        data.verify_checksum()?;
        if self.revindex().len() != self.index.len() as usize {
            return Err(Error::OffsetBeyondIndex {
                path: self.pack_path.clone(),
            });
        }
        let kind = self.index.hash_kind();
        for i in 0..self.revindex().len() {
            let (offset, pos) = self.revindex()[i];
            let id = self.index.id_at(pos);
            let end = self.entry_end(offset)?;
            if offset < crate::data::PACK_HEADER_LEN || end > data.entries_end() || end <= offset {
                return Err(Error::OffsetBeyondPack);
            }
            if let Some(crc) = self.index.crc32_at(pos) {
                data.touch(offset, end);
                let actual = crc32fast::hash(&data.bytes()[offset as usize..end as usize]);
                if actual != crc {
                    return Err(Error::CrcMismatch {
                        id,
                        path: self.pack_path.clone(),
                    });
                }
            }
            let obj = self.read_at(offset, cache, &mut |_| None)?;
            match hash_object(kind, obj.kind.name(), &obj.data) {
                Ok(h) if h == id => {}
                _ => {
                    return Err(Error::HashMismatch {
                        id,
                        path: self.pack_path.clone(),
                    });
                }
            }
        }
        Ok(())
    }
}

impl std::fmt::Debug for Pack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pack")
            .field("path", &self.pack_path)
            .field("objects", &self.index.len())
            .field("keep", &self.keep)
            .field("promisor", &self.promisor)
            .finish()
    }
}
