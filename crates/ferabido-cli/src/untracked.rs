// SPDX-License-Identifier: MIT
//! The untracked and ignored part of the work tree, shared by
//! `ls-files -o/-i`, `status` (untracked files, `--ignored`) and `clean`.
//!
//! [`Walker::walk`] visits the directories that hold tracked files and
//! returns the untracked paths it finds there as [`Node`]s: files, nested
//! repositories and untracked directories. An untracked directory is
//! scanned as a whole ([`Scan`]), so that each command can decide from the
//! summary whether to show it as one `dir/` entry or to list what is inside.
//! The rules of each command are in the functions at the end; they follow
//! git-ls-files(1), git-status(1), git-clean(1) and gitignore(5) and were
//! checked against the `git` binary (differential tests in `tests/`).
//!
//! A directory is only shown as a whole when the pathspec selects the
//! directory itself; otherwise the walk goes on inside it as if it held
//! tracked files.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ferabido_index::{Index, NameHash};
use ferabido_pathspec::{DirInterest, Pathspec};
use ferabido_worktree::ignore::Excludes;

use crate::messages::clean as msg;

/// What an untracked path is.
#[derive(Debug)]
pub(crate) enum Kind {
    /// A file, a symbolic link or anything else that is not a directory.
    File,
    /// A directory with a `.git` that makes it a repository of its own.
    Repo,
    /// A directory; `None` when it was not scanned (an excluded directory
    /// whose contents nobody asked for).
    Dir(Option<Scan>),
}

/// An untracked path.
#[derive(Debug)]
pub(crate) struct Node {
    /// Relative to the top of the work tree, without trailing slash.
    pub path: Vec<u8>,
    /// Excluded, by a pattern for the path itself or for a leading
    /// directory.
    pub excluded: bool,
    /// A directory where the index has a file: shown only by the listings
    /// that name files one by one.
    pub shadowing: bool,
    pub kind: Kind,
}

impl Node {
    /// The path with a trailing slash for directories and repositories.
    pub fn shown(&self) -> Vec<u8> {
        let mut p = self.path.clone();
        if !matches!(self.kind, Kind::File) {
            p.push(b'/');
        }
        p
    }
}

/// The contents of an untracked directory and what they amount to.
#[derive(Debug, Default)]
pub(crate) struct Scan {
    pub children: Vec<Node>,
    /// Somewhere below is a file or repository that is not excluded.
    pub untracked: bool,
    /// Like `untracked`, but an empty directory that is not excluded also
    /// counts (and so does this directory when it is empty).
    pub untracked_or_empty: bool,
    /// Somewhere below is an excluded path.
    pub has_excluded: bool,
    /// Somewhere below is a file or repository, excluded or not.
    pub has_files: bool,
}

impl Scan {
    fn summarise(&mut self) {
        self.untracked = false;
        self.untracked_or_empty = self.children.is_empty();
        self.has_excluded = false;
        self.has_files = false;
        for c in &self.children {
            self.has_excluded |= c.excluded;
            match &c.kind {
                Kind::File | Kind::Repo => {
                    self.has_files = true;
                    if !c.excluded {
                        self.untracked = true;
                        self.untracked_or_empty = true;
                    }
                }
                Kind::Dir(Some(s)) => {
                    self.has_files |= s.has_files;
                    self.has_excluded |= s.has_excluded;
                    if !c.excluded {
                        self.untracked |= s.untracked;
                        self.untracked_or_empty |= s.untracked_or_empty;
                    }
                }
                Kind::Dir(None) => {}
            }
        }
    }
}

pub(crate) fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    if rel.is_empty() {
        return root.to_path_buf();
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        root.join(std::ffi::OsStr::from_bytes(rel))
    }
    #[cfg(not(unix))]
    {
        root.join(ferabido_fs::path::path_from_bytes(rel))
    }
}

/// Whether the directory `dir` is a repository of its own: its `.git` is a
/// repository directory, a `gitdir:` file pointing to one, or a file that
/// cannot be read (better kept than removed).
pub(crate) fn is_nested_repo(dir: &Path) -> bool {
    let dot_git = dir.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
        return false;
    };
    let ov = ferabido_repo::layout::LayoutOverrides::default();
    if meta.is_dir() {
        return ferabido_repo::layout::is_git_directory(&dot_git, dir, &ov)
            && !crate::repo::is_main_git_dir(&dot_git);
    }
    if !meta.is_file() {
        return false;
    }
    match ferabido_repo::layout::read_gitfile(&dot_git, dir, &ov) {
        Ok(_) => true,
        Err(ferabido_repo::GitfileError::Read) => std::fs::File::open(&dot_git).is_err(),
        Err(_) => false,
    }
}

