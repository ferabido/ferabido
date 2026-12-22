// SPDX-License-Identifier: MIT
//! The repository handle of the commands: [`ferabido_porcelain::Repo`]
//! (configuration, object database with packs and alternates, references,
//! abbreviations) opened the command line's way, plus what has not moved
//! into the library yet: revision lookup, the conversion of work tree
//! files and reading the index.
//!
//! Opening here does what the library leaves to its caller: it takes the
//! inputs from [`Context`] and the process environment, moves into the
//! directory the command runs in, prints the diagnostics and installs the
//! process-wide hooks of the plumbing crates (path protection and
//! friends, the sparse index reader, the index write observer).

use std::cell::{OnceCell, RefCell};
use std::ops::{Deref, DerefMut};

use std::path::PathBuf;
use std::rc::Rc;

use ferabido_hash::ObjectId;
use ferabido_index::{Index, Time};
use ferabido_object::ObjectKind;
use ferabido_worktree::stat::{CheckStat, Checker, StatOptions, index_mtime};

use crate::convert::Converter;
use crate::repo::{self, Mode};
use crate::repo_objects;

use crate::{Context, Die};

/// The sparse-aware index last read or written, with the identity of the
/// file it came from.
///
/// Invariants: the entry is used only while the index file is the one it
/// was made from. That is checked on every use by the file's inode, size,
/// modification and change times (nanoseconds) and device, and by the
/// checksum that ends the file (so that a write in the same clock tick
/// that keeps size and times is noticed too). A change of the file by
/// anything but this process (a hook, an `exec` line, another command)
/// replaces the file or changes its change time, and the next read goes to
/// the file. Our own writes drop the entry first
/// ([`forget_cached_index`]); only the ones that
/// [`remember_written_index`] vouches for put one back. A repository with a
/// file system monitor never has an entry: its hook answers differently
/// per read.
struct CachedIndex {
    key: (u64, u64, i64, i64, i64),
    /// The checksum at the end of the file.
    trailer: Vec<u8>,
    path: PathBuf,
    index: Index,
    mtime: Option<Time>,
    flags: [bool; 3],
    /// Kept for one read only, which takes the index instead of copying
    /// it ([`Repo::peek_index_sparse`]).
    once: bool,
}

