// SPDX-License-Identifier: MIT

//! Comparing index entries with the work tree.
//!
//! Every index entry caches the `lstat(2)` data of its file from when it
//! was last staged or refreshed. A file whose current data equals the
//! cached data is taken as unchanged without reading it. What is compared
//! (git-config(1) `core.*`, and the racy-git technical note):
//!
//! | Field | Compared |
//! |---|---|
//! | file type | always (regular file, symbolic link, directory for a gitlink); with `core.symlinks=false` a regular file may stand for a symlink entry |
//! | executable bit | with `core.fileMode=true` (the default) |
//! | mtime seconds | always |
//! | ctime seconds | with `core.trustCtime=true` (the default) |
//! | uid, gid, inode | with `core.checkStat=default` |
//! | size (32 bits) | always |
//! | nanoseconds | only with [`StatOptions::nsec`]; off by default, as in git builds without `USE_NSEC` (the default on Linux) |
//! | device | only with [`StatOptions::dev`]; off by default (`USE_STDEV`) |
//!
//! The stat fields ferabido records ([`stat_from_metadata`]) are the same
//! `lstat` fields git records, so git and ferabido can share an index without
//! either re-hashing files the other refreshed.
//!
//! **Racy git.** A file modified within the timestamp granularity of its
//! last staging keeps its cached data. Such an entry is *racily clean*
//! when its mtime is not older than the index file's own mtime
//! ([`is_racy`]); its content is then compared ([`Checker`]). Before an
//! index is written, racily clean entries whose content differs get their
//! cached size set to 0 ([`smudge_racy_entries`]), so the mismatch survives
//! later index writes that advance the index timestamp.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::Metadata;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ferabido_hash::{HashKind, ObjectId, hash_object};
use ferabido_index::{Entry, Index, Mode, Stat, Time};

use crate::os;
use crate::precompose::Precompose;

/// `core.checkStat`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CheckStat {
    /// `default`: all fields listed in the module documentation.
    #[default]
    Default,
    /// `minimal`: only whole seconds of mtime (and ctime) and the size.
    Minimal,
}

impl CheckStat {
    /// Parses a `core.checkStat` value; `None` for an unknown value (git
    /// ignores those).
    #[must_use]
    pub fn from_config(value: &[u8]) -> Option<CheckStat> {
        match value {
            b"default" => Some(CheckStat::Default),
            b"minimal" => Some(CheckStat::Minimal),
            _ => None,
        }
    }
}

/// What to compare; see the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatOptions {
    /// `core.trustCtime` (default true).
    pub trust_ctime: bool,
    /// `core.checkStat`.
    pub check_stat: CheckStat,
    /// `core.fileMode` (default true): compare the executable bit.
    pub file_mode: bool,
    /// `core.symlinks` (default true): with false, a regular file stands in
    /// for a symbolic link entry.
    pub symlinks: bool,
    /// Compare nanoseconds of mtime and ctime, and use them for the racy
    /// check (git's `USE_NSEC` build option, off by default).
    pub nsec: bool,
    /// Compare the device number (git's `USE_STDEV`, off by default).
    pub dev: bool,
    /// A file system monitor is in use (`core.fsmonitor`): entries it
    /// vouches for ([`Entry::fsmonitor_valid`]) count as unchanged.
    pub fsmonitor: bool,
}

impl Default for StatOptions {
    fn default() -> Self {
        StatOptions {
            trust_ctime: true,
            check_stat: CheckStat::Default,
            file_mode: true,
            symlinks: true,
            nsec: false,
            dev: false,
            fsmonitor: false,
        }
    }
}

/// Differences between cached and current stat data (a bit set).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Changes(u8);

impl Changes {
    /// Nothing differs.
    pub const NONE: Changes = Changes(0);
    /// Modification time.
    pub const MTIME: Changes = Changes(1);
    /// Inode change time.
    pub const CTIME: Changes = Changes(2);
    /// Owner or group.
    pub const OWNER: Changes = Changes(4);
    /// Inode or device number.
    pub const INODE: Changes = Changes(8);
    /// Size.
    pub const DATA: Changes = Changes(16);
    /// Executable bit.
    pub const MODE: Changes = Changes(32);
    /// File type (regular file, symbolic link, directory).
    pub const TYPE: Changes = Changes(64);

    /// Whether nothing differs.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Whether all bits of `other` are set.
    #[must_use]
    pub const fn contains(self, other: Changes) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether any bit of `other` is set.
    #[must_use]
    pub const fn intersects(self, other: Changes) -> bool {
        self.0 & other.0 != 0
    }
}

