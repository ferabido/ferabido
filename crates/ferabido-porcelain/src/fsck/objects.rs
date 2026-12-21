// SPDX-License-Identifier: MIT
//! Reading and checking every object of the repository.

use std::io::Read;
use std::path::{Path, PathBuf};

use ferabido_hash::{HashKind, ObjectId};
use ferabido_object::fsck::{self, Control, MsgId, Severity, SpecialFile};
use ferabido_object::{ObjectKind, TreeIter};
use ferabido_odb::{LooseOptions, LooseStore};
use ferabido_pack::{DeltaBaseCache, PackSet};

use super::{
    Checker, ERROR_OBJECT, ERROR_PACK, Emit, Event, HAS, KIND_SHIFT, NUM_MASK, PROMISOR, Step,
    USED, code_kind, kind_code, messages as msg, num_in, severity_of,
};
use crate::Repo;

/// The delta base cache of a pass through a pack in pack order with
/// `connectivity_only` (blobs are not read), per thread: the bases of the
/// deltas are mostly close before them. 4 MiB reads git.git and
/// homebrew-core as fast as 16 MiB, whose four caches kept 140 MB more
/// resident on git.git and 150 MB more on homebrew-core.
const SCAN_DELTA_BASE_CACHE_LIMIT: usize = 4 << 20;

/// Most threads reading one pack with `connectivity_only`.
const MAX_SCAN_THREADS: usize = 4;
/// Objects per unit of work of those threads: the links of the chunks in
/// flight are held at once (with 4096, the chunks of versions of a large
/// directory kept 170 MB more of homebrew-core resident).
const SCAN_CHUNK: usize = 1024;
/// Fewest objects in a pack read by those threads.
const MIN_PARALLEL_SCAN: usize = 16 * 1024;
/// How many chunks may be read ahead of the one being entered.
const SCAN_LOOKAHEAD: usize = 12;
/// The pages of a pack the threads are done with are given back in steps
/// of this many bytes.
const RELEASE_STEP: u64 = 32 << 20;
/// A link code whose target is not among the numbered objects yet.
const UNNUMBERED: u32 = NUM_MASK;

/// Largest `.gitattributes` blob git parses (100 MiB).
const MAX_ATTRIBUTES_SIZE: usize = 100 << 20;
/// Longest `.gitattributes` line git parses.
const MAX_ATTRIBUTES_LINE: usize = 2048;

/// The loose object files below `dir`, sorted by id.
fn loose_ids(dir: &Path, hash: HashKind) -> Vec<(ObjectId, PathBuf)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut subdirs: Vec<(String, PathBuf)> = rd
        .filter_map(Result::ok)
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                ferabido_fs::path::to_slash(e.path()),
            )
        })
        .filter(|(n, _)| n.len() == 2 && n.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .collect();
    subdirs.sort();
    for (prefix, sub) in subdirs {
        let Ok(rd) = std::fs::read_dir(&sub) else {
            continue;
        };
        let names: Vec<(String, PathBuf)> = rd
            .filter_map(Result::ok)
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    ferabido_fs::path::to_slash(e.path()),
                )
            })
            .collect();
        // In the order the file system lists them, as git reads them.
        for (name, path) in names {
            if name.len() + 2 != hash.hex_len() {
                continue;
            }
            if let Ok(oid) = ObjectId::from_hex(hash, format!("{prefix}{name}").as_bytes()) {
                out.push((oid, path));
            }
        }
    }
    out
}

/// The links of one object while it is read.
#[derive(Default)]
pub(super) struct LinkBuf {
    links: Vec<(ObjectId, ObjectKind)>,
    codes: Vec<u32>,
    /// With `name_objects`: the paths of tree entries (`name` or
    /// `name/`), ending at `ends[i]`.
    paths: Vec<u8>,
    ends: Vec<u32>,
}

impl LinkBuf {
    fn clear(&mut self) {
        self.links.clear();
        self.codes.clear();
        self.paths.clear();
        self.ends.clear();
    }

    fn push(&mut self, oid: ObjectId, kind: ObjectKind, names: bool, path: &[u8], slash: bool) {
        self.links.push((oid, kind));
        if names {
            self.paths.extend_from_slice(path);
            if slash {
                self.paths.push(b'/');
            }
            self.ends.push(self.paths.len() as u32);
        }
    }
}

