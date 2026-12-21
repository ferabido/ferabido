// SPDX-License-Identifier: MIT

//! Read-only file contents, memory mapped where possible.
//!
//! This module holds the crate's only `unsafe` code (ADR 0003).

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

/// The bytes of a file: memory mapped, or read into memory when mapping is
/// not possible (empty files, file systems without mmap support) or when the
/// data comes from memory in the first place.
pub(crate) enum FileData {
    /// A mapping and its id in the window registry.
    Mapped(Arc<memmap2::Mmap>, u64),
    Owned(Vec<u8>),
}

/// Smallest window (and the granularity of the accounting): one page.
const PAGE: u64 = 4096;

/// Set once `core.packedGitLimit` is below "everything": only then are
/// reads recorded.
static TRACKING: AtomicBool = AtomicBool::new(false);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static WINDOWS: Mutex<Windows> = Mutex::new(Windows::new());

/// Identity of a mapped file: device, inode, size, modification time.
type ShareKey = (u64, u64, u64, i64, i64);

static SHARED: Mutex<BTreeMap<ShareKey, (Weak<memmap2::Mmap>, u64)>> = Mutex::new(BTreeMap::new());

#[cfg(unix)]
fn share_key(meta: &std::fs::Metadata) -> Option<ShareKey> {
    use std::os::unix::fs::MetadataExt;
    Some((
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
    ))
}

#[cfg(not(unix))]
fn share_key(_meta: &std::fs::Metadata) -> Option<ShareKey> {
    None
}

/// The settings `core.packedGitWindowSize` and `core.packedGitLimit`
/// (0: the default of that setting).
///
/// ferabido maps a pack whole (the address space is free), so the settings
/// bound the memory a pack takes instead: the pages of at most
/// about three quarters of `limit / window` windows of the packs read are kept, the pages of
/// the least recently read window are given back (they are read again
/// from the page cache when needed). Without a limit nothing is given
/// back, as in git, whose default limit is 32 TiB.
pub(crate) fn set_policy(window: u64, limit: u64) {
    let mut w = lock();
    // git rounds the window down to whole pages (at least one) and keeps
    // at least one window.
    w.window = if window == 0 {
        1 << 30
    } else {
        (window / PAGE * PAGE).max(PAGE)
    };
    w.max_windows = if limit == 0 {
        usize::MAX
    } else {
        usize::try_from(limit / w.window)
            .unwrap_or(usize::MAX)
            .max(1)
    };
    TRACKING.store(w.max_windows != usize::MAX, Ordering::Relaxed);
    w.trim();
}

fn lock() -> MutexGuard<'static, Windows> {
    WINDOWS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The mapped packs and their recently read windows.
struct Windows {
    window: u64,
    max_windows: usize,
    tick: u64,
    /// id -> the mapping.
    maps: Option<HashMap<u64, Weak<memmap2::Mmap>>>,
    /// (id, window index) -> tick of the last read.
    last: Option<HashMap<(u64, u64), u64>>,
    /// tick -> (id, window index).
    order: BTreeMap<u64, (u64, u64)>,
}

impl Windows {
    const fn new() -> Windows {
        Windows {
            window: 1 << 30,
            max_windows: usize::MAX,
            tick: 0,
            maps: None,
            last: None,
            order: BTreeMap::new(),
        }
    }

    fn touch(&mut self, id: u64, first: u64, last: u64) {
        // A read of the window read last (most reads, one after the
        // other): it stays the most recent one, nothing to do (unless
        // windows are still to go).
        if first == last
            && self
                .last
                .as_ref()
                .is_some_and(|l| l.len() <= self.max_windows)
            && self
                .order
                .last_key_value()
                .is_some_and(|(_, &newest)| newest == (id, first))
        {
            return;
        }
        let from = self.tick + 1;
        for idx in first..=last {
            self.tick += 1;
            let seen = self.last.get_or_insert_with(HashMap::new);
            if let Some(old) = seen.insert((id, idx), self.tick) {
                self.order.remove(&old);
            }
            self.order.insert(self.tick, (id, idx));
        }
        // The windows of this read are about to be read: only older
        // ones go (their pages would be read again and then never be
        // given back, were they dropped before the read).
        while self
            .last
            .as_ref()
            .is_some_and(|l| l.len() > self.max_windows)
            && self.order.first_key_value().is_some_and(|(&t, _)| t < from)
        {
            self.evict_oldest();
        }
    }

    fn evict_oldest(&mut self) {
        let Some((_, (id, idx))) = self.order.pop_first() else {
            return;
        };
        if let Some(seen) = self.last.as_mut() {
            seen.remove(&(id, idx));
        }
        let start = idx.saturating_mul(self.window);
        let end = start.saturating_add(self.window);
        self.advise(id, start, end);
    }

    fn trim(&mut self) {
        while self
            .last
            .as_ref()
            .is_some_and(|l| l.len() > self.max_windows)
        {
            self.evict_oldest();
        }
    }

    fn advise(&self, id: u64, start: u64, end: u64) {
        #[cfg(unix)]
        if let Some(map) = self.maps.as_ref().and_then(|m| m.get(&id)?.upgrade()) {
            let end = end.min(map.len() as u64);
            if start < end {
                // SAFETY: the mapping is private and read-only, of a file
                // that does not change while mapped (see
                // `FileData::open`): dropping pages loses nothing, a later
                // access reads the same bytes again.
                let _ = unsafe {
                    map.unchecked_advise_range(
                        memmap2::UncheckedAdvice::DontNeed,
                        start as usize,
                        (end - start) as usize,
                    )
                };
            }
        }
        #[cfg(not(unix))]
        let _ = (id, start, end);
    }