impl std::ops::BitOr for Changes {
    type Output = Changes;
    fn bitor(self, rhs: Changes) -> Changes {
        Changes(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for Changes {
    fn bitor_assign(&mut self, rhs: Changes) {
        self.0 |= rhs.0;
    }
}

/// The modification time of `meta` as the index stores it.
#[must_use]
pub fn mtime_of(meta: &Metadata) -> Time {
    stat_from_metadata(meta).mtime
}

/// The mtime of the index file at `path`, to be taken when the index is
/// read; `None` when the file does not exist.
///
/// # Errors
/// If `lstat` fails for another reason.
pub fn index_mtime(path: &Path) -> io::Result<Option<Time>> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(Some(mtime_of(&m))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The stat data git records for a file: all fields truncated to 32 bits.
#[cfg(unix)]
#[must_use]
pub fn stat_from_metadata(meta: &Metadata) -> Stat {
    use std::os::unix::fs::MetadataExt;
    let t = |secs: i64, nsecs: i64| Time {
        secs: secs as u32,
        nsecs: nsecs as u32,
    };
    Stat {
        ctime: t(meta.ctime(), meta.ctime_nsec()),
        mtime: t(meta.mtime(), meta.mtime_nsec()),
        dev: meta.dev() as u32,
        ino: meta.ino() as u32,
        uid: meta.uid(),
        gid: meta.gid(),
        size: meta.size() as u32,
    }
}

/// [`stat_from_metadata`] for the file `rel` below `root` that `meta` (from
/// `lstat`) describes. On Windows the size of a symbolic link is the length of
/// its target, as `lstat` reports it on Unix and Git for Windows records it;
/// the metadata alone says 0.
#[must_use]
pub fn stat_at(root: &Path, rel: &[u8], meta: &Metadata) -> Stat {
    #[allow(unused_mut)]
    let mut stat = stat_from_metadata(meta);
    #[cfg(windows)]
    if meta.file_type().is_symlink() {
        if let Ok(target) = ferabido_fs::read_link_bytes(&crate::os::join(root, rel)) {
            stat.size = target.len() as u32;
        }
    }
    #[cfg(not(windows))]
    let _ = (root, rel);
    stat
}

/// The stat data git records for a file (only times and size are available
/// on this platform).
#[cfg(not(unix))]
#[must_use]
pub fn stat_from_metadata(meta: &Metadata) -> Stat {
    let t = |st: io::Result<std::time::SystemTime>| {
        st.ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| Time {
                secs: d.as_secs() as u32,
                nsecs: d.subsec_nanos(),
            })
            .unwrap_or_default()
    };
    Stat {
        ctime: t(meta.created()),
        mtime: t(meta.modified()),
        size: meta.len() as u32,
        ..Stat::default()
    }
}

#[cfg(unix)]
fn is_executable(meta: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &Metadata) -> bool {
    false
}

/// The type of a work tree file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// A regular file.
    File,
    /// A symbolic link.
    Symlink,
    /// A directory.
    Dir,
    /// Anything else (a socket, a device, ...).
    Other,
}

/// What the comparisons need of `lstat` data, in a compact form that is
/// cheap to keep for every index entry ([`Checker::preload`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    /// The fields the index records.
    pub stat: Stat,
    /// The file type.
    pub kind: FileKind,
    /// The owner's executable bit.
    pub executable: bool,
}

impl FileStat {
    /// The data of `meta` (from `lstat`).
    #[must_use]
    pub fn from_metadata(meta: &Metadata) -> FileStat {
        let ft = meta.file_type();
        let kind = if ft.is_file() {
            FileKind::File
        } else if ft.is_symlink() {
            FileKind::Symlink
        } else if ft.is_dir() {
            FileKind::Dir
        } else {
            FileKind::Other
        };
        FileStat {
            stat: stat_from_metadata(meta),
            kind,
            executable: is_executable(meta),
        }
    }

    /// The data of a `stat` structure filled by `lstat`, truncated like
    /// [`stat_from_metadata`].
    #[cfg(unix)]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::unnecessary_cast
    )]
    pub(crate) fn from_stat(st: &libc::stat) -> FileStat {
        let t = |secs: i64, nsecs: i64| Time {
            secs: secs as u32,
            nsecs: nsecs as u32,
        };
        let kind = match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => FileKind::File,
            libc::S_IFLNK => FileKind::Symlink,
            libc::S_IFDIR => FileKind::Dir,
            _ => FileKind::Other,
        };
        FileStat {
            stat: Stat {
                ctime: t(st.st_ctime as i64, st.st_ctime_nsec as i64),
                mtime: t(st.st_mtime as i64, st.st_mtime_nsec as i64),
                dev: st.st_dev as u32,
                ino: st.st_ino as u32,
                uid: st.st_uid as u32,
                gid: st.st_gid as u32,
                size: st.st_size as u32,
            },
            kind,
            executable: st.st_mode & 0o100 != 0,
        }
    }

    /// Whether this is a directory.
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.kind == FileKind::Dir
    }

    /// Whether this is a symbolic link.
    #[must_use]
    pub fn is_symlink(&self) -> bool {
        self.kind == FileKind::Symlink
    }

    /// Whether this is a regular file.
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.kind == FileKind::File
    }
}

/// The index mode for a work tree file, as `git add` records it. `old` is
/// the existing entry's mode: with `core.fileMode=false` its executable bit
/// is kept (a new file is `100644`), with `core.symlinks=false` a regular
/// file stays a symlink entry.
/// `None` for directories and other file types.
#[must_use]
pub fn mode_from_metadata(meta: &Metadata, opts: &StatOptions, old: Option<Mode>) -> Option<Mode> {
    mode_from_stat(&FileStat::from_metadata(meta), opts, old)
}

/// [`mode_from_metadata`] for [`FileStat`] data.
#[must_use]
pub fn mode_from_stat(meta: &FileStat, opts: &StatOptions, old: Option<Mode>) -> Option<Mode> {
    if meta.is_symlink() {
        return Some(Mode::SYMLINK);
    }
    if !meta.is_file() {
        return None;
    }
    if let Some(old) = old {
        if !opts.symlinks && old.is_symlink() {
            return Some(Mode::SYMLINK);
        }
        if !opts.file_mode && old.is_file() {
            return Some(old);
        }
    }
    // Without core.fileMode a new file never gets the executable bit.
    Some(if opts.file_mode && meta.executable {
        Mode::EXECUTABLE
    } else {
        Mode::FILE
    })
}