impl Checker {
    /// Read, verify and check every object (with
    /// [`super::Options::full`], those of the alternates too).
    pub fn scan_objects(&mut self, repo: &Repo, emit: &mut Emit<'_>) {
        let mut dirs = repo.object_dirs();
        if !self.opts.full {
            dirs.truncate(1);
        }
        let hash = self.hash;
        let loose: Vec<Vec<(ObjectId, PathBuf)>> =
            dirs.iter().map(|d| loose_ids(d, hash)).collect();
        let packs_by_dir: Vec<Vec<_>> = dirs
            .iter()
            .map(|dir| PackSet::open(dir.join("pack"), hash).packs())
            .collect();
        let packs: Vec<_> = packs_by_dir.iter().flatten().cloned().collect();
        // Number the objects: sorted, so that a number is found by binary
        // search.
        let mut ids: Vec<ObjectId> = Vec::with_capacity(
            loose.iter().map(Vec::len).sum::<usize>()
                + packs
                    .iter()
                    .map(|p| p.index().len() as usize)
                    .sum::<usize>(),
        );
        for l in &loose {
            ids.extend(l.iter().map(|(id, _)| *id));
        }
        for p in &packs {
            let index = p.index();
            ids.extend((0..index.len()).map(|pos| index.id_at(pos)));
        }
        ids.sort_unstable();
        ids.dedup();
        self.set_ids(ids);
        let tip_ids = Checker::ref_tips(repo);
        self.ref_tips = tip_ids.iter().map(|id| self.number(id)).collect();
        if self.opts.connectivity_only {
            // git goes through the objects of each source before it
            // follows any link: first the loose ones, then pack by pack
            // (newest first) in index order.
            let mut seq = Vec::with_capacity(self.ids.len());
            for (objects, packs) in loose.iter().zip(&packs_by_dir) {
                for (id, _) in objects {
                    seq.push(self.number(id));
                }
                for pack in packs.iter().rev() {
                    let index = pack.index();
                    for pos in 0..index.len() {
                        seq.push(self.number(&index.id_at(pos)));
                    }
                }
            }
            self.store_seq = seq;
        }

        // Like git, the meters follow the checks of object contents: none
        // with connectivity_only.
        let progress = self.opts.meters.is_shown() && !self.opts.connectivity_only;
        let mut links = LinkBuf::default();
        let total: u64 = packs.iter().map(|p| u64::from(p.index().len())).sum();
        // The packed objects, counted pack by pack (started with the first).
        let want_pack_meter = progress && self.opts.full && total > 0;
        let mut pack_meter: Option<ferabido_progress::Progress> = None;
        let mut done = 0u64;
        // One object directory after the other: its loose objects, then
        // its packs.
        let mut sources: Vec<usize> = (0..dirs.len()).collect();
        if self.opts.connectivity_only {
            sources.reverse();
        }
        for src in sources {
            if self.opts.verbose && !self.opts.connectivity_only {
                emit(Event::Step(Step::ObjectDirectories { several: false }));
            }
            let store = LooseStore::new(&dirs[src], hash, LooseOptions::default());
            // One step per fan-out directory, shown as its objects are read.
            let mut meter = progress.then(|| {
                ferabido_progress::Progress::start(
                    msg::CHECKING_OBJECT_DIRECTORIES,
                    256,
                    &self.opts.meters,
                )
            });
            // git reads them in this order, and enters the objects of
            // `--connectivity-only` last to first.
            let objects: Vec<&(ObjectId, PathBuf)> = if self.opts.connectivity_only {
                loose[src].iter().rev().collect()
            } else {
                loose[src].iter().collect()
            };
            for (i, (oid, path)) in objects.into_iter().enumerate() {
                if i % 256 == 0 && self.cancelled() {
                    return;
                }
                if let Some(m) = &mut meter {
                    m.set(u64::from(oid.as_bytes()[0]) + 1);
                }
                self.scan_loose(&store, oid, path, &mut links, emit);
            }
            if let Some(mut m) = meter {
                m.set(256);
                m.stop();
            }
            let mut pack_order: Vec<_> = packs_by_dir[src].iter().collect();
            if self.opts.connectivity_only {
                pack_order.reverse();
            } else {
                // git's pack list starts with the newest pack (equal times
                // keep the directory order, last first).
                let dir_order: Vec<std::ffi::OsString> = std::fs::read_dir(dirs[src].join("pack"))
                    .map(|rd| rd.filter_map(Result::ok).map(|e| e.file_name()).collect())
                    .unwrap_or_default();
                pack_order.sort_by_key(|p| {
                    let secs = std::fs::metadata(p.path())
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_secs());
                    let at = p.path().file_name().and_then(|n| {
                        dir_order.iter().position(|d| {
                            d.as_encoded_bytes()
                                .starts_with(&n.as_encoded_bytes()[..n.len().saturating_sub(5)])
                        })
                    });
                    (std::cmp::Reverse(secs), std::cmp::Reverse(at))
                });
            }
            for pack in pack_order {
                if want_pack_meter && pack_meter.is_none() {
                    let mut m = ferabido_progress::Progress::start(
                        msg::CHECKING_OBJECTS,
                        total,
                        &self.opts.meters,
                    );
                    m.set(0);
                    pack_meter = Some(m);
                }
                self.scan_pack(pack, &mut links, emit);
                done += u64::from(pack.index().len());
                if let Some(m) = &mut pack_meter {
                    m.set(done);
                }
            }
        }
        if let Some(m) = pack_meter {
            m.stop();
        }
        drop(loose);
        self.links.done_adding();
        self.check_special_blobs(repo, emit);
        self.logging = true;
        // Missing promisor objects are expected only in a repository with
        // a promisor remote.
        if self.any_promisor && !crate::maintenance::has_promisor_remote(&repo.config) {
            for f in &mut self.flags {
                *f &= !PROMISOR;
            }
            self.any_promisor = false;
        }
    }

    fn scan_loose(
        &mut self,
        store: &LooseStore,
        oid: &ObjectId,
        path: &Path,
        links: &mut LinkBuf,
        emit: &mut Emit<'_>,
    ) {
        if self.opts.connectivity_only {
            // Only the type, and the links of commits, trees and tags.
            match store.header(oid) {
                Ok(Some(h)) if h.kind == ObjectKind::Blob => {
                    self.note_object(oid, ObjectKind::Blob, None, links, emit);
                }
                Ok(Some(_)) => {
                    if let Ok(Some(o)) = store.read(oid) {
                        self.note_object(oid, o.kind, Some(&o.data), links, emit);
                    }
                }
                _ => {}
            }
            return;
        }
        let big = matches!(store.header(oid),
            Ok(Some(h)) if h.kind == ObjectKind::Blob && h.size > self.big_file_threshold);
        let verified = if big {
            // Large blobs are hashed as a stream and not kept.
            store.verify_stream(oid).map(|h| ferabido_odb::RawObject {
                kind: h.kind,
                data: Vec::new(),
            })
        } else {
            store.verify(oid)
        };
        match verified {
            Ok(o) => {
                if self.opts.verbose {
                    emit(Event::Step(Step::Object {
                        id: oid,
                        kind: o.kind,
                    }));
                }
                if big {
                    self.note_object(oid, o.kind, None, links, emit);
                } else {
                    self.note_object(oid, o.kind, Some(&o.data), links, emit);
                    self.check_object(oid, o.kind, &o.data, emit);
                }
            }
            Err(error) => {
                self.errors |= ERROR_OBJECT;
                emit(Event::CorruptLoose {
                    id: oid,
                    path,
                    error: &error,
                });
            }
        }
    }

    fn scan_pack(&mut self, pack: &ferabido_pack::Pack, links: &mut LinkBuf, emit: &mut Emit<'_>) {
        let index = pack.index();
        let data = match pack.data() {
            Ok(d) => d,
            Err(error) => {
                emit(Event::BadPack {
                    pack: pack.path(),
                    error: &error,
                });
                self.errors |= ERROR_PACK;
                return;
            }
        };
        if !self.opts.connectivity_only {
            if let Err(error) = index
                .verify_checksum()
                .and_then(|()| data.verify_checksum())
            {
                emit(Event::BadPack {
                    pack: pack.path(),
                    error: &error,
                });
                self.errors |= ERROR_PACK;
            }
        }
        let mut entries: Vec<(u64, u32)> = (0..index.len())
            .filter_map(|pos| index.offset_at(pos).ok().map(|off| (off, pos)))
            .collect();
        entries.sort_unstable();
        if self.opts.connectivity_only {
            entries.reverse();
        }
        let mut cache = DeltaBaseCache::new(if self.opts.connectivity_only {
            SCAN_DELTA_BASE_CACHE_LIMIT
        } else {
            ferabido_pack::DEFAULT_DELTA_BASE_CACHE_LIMIT
        });
        let promisor = pack.is_promisor();
        let hash = self.hash;
        if self.opts.connectivity_only && !promisor && !self.opts.name_objects {
            let threads = std::thread::available_parallelism()
                .map_or(1, std::num::NonZero::get)
                .min(MAX_SCAN_THREADS);
            if threads > 1 && entries.len() >= MIN_PARALLEL_SCAN {
                self.scan_pack_parallel(pack, &entries, threads, emit);
                return;
            }
        }
        for (i, (offset, pos)) in entries.into_iter().enumerate() {
            if i % 256 == 0 && self.cancelled() {
                return;
            }
            let oid = index.id_at(pos);
            if promisor {
                self.mark_promisor(&oid);
                if let Ok(o) = pack.read_at(offset, &mut cache, &mut |_| None) {
                    if o.kind != ObjectKind::Blob {
                        let mut tmp = Vec::new();
                        links_of(hash, o.kind, &o.data, &mut tmp);
                        for id in tmp {
                            self.mark_promisor(&id);
                        }
                    }
                }
            }
            if self.opts.connectivity_only {
                match pack.object_info(offset) {
                    Ok((ObjectKind::Blob, _)) => {
                        self.note_object(&oid, ObjectKind::Blob, None, links, emit);
                    }
                    Ok(_) => {
                        if let Ok(o) = pack.read_at(offset, &mut cache, &mut |_| None) {
                            self.note_object(&oid, o.kind, Some(&o.data), links, emit);
                        }
                    }
                    Err(_) => {}
                }
                continue;
            }
            // Large whole blobs are hashed as a stream.
            let big = matches!(pack.object_info(offset),
                Ok((ObjectKind::Blob, size)) if size > self.big_file_threshold);
            if big {
                if let Ok(Some((kind, size, mut r))) = pack.stream_at(offset) {
                    let actual = hash_stream(hash, kind, size, &mut r).ok();
                    if actual != Some(oid) {
                        emit(Event::PackedHashMismatch {
                            id: &oid,
                            actual,
                            pack: pack.path(),
                            offset,
                        });
                        self.errors |= ERROR_OBJECT;
                        continue;
                    }
                    if self.opts.verbose {
                        emit(Event::Step(Step::Object { id: &oid, kind }));
                    }
                    self.note_object(&oid, kind, None, links, emit);
                    continue;
                }
            }
            match pack.read_at(offset, &mut cache, &mut |_| None) {
                Ok(o) => {
                    let actual = ferabido_hash::hash_object(hash, o.kind.name(), &o.data).ok();
                    if actual != Some(oid) {
                        emit(Event::PackedHashMismatch {
                            id: &oid,
                            actual,
                            pack: pack.path(),
                            offset,
                        });
                        self.errors |= ERROR_OBJECT;
                        continue;
                    }
                    if self.opts.verbose {
                        emit(Event::Step(Step::Object {
                            id: &oid,
                            kind: o.kind,
                        }));
                    }
                    self.note_object(&oid, o.kind, Some(&o.data), links, emit);
                    self.check_object(&oid, o.kind, &o.data, emit);
                }
                Err(error) => {
                    emit(Event::PackedUnreadable {
                        id: &oid,
                        error: &error,
                    });
                    self.errors |= ERROR_OBJECT;
                }
            }
        }
    }

    /// `connectivity_only` over one pack: threads read the objects and look
    /// up the numbers of their links, this thread enters the objects in
    /// the order git does.
    fn scan_pack_parallel(
        &mut self,
        pack: &ferabido_pack::Pack,
        entries: &[(u64, u32)],
        threads: usize,
        emit: &mut Emit<'_>,
    ) {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Condvar, Mutex};

        struct Slots {
            ready: Vec<Option<ChunkOut>>,
            consumed: usize,
        }
        let hash = self.hash;
        let chunks: Vec<&[(u64, u32)]> = entries.chunks(SCAN_CHUNK).collect();
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let slots = Mutex::new(Slots {
            ready: (0..chunks.len()).map(|_| None).collect(),
            consumed: 0,
        });
        let changed = Condvar::new();
        let (fan, ids) = (self.fan.clone(), self.ids.clone());
        let mut released = u64::MAX;
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    let mut cache = DeltaBaseCache::new(SCAN_DELTA_BASE_CACHE_LIMIT);
                    let mut numbers = vec![None; 1 << 14].into_boxed_slice();
                    let mut links = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= chunks.len() {
                            return;
                        }
                        {
                            let mut g = slots.lock().expect("no panic while locked");
                            while i >= g.consumed + SCAN_LOOKAHEAD && !stop.load(Ordering::Relaxed)
                            {
                                g = changed.wait(g).expect("no panic while locked");
                            }
                        }
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        let out = scan_chunk(
                            pack,
                            chunks[i],
                            hash,
                            &fan,
                            &ids,
                            &mut cache,
                            &mut numbers,
                            &mut links,
                        );
                        slots.lock().expect("no panic while locked").ready[i] = Some(out);
                        changed.notify_all();
                    }
                });
            }
            for (c, chunk) in chunks.iter().enumerate() {
                if self.cancelled() {
                    break;
                }
                let mut out = {
                    let mut g = slots.lock().expect("no panic while locked");
                    while g.ready[c].is_none() {
                        g = changed.wait(g).expect("no panic while locked");
                    }
                    g.consumed = c + 1;
                    changed.notify_all();
                    g.ready[c].take().expect("checked above")
                };
                let mut start = 0usize;
                let mut missing = out.missing.iter();
                let items = std::mem::take(&mut out.items);
                for item in items {
                    let end = item.links_end as usize;
                    for code in &mut out.codes[start..end] {
                        if *code & NUM_MASK == UNNUMBERED {
                            let id = missing.next().expect("a missing id per unnumbered link");
                            *code = self.number(id) | (*code & !NUM_MASK);
                        }
                    }
                    self.apply_object(
                        &item.oid,
                        item.kind,
                        &out.codes[start..end],
                        item.broken.as_deref(),
                        None,
                        emit,
                    );
                    start = end;
                }
                // The chunks still to come lie below this one, and so do
                // the bases of their deltas: the pages above are done with
                // (the resident size would grow by the whole pack).
                if let Some(&(low, _)) = chunk.last() {
                    if released - low.min(released) >= RELEASE_STEP {
                        pack.release_range(low, released);
                        released = low;
                    }
                }
            }
            stop.store(true, Ordering::Relaxed);
            changed.notify_all();
        });
    }

    fn mark_promisor(&mut self, id: &ObjectId) {
        let n = self.number(id);
        self.flags[n as usize] |= PROMISOR;
        self.any_promisor = true;
    }

    /// Record that `oid` exists with type `kind`, and its links.
    fn note_object(
        &mut self,
        oid: &ObjectId,
        kind: ObjectKind,
        data: Option<&[u8]>,
        buf: &mut LinkBuf,
        emit: &mut Emit<'_>,
    ) {
        let hash = self.hash;
        let names = self.opts.name_objects;
        buf.clear();
        let mut broken: Option<String> = None;
        if let Some(data) = data {
            match kind {
                ObjectKind::Tree => {
                    for e in TreeIter::new(hash, data) {
                        match e {
                            Ok(e) => {
                                let (kind, slash) = match e.mode_bits & 0o170000 {
                                    0o040000 => (ObjectKind::Tree, true),
                                    // Submodule commits live elsewhere.
                                    0o160000 => continue,
                                    _ => (ObjectKind::Blob, false),
                                };
                                buf.push(e.oid, kind, names, e.name, slash);
                                // The special blobs are checked only with
                                // the object checks.
                                if !self.opts.connectivity_only
                                    && e.mode_bits & 0o170000 != 0o120000
                                {
                                    if let Some(
                                        s @ (SpecialFile::Gitattributes | SpecialFile::Gitmodules),
                                    ) = fsck::special_file(e.name)
                                    {
                                        self.special.push((e.oid, s));
                                    }
                                }
                            }
                            Err(err) => {
                                broken = Some(err.to_string());
                                break;
                            }
                        }
                    }
                }
                ObjectKind::Commit => {
                    // Scanned, not parsed: the same answers without
                    // copying every header.
                    if let Ok(c) = ferabido_object::CommitScan::scan(hash, data) {
                        if let Ok(t) = ferabido_object::Commit::tree_of_data(hash, data) {
                            buf.push(t, ObjectKind::Tree, names, b"", false);
                        }
                        let parents = c.parents;
                        for p in parents.as_deref().unwrap_or_default() {
                            buf.push(*p, ObjectKind::Commit, names, b"", false);
                        }
                        // git reports neither roots nor tags with
                        // `--connectivity-only`.
                        if self.opts.root
                            && !self.opts.connectivity_only
                            && parents.is_ok_and(|p| p.is_empty())
                        {
                            emit(Event::Root { id: oid });
                        }
                    }
                }
                ObjectKind::Tag => {
                    if let Ok(t) = ferabido_object::Tag::parse(hash, data) {
                        if let (Ok(target), Ok(k)) = (t.object(), t.target_kind()) {
                            buf.push(target, k, names, b"", false);
                            if self.opts.tags && !self.opts.connectivity_only {
                                emit(Event::Tagged {
                                    tag: oid,
                                    target: &target,
                                    kind: k,
                                    name: t.name().unwrap_or_default(),
                                });
                            }
                        }
                    }
                }
                ObjectKind::Blob => {}
            }
        }
        buf.codes.clear();
        for i in 0..buf.links.len() {
            let (lid, lkind) = buf.links[i];
            let t = self.number(&lid);
            buf.codes
                .push(t | u32::from(kind_code(lkind)) << KIND_SHIFT);
        }
        let paths = names.then_some((&buf.paths[..], &buf.ends[..]));
        self.apply_object(oid, kind, &buf.codes, broken.as_deref(), paths, emit);
    }

    /// Enter an object into the table with its links (`codes`: the numbers
    /// of the targets with their types, see [`KIND_SHIFT`]).
    fn apply_object(
        &mut self,
        oid: &ObjectId,
        kind: ObjectKind,
        codes: &[u32],
        broken: Option<&str>,
        paths: Option<(&[u8], &[u32])>,
        emit: &mut Emit<'_>,
    ) {
        if let Some(cause) = broken {
            emit(Event::TreeError { id: oid, cause });
            if !self.opts.connectivity_only {
                emit(Event::BrokenLinks { id: oid, kind });
                self.errors |= ERROR_OBJECT;
            }
        }
        // An object is known with one type; a link that wants another one
        // is broken.
        let mut mismatch = false;
        for &code in codes {
            let t = code & NUM_MASK;
            let lkind = code_kind((code >> KIND_SHIFT) as u8);
            self.flags[t as usize] |= USED;
            match self.kind_of(t) {
                None => self.set_kind(t, lkind),
                Some(k) if k != lkind => {
                    let lid = *self.id(t);
                    emit(Event::TypeMismatch {
                        id: &lid,
                        is: k,
                        expected: lkind,
                    });
                    mismatch = true;
                }
                Some(_) => {}
            }
        }
        if mismatch && broken.is_none() {
            emit(Event::BrokenLinks { id: oid, kind });
            self.errors |= ERROR_OBJECT;
        }
        let n = self.number(oid);
        if !self.opts.connectivity_only {
            self.scan_seq.push(n);
        }
        if self.has(n) {
            return;
        }
        if let Some(expected) = self.kind_of(n).filter(|&k| k != kind) {
            emit(Event::TypeMismatch {
                id: oid,
                is: expected,
                expected: kind,
            });
            self.errors |= ERROR_OBJECT;
        }
        self.flags[n as usize] |= HAS;
        self.set_kind(n, kind);
        self.objects += 1;
        // With names the links are found by index, next to their paths.
        self.spans[n as usize] = self.links.add(codes, !self.opts.name_objects);
        if let Some((bytes, ends)) = paths {
            let base = self.path_bytes.len() as u32;
            self.path_bytes.extend_from_slice(bytes);
            let mut ends = ends.iter();
            for _ in 0..codes.len() {
                let end = ends.next().copied().unwrap_or(0);
                self.link_path_end.push(base + end);
            }
        }
    }

    /// Run the object checks and report the findings.
    fn check_object(&mut self, oid: &ObjectId, kind: ObjectKind, data: &[u8], emit: &mut Emit<'_>) {
        if !self.skip.is_empty() && self.skip.contains(oid) {
            return;
        }
        let mut failed = false;
        let options = fsck::Options {
            max_pathname_len: self.max_pathname_len,
            allow_group_writable: !self.opts.strict,
        };
        // In a tag, the check of the header after `tagger` runs after an
        // error too, and its verdict replaces the earlier ones (as in git).
        // A tree is checked to its end as well: every entry that is a
        // link named like `.gitmodules` is reported, and what the tree
        // has besides (`hasDotgit`, ...).
        let mut extra_header: Option<bool> = None;
        let is_tag = kind == ObjectKind::Tag;
        let is_tree = kind == ObjectKind::Tree;
        let severities = &self.severities;
        let strict = self.opts.strict;
        fsck::check_object(kind, self.hash, data, &options, &mut |finding| {
            let level = severity_of(severities, strict, finding.id);
            if finding.id == MsgId::ExtraHeaderEntry {
                extra_header = Some(matches!(level, Severity::Error | Severity::Fatal));
            }
            if level == Severity::Ignore {
                return Control::Continue;
            }
            emit(Event::Object {
                id: oid,
                kind,
                msg_id: finding.id,
                severity: level,
                detail: &finding.detail,
                cause: finding.cause.as_ref(),
            });
            if level == Severity::Error {
                failed = true;
                if !is_tag && !is_tree {
                    return Control::Stop;
                }
            }
            Control::Continue
        });
        if let Some(v) = extra_header {
            failed = v;
        }
        if failed {
            self.errors |= ERROR_OBJECT;
        }
    }

    fn report_on(
        &mut self,
        oid: &ObjectId,
        kind: ObjectKind,
        id: MsgId,
        text: &str,
        emit: &mut Emit<'_>,
    ) {
        if self.skip.contains(oid) {
            return;
        }
        let severity = self.severity(id);
        match severity {
            Severity::Ignore => return,
            Severity::Error => self.errors |= ERROR_OBJECT,
            _ => {}
        }
        emit(Event::Object {
            id: oid,
            kind,
            msg_id: id,
            severity,
            detail: text,
            cause: None,
        });
    }

    /// Checks of `.gitattributes` and `.gitmodules` blobs named by trees.
    fn check_special_blobs(&mut self, repo: &Repo, emit: &mut Emit<'_>) {
        let special = std::mem::take(&mut self.special);
        if self.opts.connectivity_only {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        for (oid, which) in special {
            if !seen.insert((oid, which)) {
                continue;
            }
            let Ok(Some(o)) = repo.odb.read_unreplaced(&oid) else {
                continue;
            };
            if o.kind != ObjectKind::Blob {
                let (id, text) = match which {
                    SpecialFile::Gitmodules => (MsgId::GitmodulesBlob, msg::GITMODULES_BLOB),
                    _ => (MsgId::GitattributesBlob, msg::GITATTRIBUTES_BLOB),
                };
                self.report_on(&oid, o.kind, id, text, emit);
                continue;
            }
            if which == SpecialFile::Gitmodules {
                for (id, text) in ferabido_submodule::fsck::check(&o.data) {
                    self.report_on(&oid, ObjectKind::Blob, id, &text, emit);
                }
                continue;
            }
            if o.data.len() > MAX_ATTRIBUTES_SIZE {
                self.report_on(
                    &oid,
                    ObjectKind::Blob,
                    MsgId::GitattributesLarge,
                    msg::GITATTRIBUTES_LARGE,
                    emit,
                );
            } else if o
                .data
                .split(|&b| b == b'\n')
                .any(|l| l.len() >= MAX_ATTRIBUTES_LINE)
            {
                self.report_on(
                    &oid,
                    ObjectKind::Blob,
                    MsgId::GitattributesLineLength,
                    msg::GITATTRIBUTES_LINE_LENGTH,
                    emit,
                );
            }
        }
    }
}