/// Per-directory exclude files (`name`, usually `.gitignore`) that are
/// marked skip-worktree in the index are read from the index, not from the
/// work tree.
pub(crate) fn use_skip_worktree_ignores(
    repo: &crate::repository::Repo,
    index: &Index,
    name: &[u8],
    ex: &mut Excludes,
) {
    for e in index.entries() {
        if !e.flags.skip_worktree || e.stage().is_conflict() {
            continue;
        }
        let path = e.path();
        let (dir, base) = match path.iter().rposition(|&b| b == b'/') {
            Some(i) => (&path[..=i], &path[i + 1..]),
            None => (&path[..0], path),
        };
        if name != base {
            continue;
        }
        if let Some(ferabido_object::Object::Blob(b)) = repo.read_object(&e.id) {
            ex.set_per_directory_contents(dir.to_vec(), b.data);
        }
    }
}

/// The entries of a directory, sorted by name, without `.git`.
#[derive(Default)]
struct Listing {
    /// All names, one after the other.
    names: Vec<u8>,
    /// Start and end of each name in `names`, and whether it is a
    /// directory (symbolic links are not followed).
    items: Vec<(usize, usize, bool)>,
}

impl Listing {
    fn iter(&self) -> impl Iterator<Item = (&[u8], bool)> {
        self.items
            .iter()
            .map(|&(start, end, is_dir)| (&self.names[start..end], is_dir))
    }
}

/// The entries of the directory `dir`.
fn read_sorted(dir: &Path) -> std::io::Result<Listing> {
    let mut out = Listing::default();
    ferabido_fs::longpath::check(ferabido_fs::longpath::Call::ReadDir, dir)?;
    ferabido_fs::path::check_win32_name(dir)?;
    let precompose = crate::index_config::precompose();
    let mut add = |name: &[u8], is_dir: bool| {
        let name = if precompose.enabled() {
            ferabido_worktree::precompose::to_nfc(name)
        } else {
            std::borrow::Cow::Borrowed(name)
        };
        if *name == *b".git" {
            return;
        }
        let start = out.names.len();
        out.names.extend_from_slice(&name);
        out.items.push((start, out.names.len(), is_dir));
    };
    #[cfg(target_os = "linux")]
    each_entry(dir, &mut add)?;
    #[cfg(not(target_os = "linux"))]
    for e in std::fs::read_dir(dir)?.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        add(&ferabido_fs::path::bytes_of_os(&e.file_name()), ft.is_dir());
    }
    let names = &out.names;
    out.items
        .sort_unstable_by(|a, b| names[a.0..a.1].cmp(&names[b.0..b.1]));
    Ok(out)
}

/// Calls `f` with the name of each entry of `dir` (but `.` and `..`)
/// and whether it is a directory (symbolic links are not followed),
/// read with `getdents64` into a buffer on the stack: `std::fs::read_dir`
/// allocates each name and, on every thread that reads a directory, a
/// heap of the C library for its buffer (the walk reads directories on
/// several threads). An entry whose type cannot be found is left out.
#[cfg(target_os = "linux")]
fn each_entry(dir: &Path, f: &mut dyn FnMut(&[u8], bool)) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(dir)?;
    let fd = file.as_raw_fd();
    let mut buf = [0u8; 16 * 1024];
    loop {
        // SAFETY: `buf` is writable for its length; the kernel fills it
        // with whole `linux_dirent64` records.
        let n = unsafe { libc::syscall(libc::SYS_getdents64, fd, buf.as_mut_ptr(), buf.len()) };
        let Ok(n) = usize::try_from(n) else {
            return Err(std::io::Error::last_os_error());
        };
        if n == 0 {
            return Ok(());
        }
        let mut off = 0;
        while off + 19 < n {
            // A record: inode (8 bytes), offset (8), length (2), type
            // (1), then the NUL-terminated name.
            let len = usize::from(u16::from_ne_bytes([buf[off + 16], buf[off + 17]]));
            if len == 0 || off + len > n {
                return Ok(());
            }
            let kind = buf[off + 18];
            let rest = &buf[off + 19..off + len];
            let name = &rest[..rest.iter().position(|&b| b == 0).unwrap_or(rest.len())];
            off += len;
            if name == b"." || name == b".." {
                continue;
            }
            let is_dir = match kind {
                libc::DT_UNKNOWN => {
                    let Ok(c) = std::ffi::CString::new(name) else {
                        continue;
                    };
                    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
                    // SAFETY: `c` is NUL-terminated and `st` is writable
                    // for one `stat`, initialised when fstatat succeeds.
                    if unsafe {
                        libc::fstatat(fd, c.as_ptr(), st.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW)
                    } != 0
                    {
                        continue;
                    }
                    // SAFETY: see above.
                    let mode = unsafe { st.assume_init() }.st_mode;
                    mode & libc::S_IFMT == libc::S_IFDIR
                }
                k => k == libc::DT_DIR,
            };
            f(name, is_dir);
        }
    }
}