/// Compares the cached stat data of `entry` with `meta` (from `lstat`).
#[must_use]
pub fn compare(entry: &Entry, meta: &Metadata, opts: &StatOptions) -> Changes {
    compare_stat(entry, &FileStat::from_metadata(meta), opts)
}

/// [`compare`] for [`FileStat`] data.
#[must_use]
pub fn compare_stat(entry: &Entry, meta: &FileStat, opts: &StatOptions) -> Changes {
    let mut changes = Changes::NONE;
    let mode = entry.mode;
    if mode.is_gitlink() {
        return if meta.is_dir() {
            Changes::NONE
        } else {
            Changes::TYPE
        };
    }
    if mode.is_symlink() {
        if !(meta.is_symlink() || (!opts.symlinks && meta.is_file())) {
            changes |= Changes::TYPE;
        }
    } else if mode.is_file() {
        if !meta.is_file() {
            changes |= Changes::TYPE;
        } else if opts.file_mode && (mode == Mode::EXECUTABLE) != meta.executable {
            changes |= Changes::MODE;
        }
    } else {
        changes |= Changes::TYPE;
    }

    let cur = &meta.stat;
    let old = &entry.stat;
    let minimal = opts.check_stat == CheckStat::Minimal;
    let nsec = opts.nsec && !minimal;
    if old.mtime.secs != cur.mtime.secs || (nsec && old.mtime.nsecs != cur.mtime.nsecs) {
        changes |= Changes::MTIME;
    }
    if opts.trust_ctime
        && (old.ctime.secs != cur.ctime.secs || (nsec && old.ctime.nsecs != cur.ctime.nsecs))
    {
        changes |= Changes::CTIME;
    }
    if !minimal {
        if old.uid != cur.uid || old.gid != cur.gid {
            changes |= Changes::OWNER;
        }
        if old.ino != cur.ino || (opts.dev && old.dev != cur.dev) {
            changes |= Changes::INODE;
        }
    }
    if old.size != cur.size {
        changes |= Changes::DATA;
    }
    changes
}

/// Whether `entry` is racily clean relative to an index file with mtime
/// `index_mtime`: its own mtime is the same as or newer than the index's.
/// Only whole seconds count unless [`StatOptions::nsec`] is set. Gitlinks
/// are never racy.
#[must_use]
pub fn is_racy(entry: &Entry, index_mtime: Time, opts: &StatOptions) -> bool {
    if entry.mode.is_gitlink() {
        return false;
    }
    let m = entry.stat.mtime;
    if opts.nsec {
        (m.secs, m.nsecs) >= (index_mtime.secs, index_mtime.nsecs)
    } else {
        m.secs >= index_mtime.secs
    }
}

/// The state of a work tree file relative to its index entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Matches the entry; nothing to do.
    Unchanged,
    /// The content matches, but the cached stat data does not: a refresh
    /// would record the new stat data.
    StatOnly,
    /// The content or the executable bit differs.
    Modified,
    /// Regular file, symbolic link or submodule turned into another type.
    TypeChanged,
    /// The file is missing (or a directory, or beyond a symbolic link).
    Deleted,
}

/// Turns the content of a regular work tree file into the form it has as
/// a blob (line endings, `ident`, `working-tree-encoding`), so that it can
/// be compared with the index.
pub trait ContentFilter {
    /// The blob form of `data`, the content of the work tree file `path`.
    /// Warnings are not printed; problems leave the content unconverted.
    fn to_git(&self, path: &[u8], data: Vec<u8>) -> Vec<u8>;

    /// Whether the content of `path` may change at all.
    fn converts(&self, _path: &[u8]) -> bool {
        true
    }
}

/// Decides whether work tree files match their index entries, reading
/// file contents only when the stat data cannot decide. Counts the files
/// it hashes ([`Checker::files_hashed`]).
pub struct Checker {
    root: PathBuf,
    kind: HashKind,
    opts: StatOptions,
    index_mtime: Option<Time>,
    hashed: Cell<usize>,
    /// The last leading directory found to be a real directory.
    dir_cache: RefCell<Vec<u8>>,
    filter: Option<Rc<dyn ContentFilter>>,
    precompose: Precompose,
    /// Files whose content was found to match (or was written from) a
    /// blob, by path: the blob, the entry's mode and the `lstat` data the
    /// file had then. Like git's "up to date" mark, it spares reading a
    /// racily clean file more than once per process.
    verified: RefCell<HashMap<Vec<u8>, (ObjectId, u32, Stat)>>,
    /// The key of this checker's up-to-date marks on entries
    /// ([`Checker::note_uptodate`]): unique in the process, so that the
    /// marks of another checker do not count.
    key: u64,
    /// Whether [`Checker::note_clean`] and [`Checker::note_uptodate`]
    /// record anything ([`Checker::without_marks`]).
    marks: bool,
}

/// A new random key for a [`Checker`] (see `Checker::key`): two checkers
/// share one with probability 2^-64, without state of this library.
fn new_key() -> u64 {
    use std::hash::BuildHasher;
    std::collections::hash_map::RandomState::new().hash_one(0u8)
}

