// SPDX-License-Identifier: MIT

//! Writing index entries to the work tree and removing them.
//!
//! Nothing is ever written through a symbolic link: leading directories
//! are checked with `lstat` and a non-directory in the way is removed
//! (or reported), and the file itself is created with `O_EXCL` after
//! whatever was at its place has been removed.

use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use ferabido_hash::ObjectId;
use ferabido_index::Entry;

use crate::messages as msg;
use crate::objects::Objects;

/// Content conversion applied to regular files on their way into the work
/// tree (line endings, `ident`, `working-tree-encoding`, filter drivers).
/// [`Identity`] leaves the blob unchanged.
pub trait Filter {
    /// The work tree form of `data`, the blob `id` of the index entry at
    /// `path`.
    fn to_worktree(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Vec<u8>;

    /// [`Filter::to_worktree`] for a checkout that can wait: `None` when
    /// the conversion was delayed (a `process` filter driver with the
    /// `delay` capability); [`Filter::finish_delayed`] delivers it later.
    fn to_worktree_delayable(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Option<Vec<u8>> {
        Some(self.to_worktree(path, id, data))
    }

    /// Hands every delayed path with its work tree content to `ready`;
    /// returns messages (without `error: `) for paths that never came.
    fn finish_delayed(&self, _ready: &mut dyn FnMut(&[u8], Vec<u8>)) -> Vec<String> {
        Vec::new()
    }

    /// Whether the content of `path` reaches the work tree unchanged, so
    /// that a large blob can be streamed to it. The default says no.
    fn passes_unchanged(&self, path: &[u8]) -> bool {
        let _ = path;
        false
    }

    /// The conversion of blob `id` at `path` as a function that can run
    /// on a worker thread, when it needs no external filter driver; `None`
    /// keeps the entry out of a parallel checkout. The default says `None`.
    fn parallel_conversion(
        &self,
        path: &[u8],
        id: &ObjectId,
    ) -> Option<crate::parallel::Conversion> {
        let _ = (path, id);
        None
    }

    /// `checkout.workers` and `checkout.thresholdForParallelism` of the
    /// repository the filter belongs to. The default is a sequential
    /// checkout.
    fn parallel_config(&self) -> crate::parallel::ParallelConfig {
        crate::parallel::ParallelConfig::default()
    }
}

/// The filter that changes nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct Identity;

impl Filter for Identity {
    fn to_worktree(&self, _path: &[u8], _id: &ObjectId, data: Vec<u8>) -> Vec<u8> {
        data
    }

    fn passes_unchanged(&self, _path: &[u8]) -> bool {
        true
    }

    fn parallel_conversion(
        &self,
        _path: &[u8],
        _id: &ObjectId,
    ) -> Option<crate::parallel::Conversion> {
        Some(Box::new(|data| data))
    }
}

/// Failure to write one entry.
#[derive(Debug, thiserror::Error)]
pub enum CheckoutError {
    /// A leading directory is blocked by a file (only without `force`).
    #[error("{}", msg::cannot_create_directory(.path, .error))]
    LeadingDirectory {
        /// The leading directory, as shown.
        path: String,
        /// `strerror` text.
        error: String,
    },
    /// Creating or writing the file failed.
    #[error("{}", msg::unable_to_create_file(.path, .error))]
    CreateFile {
        /// The path, as shown.
        path: String,
        /// `strerror` text.
        error: String,
    },
    /// The file in the way could not be removed.
    #[error("{}", msg::unable_to_unlink_old(.path, .error))]
    UnlinkOld {
        /// The path, as shown.
        path: String,
        /// `strerror` text.
        error: String,
    },
    /// The blob could not be read while it was streamed to the file.
    #[error("{}", msg::unable_to_read_sha1(&.id.to_hex()))]
    ReadBlob {
        /// The blob.
        id: ObjectId,
    },
    /// A checkout worker could not read the blob of `path`.
    #[error("{}", msg::cannot_read_object(&.id.to_hex(), .path))]
    ReadObject {
        /// The blob.
        id: ObjectId,
        /// The path, as shown.
        path: String,
    },
    /// Creating the symbolic link failed.
    #[error("{}", msg::unable_to_create_symlink(.path, .error))]
    CreateSymlink {
        /// The path, as shown.
        path: String,
        /// `strerror` text.
        error: String,
    },
}

/// The error of removing the file at `rel` in the way of a checkout. Git
/// for Windows reports a file another process holds open as "Invalid
/// argument".
pub(crate) fn unlink_old_err(rel: &[u8], e: &io::Error) -> CheckoutError {
    // ERROR_SHARING_VIOLATION
    let error = if cfg!(windows) && e.raw_os_error() == Some(32) {
        "Invalid argument".to_owned()
    } else {
        strerror(e)
    };
    CheckoutError::UnlinkOld {
        path: lossy(rel),
        error,
    }
}

pub(crate) fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        ferabido_fs::path::path_from_bytes(bytes)
    }
}

