// SPDX-License-Identifier: MIT

//! Reading and writing the index file on disk.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use ferabido_fs::{LockError, LockFile, LockOptions};
use ferabido_hash::HashKind;

use crate::sparse::{ScopedTreeReader, ScopedWriteTransform};

use crate::{Error, Index, ReadOptions, WriteOptions};

/// Environment variable naming an alternative index file. The crate does
/// not read it: the command line passes its value to [`index_path`].
pub const INDEX_FILE_ENV: &str = "GIT_INDEX_FILE";

/// The index file of a repository: `index_file` if given
/// (`$GIT_INDEX_FILE` on the command line, taken as is, relative to the
/// current directory), else `<git_dir>/index`.
///
/// An empty name is a name too (git does not treat an empty
/// `GIT_INDEX_FILE` as unset): the index does not exist then.
///
/// ```
/// use std::path::Path;
///
/// assert_eq!(ferabido_index::index_path(Path::new(".git"), None), Path::new(".git").join("index"));
/// assert_eq!(ferabido_index::index_path(Path::new(".git"), Some(Path::new("tmp-index"))), Path::new("tmp-index"));
/// ```
pub fn index_path(git_dir: &Path, index_file: Option<&Path>) -> PathBuf {
    match index_file {
        Some(p) => p.to_path_buf(),
        None => ferabido_fs::path::join(git_dir, "index"),
    }
}

/// What a caller plugs into reading and writing index files
/// ([`Index::read_file_with`], [`Index::write_file_with`],
/// [`Index::write_locked_with`]). Every hook is optional; the default
/// ([`IndexHooks::NONE`]) reads and writes the index as it is.
///
/// The hooks are borrowed for one call and run once per file, never per
/// entry.
///
/// ```no_run
/// use ferabido_index::{Index, IndexHooks, ReadOptions, WriteOptions};
/// # let kind = ferabido_hash::HashKind::Sha1;
///
/// let observer = |path: &std::path::Path| println!("wrote {}", path.display());
/// let hooks = IndexHooks { write_observer: Some(&observer), ..IndexHooks::NONE };
/// let index = Index::read_file_with(".git/index", kind, &ReadOptions::default(), None, &hooks).unwrap();
/// index
///     .write_file_with(".git/index", &ferabido_fs::LockOptions::outside_repository(), &WriteOptions::default(), &hooks)
///     .unwrap();
/// ```
#[derive(Clone, Copy, Default)]
pub struct IndexHooks<'a> {
    /// Reads tree objects to expand the sparse directory entries of an
    /// index read without [`ReadOptions::keep_sparse`]. Without it, the
    /// sparse directory entries stay as they are.
    pub tree_reader: Option<&'a ScopedTreeReader<'a>>,
    /// Turns an index about to be written into the form to write (e.g.
    /// collapsed into a sparse index).
    pub write_transform: Option<&'a ScopedWriteTransform<'a>>,
    /// Told the path of every index file written by
    /// [`Index::write_file_with`] (e.g. to run the `post-index-change`
    /// hook); see also [`IndexHooks::notify_written`].
    pub write_observer: Option<&'a dyn Fn(&Path)>,
}

impl IndexHooks<'_> {
    /// No hooks.
    pub const NONE: IndexHooks<'static> = IndexHooks {
        tree_reader: None,
        write_transform: None,
        write_observer: None,
    };

    /// Tells the write observer that the index file at `path` was
    /// written, for callers that commit a lock file themselves after
    /// [`Index::write_locked_with`].
    pub fn notify_written(&self, path: &Path) {
        if let Some(f) = self.write_observer {
            f(path);
        }
    }

    fn transform(&self, path: &Path, index: &Index) -> Option<Index> {
        self.write_transform.and_then(|f| f(path, index))
    }
}

impl std::fmt::Debug for IndexHooks<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexHooks")
            .field("tree_reader", &self.tree_reader.is_some())
            .field("write_transform", &self.write_transform.is_some())
            .field("write_observer", &self.write_observer.is_some())
            .finish()
    }
}