/// The fewest directories worth a thread of their own in [`prefetch`].
const PREFETCH_PER_THREAD: usize = 64;

/// Reads the directories that hold tracked files (all of which the walk
/// visits when no pathspec limits it) with several threads, keyed by their
/// path as [`Walker::walk_dir`] gets it (empty or ending in `/`); `None`
/// for a directory that could not be read.
fn prefetch(root: &Path, index: &Index) -> HashMap<Vec<u8>, Option<Listing>> {
    let mut seen: HashSet<&[u8]> = HashSet::new();
    let mut dirs: Vec<&[u8]> = vec![b""];
    let mut last: &[u8] = b"";
    for e in index.entries() {
        let p = e.path();
        let Some(slash) = p.iter().rposition(|&b| b == b'/') else {
            continue;
        };
        let dir = &p[..=slash];
        if dir == last {
            continue;
        }
        last = dir;
        for (i, &b) in dir.iter().enumerate() {
            if b == b'/' && seen.insert(&dir[..=i]) {
                dirs.push(&dir[..=i]);
            }
        }
    }
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get().min(20))
        .min(dirs.len() / PREFETCH_PER_THREAD);
    if threads < 2 {
        return HashMap::new();
    }
    let next = AtomicUsize::new(0);
    let read = || {
        let mut got = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(dir) = dirs.get(i) else { break };
            got.push((dir.to_vec(), read_sorted(&os_path(root, dir)).ok()));
        }
        got
    };
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads).map(|_| s.spawn(read)).collect();
        let mut map = HashMap::with_capacity(dirs.len());
        for h in handles {
            match h.join() {
                Ok(got) => map.extend(got),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        map
    })
}

/// What a walk read, for the trace2 data of its `read_directory` region.
static VISITED_DIRS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static VISITED_PATHS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn note_visited(paths: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    VISITED_DIRS.fetch_add(1, Relaxed);
    VISITED_PATHS.fetch_add(paths as u64, Relaxed);
}

/// The work tree walk.
pub(crate) struct Walker<'a> {
    pub root: &'a Path,
    pub index: &'a Index,
    pub excludes: Option<&'a mut Excludes>,
    pub pathspec: Option<&'a Pathspec>,
    /// Also scan excluded directories (for commands that show ignored
    /// paths one by one or need to know whether they hold files).
    pub scan_excluded: bool,
    /// `core.ignoreCase`: a file is tracked when the index has its path in
    /// any case, and a directory holds tracked files when the index has
    /// entries below a directory of that name in any case.
    pub ignore_case: bool,
    /// With `core.ignoreCase`, a leading directory of the pathspec typed in
    /// another case than the file system spells it is walked as typed.
    /// `status` and `clean` still look tracked paths up in any case there;
    /// `ls-files` compares the typed spelling with the index as it is.
    pub typed_folds: bool,
    /// Report the walk as a trace2 `read_directory` region with its data
    /// (off for `status`, which reports the region itself).
    pub trace: bool,
}

/// Whether a directory the walk entered is excluded, itself or through
/// a leading directory: worked out only when an untracked path below
/// needs it. A clean work tree then matches no directory against the
/// exclude patterns (on git.git 225 directories against some 250
/// patterns, a tenth of the walk's time).
struct DirExcluded<'p> {
    /// The directory, without a trailing slash (empty: the top).
    path: &'p [u8],
    /// The directory it is in.
    up: Option<&'p DirExcluded<'p>>,
    value: std::cell::Cell<Option<bool>>,
}