    fn forget(&mut self, id: u64) {
        if let Some(m) = self.maps.as_mut() {
            m.remove(&id);
        }
        if let Some(l) = self.last.as_mut() {
            let order = &mut self.order;
            l.retain(|&(i, _), tick| {
                let keep = i != id;
                if !keep {
                    order.remove(tick);
                }
                keep
            });
        }
    }
}

impl FileData {
    /// Map `path` read-only, falling back to reading it.
    pub(crate) fn open(path: &Path) -> io::Result<FileData> {
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        let len = meta.len();
        if len > 0 {
            // One mapping per file and process: opening the object store
            // several times (as the porcelain commands do) must not map
            // and fault in the same index once per open, since every
            // mapping counts the pages it touched towards the resident size.
            let key = share_key(&meta);
            if let Some(key) = key {
                if let Some((map, id)) = SHARED
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&key)
                    .and_then(|(w, id)| Some((w.upgrade()?, *id)))
                {
                    return Ok(FileData::Mapped(map, id));
                }
            }
            // SAFETY: the mapping is read-only and private to this process.
            // Pack and index files are immutable once written: git and ferabido
            // write them under a temporary name and rename them into place,
            // so their content never changes while mapped. A file truncated
            // by another process would raise SIGBUS on access, the same
            // assumption every git implementation that maps packs makes.
            // All offsets taken from the mapped data are bounds-checked
            // against `len()` before they are used.
            if let Ok(map) = unsafe { memmap2::Mmap::map(&file) } {
                let map = Arc::new(map);
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                if let Some(key) = key {
                    let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
                    shared.retain(|_, (w, _)| w.strong_count() > 0);
                    shared.insert(key, (Arc::downgrade(&map), id));
                }
                lock()
                    .maps
                    .get_or_insert_with(HashMap::new)
                    .insert(id, Arc::downgrade(&map));
                return Ok(FileData::Mapped(map, id));
            }
        }
        let mut buf = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        file.read_to_end(&mut buf)?;
        Ok(FileData::Owned(buf))
    }

    /// Let go of the pages of the mapping this process has touched: they
    /// are read from the file (the page cache) again when touched next.
    /// Keeps the resident size of a process that reads through a large
    /// pack once from growing by the whole pack.
    pub(crate) fn release(&self) {
        #[cfg(unix)]
        if let FileData::Mapped(m, _) = self {
            // SAFETY: the mapping is private and read-only, of a file that
            // does not change while mapped (see `open`): dropping its pages
            // loses nothing, a later access reads the same bytes again.
            let _ = unsafe { m.unchecked_advise(memmap2::UncheckedAdvice::DontNeed) };
        }
    }

    /// [`FileData::release`] for the whole pages within `start..end`.
    pub(crate) fn release_range(&self, start: u64, end: u64) {
        #[cfg(unix)]
        if let FileData::Mapped(m, _) = self {
            let start = start.div_ceil(PAGE) * PAGE;
            let end = end.min(m.len() as u64) / PAGE * PAGE;
            if start < end {
                // SAFETY: as in `release`.
                let _ = unsafe {
                    m.unchecked_advise_range(
                        memmap2::UncheckedAdvice::DontNeed,
                        start as usize,
                        (end - start) as usize,
                    )
                };
            }
        }
        #[cfg(not(unix))]
        let _ = (start, end);
    }

    /// Record that the bytes `start..end` are about to be read: with a
    /// `core.packedGitLimit` the pages of the least recently read windows
    /// are given back (see [`set_policy`]).
    pub(crate) fn touch(&self, start: u64, end: u64) {
        if let FileData::Mapped(_, id) = self {
            if TRACKING.load(Ordering::Relaxed) {
                let mut w = lock();
                let win = w.window;
                w.touch(*id, start / win, end.max(start) / win);
            }
        }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            FileData::Mapped(m, _) => m,
            FileData::Owned(v) => v,
        }
    }
}

impl Drop for FileData {
    fn drop(&mut self) {
        if let FileData::Mapped(map, id) = self {
            // Other holders of a shared mapping still use its tracking.
            if Arc::strong_count(map) == 1 {
                lock().forget(*id);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Reads of the newest window again keep the order of the others;
    /// the least recently read window still goes first.
    #[test]
    fn repeated_reads_keep_the_order() {
        let mut w = Windows::new();
        w.max_windows = 2;
        let held = |w: &Windows| {
            let mut v: Vec<(u64, u64)> = w.last.as_ref().unwrap().keys().copied().collect();
            v.sort_unstable();
            v
        };
        w.touch(1, 0, 0);
        w.touch(1, 1, 1);
        w.touch(1, 1, 1);
        w.touch(1, 0, 0);
        w.touch(1, 0, 0);
        w.touch(1, 2, 2);
        assert_eq!(held(&w), vec![(1, 0), (1, 2)]);
        w.touch(1, 2, 3);
        w.touch(1, 3, 3);
        assert_eq!(held(&w), vec![(1, 2), (1, 3)]);
    }

    #[test]
    fn one_file_is_mapped_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, vec![7u8; 10_000]).unwrap();
        let (a, b) = (
            FileData::open(&path).unwrap(),
            FileData::open(&path).unwrap(),
        );
        assert_eq!(a.as_slice().as_ptr(), b.as_slice().as_ptr());
        drop((a, b));
        // Replaced by another file (even of the same size): its own mapping.
        let first = FileData::open(&path).unwrap();
        let other = dir.path().join("b");
        std::fs::write(&other, vec![8u8; 10_000]).unwrap();
        std::fs::rename(&other, &path).unwrap();
        let second = FileData::open(&path).unwrap();
        assert_ne!(first.as_slice().as_ptr(), second.as_slice().as_ptr());
        assert_eq!(second.as_slice()[0], 8);
        assert_eq!(first.as_slice()[0], 7);
    }
}
