// SPDX-License-Identifier: MIT
//! The object stores of a repository: [`PackStore`] plugs a
//! [`ferabido_pack::PackSet`] into [`ferabido_odb::ObjectStore`], [`pack_set`]
//! opens one with its multi-pack index.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use ferabido_hash::{HashKind, ObjectId, Prefix};
use ferabido_object::{ObjectHeader, ObjectKind};
use ferabido_odb::{LooseStore, ObjectReader, ObjectStore, RawObject};
use ferabido_pack::{DeltaBaseCache, PackSet};

use crate::error::{Diagnostic, Error};

/// A pack directory as an [`ObjectStore`].
#[derive(Debug)]
pub struct PackStore {
    pub(crate) set: Arc<PackSet>,
    /// Delta base caches, one per reading thread (up to [`CACHE_SHARDS`],
    /// then shared): a read holds its cache while it inflates, so one
    /// cache for all would let only one thread read at a time. Made on
    /// first use, so a single-threaded command has just one.
    caches: [OnceLock<Mutex<DeltaBaseCache>>; CACHE_SHARDS],
    limit: std::sync::atomic::AtomicUsize,
}

/// The most delta base caches of one [`PackStore`].
const CACHE_SHARDS: usize = 8;

/// The cache slot of the calling thread: threads are numbered in the
/// order they first read from any pack store.
fn cache_slot() -> usize {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SLOT: usize = NEXT.fetch_add(1, Ordering::Relaxed) % CACHE_SHARDS;
    }
    SLOT.with(|s| *s)
}

impl PackStore {
    /// The store of the packs in `set`, with a delta base cache of the
    /// default size.
    pub fn new(set: Arc<PackSet>) -> PackStore {
        PackStore::with_cache_limit(set, ferabido_pack::DEFAULT_DELTA_BASE_CACHE_LIMIT)
    }

    /// The store of the packs in `set`, with a delta base cache of
    /// `limit` bytes (`core.deltaBaseCacheLimit`).
    pub fn with_cache_limit(set: Arc<PackSet>, limit: usize) -> PackStore {
        PackStore {
            set,
            caches: std::array::from_fn(|_| OnceLock::new()),
            limit: std::sync::atomic::AtomicUsize::new(limit),
        }
    }

    /// Delta base caches of `limit` bytes from now on; what the caches
    /// hold is dropped.
    pub fn set_cache_limit(&self, limit: usize) {
        self.limit
            .store(limit, std::sync::atomic::Ordering::Relaxed);
        for cache in self.caches.iter().filter_map(OnceLock::get) {
            *cache.lock().unwrap_or_else(|p| p.into_inner()) = DeltaBaseCache::new(limit);
        }
    }

    /// The pack holding `oid` and the offset of its entry.
    pub(crate) fn locate(&self, oid: &ObjectId) -> Option<(Arc<ferabido_pack::Pack>, u64)> {
        let packs = self.set.packs_shared_list();
        for (at, pack) in self.set.search_order(&packs) {
            if let Some(pos) = pack.index().lookup(oid) {
                self.set.note_hit(at);
                if let Ok(off) = pack.index().offset_at(pos) {
                    return Some((pack.clone(), off));
                }
            }
        }
        None
    }
}

fn kind_of(k: ferabido_pack::ObjectKind) -> ObjectKind {
    ObjectKind::from_pack_type(k.pack_type()).expect("pack kinds are object kinds")
}

fn store_err(e: ferabido_pack::Error) -> ferabido_odb::Error {
    match e {
        ferabido_pack::Error::MultiPackIndex(text) => ferabido_odb::Error::MultiPackIndex(text),
        e => ferabido_odb::Error::Store(Box::new(e)),
    }
}

impl ObjectStore for PackStore {
    fn hash_kind(&self) -> HashKind {
        self.set.hash_kind()
    }

    fn contains(&self, oid: &ObjectId) -> bool {
        self.set.contains(oid) || (self.set.rescan_if_changed() && self.set.contains(oid))
    }

    /// The packs found at the last scan of the directory.
    fn contains_cached(&self, oid: &ObjectId) -> bool {
        self.set.contains(oid)
    }

    /// A copy in a cruft pack does not count (see `PackSet::freshen`).
    fn freshen(&self, oid: &ObjectId) -> bool {
        self.set.freshen(oid)
    }