impl<'p> DirExcluded<'p> {
    fn known(value: bool) -> DirExcluded<'static> {
        DirExcluded {
            path: b"",
            up: None,
            value: std::cell::Cell::new(Some(value)),
        }
    }

    fn below(path: &'p [u8], up: &'p DirExcluded<'p>) -> DirExcluded<'p> {
        DirExcluded {
            path,
            up: Some(up),
            value: std::cell::Cell::new(None),
        }
    }
}

impl Walker<'_> {
    /// The value of `dir` (see [`DirExcluded`]), computed once.
    fn dir_excluded(&mut self, dir: &DirExcluded<'_>) -> bool {
        if let Some(v) = dir.value.get() {
            return v;
        }
        let v = dir.up.is_some_and(|up| self.dir_excluded(up)) || self.excluded(dir.path, true);
        dir.value.set(Some(v));
        v
    }

    fn excluded(&mut self, path: &[u8], is_dir: bool) -> bool {
        match self.excludes.as_deref_mut() {
            Some(ex) => ex.is_excluded(path, is_dir),
            None => false,
        }
    }

    fn selects(&self, path: &[u8]) -> bool {
        self.pathspec.is_none_or(|ps| ps.match_path(path).is_some())
    }

    fn selects_dir(&self, path: &[u8]) -> bool {
        let mut d = path.to_vec();
        d.push(b'/');
        self.selects(&d)
    }

    fn interest(&self, path: &[u8]) -> DirInterest {
        self.pathspec
            .map_or(DirInterest::All, |ps| ps.dir_interest(path))
    }

    /// Walks the whole work tree; the untracked paths found in directories
    /// that hold tracked files (or that the pathspec does not select as a
    /// whole), in walk order.
    pub fn walk(&mut self) -> Vec<Node> {
        let _region = self
            .trace
            .then(|| ferabido_trace::trace2::region("dir", "read_directory", true));
        VISITED_DIRS.store(0, std::sync::atomic::Ordering::Relaxed);
        VISITED_PATHS.store(0, std::sync::atomic::Ordering::Relaxed);
        let mut out = Vec::new();
        let mut listings = if self.pathspec.is_none() {
            prefetch(self.root, self.index)
        } else {
            HashMap::new()
        };
        let names = self.ignore_case.then(|| NameHash::new(self.index));
        self.walk_dir(
            b"",
            &DirExcluded::known(false),
            &mut listings,
            names.as_ref(),
            &mut out,
        );
        if names.is_some() && self.pathspec.is_some() {
            self.walk_typed_directories(&mut listings, names.as_ref(), &mut out);
        }
        if !self.trace {
            return out;
        }
        use std::sync::atomic::Ordering::Relaxed;
        ferabido_trace::trace2::data("read_directory", "path", "", true);
        ferabido_trace::trace2::data(
            "read_directory",
            "directories-visited",
            &VISITED_DIRS.load(Relaxed).to_string(),
            true,
        );
        ferabido_trace::trace2::data(
            "read_directory",
            "paths-visited",
            &VISITED_PATHS.load(Relaxed).to_string(),
            true,
        );
        out
    }

    fn walk_dir(
        &mut self,
        dir: &[u8],
        here: &DirExcluded<'_>,
        listings: &mut HashMap<Vec<u8>, Option<Listing>>,
        names: Option<&NameHash>,
        out: &mut Vec<Node>,
    ) {
        let listing = match listings.remove(dir) {
            Some(l) => l,
            None => read_sorted(&os_path(self.root, dir)).ok(),
        };
        let Some(entries) = listing else {
            return;
        };
        note_visited(entries.iter().count());
        // The index entries below `dir`.
        let tracked = &self.index.entries()[self.index.dir_range(dir)];
        fn below<'e>(e: &'e ferabido_index::Entry, dir: &[u8]) -> &'e [u8] {
            &e.path()[dir.len()..]
        }
        let mut cursor = 0;
        for (name, is_dir) in entries.iter() {
            if !is_dir {
                // Both are sorted: look from the previous position on.
                cursor += tracked[cursor..].partition_point(|e| below(e, dir) < name);
                if tracked.get(cursor).is_some_and(|e| below(e, dir) == name) {
                    continue;
                }
            }
            let mut path = Vec::with_capacity(dir.len() + name.len() + 1);
            path.extend_from_slice(dir);
            path.extend_from_slice(name);
            if !is_dir {
                if names.is_some_and(|n| n.has_file(&path)) {
                    // Tracked under another spelling.
                    continue;
                }
                if !self.selects(&path) {
                    continue;
                }
                let excluded = self.dir_excluded(here) || self.excluded(&path, false);
                out.push(Node {
                    excluded,
                    path,
                    shadowing: false,
                    kind: Kind::File,
                });
                continue;
            }
            self.dir_entry(path, here, listings, names, out);
        }
    }

    /// A directory found while walking: walks into it, or records it as
    /// an untracked directory or repository.
    fn dir_entry(
        &mut self,
        path: Vec<u8>,
        parent: &DirExcluded<'_>,
        listings: &mut HashMap<Vec<u8>, Option<Listing>>,
        names: Option<&NameHash>,
        out: &mut Vec<Node>,
    ) {
        let at_path = self.index.entries_for_path(&path);
        if at_path.iter().any(|e| e.mode.is_gitlink()) {
            return;
        }
        let shadowing = !at_path.is_empty();
        if self.interest(&path) == DirInterest::None {
            return;
        }
        let me = DirExcluded::below(&path, parent);
        let tracked_below = !self.index.dir_range(&path).is_empty()
            || names.is_some_and(|n| n.dir(&path).is_some());
        if !tracked_below && is_nested_repo(&os_path(self.root, &path)) {
            if self.selects_dir(&path) {
                let excluded = self.dir_excluded(&me);
                out.push(Node {
                    path,
                    excluded,
                    shadowing,
                    kind: Kind::Repo,
                });
            }
            return;
        }
        if tracked_below || (!shadowing && !self.selects_dir(&path)) {
            let mut dir = Vec::with_capacity(path.len() + 1);
            dir.extend_from_slice(&path);
            dir.push(b'/');
            self.walk_dir(&dir, &me, listings, names, out);
            return;
        }
        let excluded = self.dir_excluded(&me);
        let scan = (!excluded || self.scan_excluded).then(|| self.scan(&path, excluded));
        out.push(Node {
            path,
            excluded,
            shadowing,
            kind: Kind::Dir(scan),
        });
    }

    /// The leading directories (ending in `/`) of the literal part of the
    /// pathspec that the file system spells in another case than typed:
    /// git starts its walk at the literal prefix as typed, so the regular
    /// walk does not get there.
    fn typed_directories(&self) -> Vec<Vec<u8>> {
        let Some(ps) = self.pathspec else {
            return Vec::new();
        };
        let mut dirs: Vec<Vec<u8>> = Vec::new();
        for it in ps.items() {
            if it.is_exclude() {
                continue;
            }
            let literal = &it.pattern()[..it.nowildcard_len().min(it.pattern().len())];
            let Some(slash) = literal.iter().rposition(|&b| b == b'/') else {
                continue;
            };
            let dir = &literal[..=slash];
            // Listings never show `.git`, which is no spelling to look for.
            if dir.split(|&b| b == b'/').any(|c| c == b".git") {
                continue;
            }
            if !dirs.iter().any(|d| d == dir) && !self.spelled_as_on_disk(dir) {
                dirs.push(dir.to_vec());
            }
        }
        dirs
    }

    /// Whether every component of `dir` (ending in `/`) is a name its
    /// parent directory lists.
    fn spelled_as_on_disk(&self, dir: &[u8]) -> bool {
        let mut at = 0;
        while let Some(len) = dir[at..].iter().position(|&b| b == b'/') {
            let name = &dir[at..at + len];
            let Ok(listing) = read_sorted(&os_path(self.root, &dir[..at])) else {
                return true;
            };
            if !listing.iter().any(|(n, _)| n == name) {
                return false;
            }
            at += len + 1;
        }
        true
    }

    fn walk_typed_directories(
        &mut self,
        listings: &mut HashMap<Vec<u8>, Option<Listing>>,
        names: Option<&NameHash>,
        out: &mut Vec<Node>,
    ) {
        let dirs = self.typed_directories();
        if dirs.is_empty() {
            return;
        }
        let names = names.filter(|_| self.typed_folds);
        for dir in dirs {
            let path = dir[..dir.len() - 1].to_vec();
            // Whether a pattern covers a leading directory is known for
            // the directories above; the walk itself starts here.
            let mut above = false;
            for (i, _) in path.iter().enumerate().filter(|(_, b)| **b == b'/') {
                above = above || self.excluded(&path[..i], true);
            }
            self.dir_entry(path, &DirExcluded::known(above), listings, names, out);
        }
        out.sort_by_key(Node::shown);
    }

    /// Scans the untracked directory `dir` (no trailing slash).
    fn scan(&mut self, dir: &[u8], excluded: bool) -> Scan {
        let mut scan = Scan::default();
        let entries = match read_sorted(&os_path(self.root, dir)) {
            Ok(e) => e,
            Err(e) => {
                let mut shown = String::from_utf8_lossy(dir).into_owned();
                shown.push('/');
                eprintln!(
                    "warning: {}",
                    msg::could_not_open_dir(&shown, &crate::global::strerror(&e))
                );
                Listing::default()
            }
        };
        note_visited(entries.iter().count());
        for (name, is_dir) in entries.iter() {
            let mut path = dir.to_vec();
            path.push(b'/');
            path.extend_from_slice(name);
            let child_excluded = excluded || self.excluded(&path, is_dir);
            let kind = if !is_dir {
                Kind::File
            } else if is_nested_repo(&os_path(self.root, &path)) {
                Kind::Repo
            } else if !child_excluded || self.scan_excluded {
                Kind::Dir(Some(self.scan(&path, child_excluded)))
            } else {
                Kind::Dir(None)
            };
            scan.children.push(Node {
                path,
                excluded: child_excluded,
                shadowing: false,
                kind,
            });
        }
        scan.summarise();
        scan
    }
}