thread_local! {
    static INDEX_CACHE: RefCell<Option<CachedIndex>> = const { RefCell::new(None) };
    /// The index read or written last, also where the file has no identity
    /// to key [`INDEX_CACHE`] with (Windows); not kept with a file system
    /// monitor.
    static LAST_INDEX: RefCell<Option<Index>> = const { RefCell::new(None) };
    /// Set by a sequence of picks: its reads of a large index are kept
    /// (see [`keep_large_indexes`]).
    static KEEP_LARGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether this process has read the sparse-aware index before: only
    /// a read after the first one is copied into [`INDEX_CACHE`].
    static READ_BEFORE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Entries from which a read index is copied for [`INDEX_CACHE`] only
/// when [`keep_large_indexes`] was called: copying an index of this size
/// costs as much as reading it, and a command that reads it once never
/// asks for the copies. A smaller one is copied from its second read in
/// the process on (most commands read the index once: `status` on
/// git.git spent about 0.5 ms and 250 page faults on two copies nobody
/// used). [`LAST_INDEX`] keeps reads only in a sequence of picks, its
/// only user.
const KEEP_ALWAYS_BELOW: usize = 20_000;

/// A sequence of picks reads the same index again and compares against the
/// one it read last: from now on reads of large indexes are kept too.
pub(crate) fn keep_large_indexes() {
    KEEP_LARGE.with(|k| k.set(true));
}

/// The index this process read or wrote last, whatever the file holds now
/// (git checks a later pick of a sequence against the index it holds in
/// memory).
pub(crate) fn last_known_index() -> Option<Index> {
    LAST_INDEX.with(|c| c.borrow().clone())
}

/// Note `index` as the one read or written last.
fn remember_last_index(index: &Index) {
    LAST_INDEX.with(|c| *c.borrow_mut() = Some(index.clone()));
}

/// Forget the index read last (the file is about to change).
pub(crate) fn forget_cached_index() {
    INDEX_CACHE.with(|c| *c.borrow_mut() = None);
    LAST_INDEX.with(|c| *c.borrow_mut() = None);
}

/// The index just written to the repository's index file, for the next
/// read of it: what the file holds is what a read would return, so the
/// read is spared (the identity of the file is checked on every use, see
/// [`CachedIndex`]).
///
/// Invariants for the caller: `index` is what the write put into the file
/// (the output of the write transform, not the input: collapsing sparse
/// directories changes it), the lock was committed before the call, and
/// nothing else wrote the file in between (the file's identity is taken
/// here, after the commit). The flags a read would raise (untracked cache
/// or sparse conversions, a split index being switched) are none: the
/// index in memory already went through them.
pub(crate) fn remember_written_index(repo: &Repo, index: &Index) {
    if crate::fsmonitor::enabled(repo) {
        return;
    }
    remember_last_index(index);
    let path = repo.index_path();
    let Some(key) = index_file_key(&path) else {
        return;
    };
    let Some(trailer) = index_trailer(&path, repo.hash.byte_len()) else {
        return;
    };
    let mtime = index_mtime(&path).ok().flatten();
    // Debug builds (the tests) check that a read would return the same.
    #[cfg(debug_assertions)]
    if let Ok((read, _, _)) = repo.read_index_uncached(true) {
        let same = read.entries().len() == index.entries().len()
            && read.entries().iter().zip(index.entries()).all(|(a, b)| {
                a.path() == b.path()
                    && a.stage() == b.stage()
                    && a.mode == b.mode
                    && a.id == b.id
                    && a.flags.skip_worktree == b.flags.skip_worktree
                    && a.stat == b.stat
            })
            && read.is_sparse() == index.is_sparse()
            && read.cache_tree().is_some() == index.cache_tree().is_some();
        assert!(same, "the written index differs from a read of it");
    }
    INDEX_CACHE.with(|c| {
        *c.borrow_mut() = Some(CachedIndex {
            key,
            trailer,
            path,
            index: index.clone(),
            mtime,
            flags: [false; 3],
            once: false,
        });
    });
}

/// The last `len` bytes of the index file: its checksum.
fn index_trailer(path: &std::path::Path, len: usize) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    f.seek(SeekFrom::End(-i64::try_from(len).ok()?)).ok()?;
    let mut buf = vec![0; len];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// Inode, size, change and modification times (nanoseconds) and device of
/// the index file: what tells that it is the file read before.
#[cfg(unix)]
fn index_file_key(path: &std::path::Path) -> Option<(u64, u64, i64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    Some((
        m.ino(),
        m.size(),
        m.mtime() * 1_000_000_000 + m.mtime_nsec(),
        m.ctime() * 1_000_000_000 + m.ctime_nsec(),
        i64::try_from(m.dev()).unwrap_or(0),
    ))
}

#[cfg(not(unix))]
fn index_file_key(_path: &std::path::Path) -> Option<(u64, u64, i64, i64, i64)> {
    None
}

pub use ferabido_porcelain::MIN_ABBREV;
pub use ferabido_porcelain::submodule::{
    submodule_head, submodule_head_or_other, submodule_of_other_hash,
};

/// The pathspec switches from the environment and the global options.
pub fn pathspec_globals(ctx: &Context) -> ferabido_pathspec::GlobalFlags {
    let mut g = ferabido_pathspec::GlobalFlags::from_env().unwrap_or_default();
    g.literal |= ctx.literal_pathspecs;
    g.glob |= ctx.glob_pathspecs;
    g.noglob |= ctx.noglob_pathspecs;
    g.icase |= ctx.icase_pathspecs;
    g
}

/// A repository opened by a command: the library's handle
/// ([`ferabido_porcelain::Repo`], reached through `Deref`) and the caches of
/// the parts that are still command line code.
pub struct Repo {
    inner: repo_objects::Repo,
    auto_abbrev: OnceCell<usize>,
    converter: OnceCell<Rc<Converter>>,
    /// Trees read last (see [`Repo::read_tree_data`]).
    trees: RefCell<crate::objects::Recent>,
    /// [`Repo::read_index`] added or removed the untracked cache
    /// (`core.untrackedCache`), so the index wants to be written.
    pub untracked_toggled: std::cell::Cell<bool>,
    /// [`Repo::read_index`] converted a full index to a sparse one or
    /// expanded a sparse one (`index.sparse`), so the index wants to be
    /// written.
    pub sparse_converted: std::cell::Cell<bool>,
    /// [`Repo::read_index`] changed the file system monitor data (a new
    /// token, the extension added or dropped), so the index wants to be
    /// written.
    pub fsmonitor_changed: std::cell::Cell<bool>,
    /// The paths the file system monitor reported since the index was read:
    /// a command that finds them unchanged does not vouch for them again.
    pub fsmonitor_reported: std::cell::RefCell<std::collections::HashSet<Vec<u8>>>,
    /// [`Repo::read_index`] found an index that is split while
    /// `core.splitIndex` is false, or whole while it is true: the next
    /// write changes its form, so the index wants to be written
    /// (git-update-index(1), "SPLIT INDEX").
    pub split_toggled: std::cell::Cell<bool>,
    /// The diff settings from the configuration, read once
    /// ([`crate::diff::output::ConfigCache`]).
    pub diff_config: crate::diff::output::ConfigCache,
}

impl Deref for Repo {
    type Target = repo_objects::Repo;

    fn deref(&self) -> &repo_objects::Repo {
        &self.inner
    }
}

impl DerefMut for Repo {
    fn deref_mut(&mut self) -> &mut repo_objects::Repo {
        &mut self.inner
    }
}

/// With `core.precomposeUnicode` in effect, the directories of the
/// repository are spelled in precomposed form as well: the system reports
/// the current directory as it is stored (often decomposed), while the
/// arguments were converted, and paths given on the command line are
/// compared with these to find their place in the work tree.
pub(crate) fn precompose_setup(setup: &mut ferabido_repo::Setup) {
    use std::borrow::Cow;
    if !crate::index_config::precompose().enabled() {
        return;
    }
    fn nfc(text: &std::ffi::OsStr) -> Option<String> {
        match ferabido_worktree::precompose::to_nfc(text.as_encoded_bytes()) {
            Cow::Owned(bytes) => String::from_utf8(bytes).ok(),
            Cow::Borrowed(_) => None,
        }
    }
    let paths = [
        Some(&mut setup.git_dir),
        Some(&mut setup.common_dir),
        setup.work_tree.as_mut(),
        Some(&mut setup.cwd),
        Some(&mut setup.original_cwd),
    ];
    for path in paths.into_iter().flatten() {
        if let Some(composed) = nfc(path.as_os_str()) {
            *path = PathBuf::from(composed);
        }
    }
    if let Some(prefix) = setup.prefix.as_mut() {
        if let Some(composed) = nfc(prefix) {
            *prefix = composed.into();
        }
    }
}

impl Repo {
    /// Set up the repository and open its configuration and objects.
    pub fn open(ctx: &Context, mode: Mode) -> Result<Repo, Die> {
        let setup = repo::setup(ctx, mode)?;
        Repo::from_setup(ctx, setup)
    }

    /// Open the repository of an existing `setup` (e.g. one a command
    /// just created).
    pub fn from_setup(ctx: &Context, setup: ferabido_repo::Setup) -> Result<Repo, Die> {
        let mut inner = repo_objects::Repo::open(ctx, setup)?;
        crate::index_config::apply_max_path_len(&inner.config)?;
        crate::index_config::apply_path_protection(&inner.config);
        crate::index_config::apply_unset_env_vars(&inner.config);
        crate::index_config::apply_precompose_unicode(&inner.config);
        crate::index_config::apply_hide_dot_files(&inner.config);
        crate::index_config::apply_long_paths(&inner.config);
        precompose_setup(&mut inner.setup);
        let repo = Repo::wrap(inner);
        crate::odb_env::remember_sets(repo.pack_sets());
        crate::sparse_index::install(&repo);
        Ok(repo)
    }

    /// Like [`Repo::open`], `None` outside a repository (`RUN_SETUP_GENTLY`).
    pub fn open_gently(ctx: &Context) -> Result<Option<Repo>, Die> {
        let Some(setup) = repo::setup_gently(ctx)? else {
            return Ok(None);
        };
        let repo = Repo::wrap(repo_objects::Repo::open(ctx, setup)?);
        crate::odb_env::remember_sets(repo.pack_sets());
        crate::sparse_index::install(&repo);
        Ok(Some(repo))
    }

    fn wrap(inner: repo_objects::Repo) -> Repo {
        Repo {
            inner,
            auto_abbrev: OnceCell::new(),
            converter: OnceCell::new(),
            trees: RefCell::new(crate::objects::Recent::new(4096, 16 << 20)),
            untracked_toggled: std::cell::Cell::new(false),
            sparse_converted: std::cell::Cell::new(false),
            fsmonitor_changed: std::cell::Cell::new(false),
            fsmonitor_reported: std::cell::RefCell::default(),
            split_toggled: std::cell::Cell::new(false),
            diff_config: Default::default(),
        }
    }

    /// The content of tree `id` (the empty tree even when it is not
    /// stored), `None` when it is missing, unreadable or not a tree.
    /// Trees read last are kept: comparing the trees of a series of
    /// commits reads most of them twice.
    pub fn read_tree_data(&self, id: &ObjectId) -> Option<Rc<[u8]>> {
        if let Some((_, data)) = self.trees.borrow_mut().get(id) {
            return Some(data);
        }
        match self.odb.read(id) {
            Ok(Some(raw)) if raw.kind == ObjectKind::Tree => {
                let data: Rc<[u8]> = raw.data.into();
                self.trees
                    .borrow_mut()
                    .insert(*id, ObjectKind::Tree, data.clone());
                Some(data)
            }
            _ => None,
        }
    }

    /// Resolve an object name (`gitrevisions(7)`); `None` when it does not
    /// name an object. Errors git reports on the way (`expected tree type,
    /// ...`) are printed.
    pub fn resolve(&mut self, name: &str) -> Option<ObjectId> {
        crate::revision::resolver(&mut self.inner)
            .resolve(name)
            .ok()
            .map(|r| r.oid)
    }

    /// Resolve an object name with the tree entry mode and the path a
    /// `<tree-ish>:<path>` or `:<path>` name gives.
    pub fn resolve_entry(&mut self, name: &str) -> Option<(ObjectId, Option<u32>, Option<String>)> {
        let mut r = crate::revision::resolver(&mut self.inner);
        let resolved = r.resolve(name).ok()?;
        let path = r.object_path(name);
        Some((resolved.oid, resolved.mode, path))
    }

    /// Why `name` does not resolve, when git says more than "ambiguous
    /// argument" (`path 'x' does not exist in 'HEAD'`).
    pub fn resolve_diagnosis(&mut self, name: &str) -> Option<String> {
        match crate::revision::resolver(&mut self.inner).resolve(name) {
            Err(crate::revision::Failure::Missing { diagnosis }) => diagnosis,
            Err(crate::revision::Failure::Fatal(m)) => Some(m),
            _ => None,
        }
    }

    /// Resolve `name` to an object of type `kind`; an ambiguous short id
    /// is narrowed to the candidates that peel to `kind`.
    pub fn resolve_as(&mut self, name: &str, kind: ObjectKind) -> Option<ObjectId> {
        let mut r = crate::revision::resolver(&mut self.inner);
        r.want = Some(kind);
        let id = r.resolve(name).ok()?.oid;
        r.peel_to(id, kind, None)
    }

    /// Peel tags and commits down to an object of type `kind`.
    pub fn peel_to(&mut self, id: ObjectId, kind: ObjectKind) -> Option<ObjectId> {
        crate::revision::resolver(&mut self.inner).peel_to(id, kind, None)
    }

    fn config_bool(&self, key: &str, default: bool) -> bool {
        self.config.bool(key).ok().flatten().unwrap_or(default)
    }

    /// What stat comparisons trust (`core.trustCtime`, `core.checkStat`,
    /// `core.fileMode`, `core.symlinks`).
    pub fn stat_options(&self) -> StatOptions {
        let check_stat = match self.config.string("core.checkstat") {
            Ok(Some(v)) => CheckStat::from_config(v.as_ref()).unwrap_or_default(),
            _ => CheckStat::default(),
        };
        StatOptions {
            trust_ctime: self.config_bool("core.trustctime", true),
            check_stat,
            file_mode: self.config_bool("core.filemode", true),
            symlinks: self.config_bool("core.symlinks", true),
            fsmonitor: crate::fsmonitor::enabled(self),
            ..StatOptions::default()
        }
    }

    /// Lock options for writing the index: permissions follow
    /// `core.sharedRepository`.
    pub fn index_lock_options(&self) -> ferabido_fs::LockOptions {
        ferabido_fs::LockOptions::new(self.shared())
    }

    /// Read the index; also returns the index file's mtime for the racy-git
    /// check.
    pub fn read_index(&self) -> Result<(Index, Option<Time>), Die> {
        self.read_index_with(false)
    }

    /// [`Repo::read_index`] for the commands that work on a sparse index
    /// (Documentation/technical/sparse-index.adoc): while the index is
    /// sparse in git's sense its sparse directory entries stay in memory
    /// (mode `040000`, path with trailing `/`) instead of being expanded
    /// into the files of their trees. Callers expand with
    /// [`crate::sparse_index::expand`] (in memory only; git's notion of
    /// a sparse index stays) before work that needs every file entry.
    pub fn read_index_sparse(&self) -> Result<(Index, Option<Time>), Die> {
        self.read_index_with(true)
    }

    /// The error for reading the index file failing with `e`: git's lines,
    /// the last one ends the command.
    pub(crate) fn index_error(&self, e: &ferabido_index::Error) -> Die {
        let path = self.index_path();
        let mut lines = e.report(&path.display().to_string());
        let last = lines.pop().unwrap_or_default();
        for l in lines {
            eprintln!("{l}");
        }
        match last.strip_prefix("fatal: ") {
            Some(m) => Die::Fatal(m.to_owned()),
            None => Die::Error(
                last.strip_prefix("error: ").unwrap_or(&last).to_owned(),
                128,
            ),
        }
    }

    /// [`Repo::read_index_sparse`] for a look at the index with `f`: a
    /// large index is then kept for the next [`Repo::read_index_sparse`]
    /// of the unchanged file, which takes it instead of reading the file
    /// again (`merge` looks for conflicts before it reads the index to
    /// update it; reading an index of 845,000 entries took 0.1 s and
    /// 40 MB more at the peak).
    pub fn peek_index_sparse<R>(&self, f: impl FnOnce(&Index) -> R) -> Result<R, Die> {
        let path = self.index_path();
        let key = index_file_key(&path).filter(|_| !crate::fsmonitor::enabled(self));
        let (index, mtime, flags) = self.read_index_flags(true)?;
        let r = f(&index);
        if index.entries().len() >= KEEP_ALWAYS_BELOW
            && !KEEP_LARGE.with(std::cell::Cell::get)
            && let Some(key) = key
            && let Some(trailer) = index_trailer(&path, self.hash.byte_len())
        {
            INDEX_CACHE.with(|c| {
                *c.borrow_mut() = Some(CachedIndex {
                    key,
                    trailer,
                    path,
                    index,
                    mtime,
                    flags,
                    once: true,
                });
            });
        }
        Ok(r)
    }

    fn read_index_with(&self, keep_sparse: bool) -> Result<(Index, Option<Time>), Die> {
        self.read_index_flags(keep_sparse).map(|(i, m, _)| (i, m))
    }

    /// [`Repo::read_index_with`] with the flags of the read (see
    /// [`Repo::read_index_uncached`]).
    fn read_index_flags(&self, keep_sparse: bool) -> Result<(Index, Option<Time>, [bool; 3]), Die> {
        if !keep_sparse {
            // An index kept for one sparse read goes before this read.
            INDEX_CACHE.with(|c| {
                let mut c = c.borrow_mut();
                if c.as_ref().is_some_and(|e| e.once) {
                    *c = None;
                }
            });
            return self.read_index_uncached(false);
        }
        // A sequence of picks reads the unchanged sparse index three times
        // per pick; the file's identity says when the earlier result holds.
        let path = self.index_path();
        let keep = KEEP_LARGE.with(std::cell::Cell::get);
        let read_before = READ_BEFORE.with(|r| r.replace(true));
        // Nothing to look up or to keep on a first read: no identity.
        let cached = INDEX_CACHE.with(|c| c.borrow().is_some());
        let key = (cached || keep || read_before)
            .then(|| index_file_key(&path))
            .flatten()
            .filter(|_| !crate::fsmonitor::enabled(self));
        if let Some(key) = key.as_ref().filter(|_| cached) {
            let hit = INDEX_CACHE.with(|c| {
                let mut c = c.borrow_mut();
                let e = c
                    .as_ref()
                    .filter(|e| e.key == *key && e.path == path)
                    .filter(|e| {
                        index_trailer(&path, self.hash.byte_len()).as_deref() == Some(&e.trailer)
                    })?;
                if e.once {
                    c.take().map(|e| (e.index, e.mtime, e.flags))
                } else {
                    Some((e.index.clone(), e.mtime, e.flags))
                }
            });
            if let Some((index, mtime, flags)) = hit {
                self.replay_flags(flags);
                return Ok((index, mtime, flags));
            }
        }
        let (index, mtime, flags) = self.read_index_uncached(true)?;
        if !keep && (index.entries().len() >= KEEP_ALWAYS_BELOW || !read_before) {
            return Ok((index, mtime, flags));
        }
        if keep && !crate::fsmonitor::enabled(self) {
            remember_last_index(&index);
        }
        if let Some(key) = key
            && let Some(trailer) = index_trailer(&path, self.hash.byte_len())
        {
            INDEX_CACHE.with(|c| {
                *c.borrow_mut() = Some(CachedIndex {
                    key,
                    trailer,
                    path,
                    index: index.clone(),
                    mtime,
                    flags,
                    once: false,
                });
            });
        }
        Ok((index, mtime, flags))
    }

    fn replay_flags(&self, [untracked, converted, split]: [bool; 3]) {
        if untracked {
            self.untracked_toggled.set(true);
        }
        if converted {
            self.sparse_converted.set(true);
        }
        if split {
            self.split_toggled.set(true);
        }
    }

    pub(crate) fn read_index_uncached(
        &self,
        keep_sparse: bool,
    ) -> Result<(Index, Option<Time>, [bool; 3]), Die> {
        let mut flags = [false; 3];
        let path = self.index_path();
        let mtime = index_mtime(&path).ok().flatten();
        let mut opts = crate::index_config::read_options(&self.config);
        opts.keep_sparse = keep_sparse;
        let mut index =
            crate::sparse_index::read_file_in(&path, self.hash, &opts, Some(&self.setup.git_dir))
                .map_err(|e| self.index_error(&e))?;
        if keep_sparse {
            crate::sparse_index::before_sparse_read(&mut index);
        }
        if crate::index_config::apply_untracked_setting(
            &self.config,
            self.setup.work_tree.as_deref(),
            &mut index,
        ) {
            self.untracked_toggled.set(true);
            flags[0] = true;
        }
        if crate::sparse_index::after_read(&mut index) {
            self.sparse_converted.set(true);
            flags[1] = true;
        }
        crate::fsmonitor::after_read(self, &mut index);
        if crate::index_config::split_setting(&self.config)
            .is_some_and(|on| on != index.shared_index().is_some())
        {
            self.split_toggled.set(true);
            flags[2] = true;
        }
        // Skip-worktree entries whose files are present after all
        // (config/sparse.adoc, sparse.expectFilesOutsideOfPatterns).
        if let Some(wt) = &self.setup.work_tree {
            if index.entries().iter().any(|e| e.flags.skip_worktree) {
                let root = self.setup.cwd.join(wt);
                crate::sparse::clear_present(&self.config, &root, &mut index);
            }
        }
        if keep_sparse {
            crate::sparse_index::after_sparse_read(self, &mut index)?;
        }
        Ok((index, mtime, flags))
    }

    /// The top of the work tree, or git's error for commands that need one.
    pub fn work_tree(&self) -> Result<PathBuf, Die> {
        self.setup
            .require_work_tree()
            .map(|p| p.to_path_buf())
            .map_err(repo::die)
    }

    /// A checker comparing index entries with the work tree, converting
    /// work tree files with [`Repo::converter`].
    pub fn checker(&self, index_mtime: Option<Time>) -> Result<Checker, Die> {
        let checker = Checker::new(
            self.work_tree()?,
            self.hash,
            self.stat_options(),
            index_mtime,
        );
        Ok(checker
            .with_filter(self.converter()?)
            .with_precompose(crate::index_config::precompose()))
    }

    /// The conversion of work tree files into blobs (line endings,
    /// `ident`, `working-tree-encoding`), created on first use.
    ///
    /// # Errors
    /// Invalid `core.autocrlf` or `core.safecrlf`.
    pub fn converter(&self) -> Result<Rc<Converter>, Die> {
        if let Some(c) = self.converter.get() {
            return Ok(c.clone());
        }
        let c = Rc::new(Converter::worktree(self)?);
        let _ = self.converter.set(c.clone());
        Ok(c)
    }

    /// Makes [`Repo::converter`] read `.gitattributes` from the work tree
    /// only, for commands that compare commits without reading the index
    /// (`log`, `show`, `diff <commit> <commit>`): git has no index loaded
    /// there, so an index copy of a `.gitattributes` file missing from the
    /// work tree does not count. Does nothing once the converter exists.
    ///
    /// # Errors
    /// Invalid `core.autocrlf` or `core.safecrlf`.
    pub fn attributes_without_index(&self) -> Result<(), Die> {
        if self.converter.get().is_none() {
            let _ = self.converter.set(Rc::new(Converter::without_index(self)?));
        }
        Ok(())
    }

    /// The default abbreviation length: `core.abbrev`, else computed from
    /// the number of objects.
    pub fn default_abbrev(&self) -> usize {
        *self
            .auto_abbrev
            .get_or_init(|| crate::revision::default_abbrev(&self.inner))
    }
}