    fn header(&self, oid: &ObjectId) -> Result<Option<ObjectHeader>, ferabido_odb::Error> {
        // One index lookup when the object is there (`contains` would be
        // a second one).
        let found = self.locate(oid);
        if found.is_none() && !self.contains(oid) {
            return Ok(None);
        }
        if let Some((pack, off)) = found {
            if let Ok((kind, size)) = pack.object_info(off) {
                return Ok(Some(ObjectHeader {
                    kind: kind_of(kind),
                    size,
                }));
            }
        }
        Ok(self.read(oid)?.map(|o| o.header()))
    }

    fn read(&self, oid: &ObjectId) -> Result<Option<RawObject>, ferabido_odb::Error> {
        self.read_with_bases(oid, &mut |_| {}, &mut |_| None)
    }

    fn read_with_bases(
        &self,
        oid: &ObjectId,
        _report: &mut dyn FnMut(&ferabido_odb::Error),
        bases: &mut dyn FnMut(&ObjectId) -> Option<RawObject>,
    ) -> Result<Option<RawObject>, ferabido_odb::Error> {
        ferabido_odb::check_pack_alloc(&self.set, oid)?;
        let mut cache = self.caches[cache_slot()]
            .get_or_init(|| {
                Mutex::new(DeltaBaseCache::new(
                    self.limit.load(std::sync::atomic::Ordering::Relaxed),
                ))
            })
            .lock()
            .expect("cache lock");
        let obj = self
            .set
            .read_with_fallback(oid, &mut cache, &mut |_| {}, bases)
            .map_err(store_err)?;
        Ok(obj.map(|o| RawObject {
            kind: kind_of(o.kind),
            data: o.data,
        }))
    }

    fn stream(&self, oid: &ObjectId) -> Result<Option<ObjectReader>, ferabido_odb::Error> {
        if !self.contains(oid) {
            return Ok(None);
        }
        match ferabido_odb::stream_from_packs(&self.set, oid) {
            Some(r) => Ok(Some(r)),
            None => Ok(self.read(oid)?.map(ObjectReader::from_raw)),
        }
    }

    fn for_each_prefix_match(
        &self,
        prefix: &Prefix,
        f: &mut dyn FnMut(ObjectId),
    ) -> Result<(), ferabido_odb::Error> {
        for id in self.set.lookup_prefix(prefix, usize::MAX) {
            f(id);
        }
        Ok(())
    }

    /// Without duplicates removed or sorting (abbreviating ids).
    fn for_each_prefix_match_quick(
        &self,
        prefix: &Prefix,
        f: &mut dyn FnMut(ObjectId),
    ) -> Result<(), ferabido_odb::Error> {
        self.set.for_each_prefix_match(prefix, f);
        Ok(())
    }

    /// Pack by pack ([`PackSet::packs_in_read_order`]), each in entry
    /// order.
    fn for_each_object_unordered(
        &self,
        f: &mut dyn FnMut(ObjectId, Option<ObjectHeader>),
    ) -> Result<(), ferabido_odb::Error> {
        self.set.rescan_if_changed();
        for pack in self.set.packs_in_read_order() {
            for (oid, off) in pack.objects_in_pack_order() {
                let header = pack.object_info(off).ok().map(|(kind, size)| ObjectHeader {
                    kind: kind_of(kind),
                    size,
                });
                f(oid, header);
            }
        }
        Ok(())
    }

    fn for_each_object(&self, f: &mut dyn FnMut(ObjectId)) -> Result<(), ferabido_odb::Error> {
        for id in self.set.all_ids() {
            f(id);
        }
        Ok(())
    }
}

/// One object directory: its loose objects and packs.
#[derive(Clone)]
pub(crate) struct ObjectDir {
    pub(crate) loose: Arc<LooseStore>,
    pub(crate) packs: Arc<PackStore>,
}

/// Where a copy of an object is stored.
pub enum Location {
    /// A loose object file.
    Loose(PathBuf),
    /// An entry of a pack, at this offset.
    Packed(Arc<ferabido_pack::Pack>, u64),
}

/// The pack set of `pack_dir`, with its multi-pack index when `use_midx`
/// (`core.multiPackIndex`). Problems that make the multi-pack index
/// unusable are added to `diagnostics` as errors (git goes on without
/// it).
///
/// # Errors
/// A multi-pack index git refuses to go on with.
pub fn pack_set(
    pack_dir: PathBuf,
    kind: HashKind,
    use_midx: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<PackSet, Error> {
    if !use_midx {
        return Ok(PackSet::open(pack_dir, kind));
    }
    let mut errors = Vec::new();
    let set = PackSet::open_with_midx(pack_dir, kind, &mut errors);
    diagnostics.extend(errors.into_iter().map(Diagnostic::error));
    set.map_err(|e| Error::fatal(e.0))
}