impl std::fmt::Debug for Checker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Checker")
            .field("root", &self.root)
            .field("kind", &self.kind)
            .field("opts", &self.opts)
            .field("index_mtime", &self.index_mtime)
            .field("filter", &self.filter.is_some())
            .finish_non_exhaustive()
    }
}

impl Checker {
    /// A checker for the work tree at `root`. `index_mtime` is the mtime of
    /// the index file when it was read ([`index_mtime`]); `None` for an
    /// index that was not read from a file (then nothing is racy).
    #[must_use]
    pub fn new(
        root: impl Into<PathBuf>,
        kind: HashKind,
        opts: StatOptions,
        index_mtime: Option<Time>,
    ) -> Checker {
        Checker {
            root: root.into(),
            kind,
            opts,
            index_mtime,
            hashed: Cell::new(0),
            dir_cache: RefCell::new(Vec::new()),
            filter: None,
            precompose: Precompose::default(),
            verified: RefCell::new(HashMap::new()),
            key: new_key(),
            marks: true,
        }
    }

    /// A checker whose [`Checker::note_clean`] and
    /// [`Checker::note_uptodate`] record nothing: for a process that looks
    /// at no file again after writing it (the checkout of `clone`), where
    /// the marks would only take time (and a map by path of every file).
    #[must_use]
    pub fn without_marks(mut self) -> Checker {
        self.marks = false;
        self
    }

    /// Marks `entry` as up to date: its file was just found unchanged, or
    /// written, with the stat data the entry records. [`Checker::check`]
    /// and the racy smudging then take it as unchanged while the entry
    /// keeps its blob, mode and stat data. Only for code that changes no
    /// work tree file behind the checker's back afterwards. The mark is
    /// kept in the entry, like git's in-core "up to date" flag, and goes
    /// with its copies (a merge copies the entries it keeps into the
    /// index it builds); an index of 845,000 entries kept them in a map
    /// by path of 100 MB before.
    pub fn note_uptodate(&self, entry: &mut Entry) {
        if self.marks {
            entry.mark_uptodate(self.key);
        }
    }

    /// Whether `entry` was marked with [`Checker::note_uptodate`] and still
    /// has the blob, mode and stat data it had then.
    #[must_use]
    pub fn is_uptodate(&self, entry: &Entry) -> bool {
        self.marks && entry.is_marked_uptodate(self.key)
    }

    /// Notes that the file of `entry` was just written from its blob and
    /// has the `lstat` data recorded in it: a later content comparison
    /// with that data finds it unchanged without reading it.
    pub fn note_clean(&self, entry: &Entry) {
        if !self.marks {
            return;
        }
        self.verified
            .borrow_mut()
            .insert(entry.path().to_vec(), (entry.id, entry.mode.0, entry.stat));
    }

    /// Spells names read from directories of the work tree in precomposed
    /// form, as `precompose` says (`core.precomposeUnicode`; off by
    /// default). Code that lists directories through this checker's work
    /// tree, such as `ferabido-unpack`, reads the value with
    /// [`Checker::precompose`].
    #[must_use]
    pub fn with_precompose(mut self, precompose: Precompose) -> Checker {
        self.precompose = precompose;
        self
    }

    /// `core.precomposeUnicode` for this work tree.
    #[must_use]
    pub fn precompose(&self) -> Precompose {
        self.precompose
    }

    /// Converts regular files with `filter` before comparing them with
    /// their blobs.
    #[must_use]
    pub fn with_filter(mut self, filter: Rc<dyn ContentFilter>) -> Checker {
        self.filter = Some(filter);
        self
    }

    /// The content filter, if any.
    #[must_use]
    pub fn filter(&self) -> Option<&Rc<dyn ContentFilter>> {
        self.filter.as_ref()
    }

    /// The options in use.
    #[must_use]
    pub fn options(&self) -> &StatOptions {
        &self.opts
    }

    /// Whether `entry` is racily clean relative to the index this checker
    /// compares with ([`is_racy`]).
    #[must_use]
    pub fn is_racy(&self, entry: &Entry) -> bool {
        self.index_mtime
            .is_some_and(|t| is_racy(entry, t, &self.opts))
    }

    /// Whether a file system monitor in use vouches for `entry`, so that
    /// its file need not be examined.
    #[must_use]
    pub fn fsmonitor_valid(&self, entry: &Entry) -> bool {
        self.opts.fsmonitor && !entry.mode.is_gitlink() && entry.fsmonitor_valid()
    }

    /// How many files [`Checker::content_differs`] has read and hashed.
    #[must_use]
    pub fn files_hashed(&self) -> usize {
        self.hashed.get()
    }

    /// The `lstat` data of the work tree file of `path`; `None` when it is
    /// missing or lies beyond a symbolic link.
    ///
    /// # Errors
    /// If `lstat` fails for a reason other than a missing path.
    pub fn lstat(&self, path: &[u8]) -> io::Result<Option<Metadata>> {
        lstat_at(&self.root, path, &mut self.dir_cache.borrow_mut())
    }

    /// [`Checker::lstat`] for every entry of `entries`, in order, spread
    /// over up to `threads` threads (git's `core.preloadIndex`). `None`
    /// for a file that is missing, lies beyond a symbolic link or cannot
    /// be examined, and for an entry [`Checker::fsmonitor_valid`] vouches
    /// for (it is not examined).
    #[must_use]
    pub fn preload(&self, entries: &[Entry], threads: usize) -> Vec<Option<FileStat>> {
        self.preloader().run(entries, threads)
    }