pub(crate) fn join(root: &Path, rel: &[u8]) -> PathBuf {
    root.join(path_from_bytes(rel))
}

pub(crate) fn lossy(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

/// The text of an I/O error as `strerror` prints it.
pub(crate) fn strerror(e: &io::Error) -> String {
    ferabido_fs::messages::strerror(e)
}

/// How the program ends at once with `fatal: <message>` (see
/// [`set_fatal_handler`]).
static FATAL: std::sync::OnceLock<fn(&str) -> !> = std::sync::OnceLock::new();

/// Sets what ends the program with `fatal: <message>` where git dies in the
/// middle of a checkout (a directory that is too long to create on
/// Windows). Without it the failure is an ordinary [`CheckoutError`].
pub fn set_fatal_handler(die: fn(&str) -> !) {
    let _ = FATAL.set(die);
}

/// Makes every leading directory of `rel` (relative to `root`) a real
/// directory. A file or symbolic link in the way is removed when `force`
/// is set, and reported otherwise.
///
/// # Errors
/// [`CheckoutError::LeadingDirectory`].
pub fn create_leading_dirs(root: &Path, rel: &[u8], force: bool) -> Result<(), CheckoutError> {
    let Some(last) = rel.iter().rposition(|&b| b == b'/') else {
        return Ok(());
    };
    let parent = join(root, &rel[..last]);
    // How much of the directory is known already: all of it for a
    // further file of the same directory, its first components for a
    // file of a directory next to it or below it.
    let known = KNOWN_DIR.with_borrow(|k| match &k.dir {
        Some(dir) if *dir == parent => last,
        Some(dir) => dir.strip_prefix(root).map_or(0, |dir| {
            shared_dirs(dir.as_os_str().as_encoded_bytes(), &rel[..last])
        }),
        None => 0,
    });
    if known == last {
        return Ok(());
    }
    create_leading_dirs_from(root, rel, force, known)?;
    KNOWN_DIR.with_borrow_mut(|k| k.dir = Some(parent));
    Ok(())
}

/// The length of the longest path that is `a` or leads to it and is `b`
/// or leads to it (both are directories, without a trailing slash); 0
/// when they share no leading directory.
fn shared_dirs(a: &[u8], b: &[u8]) -> usize {
    let n = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let ends = |p: &[u8]| n == p.len() || p[n] == b'/';
    if ends(a) && ends(b) {
        n
    } else {
        a[..n].iter().rposition(|&c| c == b'/').unwrap_or(0)
    }
}

/// What a thread remembers between the files it writes.
struct Known {
    /// The directory [`create_leading_dirs`] last found (or made) to be
    /// a real directory with real leading directories.
    dir: Option<PathBuf>,
    /// Whether the file [`write_entry`] last looked for was there.
    replacing: bool,
}

thread_local! {
    /// The directory [`create_leading_dirs`] last found (or made) to be a
    /// real directory with real leading directories: index order puts
    /// the files of a directory together, and git, too, does not look at
    /// the same leading directories again for each of them. Forgotten
    /// whenever this module removes a directory or a file in the way; a
    /// file that cannot be created for a missing or non-directory leading
    /// component is tried once more after the directories are checked.
    ///
    /// With it, whether the last file written replaced one: the files of
    /// a new directory (or of a fresh work tree) are created without a
    /// look at what is there first, which only a failure to create one
    /// brings back.
    static KNOWN_DIR: std::cell::RefCell<Known> = const {
        std::cell::RefCell::new(Known { dir: None, replacing: false })
    };
}

/// Forgets the directory [`create_leading_dirs`] knows to be there.
fn forget_known_dir() {
    KNOWN_DIR.with_borrow_mut(|k| k.dir = None);
}

/// Opens `full` (the file of `rel` below `root`) with `opts`; when that
/// fails for a leading directory that is not (or no longer) there, the
/// leading directories are made afresh and it is tried once more.
fn open_new(root: &Path, rel: &[u8], full: &Path, opts: &fs::OpenOptions) -> io::Result<File> {
    match opts.open(full) {
        Err(e)
            if e.kind() == io::ErrorKind::NotFound || e.kind() == io::ErrorKind::NotADirectory =>
        {
            forget_known_dir();
            if create_leading_dirs_uncached(root, rel, true).is_err() {
                return Err(e);
            }
            opts.open(full)
        }
        r => r,
    }
}

fn create_leading_dirs_uncached(root: &Path, rel: &[u8], force: bool) -> Result<(), CheckoutError> {
    create_leading_dirs_from(root, rel, force, 0)
}

/// [`create_leading_dirs_uncached`] without a look at the directories
/// within the first `known` bytes of `rel` (a path of whole components,
/// known to be real directories).
fn create_leading_dirs_from(
    root: &Path,
    rel: &[u8],
    force: bool,
    known: usize,
) -> Result<(), CheckoutError> {
    for (i, &b) in rel.iter().enumerate() {
        if b != b'/' || (known > 0 && i <= known) {
            continue;
        }
        let dir = &rel[..i];
        let full = join(root, dir);
        let fail = |e: &io::Error| CheckoutError::LeadingDirectory {
            path: lossy(dir),
            error: strerror(e),
        };
        match fs::symlink_metadata(&full) {
            Ok(m) if m.is_dir() => continue,
            Ok(_) => {
                if !force {
                    return Err(CheckoutError::LeadingDirectory {
                        path: lossy(dir),
                        error: "File exists".into(),
                    });
                }
                forget_known_dir();
                ferabido_fs::remove_file(&full).map_err(|e| fail(&e))?;
            }
            Err(_) => {}
        }
        if let Err(e) = ferabido_fs::longpath::check(ferabido_fs::longpath::Call::Mkdir, &full) {
            // Git for Windows dies here instead of going on with the
            // other files.
            if let Some(die) = FATAL.get() {
                die(&msg::cannot_create_directory(&lossy(dir), &strerror(&e)));
            }
            return Err(fail(&e));
        }
        fs::create_dir(&full).map_err(|e| fail(&e))?;
    }
    Ok(())
}

/// Removes whatever is at `full` (a file, symbolic link or directory tree).
pub(crate) fn remove_any(full: &Path, rel: &[u8]) -> io::Result<()> {
    remove_found(full, rel).map(|_| ())
}

/// [`remove_any`]; whether something was there.
fn remove_found(full: &Path, rel: &[u8]) -> io::Result<bool> {
    // Mostly a file is there, or nothing: unlink it right away, as git
    // does, and look closer only when that fails.
    let unlinked = match ferabido_fs::remove_file_asking(full, || rel.to_vec()) {
        Ok(()) => return Ok(true),
        // Nothing there; a leading directory that is not one is dealt
        // with when the file is created.
        Err(e)
            if e.kind() == io::ErrorKind::NotFound || e.kind() == io::ErrorKind::NotADirectory =>
        {
            return Ok(false);
        }
        Err(e) => e,
    };
    match fs::symlink_metadata(full) {
        Ok(m) if m.is_dir() => {
            forget_known_dir();
            fs::remove_dir_all(full).map(|()| true)
        }
        Ok(_) => Err(unlinked),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Writes `entry` to `rel` below `root` (`rel` is the entry's path, or the
/// path with a `--prefix`): leading directories are created (replacing
/// files in the way), whatever is at `rel` is removed, and the file,
/// symbolic link (a regular file holding the target when `symlinks` is
/// false) or, for a gitlink, an empty directory is created. `data` is the
/// content (already filtered) or the link target.
///
/// Returns the `lstat` data of the new file; `None` for a gitlink.
///
/// # Errors
/// When a directory, file or link cannot be created.
pub fn write_entry(
    root: &Path,
    rel: &[u8],
    entry: &Entry,
    data: &[u8],
    symlinks: bool,
) -> Result<Option<Metadata>, CheckoutError> {
    write_entry_found(root, rel, entry, data, symlinks).map(|(meta, _)| meta)
}

/// [`write_entry`]; also whether something (a file, link or directory)
/// was at `rel` before and had to make way, which tells an initial
/// checkout into an empty work tree that another entry wrote the same
/// file (a collision) without a look at the path first.
///
/// # Errors
/// When a directory, file or link cannot be created.
pub fn write_entry_found(
    root: &Path,
    rel: &[u8],
    entry: &Entry,
    data: &[u8],
    symlinks: bool,
) -> Result<(Option<Metadata>, bool), CheckoutError> {
    create_leading_dirs(root, rel, true)?;
    let full = join(root, rel);
    let create_err = |e: &io::Error| CheckoutError::CreateFile {
        path: lossy(rel),
        error: strerror(e),
    };
    // Windows without `core.longpaths`: the file cannot be created.
    ferabido_fs::longpath::check(ferabido_fs::longpath::Call::Open, &full)
        .map_err(|e| create_err(&e))?;
    if entry.mode.is_gitlink() {
        let found = match fs::symlink_metadata(&full) {
            Ok(m) if m.is_dir() => true,
            Ok(_) => {
                ferabido_fs::remove_file(&full).map_err(|e| create_err(&e))?;
                fs::create_dir(&full).map_err(|e| create_err(&e))?;
                true
            }
            Err(_) => {
                fs::create_dir(&full).map_err(|e| create_err(&e))?;
                false
            }
        };
        return Ok((None, found));
    }
    let found;
    if entry.mode.is_symlink() && symlinks {
        found = remove_found(&full, rel).map_err(|e| unlink_old_err(rel, &e))?;
        let target = path_from_bytes(data);
        let res = make_symlink(&target, &full);
        res.map_err(|e| CheckoutError::CreateSymlink {
            path: lossy(rel),
            error: strerror(&e),
        })?;
    } else {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let exec = entry.mode.0 & 0o111 != 0 && entry.mode.is_file();
            opts.mode(if exec { 0o777 } else { 0o666 });
        }
        // Whatever is at the path is removed first. When the file before
        // this one was not there (a fresh work tree, a new directory),
        // this one is created right away instead, which fails when
        // something is there after all (`O_EXCL`, a symbolic link
        // included): one system call for a new file, as before for one
        // that replaces another.
        let created = if KNOWN_DIR.with_borrow(|k| k.replacing) {
            None
        } else {
            opts.open(&full).ok()
        };
        let mut f = match created {
            Some(f) => {
                found = false;
                f
            }
            None => {
                found = remove_found(&full, rel).map_err(|e| unlink_old_err(rel, &e))?;
                KNOWN_DIR.with_borrow_mut(|k| k.replacing = found);
                open_new(root, rel, &full, &opts).map_err(|e| create_err(&e))?
            }
        };
        f.write_all(data).map_err(|e| create_err(&e))?;
        // The new file's data, as git takes it: from the descriptor.
        let meta = f.metadata();
        drop(f);
        ferabido_fs::hide_if_dot_file(&full, rel);
        #[cfg(unix)]
        return meta.map(|m| (Some(m), found)).map_err(|e| create_err(&e));
        #[cfg(not(unix))]
        let _ = meta;
    }
    fs::symlink_metadata(&full)
        .map(|m| (Some(m), found))
        .map_err(|e| create_err(&e))
}

/// Writes a regular file entry whose content is a large blob read from
/// the object database as a stream (never held in memory), when that is
/// possible: `entry` is a regular file, `filter` leaves `path` unchanged
/// and the blob is above `core.bigFileThreshold`. `None` otherwise; the
/// caller then reads the blob and uses [`write_entry`]. `rel` is where
/// the file goes below `root` (the path, or the path with a prefix).
pub fn stream_entry(
    odb: &dyn Objects,
    filter: &dyn Filter,
    root: &Path,
    rel: &[u8],
    entry: &Entry,
) -> Option<Result<Metadata, CheckoutError>> {
    let mut reader = big_blob_stream(odb, filter, entry)?;
    Some(write_file_from(root, rel, entry, &mut reader))
}

/// The stream [`stream_entry`] writes `entry` from, if it streams it.
pub fn big_blob_stream(
    odb: &dyn Objects,
    filter: &dyn Filter,
    entry: &Entry,
) -> Option<Box<dyn std::io::Read + Send>> {
    if !entry.mode.is_file() || !filter.passes_unchanged(entry.path()) {
        return None;
    }
    odb.stream_big_blob(&entry.id)
}

/// [`write_entry`] for a regular file whose content comes from `reader`
/// (a stream from [`big_blob_stream`], say).
pub fn write_file_from(
    root: &Path,
    rel: &[u8],
    entry: &Entry,
    reader: &mut dyn Read,
) -> Result<Metadata, CheckoutError> {
    create_leading_dirs(root, rel, true)?;
    let full = join(root, rel);
    let create_err = |e: &io::Error| CheckoutError::CreateFile {
        path: lossy(rel),
        error: strerror(e),
    };
    remove_any(&full, rel).map_err(|e| unlink_old_err(rel, &e))?;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(if entry.mode.0 & 0o111 != 0 {
            0o777
        } else {
            0o666
        });
    }
    let mut f = open_new(root, rel, &full, &opts).map_err(|e| create_err(&e))?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                drop(f);
                let _ = fs::remove_file(&full);
                return Err(CheckoutError::ReadBlob { id: entry.id });
            }
        };
        f.write_all(&buf[..n]).map_err(|e| create_err(&e))?;
    }
    drop(f);
    ferabido_fs::hide_if_dot_file(&full, rel);
    fs::symlink_metadata(&full).map_err(|e| create_err(&e))
}