/// Sorts paths the way git lists them (byte order of the whole path, a
/// directory with its trailing slash).
pub(crate) fn sort_paths(paths: &mut Vec<Vec<u8>>) {
    paths.sort();
    paths.dedup();
}

// ---------------------------------------------------------------------
// ls-files -o [-i] [--directory] [--no-empty-directory]

/// What `ls-files --others` shows; `ignored` selects the excluded paths
/// (`-i`) instead of the others.
pub(crate) fn ls_files_others(
    roots: &[Node],
    ignored: bool,
    directory: bool,
    no_empty: bool,
) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for n in roots.iter().filter(|n| !(directory && n.shadowing)) {
        ls_node(n, ignored, directory, no_empty, &mut out);
    }
    sort_paths(&mut out);
    out
}

fn ls_node(n: &Node, ignored: bool, directory: bool, no_empty: bool, out: &mut Vec<Vec<u8>>) {
    match &n.kind {
        Kind::File | Kind::Repo => {
            if n.excluded == ignored {
                out.push(n.shown());
            }
        }
        Kind::Dir(scan) => {
            if !directory {
                if let Some(s) = scan {
                    for c in &s.children {
                        ls_node(c, ignored, false, no_empty, out);
                    }
                }
                return;
            }
            if !ignored {
                let show = !n.excluded && scan.as_ref().is_some_and(|s| !no_empty || s.untracked);
                if show {
                    out.push(n.shown());
                }
                return;
            }
            let has_files = scan.as_ref().is_some_and(|s| s.has_files);
            if n.excluded {
                if !no_empty || has_files {
                    out.push(n.shown());
                }
                return;
            }
            let Some(s) = scan else { return };
            if no_empty {
                if !s.untracked && s.has_files {
                    out.push(n.shown());
                }
                return;
            }
            if !s.untracked_or_empty {
                out.push(n.shown());
            }
            for c in &s.children {
                ls_node(c, true, true, false, out);
            }
        }
    }
}