    /// [`Checker::preload`] with, for each entry, whether it is certainly
    /// unchanged (see [`Preloader::run_checked`]).
    #[must_use]
    pub fn preload_checked(
        &self,
        entries: &[Entry],
        threads: usize,
    ) -> (Vec<Option<FileStat>>, Vec<bool>) {
        self.preloader().run_checked(entries, threads)
    }

    /// What [`Checker::preload`] needs, to run it on another thread
    /// while this one goes on with the checker's repository.
    #[must_use]
    pub fn preloader(&self) -> Preloader<'_> {
        Preloader {
            root: &self.root,
            fsmonitor: self.opts.fsmonitor,
            opts: self.opts,
            index_mtime: self.index_mtime,
        }
    }

    /// The state of the work tree file of `entry`. Entries marked
    /// skip-worktree or assume-unchanged count as unchanged.
    ///
    /// # Errors
    /// If the file cannot be examined or read.
    pub fn check(&self, entry: &Entry) -> io::Result<Status> {
        if entry.flags.skip_worktree
            || entry.flags.assume_valid
            || self.fsmonitor_valid(entry)
            || self.is_uptodate(entry)
        {
            return Ok(Status::Unchanged);
        }
        let Some(meta) = self.lstat(entry.path())? else {
            return Ok(Status::Deleted);
        };
        self.check_with(entry, &meta)
    }

    /// [`Checker::check`] with the `lstat` data [`Checker::preload`] found
    /// for `entry` (`None`: looked at afresh).
    ///
    /// # Errors
    /// If the file cannot be examined or read.
    pub fn check_preloaded(&self, entry: &Entry, pre: Option<&FileStat>) -> io::Result<Status> {
        if entry.flags.skip_worktree
            || entry.flags.assume_valid
            || self.fsmonitor_valid(entry)
            || self.is_uptodate(entry)
        {
            return Ok(Status::Unchanged);
        }
        match pre {
            Some(fs) => self.check_stat(entry, fs),
            None => self.check(entry),
        }
    }

    /// Like [`Checker::check`] with `lstat` data the caller already has,
    /// ignoring the assume-unchanged bit (`--really-refresh`).
    ///
    /// # Errors
    /// If the file cannot be read.
    pub fn check_with(&self, entry: &Entry, meta: &Metadata) -> io::Result<Status> {
        self.check_stat(entry, &self.file_stat(entry, meta))
    }

    /// The [`FileStat`] of `meta`, the `lstat` data of the file of `entry`
    /// (see [`stat_at`] for the size of a symbolic link on Windows).
    fn file_stat(&self, entry: &Entry, meta: &Metadata) -> FileStat {
        #[allow(unused_mut)]
        let mut fs = FileStat::from_metadata(meta);
        #[cfg(windows)]
        {
            fs.stat = stat_at(&self.root, entry.path(), meta);
        }
        #[cfg(not(windows))]
        let _ = entry;
        fs
    }

    /// Hashes ahead, on up to `threads` threads, the files that
    /// [`Checker::check_preloaded`] would read for `entries` with the
    /// `lstat` data `preloaded` found (same positions): those whose stat
    /// data cannot decide (racily clean ones, mostly) and whose content
    /// is compared as it is. Files found to match their blob are noted,
    /// so that the check takes them as unchanged without reading them
    /// again; the others are read again by the check.
    pub fn verify_ahead(&self, entries: &[Entry], preloaded: &[Option<FileStat>], threads: usize) {
        let files: Vec<(usize, &Entry, FileStat)> = entries
            .iter()
            .zip(preloaded)
            .enumerate()
            .filter_map(|(pos, (e, pre))| {
                let pre = pre.as_ref()?;
                (e.stage().get() == 0
                    && !e.flags.skip_worktree
                    && !e.flags.assume_valid
                    && !e.flags.intent_to_add
                    && !self.fsmonitor_valid(e)
                    && self.needs_content(e, pre)
                    && !self.is_uptodate(e)
                    && !self.is_verified(e, pre)
                    && self.reads_plain(e, pre))
                .then_some((pos, e, *pre))
            })
            .collect();
        let _ = self.plain_differs(&files, threads);
    }

    /// Whether [`Checker::check_stat`] reads the file of `entry`, which
    /// has the stat data `meta`.
    fn needs_content(&self, entry: &Entry, meta: &FileStat) -> bool {
        if (meta.is_dir() && !entry.mode.is_gitlink()) || entry.mode.is_gitlink() {
            return false;
        }
        let changes = compare_stat(entry, meta, &self.opts);
        if changes.contains(Changes::TYPE) || changes.contains(Changes::MODE) {
            return false;
        }
        if changes.is_empty() {
            return self
                .index_mtime
                .is_some_and(|t| is_racy(entry, t, &self.opts));
        }
        !(changes.contains(Changes::DATA) && entry.stat.size != 0)
    }

    /// [`Checker::check_with`] for [`FileStat`] data.
    ///
    /// # Errors
    /// If the file cannot be read.
    pub fn check_stat(&self, entry: &Entry, meta: &FileStat) -> io::Result<Status> {
        if meta.is_dir() && !entry.mode.is_gitlink() {
            return Ok(Status::Deleted);
        }
        if entry.flags.intent_to_add {
            return Ok(Status::Modified);
        }
        let changes = compare_stat(entry, meta, &self.opts);
        if changes.contains(Changes::TYPE) {
            return Ok(Status::TypeChanged);
        }
        if changes.contains(Changes::MODE) {
            return Ok(Status::Modified);
        }
        if entry.mode.is_gitlink() {
            return Ok(Status::Unchanged);
        }
        if changes.is_empty() {
            let racy = self
                .index_mtime
                .is_some_and(|t| is_racy(entry, t, &self.opts));
            if racy && self.content_differs_stat(entry, meta)? {
                return Ok(Status::Modified);
            }
            return Ok(Status::Unchanged);
        }
        // A size difference is final, unless the cached size was smudged to
        // 0 for a racily clean entry (or the entry never had stat data).
        if changes.contains(Changes::DATA) && entry.stat.size != 0 {
            return Ok(Status::Modified);
        }
        if self.content_differs_stat(entry, meta)? {
            Ok(Status::Modified)
        } else {
            Ok(Status::StatOnly)
        }
    }

    /// Whether the work tree content of `entry` differs from its blob: the
    /// file (or the target of the symbolic link) is read and hashed as a
    /// blob, regular files after the [`ContentFilter`] if there is one.
    ///
    /// # Errors
    /// If the file cannot be read.
    pub fn content_differs(&self, entry: &Entry, meta: &Metadata) -> io::Result<bool> {
        self.content_differs_stat(entry, &FileStat::from_metadata(meta))
    }

    fn content_differs_stat(&self, entry: &Entry, meta: &FileStat) -> io::Result<bool> {
        let key = (entry.id, entry.mode.0, meta.stat);
        if self.verified.borrow().get(entry.path()) == Some(&key) {
            return Ok(false);
        }
        let differs = self.content_differs_read(entry, meta)?;
        if !differs {
            self.verified
                .borrow_mut()
                .insert(entry.path().to_vec(), key);
        }
        Ok(differs)
    }

    /// Whether the file of `entry`, with stat data `meta`, was found to
    /// match its blob before.
    fn is_verified(&self, entry: &Entry, meta: &FileStat) -> bool {
        self.verified.borrow().get(entry.path()) == Some(&(entry.id, entry.mode.0, meta.stat))
    }

    /// Whether the content of `entry`'s file (stat data `meta`) is compared
    /// as it is: not a symbolic link, and no conversion applies.
    fn reads_plain(&self, entry: &Entry, meta: &FileStat) -> bool {
        let converts = entry.mode.is_file()
            && self
                .filter
                .as_ref()
                .is_some_and(|f| f.converts(entry.path()));
        !meta.is_symlink() && !converts
    }

    /// For files that [`Checker::reads_plain`]: whether each differs from
    /// its blob, hashed on several threads when there are many.
    fn plain_differs(
        &self,
        files: &[(usize, &Entry, FileStat)],
        max_threads: usize,
    ) -> io::Result<Vec<bool>> {
        /// Files per thread, at least.
        const PER_THREAD: usize = 16;
        /// The read buffer of each thread.
        const BUF: usize = 64 * 1024;
        let kind = self.kind;
        let root = &self.root;
        let one = |e: &Entry, buf: &mut [u8], path: &mut PathBuf| -> io::Result<bool> {
            os::join_into(path, root, e.path());
            Ok(stream_blob_id_with(kind, path, buf)? != e.id)
        };
        // (Asking for the number of CPUs reads files: only when it matters.)
        let wanted = max_threads.min(files.len() / PER_THREAD);
        let threads = if wanted > 1 {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .min(wanted)
        } else {
            1
        };
        // The threads get their memory from here: memory first allocated
        // on a thread costs that thread pages of its own.
        let mut results: Vec<Option<io::Result<bool>>> = (0..files.len()).map(|_| None).collect();
        let mut scratch: Vec<(Vec<u8>, PathBuf)> = (0..threads)
            .map(|_| {
                (
                    vec![0u8; BUF],
                    PathBuf::with_capacity(root.as_os_str().len() + 256),
                )
            })
            .collect();
        let per = files.len().div_ceil(threads).max(1);
        if threads == 1 {
            let (buf, path) = &mut scratch[0];
            for ((_, e, _), slot) in files.iter().zip(&mut results) {
                *slot = Some(one(e, buf, path));
            }
        } else {
            std::thread::scope(|s| {
                for ((part, out), (buf, path)) in files
                    .chunks(per)
                    .zip(results.chunks_mut(per))
                    .zip(&mut scratch)
                {
                    let one = &one;
                    s.spawn(move || {
                        for ((_, e, _), slot) in part.iter().zip(out) {
                            *slot = Some(one(e, buf, path));
                        }
                    });
                }
            });
        }
        let results = results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(io::Error::other("hashing failed"))));
        let mut out = Vec::with_capacity(files.len());
        for ((_, e, meta), r) in files.iter().zip(results) {
            let differs = r?;
            self.hashed.set(self.hashed.get() + 1);
            if !differs {
                self.verified
                    .borrow_mut()
                    .insert(e.path().to_vec(), (e.id, e.mode.0, meta.stat));
            }
            out.push(differs);
        }
        Ok(out)
    }

    fn content_differs_read(&self, entry: &Entry, meta: &FileStat) -> io::Result<bool> {
        let path = os::join(&self.root, entry.path());
        if self.reads_plain(entry, meta) {
            // Hashed as a stream: the file may be large.
            self.hashed.set(self.hashed.get() + 1);
            return Ok(stream_blob_id(self.kind, &path)? != entry.id);
        }
        let data = if meta.is_symlink() {
            ferabido_fs::read_link_bytes(&path)?
        } else {
            let data = std::fs::read(&path)?;
            match &self.filter {
                Some(f) if entry.mode.is_file() => f.to_git(entry.path(), data),
                _ => data,
            }
        };
        self.hashed.set(self.hashed.get() + 1);
        Ok(blob_id(self.kind, &data)? != entry.id)
    }

    /// Records the current stat data (and, with [`mode_from_metadata`], the
    /// mode) of a file whose content was found unchanged.
    pub fn refresh(&self, entry: &mut Entry, meta: &Metadata) {
        let fs = self.file_stat(entry, meta);
        self.refresh_stat(entry, &fs);
    }

    /// [`Checker::refresh`] for [`FileStat`] data.
    pub fn refresh_stat(&self, entry: &mut Entry, meta: &FileStat) {
        entry.stat = meta.stat;
        if let Some(mode) = mode_from_stat(meta, &self.opts, Some(entry.mode)) {
            entry.mode = mode;
        }
    }
}