/// What was found for one packed object by [`scan_chunk`].
struct Scanned {
    oid: ObjectId,
    kind: ObjectKind,
    broken: Option<String>,
    /// The end of its link codes in [`ChunkOut::codes`].
    links_end: u32,
}

/// The objects of one chunk of a pack, in the order of the chunk.
#[derive(Default)]
struct ChunkOut {
    items: Vec<Scanned>,
    /// Link codes ([`KIND_SHIFT`]); [`UNNUMBERED`] for targets that are not
    /// among the objects found on disk.
    codes: Vec<u32>,
    /// The ids of those targets, in the order of their codes.
    missing: Vec<ObjectId>,
}

/// Read the objects at `entries` (offset, index position) and look up the
/// numbers of their links. Does what `Checker::note_object` does with
/// `connectivity_only`, up to entering the object.
#[allow(clippy::too_many_arguments)]
fn scan_chunk(
    pack: &ferabido_pack::Pack,
    entries: &[(u64, u32)],
    hash: HashKind,
    fan: &[u32],
    ids: &[ObjectId],
    cache: &mut DeltaBaseCache,
    numbers: &mut [Option<(ObjectId, u32)>],
    links: &mut Vec<(ObjectId, ObjectKind)>,
) -> ChunkOut {
    let index = pack.index();
    let mut out = ChunkOut::default();
    out.items.reserve(entries.len());
    for &(offset, pos) in entries {
        let oid = index.id_at(pos);
        let Ok((kind, _)) = pack.object_info(offset) else {
            continue;
        };
        let mut broken = None;
        let kind = if kind == ObjectKind::Blob {
            kind
        } else {
            let Ok(o) = pack.read_at(offset, cache, &mut |_| None) else {
                continue;
            };
            links.clear();
            broken = extract_links(hash, o.kind, &o.data, links);
            for &(lid, lkind) in links.iter() {
                let b = lid.as_bytes();
                let slot = (usize::from(b[2]) << 8 | usize::from(b[3])) & (numbers.len() - 1);
                let t = match numbers[slot] {
                    Some((cached, n)) if cached == lid => Some(n),
                    _ => {
                        let n = num_in(fan, ids, &lid);
                        if let Some(n) = n {
                            numbers[slot] = Some((lid, n));
                        }
                        n
                    }
                };
                let t = t.unwrap_or_else(|| {
                    out.missing.push(lid);
                    UNNUMBERED
                });
                out.codes
                    .push(t | u32::from(kind_code(lkind)) << KIND_SHIFT);
            }
            o.kind
        };
        out.items.push(Scanned {
            oid,
            kind,
            broken,
            links_end: out.codes.len() as u32,
        });
    }
    out
}