// ---------------------------------------------------------------------
// status

/// `status --ignored=<mode>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IgnoredMode {
    No,
    Traditional,
    Matching,
}

/// The untracked and the ignored paths, each sorted.
pub(crate) type StatusLists = (Vec<Vec<u8>>, Vec<Vec<u8>>);

/// The untracked and the ignored paths `status` shows; `all` is
/// `--untracked-files=all`.
pub(crate) fn status_lists(roots: &[Node], all: bool, ignored: IgnoredMode) -> StatusLists {
    let mut untracked = Vec::new();
    let mut ign = Vec::new();
    for n in roots.iter().filter(|n| all || !n.shadowing) {
        status_untracked(n, all, &mut untracked);
        match ignored {
            IgnoredMode::No => {}
            IgnoredMode::Traditional if all => all_excluded_files(n, &mut ign),
            IgnoredMode::Traditional => status_traditional(n, &mut ign),
            IgnoredMode::Matching => status_matching(n, &mut ign),
        }
    }
    sort_paths(&mut untracked);
    sort_paths(&mut ign);
    (untracked, ign)
}

fn status_untracked(n: &Node, all: bool, out: &mut Vec<Vec<u8>>) {
    if n.excluded {
        return;
    }
    match &n.kind {
        Kind::File | Kind::Repo => out.push(n.shown()),
        Kind::Dir(Some(s)) if all => {
            for c in &s.children {
                status_untracked(c, true, out);
            }
        }
        Kind::Dir(Some(s)) => {
            if s.untracked {
                out.push(n.shown());
            }
        }
        Kind::Dir(None) => {}
    }
}