/// The least number of entries worth a thread of their own in
/// [`Checker::preload`].
const PRELOAD_PER_THREAD: usize = 500;

/// How many threads [`Checker::preload`] uses for `n` entries: at most
/// `max`, one per [`PRELOAD_PER_THREAD`] entries.
fn preload_threads(n: usize, max: usize) -> usize {
    (n / PRELOAD_PER_THREAD).clamp(1, max.max(1))
}

/// `lstat` of the work tree path `path` below `root`; `None` when it is
/// missing or lies beyond a symbolic link. `cache` holds the last leading
/// directory found to be a real directory.
fn lstat_at(root: &Path, path: &[u8], cache: &mut Vec<u8>) -> io::Result<Option<Metadata>> {
    let is_real_dir =
        |rel: &[u8]| std::fs::symlink_metadata(os::join(root, rel)).is_ok_and(|m| m.is_dir());
    if beyond_symlink(path, cache, is_real_dir) {
        return Ok(None);
    }
    let full = os::join(root, path);
    // Windows without `core.longpaths`: git cannot see the file (it counts
    // as deleted).
    if ferabido_fs::longpath::check(ferabido_fs::longpath::Call::Stat, &full).is_err() {
        return Ok(None);
    }
    match std::fs::symlink_metadata(full) {
        Ok(m) => Ok(Some(m)),
        Err(e) if is_missing(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Whether a leading directory of `path` is not a real directory.
fn beyond_symlink(path: &[u8], cache: &mut Vec<u8>, is_real_dir: impl Fn(&[u8]) -> bool) -> bool {
    let Some(slash) = path.iter().rposition(|&b| b == b'/') else {
        return false;
    };
    let dir = &path[..slash];
    let known = cache.as_slice() == dir
        || (cache.len() > dir.len() && cache.starts_with(dir) && cache[dir.len()] == b'/');
    if known {
        return false;
    }
    // The leading directories `dir` shares with the cached one are known
    // to be real directories.
    let common = cache.iter().zip(dir).take_while(|(a, b)| a == b).count();
    let mut start = dir[..common]
        .iter()
        .rposition(|&b| b == b'/')
        .map_or(0, |i| i + 1);
    if common == cache.len() && dir.get(common) == Some(&b'/') {
        start = common + 1;
    }
    for (i, &b) in dir.iter().enumerate().skip(start) {
        if b == b'/' && !is_real_dir(&dir[..i]) {
            return true;
        }
    }
    if !is_real_dir(dir) {
        return true;
    }
    cache.clear();
    cache.extend_from_slice(dir);
    false
}

/// The blob id of the file at `path`, read in pieces.
fn stream_blob_id(kind: HashKind, path: &Path) -> io::Result<ObjectId> {
    stream_blob_id_with(kind, path, &mut vec![0u8; 64 * 1024])
}

/// [`stream_blob_id`] reading through `buf`.
fn stream_blob_id_with(kind: HashKind, path: &Path, buf: &mut [u8]) -> io::Result<ObjectId> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    let mut h = ferabido_hash::object_hasher(kind, "blob", size);
    let mut left = size;
    while left > 0 {
        let want = left.min(buf.len() as u64) as usize;
        match f.read(&mut buf[..want]) {
            Ok(0) => return Ok(ObjectId::null(kind)),
            Ok(n) => {
                h.update(&buf[..n]);
                left -= n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    h.finalize().map_err(|e| io::Error::other(e.to_string()))
}

fn blob_id(kind: HashKind, data: &[u8]) -> io::Result<ObjectId> {
    hash_object(kind, "blob", data).map_err(|e| io::Error::other(e.to_string()))
}

fn is_missing(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// Before writing `index`, which was read when the index file had mtime
/// `reference`: sets the cached size of every racily clean entry whose
/// work tree file differs from its blob to 0, so the entry
/// stays "changed" after the new index gets a newer timestamp. Returns the
/// number of smudged entries.
///
/// # Errors
/// If a work tree file cannot be read.
pub fn smudge_racy_entries(
    index: &mut Index,
    reference: Time,
    checker: &Checker,
) -> io::Result<usize> {
    smudge_racy_entries_with(index, reference, checker, |_| {})
}

/// [`smudge_racy_entries`] calling `before` for every entry whose content is
/// about to be compared (to set up the conversion the entry needs).
///
/// # Errors
/// If a work tree file cannot be read.
pub fn smudge_racy_entries_with(
    index: &mut Index,
    reference: Time,
    checker: &Checker,
    before: impl FnMut(&Entry),
) -> io::Result<usize> {
    let smudge = racy_entries_to_smudge(index, reference, checker, before)?;
    smudge_entries(index, &smudge);
    Ok(smudge.len())
}

/// The positions of the entries [`smudge_racy_entries_with`] smudges,
/// found without changing `index` ([`smudge_entries`] smudges them).
///
/// # Errors
/// If a work tree file cannot be read.
pub fn racy_entries_to_smudge(
    index: &Index,
    reference: Time,
    checker: &Checker,
    mut before: impl FnMut(&Entry),
) -> io::Result<Vec<usize>> {
    let mut smudge = Vec::new();
    // Files read without conversion are hashed after the loop, together
    // and on several threads: (position, entry, stat data).
    let mut plain: Vec<(usize, &Entry, FileStat)> = Vec::new();
    for (pos, e) in index.entries().iter().enumerate() {
        if e.stage().get() != 0
            || e.flags.skip_worktree
            || e.flags.assume_valid
            || e.stat.size == 0
            || !is_racy(e, reference, checker.options())
            || checker.is_uptodate(e)
        {
            continue;
        }
        before(e);
        let differs = match checker.lstat(e.path())? {
            Some(meta) if compare(e, &meta, checker.options()).is_empty() => {
                let meta = FileStat::from_metadata(&meta);
                if checker.is_verified(e, &meta) {
                    false
                } else if checker.reads_plain(e, &meta) {
                    plain.push((pos, e, meta));
                    false
                } else {
                    checker.content_differs_stat(e, &meta)?
                }
            }
            // Missing or with changed stat data: not racily clean.
            _ => false,
        };
        if differs {
            smudge.push(pos);
        }
    }
    for (i, differs) in checker.plain_differs(&plain, 8)?.into_iter().enumerate() {
        if differs {
            smudge.push(plain[i].0);
        }
    }
    Ok(smudge)
}

/// Smudges the entries of `index` at `positions` (see
/// [`racy_entries_to_smudge`]): their cached size becomes 0.
pub fn smudge_entries(index: &mut Index, positions: &[usize]) {
    for &pos in positions {
        if let Some(e) = index.entry_mut(pos) {
            e.stat.size = 0;
            e.set_fsmonitor_valid(false);
        }
    }
}

/// [`Checker::preload`] apart from its checker ([`Checker::preloader`]).
#[derive(Clone, Copy, Debug)]
pub struct Preloader<'a> {
    root: &'a Path,
    fsmonitor: bool,
    opts: StatOptions,
    index_mtime: Option<Time>,
}

impl Preloader<'_> {
    /// [`Checker::preload`].
    #[must_use]
    pub fn run(&self, entries: &[Entry], threads: usize) -> Vec<Option<FileStat>> {
        self.run_checked(entries, threads).0
    }

    /// [`Preloader::run`] and, for each entry, whether its file is
    /// certainly unchanged: a stage 0 entry of a regular file or symbolic
    /// link whose stat data matches the `lstat` data and that is not
    /// racily clean (the file need not be read). Decided on the same
    /// threads, so the caller need not look at these entries again.
    #[must_use]
    pub fn run_checked(
        &self,
        entries: &[Entry],
        threads: usize,
    ) -> (Vec<Option<FileStat>>, Vec<bool>) {
        let root = os::Root::open(self.root);
        let root = &root;
        let fsmonitor = self.fsmonitor;
        let (opts, mtime) = (self.opts, self.index_mtime);
        let run = move |chunk: &[Entry], out: &mut [Option<FileStat>], clean: &mut [bool]| {
            let mut cache = Vec::new();
            let is_real_dir =
                |rel: &[u8]| root.lstat(rel).is_ok_and(|m| m.is_some_and(|m| m.is_dir()));
            for ((e, slot), clean) in chunk.iter().zip(out).zip(clean) {
                if fsmonitor && !e.mode.is_gitlink() && e.fsmonitor_valid() {
                    continue;
                }
                // No work tree file is looked at for these (git's preload
                // skips them too): the many sparse directory entries and
                // skip-worktree files of a sparse checkout cost nothing.
                if e.flags.skip_worktree || e.mode.is_dir() {
                    continue;
                }
                if !beyond_symlink(e.path(), &mut cache, is_real_dir) {
                    *slot = root.lstat(e.path()).ok().flatten();
                    if let Some(fs) = slot {
                        *clean = e.stage().get() == 0
                            && !e.flags.intent_to_add
                            && !e.mode.is_gitlink()
                            && !fs.is_dir()
                            && compare_stat(e, fs, &opts).is_empty()
                            && !mtime.is_some_and(|t| is_racy(e, t, &opts));
                    }
                }
            }
        };
        let mut out = vec![None; entries.len()];
        let mut clean = vec![false; entries.len()];
        let threads = preload_threads(entries.len(), threads);
        if threads <= 1 {
            run(entries, &mut out, &mut clean);
            return (out, clean);
        }
        let per = entries.len().div_ceil(threads);
        std::thread::scope(|s| {
            for ((chunk, slots), clean) in entries
                .chunks(per)
                .zip(out.chunks_mut(per))
                .zip(clean.chunks_mut(per))
            {
                s.spawn(move || run(chunk, slots, clean));
            }
        });
        (out, clean)
    }
}