fn make_symlink(target: &Path, link: &Path) -> io::Result<()> {
    ferabido_fs::symlink(target, link)
}

/// Removes the work tree file of a deleted index entry at `rel` and then
/// every leading directory that became empty. A gitlink's directory is only
/// removed when empty. A path beyond a symbolic link is left alone. A
/// directory that stays (a populated submodule, a directory where a file
/// was) is reported to `sink` as a warning.
///
/// # Errors
/// When an existing file cannot be removed.
pub fn remove_entry(
    root: &Path,
    rel: &[u8],
    gitlink: bool,
    sink: &ferabido_progress::callback::Sink,
) -> io::Result<()> {
    if beyond_non_dir(root, rel) {
        return Ok(());
    }
    remove_file_only(root, rel, gitlink, sink)?;
    remove_empty_parents(root, rel);
    Ok(())
}

/// [`remove_entry`] without the check of the leading directories and
/// without removing the ones that become empty.
fn remove_file_only(
    root: &Path,
    rel: &[u8],
    gitlink: bool,
    sink: &ferabido_progress::callback::Sink,
) -> io::Result<()> {
    let full = join(root, rel);
    match fs::symlink_metadata(&full) {
        Ok(m) if m.is_dir() => {
            // A populated submodule stays; git warns about it.
            if gitlink {
                forget_known_dir();
                if let Err(e) = ferabido_fs::remove_dir_asking(&full, || rel.to_vec()) {
                    sink.warning(&crate::messages::unable_to_rmdir(
                        &String::from_utf8_lossy(rel),
                        &strerror(&e),
                    ));
                }
            } else if let Err(e) = ferabido_fs::remove_file_asking(&full, || rel.to_vec()) {
                // A directory where a file was stays (and keeps whatever is
                // in it); git only warns.
                sink.warning(&crate::messages::unable_to_unlink(
                    &String::from_utf8_lossy(rel),
                    &strerror(&e),
                ));
            }
        }
        Ok(_) => ferabido_fs::remove_file_asking(&full, || rel.to_vec())?,
        Err(_) => {}
    }
    Ok(())
}