/// Failure to write the index file.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// `index.lock` could not be taken.
    #[error("{0}")]
    Lock(#[from] LockError),
    /// Writing or renaming the lock file failed.
    #[error("unable to write new index file")]
    Io(#[from] io::Error),
}

impl Index {
    /// Reads the index file at `path`. A missing file is an empty index
    /// (version 2), as in git. The shared index of a split index is looked
    /// for next to it. Sparse directory entries are kept (no hooks, see
    /// [`Index::read_file_with`]).
    pub fn read_file(
        path: impl AsRef<Path>,
        kind: HashKind,
        opts: &ReadOptions,
    ) -> Result<Index, Error> {
        Index::read_file_with(path, kind, opts, None, &IndexHooks::NONE)
    }

    /// [`Index::read_file`], also looking for the shared index of a split
    /// index in `git_dir`.
    pub fn read_file_in(
        path: impl AsRef<Path>,
        kind: HashKind,
        opts: &ReadOptions,
        git_dir: Option<&Path>,
    ) -> Result<Index, Error> {
        Index::read_file_with(path, kind, opts, git_dir, &IndexHooks::NONE)
    }

    /// [`Index::read_file_in`] with `hooks`: unless
    /// [`ReadOptions::keep_sparse`] is set, a sparse index is expanded
    /// with [`IndexHooks::tree_reader`] (see [`Index::expand_sparse`]).
    ///
    /// # Errors
    ///
    /// The file cannot be read or does not parse, a shared index is
    /// missing, or a tree needed for the expansion cannot be read.
    pub fn read_file_with(
        path: impl AsRef<Path>,
        kind: HashKind,
        opts: &ReadOptions,
        git_dir: Option<&Path>,
        hooks: &IndexHooks<'_>,
    ) -> Result<Index, Error> {
        let path = path.as_ref();
        match FileData::open(path) {
            Ok(data) => {
                let mut index = crate::read::parse_split(data.as_slice(), kind, opts, &mut |id| {
                    load_shared(path, git_dir, id)
                })?;
                if !opts.keep_sparse && index.is_sparse_index() {
                    if let Some(read) = hooks.tree_reader {
                        crate::sparse::expand_with_reader(path, &mut index, read)?;
                    }
                }
                Ok(index)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Index::new(kind)),
            // git maps the file; a directory cannot be mapped.
            Err(_) if path.is_dir() => Err(Error::Io {
                path: path.to_owned(),
                source: io::Error::other("unable to map index file: No such device"),
            }),
            Err(source) => Err(Error::Io {
                path: path.to_owned(),
                source,
            }),
        }
    }

    /// Whether the index file at `path` certainly holds neither a gitlink
    /// entry nor a `.gitmodules` entry (in any stage): a quick walk over
    /// the entry headers instead of a full read, for commands that only
    /// look at the index for submodules (`fetch` on a large index without
    /// any). A missing file holds none. `false` when the file holds one,
    /// cannot be read, or the walk cannot tell (a split or sparse index,
    /// anything unusual): the caller then reads the index.
    pub fn file_lacks_submodules(path: impl AsRef<Path>, kind: HashKind) -> bool {
        match FileData::open(path.as_ref()) {
            Ok(data) => crate::read::mentions_submodules(data.as_slice(), kind) == Some(false),
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        }
    }

    /// Whether the index file at `path` holds an entry of a conflict
    /// (stage 1 to 3), found by a quick walk over the entry headers
    /// instead of a full read (see [`Index::file_lacks_submodules`]). A
    /// missing file holds none. `None` when the file cannot be read or the
    /// walk cannot tell (a split index, anything unusual): the caller then
    /// reads the index.
    pub fn file_has_conflicts(path: impl AsRef<Path>, kind: HashKind) -> Option<bool> {
        match FileData::open(path.as_ref()) {
            Ok(data) => crate::read::has_conflict_entries(data.as_slice(), kind),
            Err(e) => (e.kind() == io::ErrorKind::NotFound).then_some(false),
        }
    }

    /// Writes the index to `path` through `<path>.lock`: the lock is taken,
    /// the new content written and renamed over `path`. On error the lock
    /// is rolled back. A split index writes its shared index next to it.
    /// No hooks (see [`Index::write_file_with`]).
    pub fn write_file(
        &self,
        path: impl AsRef<Path>,
        lock: &LockOptions,
        opts: &WriteOptions,
    ) -> Result<(), WriteError> {
        self.write_file_with(path, lock, opts, &IndexHooks::NONE)
    }

    /// [`Index::write_file`] with `hooks`: the index is passed through
    /// [`IndexHooks::write_transform`] first, and
    /// [`IndexHooks::write_observer`] is told about the written file.
    ///
    /// # Errors
    ///
    /// The lock cannot be taken, or writing or renaming it fails.
    pub fn write_file_with(
        &self,
        path: impl AsRef<Path>,
        lock: &LockOptions,
        opts: &WriteOptions,
        hooks: &IndexHooks<'_>,
    ) -> Result<(), WriteError> {
        let path = path.as_ref();
        let transformed = hooks.transform(path, self);
        let index = transformed.as_ref().unwrap_or(self);
        let mut file = LockFile::acquire(path, lock)?;
        index.stream_file(path, lock, opts, &mut |b| file.write_all(b))?;
        file.commit()?;
        hooks.notify_written(path);
        Ok(())
    }

    /// Writes the index into an already acquired lock file without
    /// committing it, for callers that hold `index.lock` across a longer
    /// operation. No hooks (see [`Index::write_locked_with`]).
    pub fn write_locked(&self, file: &mut LockFile, opts: &WriteOptions) -> io::Result<()> {
        self.write_locked_with(file, opts, &IndexHooks::NONE)
    }

    /// [`Index::write_locked`], passing the index through
    /// [`IndexHooks::write_transform`] first. The observer is not called:
    /// the caller commits the lock and then calls
    /// [`IndexHooks::notify_written`].
    pub fn write_locked_with(
        &self,
        file: &mut LockFile,
        opts: &WriteOptions,
        hooks: &IndexHooks<'_>,
    ) -> io::Result<()> {
        self.write_locked_transformed(file, opts, hooks).map(drop)
    }

    /// [`Index::write_locked_with`] that also returns the index the file
    /// holds when the write transform changed it (`None`: this one).
    pub fn write_locked_transformed(
        &self,
        file: &mut LockFile,
        opts: &WriteOptions,
        hooks: &IndexHooks<'_>,
    ) -> io::Result<Option<Index>> {
        let target = file.target().to_path_buf();
        let transformed = hooks.transform(&target, self);
        let index = transformed.as_ref().unwrap_or(self);
        index.stream_file(&target, &LockOptions::new(file.shared()), opts, &mut |b| {
            file.write_all(b)
        })?;
        Ok(transformed)
    }

    /// The content of the index file at `path`; for a split index the
    /// shared index is written (or freshened) first. When it cannot be
    /// written the index is written whole, as git does.
    /// [`Index::file_bytes`] handed to `sink` in parts when the index is
    /// written whole (the file is not built in memory first).
    fn stream_file(
        &self,
        path: &Path,
        lock: &LockOptions,
        opts: &WriteOptions,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        use crate::split::Plan;
        if matches!(crate::split::plan(self, opts), Plan::Whole) {
            crate::write::write_to(self, opts, crate::write::Content::Whole, Some(sink))?;
            Ok(())
        } else {
            sink(&self.file_bytes(path, lock, opts))
        }
    }

    fn file_bytes(&self, path: &Path, lock: &LockOptions, opts: &WriteOptions) -> Vec<u8> {
        use crate::split::Plan;
        use crate::write::{Content, write};
        let dir = path.parent().unwrap_or(Path::new("."));
        match crate::split::plan(self, opts) {
            Plan::Whole => self.to_bytes(opts),
            Plan::Reuse => {
                let split = self.split.as_ref().expect("planned from a split index");
                freshen(&dir.join(shared_name(&split.base_id)));
                let (own, link) = crate::split::own_entries(self, split);
                write(self, opts, Content::Split(own, link))
            }
            Plan::NewShared => {
                let shared = write(self, opts, Content::Shared);
                let n = self.kind.byte_len();
                let Ok(id) =
                    ferabido_hash::ObjectId::from_bytes(self.kind, &shared[shared.len() - n..])
                else {
                    return self.to_bytes(opts);
                };
                let name = dir.join(shared_name(&id));
                let written = LockFile::acquire(&name, lock)
                    .map_err(|_| ())
                    .and_then(|mut f| {
                        f.write_all(&shared).map_err(|_| ())?;
                        f.commit().map_err(|_| ())
                    });
                if written.is_err() {
                    return self.to_bytes(opts);
                }
                expire_shared(dir, &name, opts.split.expire_before);
                let mut link = id.as_bytes().to_vec();
                crate::ewah::encode(&[], &mut link);
                crate::ewah::encode(&[], &mut link);
                write(self, opts, Content::Split(Vec::new(), link))
            }
        }
    }
}

/// The file name of the shared index with checksum `id`.
pub fn shared_index_name(id: &ferabido_hash::ObjectId) -> String {
    format!("sharedindex.{}", id.to_hex())
}

fn shared_name(id: &ferabido_hash::ObjectId) -> String {
    shared_index_name(id)
}

/// Marks a shared index as used now (its mtime decides when it expires).
fn freshen(path: &Path) {
    if let Ok(f) = std::fs::File::options().append(true).open(path) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
}

/// Removes the shared indexes in `dir` other than `keep` that were last
/// modified before `before` (seconds since the epoch; 0 keeps all).
fn expire_shared(dir: &Path, keep: &Path, before: u64) {
    if before == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let path = e.path();
        if path == keep
            || !e
                .file_name()
                .as_encoded_bytes()
                .starts_with(b"sharedindex.")
        {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|d| d.as_secs() < before || before == u64::MAX);
        if old {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The shared index `id` of the split index at `index`: next to it, else
/// in `git_dir`.
fn load_shared(
    index: &Path,
    git_dir: Option<&Path>,
    id: &ferabido_hash::ObjectId,
) -> Result<Vec<u8>, Error> {
    let name = shared_name(id);
    let mut tried = vec![index.parent().unwrap_or(Path::new(".")).join(&name)];
    if let Some(g) = git_dir {
        tried.push(g.join(&name));
    }
    let mut last = None;
    for p in &tried {
        match std::fs::read(p) {
            Ok(data) => {
                freshen(p);
                return Ok(data);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(Error::SharedIndexOpen {
        path: tried[0].display().to_string(),
        source: last.unwrap_or_else(|| io::Error::from(io::ErrorKind::NotFound)),
    })
}

/// Index files at least this large are memory mapped instead of read.
const MAP_MIN: u64 = 64 << 10;

/// The bytes of an index file: memory mapped when it is large, else read.
enum FileData {
    Mapped(memmap2::Mmap),
    Owned(Vec<u8>),
}

impl FileData {
    fn open(path: &Path) -> io::Result<FileData> {
        let mut file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        if len >= MAP_MIN {
            // SAFETY: the mapping is read-only and private to this process
            // and only lives while the index is parsed. Index files are
            // never changed in place: git and ferabido write `index.lock` and
            // rename it over the index, which leaves this mapping intact.
            // The parser bounds-checks every offset against the length.
            if let Ok(map) = unsafe { memmap2::Mmap::map(&file) } {
                return Ok(FileData::Mapped(map));
            }
        }
        let mut buf = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        file.read_to_end(&mut buf)?;
        Ok(FileData::Owned(buf))
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            FileData::Mapped(m) => m,
            FileData::Owned(v) => v,
        }
    }
}