/// Every excluded file below `n` (or `n` itself), one by one.
fn all_excluded_files(n: &Node, out: &mut Vec<Vec<u8>>) {
    match &n.kind {
        Kind::File | Kind::Repo => {
            if n.excluded {
                out.push(n.shown());
            }
        }
        Kind::Dir(Some(s)) => {
            for c in &s.children {
                all_excluded_files(c, out);
            }
        }
        Kind::Dir(None) => {}
    }
}

fn status_traditional(n: &Node, out: &mut Vec<Vec<u8>>) {
    match &n.kind {
        Kind::File | Kind::Repo => {
            if n.excluded {
                out.push(n.shown());
            }
        }
        Kind::Dir(scan) => {
            let Some(s) = scan else { return };
            if n.excluded || !s.untracked {
                if s.has_files {
                    out.push(n.shown());
                }
                return;
            }
            for c in &s.children {
                status_traditional(c, out);
            }
        }
    }
}

fn status_matching(n: &Node, out: &mut Vec<Vec<u8>>) {
    match &n.kind {
        Kind::File | Kind::Repo => {
            if n.excluded {
                out.push(n.shown());
            }
        }
        Kind::Dir(scan) => {
            if n.excluded {
                out.push(n.shown());
                return;
            }
            if let Some(s) = scan {
                for c in &s.children {
                    status_matching(c, out);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------
// clean

/// A path `clean` removes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CleanItem {
    /// Relative to the top, without trailing slash.
    pub path: Vec<u8>,
    pub is_dir: bool,
}

/// What `clean` removes. `only_ignored` is `-X`; `dirs` is `-d` (or a
/// pathspec was given); `force_repos` is a second `-f`.
pub(crate) fn clean_items(
    roots: &[Node],
    only_ignored: bool,
    dirs: bool,
    force_repos: bool,
) -> Vec<CleanItem> {
    let mut out = Vec::new();
    for n in roots.iter().filter(|n| !n.shadowing) {
        if only_ignored {
            clean_ignored(n, force_repos, &mut out);
        } else {
            clean_untracked(n, dirs, force_repos, true, &mut out);
        }
    }
    if !dirs {
        out.retain(|i| !i.is_dir);
    }
    out.sort_by_key(item_key);
    out.dedup();
    out
}

fn item_key(i: &CleanItem) -> Vec<u8> {
    let mut k = i.path.clone();
    if i.is_dir {
        k.push(b'/');
    }
    k
}

fn item(n: &Node, is_dir: bool) -> CleanItem {
    CleanItem {
        path: n.path.clone(),
        is_dir,
    }
}

fn clean_untracked(n: &Node, dirs: bool, force_repos: bool, root: bool, out: &mut Vec<CleanItem>) {
    if n.excluded {
        return;
    }
    match &n.kind {
        Kind::File => out.push(item(n, false)),
        Kind::Repo => {
            if force_repos {
                out.push(item(n, true));
            }
        }
        Kind::Dir(scan) => {
            if root && !dirs {
                return;
            }
            let Some(s) = scan else { return };
            if !s.has_excluded {
                out.push(item(n, true));
                return;
            }
            for c in &s.children {
                clean_untracked(c, dirs, force_repos, false, out);
            }
        }
    }
}

fn clean_ignored(n: &Node, force_repos: bool, out: &mut Vec<CleanItem>) {
    match &n.kind {
        Kind::File => {
            if n.excluded {
                out.push(item(n, false));
            }
        }
        Kind::Repo => {
            if n.excluded && force_repos {
                out.push(item(n, true));
            }
        }
        Kind::Dir(scan) => {
            if n.excluded {
                out.push(item(n, true));
                return;
            }
            let Some(s) = scan else { return };
            if !s.untracked_or_empty {
                out.push(item(n, true));
                return;
            }
            for c in &s.children {
                clean_ignored(c, force_repos, out);
            }
        }
    }
}