/// The links of an object for `connectivity_only`; the error of a tree
/// that cannot be read to its end.
fn extract_links(
    hash: HashKind,
    kind: ObjectKind,
    data: &[u8],
    out: &mut Vec<(ObjectId, ObjectKind)>,
) -> Option<String> {
    match kind {
        ObjectKind::Tree => {
            for e in TreeIter::new(hash, data) {
                match e {
                    Ok(e) => match e.mode_bits & 0o170000 {
                        0o040000 => out.push((e.oid, ObjectKind::Tree)),
                        // Submodule commits live elsewhere.
                        0o160000 => {}
                        _ => out.push((e.oid, ObjectKind::Blob)),
                    },
                    Err(err) => return Some(err.to_string()),
                }
            }
        }
        ObjectKind::Commit => {
            if let Ok(c) = ferabido_object::CommitScan::scan(hash, data) {
                if let Ok(t) = ferabido_object::Commit::tree_of_data(hash, data) {
                    out.push((t, ObjectKind::Tree));
                }
                for p in c.parents.as_deref().unwrap_or_default() {
                    out.push((*p, ObjectKind::Commit));
                }
            }
        }
        ObjectKind::Tag => {
            if let Ok(t) = ferabido_object::Tag::parse(hash, data) {
                if let (Ok(target), Ok(k)) = (t.object(), t.target_kind()) {
                    out.push((target, k));
                }
            }
        }
        ObjectKind::Blob => {}
    }
    None
}