/// [`remove_entry`] for many paths in index order, as git does it: the
/// leading directories found to be real are not looked at again for the
/// next path in them, and the directories that become empty are removed
/// once the paths move on to another directory (and at [`Remover::finish`])
/// instead of after every file.
pub(crate) struct Remover<'a> {
    root: &'a Path,
    /// A directory (relative, no trailing slash) whose leading components,
    /// and itself, are known to be real directories.
    known: Option<Vec<u8>>,
    /// The directory of the last removed file, to be pruned.
    pending: Option<Vec<u8>>,
}

impl<'a> Remover<'a> {
    pub(crate) fn new(root: &'a Path) -> Remover<'a> {
        Remover {
            root,
            known: None,
            pending: None,
        }
    }

    /// Removes the file of `rel` like [`remove_entry`].
    pub(crate) fn remove(
        &mut self,
        rel: &[u8],
        gitlink: bool,
        sink: &ferabido_progress::callback::Sink,
    ) -> io::Result<()> {
        let dir = rel
            .iter()
            .rposition(|&b| b == b'/')
            .map_or(&rel[..0], |i| &rel[..i]);
        if self.pending.as_deref().is_some_and(|p| p != dir) {
            self.prune();
        }
        let known = dir.is_empty()
            || self.known.as_deref().is_some_and(|k| {
                k.starts_with(dir) && (k.len() == dir.len() || k[dir.len()] == b'/')
            });
        if !known {
            if beyond_non_dir(self.root, rel) {
                return Ok(());
            }
            self.known = Some(dir.to_vec());
        }
        let res = remove_file_only(self.root, rel, gitlink, sink);
        if !dir.is_empty() {
            self.pending = Some(dir.to_vec());
        }
        res
    }

    /// Removes the directories left empty by the last paths.
    pub(crate) fn finish(mut self) {
        self.prune();
    }

    fn prune(&mut self) {
        let Some(dir) = self.pending.take() else {
            return;
        };
        let first = join(self.root, &dir);
        if ferabido_fs::cwd::is_startup_dir(&first)
            || ferabido_fs::remove_dir_asking(&first, || dir.clone()).is_err()
        {
            return;
        }
        // Directories went: nothing is known about them any more.
        self.known = None;
        forget_known_dir();
        remove_empty_parents(self.root, &dir);
    }
}

/// `rmdir` the leading directories of `rel`, deepest first, until one is
/// not empty or is the directory the command was started in.
pub fn remove_empty_parents(root: &Path, rel: &[u8]) {
    forget_known_dir();
    let mut end = rel.len();
    while let Some(slash) = rel[..end].iter().rposition(|&b| b == b'/') {
        let dir = join(root, &rel[..slash]);
        if ferabido_fs::cwd::is_startup_dir(&dir)
            || ferabido_fs::remove_dir_asking(&dir, || rel[..slash].to_vec()).is_err()
        {
            break;
        }
        end = slash;
    }
}

/// Whether a leading directory of `rel` is missing or not a real directory.
pub(crate) fn beyond_non_dir(root: &Path, rel: &[u8]) -> bool {
    rel.iter().enumerate().any(|(i, &b)| {
        b == b'/' && !fs::symlink_metadata(join(root, &rel[..i])).is_ok_and(|m| m.is_dir())
    })
}