/// The ids an object refers to (for promisor objects).
fn links_of(hash: HashKind, kind: ObjectKind, data: &[u8], out: &mut Vec<ObjectId>) {
    match kind {
        ObjectKind::Tree => {
            for e in TreeIter::new(hash, data) {
                let Ok(e) = e else { break };
                if e.mode_bits & 0o170000 != 0o160000 {
                    out.push(e.oid);
                }
            }
        }
        ObjectKind::Commit => {
            if let Ok(c) = ferabido_object::Commit::parse(hash, data) {
                out.extend(c.tree());
                out.extend(c.parents().unwrap_or_default());
            }
        }
        ObjectKind::Tag => {
            if let Ok(t) = ferabido_object::Tag::parse(hash, data) {
                out.extend(t.object());
            }
        }
        ObjectKind::Blob => {}
    }
}

/// The id of an object of `size` bytes read from `reader`.
fn hash_stream(
    hash: HashKind,
    kind: ObjectKind,
    size: u64,
    reader: &mut dyn Read,
) -> std::io::Result<ObjectId> {
    let mut h = ferabido_hash::object_hasher(hash, kind.name(), size);
    let mut buf = vec![0u8; 64 * 1024];
    let mut left = size;
    while left > 0 {
        let want = left.min(buf.len() as u64) as usize;
        let n = match reader.read(&mut buf[..want]) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        h.update(&buf[..n]);
        left -= n as u64;
    }
    h.finalize()
        .map_err(|e| std::io::Error::other(e.to_string()))
}
