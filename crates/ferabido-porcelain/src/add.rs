// SPDX-License-Identifier: MIT
//! The search of `git add` for files to add (ADR 0005, step 7, #729):
//! [`Walk`] finds the untracked files below the work tree that match the
//! pathspecs and are not ignored, and the ignored ones a pathspec names.

use std::path::{Path, PathBuf};

use ferabido_index::{Entry, Index, NameHash};
use ferabido_pathspec::{DirInterest, MatchKind, Pathspec};
use ferabido_worktree::ignore::Excludes;
use ferabido_worktree::precompose::Precompose;

#[cfg(unix)]
fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    root.join(std::ffi::OsStr::from_bytes(rel))
}

#[cfg(not(unix))]
fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    root.join(ferabido_fs::path::path_from_bytes(rel))
}

/// Matches a path against the pathspec, marking the items that matched
/// in `seen` when given (the caller decides how `attr:` magic is
/// evaluated). Called once or twice per file of the walk; a generic
/// parameter, so the call is static.
pub trait Matcher {
    /// How `path` matches, `None` if it does not.
    fn matches(&mut self, path: &[u8], seen: Option<&mut [bool]>) -> Option<MatchKind>;
}

impl<F: FnMut(&[u8], Option<&mut [bool]>) -> Option<MatchKind>> Matcher for F {
    fn matches(&mut self, path: &[u8], seen: Option<&mut [bool]>) -> Option<MatchKind> {
        self(path, seen)
    }
}

/// The search for untracked files of `git add`.
///
/// Fill in the fields, call [`Walk::walk_typed_directories`] (with
/// `core.ignoreCase`) and [`Walk::walk`] with an empty directory, then
/// read [`Walk::found`], [`Walk::ignored`] and [`Walk::seen`].
///
/// # Example
/// ```no_run
/// use ferabido_index::Index;
/// use ferabido_pathspec::{ParseOptions, Pathspec};
/// use ferabido_porcelain::add::Walk;
/// use ferabido_worktree::ignore::Excludes;
///
/// let root = std::path::PathBuf::from("/path/to/checkout");
/// let index = Index::new(ferabido_hash::HashKind::Sha1);
/// let pathspec = Pathspec::parse(&["src"], &ParseOptions::default())?;
/// let mut walk = Walk {
///     root: root.clone(),
///     index: &index,
///     pathspec: &pathspec,
///     matcher: |p: &[u8], seen: Option<&mut [bool]>| match seen {
///         Some(seen) => pathspec.match_path_seen(p, seen),
///         None => pathspec.match_path(p),
///     },
///     excludes: Excludes::new(root),
///     force: false,
///     seen: vec![false; pathspec.items().len()],
///     found: Vec::new(),
///     ignored: Vec::new(),
///     names: None,
///     precompose: Default::default(),
///     is_main_git_dir: &|_| false,
///     unreadable: Vec::new(),
/// };
/// walk.walk(b"", false);
/// for (path, _is_repository) in &walk.found {
///     println!("{}", String::from_utf8_lossy(path));
/// }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Walk<'a, M> {
    /// The top of the work tree.
    pub root: PathBuf,
    /// The index: tracked paths are not reported.
    pub index: &'a Index,
    /// What to look for (empty: everything).
    pub pathspec: &'a Pathspec,
    /// Matches paths against `pathspec`.
    pub matcher: M,
    /// The ignore rules.
    pub excludes: Excludes,
    /// `--force`: ignored files are found too.
    pub force: bool,
    /// Which pathspec items matched something.
    pub seen: Vec<bool>,
    /// The untracked files found, in directory order; `true` for an
    /// embedded repository (added as a gitlink).
    pub found: Vec<(Vec<u8>, bool)>,
    /// Ignored files and directories a pathspec names.
    pub ignored: Vec<Vec<u8>>,
    /// `core.ignoreCase`: the index paths by folded name.
    pub names: Option<&'a NameHash>,
    /// `core.precomposeUnicode`: how names read from directories are
    /// converted.
    pub precompose: Precompose,
    /// Whether a `.git` found in the work tree is the repository itself
    /// (a work tree inside its own git directory's parent is not an
    /// embedded repository).
    pub is_main_git_dir: &'a dyn Fn(&Path) -> bool,
    /// The directories that could not be read (git warns `could not open
    /// directory '<dir>'`), the top directory not among them.
    pub unreadable: Vec<(Vec<u8>, std::io::Error)>,
}

impl<M: Matcher> Walk<'_, M> {
    /// Whether a pathspec names the directory `dir` or a path below it.
    fn names_inside(&self, dir: &[u8]) -> bool {
        self.pathspec.items().iter().any(|it| {
            if it.is_exclude() {
                return false;
            }
            let p = it.pattern();
            let p = p.strip_suffix(b"/").unwrap_or(p);
            p == dir || (p.len() > dir.len() && p.starts_with(dir) && p[dir.len()] == b'/')
        })
    }

    /// Whether the index has the file `path` (with `core.ignoreCase`: in
    /// any case); `span` holds the index entries of `path`'s directory.
    fn tracked(&self, span: &[Entry], path: &[u8]) -> bool {
        !entries_of(span, path).is_empty() || self.names.is_some_and(|n| n.has_file(path))
    }

    /// Whether the index has entries below directory `path` (in `span`).
    fn tracked_below(&self, span: &[Entry], path: &[u8]) -> bool {
        !below(span, path).is_empty() || self.names.is_some_and(|n| n.dir(path).is_some())
    }

    /// With `core.ignoreCase`, git reads the leading directory of a
    /// pathspec as it was typed, not as the file system spells it:
    /// `dir/SUB/file` finds `file` in `dir/sub` under the typed name (the
    /// index then keeps the spelling it already has for the directory).
    /// Walks those directories whose spelling the regular walk cannot reach.
    pub fn walk_typed_directories(&mut self) {
        let mut dirs: Vec<Vec<u8>> = Vec::new();
        for it in self.pathspec.items() {
            if it.is_exclude() {
                continue;
            }
            let literal = &it.pattern()[..it.nowildcard_len().min(it.pattern().len())];
            let Some(slash) = literal.iter().rposition(|&b| b == b'/') else {
                continue;
            };
            let dir = &literal[..=slash];
            // The git directory is never added, in whatever case it is typed.
            if cfg!(windows)
                && dir
                    .split(|&b| b == b'/')
                    .next()
                    .is_some_and(|c| c.eq_ignore_ascii_case(b".git"))
            {
                continue;
            }
            // A directory the file system does not have at all (inside a
            // sparse directory, say) is not read: nothing to find there.
            if !dirs.iter().any(|d| d == dir)
                && !self.spelled_as_on_disk(dir)
                && std::fs::metadata(os_path(&self.root, dir)).is_ok_and(|m| m.is_dir())
            {
                dirs.push(dir.to_vec());
            }
        }
        for dir in dirs {
            self.walk(&dir, false);
        }
    }

    /// Whether every component of `dir` (ending in `/`) is a name its
    /// parent directory lists, so that the regular walk gets there.
    fn spelled_as_on_disk(&self, dir: &[u8]) -> bool {
        let mut at = 0;
        while let Some(len) = dir[at..].iter().position(|&b| b == b'/') {
            let name = &dir[at..at + len];
            let Ok(mut rd) = std::fs::read_dir(os_path(&self.root, &dir[..at])) else {
                return true;
            };
            if !rd.any(|e| e.is_ok_and(|e| self.precompose.file_name(&e.file_name()) == name)) {
                return false;
            }
            at += len + 1;
        }
        true
    }

    /// Search the directory `dir` (empty for the top, else ending in `/`)
    /// and below; `parent_excluded` says that an ignore rule matched a
    /// directory above.
    pub fn walk(&mut self, dir: &[u8], parent_excluded: bool) {
        self.walk_in(dir, parent_excluded, None);
    }

    /// [`Walk::walk`] of the whole work tree, the directories that hold
    /// tracked files read ahead on up to `threads` threads (the walk itself
    /// stays on this one, so its results and their order are the same).
    pub fn walk_all(&mut self, threads: usize) {
        let dirs = if threads == 0 {
            Vec::new()
        } else {
            tracked_dirs(self.index.entries(), self.pathspec)
        };
        if dirs.len() < PREFETCH_MIN_DIRS {
            self.walk_in(b"", false, None);
            return;
        }
        let ahead = Prefetch::new(dirs);
        let (root, precompose) = (self.root.clone(), self.precompose);
        std::thread::scope(|s| {
            let workers: Vec<_> = (0..threads)
                .map(|_| s.spawn(|| ahead.work(&root, precompose)))
                .collect();
            // Stops the readers also when the walk panics.
            let _stop = StopOnDrop(&ahead);
            self.walk_in(b"", false, Some(&ahead));
            drop(_stop);
            for w in workers {
                if let Err(panic) = w.join() {
                    std::panic::resume_unwind(panic);
                }
            }
        });
    }

    fn walk_in(&mut self, dir: &[u8], parent_excluded: bool, ahead: Option<&Prefetch<'_>>) {
        let read = match ahead.and_then(|a| a.take(dir)) {
            Some(listing) => Ok(listing),
            None => read_listing(&os_path(&self.root, dir), self.precompose),
        };
        let listing = match read {
            Ok(listing) => listing,
            Err(e) => {
                if !dir.is_empty() {
                    // Git tells of a directory it cannot read only when the
                    // pathspec stops at it (or is empty).
                    let mut named = self.pathspec.is_empty();
                    if !named {
                        let bare = dir.strip_suffix(b"/").unwrap_or(dir);
                        let a = self.matcher.matches(bare, Some(&mut self.seen)).is_some();
                        let b = self.matcher.matches(dir, Some(&mut self.seen)).is_some();
                        named = a || b;
                    }
                    if named {
                        self.unreadable.push((dir.to_vec(), e));
                    }
                }
                return;
            }
        };
        // A directory whose listing lacks the per-directory ignore file is
        // not searched for it again.
        let mut ignore_file_known = self.excludes.ignore_case()
            || self
                .excludes
                .per_directory_name()
                .is_none_or(|name| listing.has(name));
        // The index entries below `dir`: lookups of its names search only
        // these.
        let span = below(self.index.entries(), dir);
        for (name, is_dir) in listing.iter() {
            if name == b".git" {
                continue;
            }
            let mut path = dir.to_vec();
            path.extend_from_slice(name);
            if is_dir {
                // A submodule is handled with the tracked files; a tracked
                // file that turned into a directory is walked (adding a
                // file below it replaces the entry).
                if entries_of(span, &path).iter().any(|e| e.mode.is_gitlink()) {
                    continue;
                }
                if !self.pathspec.is_empty()
                    && self.pathspec.dir_interest(&path) == DirInterest::None
                {
                    continue;
                }
                if !parent_excluded && !ignore_file_known {
                    self.excludes.note_no_per_directory_file(dir);
                    ignore_file_known = true;
                }
                let excluded = parent_excluded || self.excludes.is_excluded(&path, true);
                let dot_git = os_path(&self.root, &path).join(".git");
                if !self.tracked_below(span, &path)
                    && std::fs::symlink_metadata(&dot_git).is_ok()
                    && !(self.is_main_git_dir)(&dot_git)
                {
                    // An embedded repository: added as a gitlink when a
                    // pathspec names it (not a path inside it).
                    if excluded && !self.force {
                        if self.names_inside(&path) {
                            self.ignored.push(path);
                        }
                        continue;
                    }
                    let mut slashed = path.clone();
                    slashed.push(b'/');
                    if !self.pathspec.is_empty() {
                        let hit = self.matcher.matches(&path, Some(&mut self.seen)).is_some()
                            | self
                                .matcher
                                .matches(&slashed, Some(&mut self.seen))
                                .is_some();
                        if !hit {
                            continue;
                        }
                    }
                    self.found.push((path, true));
                    continue;
                }
                if excluded && !self.force {
                    // Nothing below is added; the directory itself is
                    // reported when a pathspec reaches into it.
                    if self.names_inside(&path) {
                        self.ignored.push(path);
                    }
                    continue;
                }
                path.push(b'/');
                self.walk_in(&path, excluded, ahead);
            } else {
                if self.tracked(span, &path) {
                    continue;
                }
                let kind = if self.pathspec.is_empty() {
                    Some(MatchKind::Recursive)
                } else {
                    self.matcher.matches(&path, None)
                };
                let Some(kind) = kind else { continue };
                if !parent_excluded && !ignore_file_known {
                    self.excludes.note_no_per_directory_file(dir);
                    ignore_file_known = true;
                }
                let excluded = parent_excluded || self.excludes.is_excluded(&path, false);
                if excluded && !self.force {
                    if kind == MatchKind::Exact {
                        self.ignored.push(path);
                    }
                    continue;
                }
                if !self.pathspec.is_empty() {
                    let _ = self.matcher.matches(&path, Some(&mut self.seen));
                }
                self.found.push((path, false));
            }
        }
    }
}

/// The fewest directories that make [`Walk::walk_all`] read ahead.
const PREFETCH_MIN_DIRS: usize = 256;

/// How many directories the readers of [`Walk::walk_all`] may be ahead of
/// the walk (a bound on the listings held at once).
const PREFETCH_WINDOW: usize = 1024;

/// The entries of a directory, sorted by name.
#[derive(Debug, Default)]
struct Listing {
    /// All names, one after the other.
    names: Vec<u8>,
    /// Start and end of each name in `names`, and whether it is a
    /// directory (symbolic links are not followed).
    items: Vec<(u32, u32, bool)>,
}

impl Listing {
    fn iter(&self) -> impl Iterator<Item = (&[u8], bool)> {
        self.items
            .iter()
            .map(|&(start, end, is_dir)| (&self.names[start as usize..end as usize], is_dir))
    }

    fn has(&self, name: &[u8]) -> bool {
        self.items
            .binary_search_by(|&(start, end, _)| self.names[start as usize..end as usize].cmp(name))
            .is_ok()
    }
}

/// The entries of the directory `full`; entries whose type cannot be
/// read are left out.
fn read_listing(full: &Path, precompose: Precompose) -> std::io::Result<Listing> {
    ferabido_fs::longpath::check(ferabido_fs::longpath::Call::ReadDir, full)?;
    ferabido_fs::path::check_win32_name(full)?;
    let mut out = Listing::default();
    for e in std::fs::read_dir(full)?.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let name = e.file_name();
        let start = out.names.len();
        if precompose.enabled() {
            out.names.extend_from_slice(&precompose.file_name(&name));
        } else {
            out.names
                .extend_from_slice(&ferabido_fs::path::bytes_of_os(&name));
        }
        let (Ok(start), Ok(end)) = (u32::try_from(start), u32::try_from(out.names.len())) else {
            return Err(std::io::Error::other("directory listing too large"));
        };
        out.items.push((start, end, ft.is_dir()));
    }
    let names = &out.names;
    out.items.sort_unstable_by(|a, b| {
        names[a.0 as usize..a.1 as usize].cmp(&names[b.0 as usize..b.1 as usize])
    });
    Ok(out)
}

/// The directories (empty for the top, else ending in `/`) that hold the
/// tracked paths `entries` and that the pathspec may reach, sorted.
fn tracked_dirs<'e>(entries: &'e [Entry], pathspec: &Pathspec) -> Vec<&'e [u8]> {
    let mut dirs: Vec<&[u8]> = vec![b""];
    // The paths below a directory are next to each other in the index:
    // the directories of a path that are not those of the one before are
    // new.
    let mut last: &[u8] = b"";
    for e in entries {
        let p = e.path();
        let Some(slash) = p.iter().rposition(|&b| b == b'/') else {
            continue;
        };
        let dir = &p[..=slash];
        if dir == last {
            continue;
        }
        let common = dir
            .iter()
            .zip(last)
            .position(|(a, b)| a != b)
            .unwrap_or(dir.len().min(last.len()));
        // The new directories end after the last `/` both share.
        let from = dir[..common]
            .iter()
            .rposition(|&b| b == b'/')
            .map_or(0, |i| i + 1);
        for (i, &b) in dir.iter().enumerate().skip(from) {
            if b == b'/' {
                let d = &dir[..=i];
                if pathspec.is_empty()
                    || pathspec.dir_interest(&d[..d.len() - 1]) != DirInterest::None
                {
                    dirs.push(d);
                }
            }
        }
        last = dir;
    }
    dirs.sort_unstable();
    dirs.dedup();
    dirs
}

/// A slot of [`Prefetch`].
enum Slot {
    /// Not read yet.
    Pending,
    /// Read (`None`: it failed, the walk reads it again for the error).
    Ready(Option<Box<Listing>>),
    /// Taken by the walk.
    Taken,
}

struct PrefetchState {
    slots: Vec<Slot>,
    /// The next directory a reader takes.
    next: usize,
    /// The furthest directory the walk has asked for.
    wanted: usize,
    stop: bool,
}

/// Directory listings read ahead of [`Walk::walk_all`] by other threads.
struct Prefetch<'e> {
    dirs: Vec<&'e [u8]>,
    state: std::sync::Mutex<PrefetchState>,
    /// Signalled when a listing is ready.
    ready: std::sync::Condvar,
    /// Signalled when the walk asks for more (or stops).
    more: std::sync::Condvar,
}

impl<'e> Prefetch<'e> {
    fn new(dirs: Vec<&'e [u8]>) -> Self {
        let slots = dirs.iter().map(|_| Slot::Pending).collect();
        Prefetch {
            dirs,
            state: std::sync::Mutex::new(PrefetchState {
                slots,
                next: 0,
                wanted: 0,
                stop: false,
            }),
            ready: std::sync::Condvar::new(),
            more: std::sync::Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PrefetchState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A reader: takes the directories in order, at most
    /// [`PREFETCH_WINDOW`] beyond what the walk has asked for.
    fn work(&self, root: &Path, precompose: Precompose) {
        loop {
            let i = {
                let mut st = self.lock();
                loop {
                    if st.stop || st.next >= self.dirs.len() {
                        return;
                    }
                    if st.next <= st.wanted + PREFETCH_WINDOW {
                        break;
                    }
                    st = self
                        .more
                        .wait(st)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                st.next += 1;
                st.next - 1
            };
            let got = read_listing(&os_path(root, self.dirs[i]), precompose)
                .ok()
                .map(Box::new);
            let mut st = self.lock();
            if matches!(st.slots[i], Slot::Pending) {
                st.slots[i] = Slot::Ready(got);
            }
            drop(st);
            self.ready.notify_all();
        }
    }

    /// The listing of `dir` if it is one of the directories read ahead
    /// (and read without error); waits for it.
    fn take(&self, dir: &[u8]) -> Option<Listing> {
        let i = self.dirs.binary_search(&dir).ok()?;
        let mut st = self.lock();
        if i > st.wanted {
            st.wanted = i;
            self.more.notify_all();
        }
        loop {
            match std::mem::replace(&mut st.slots[i], Slot::Taken) {
                Slot::Ready(got) => return got.map(|b| *b),
                Slot::Taken => return None,
                Slot::Pending => {
                    st.slots[i] = Slot::Pending;
                    st = self
                        .ready
                        .wait(st)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
        }
    }

    fn stop(&self) {
        self.lock().stop = true;
        self.more.notify_all();
    }
}

/// Stops the readers of a [`Prefetch`] when dropped.
struct StopOnDrop<'p, 'e>(&'p Prefetch<'e>);

impl Drop for StopOnDrop<'_, '_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// The entries (any stage) of `path` in the sorted `entries`.
fn entries_of<'e>(entries: &'e [Entry], path: &[u8]) -> &'e [Entry] {
    let start = entries.partition_point(|e| e.path() < path);
    let len = entries[start..].partition_point(|e| e.path() == path);
    &entries[start..start + len]
}

/// The entries below directory `dir` (with or without a trailing `/`;
/// empty: all) in the sorted `entries`.
fn below<'e>(entries: &'e [Entry], dir: &[u8]) -> &'e [Entry] {
    let dir = dir.strip_suffix(b"/").unwrap_or(dir);
    if dir.is_empty() {
        return entries;
    }
    let n = dir.len();
    let inside = |p: &[u8]| p.len() > n && p[n] == b'/' && p.starts_with(dir);
    // Everything before the paths below `dir` sorts before `dir/`.
    let start = entries.partition_point(|e| {
        let p = e.path();
        let m = p.len().min(n);
        match p[..m].cmp(&dir[..m]) {
            std::cmp::Ordering::Equal => p.len() <= n || p[n] < b'/',
            other => other.is_lt(),
        }
    });
    let len = entries[start..].partition_point(|e| inside(e.path()));
    &entries[start..start + len]
}

/// Why [`worktree_entry`] failed.
#[derive(Debug)]
pub enum EntryError<E> {
    /// The file could not be read or its blob not stored: git's `error:`
    /// text, and the I/O error behind it if there is one.
    Read(String, Option<std::io::Error>),
    /// The converter could not be made (the caller's error).
    Converter(E),
    /// A conversion git refuses (`core.safecrlf=true`, an encoding that
    /// does not fit, a `required` filter driver that failed).
    Convert(crate::Error),
}

/// git's error text for a blob of the work tree file `path` that the
/// object database refused: its own lines, then `<path>: failed to
/// insert into database`, joined with `\nerror: `.
#[must_use]
pub fn insert_failure(err: &ferabido_odb::Error, path: &str) -> String {
    let mut lines = err.git_lines();
    lines.push(crate::messages::add::failed_to_insert(path));
    lines.join("\nerror: ")
}

/// Blobs of work tree files hashed ahead of [`worktree_entry`], on several
/// threads: `add` hashes the files it will most likely add (new files,
/// tracked files whose stat data changed) at once, and
/// [`worktree_entry`] takes the result for a file that still has the same
/// stat data and whose conversion leaves the content as it is.
#[derive(Default)]
pub struct Prehashed {
    map: std::collections::HashMap<Vec<u8>, Prehash>,
}

struct Prehash {
    stat: ferabido_index::Stat,
    id: ferabido_hash::ObjectId,
    /// The blob has been stored (by the thread that hashed it).
    stored: bool,
}

/// Files above this size are left to the one-by-one path: the threads
/// hold a file each while they hash and store it.
const PREHASH_FILE_MAX: u64 = 1 << 20;

/// Files between two calls of the `trim` function of [`Prehashed::compute`].
const TRIM_EVERY: usize = 512;

/// What the content conversion of a path comes to, as far as it is known
/// without the content: whether the blob is the file as it is depends on
/// what [`Stats`](ferabido_convert::Stats) of the file say.
#[derive(Clone, Copy, Debug)]
pub struct KeepPlan {
    mode: ferabido_convert::eol::Mode,
    crlf: bool,
}

impl KeepPlan {
    /// The plan for `path`: `None` when a filter driver, `ident` or an
    /// encoding may change the content.
    pub fn of<O, I>(
        conv: &crate::worktree_content::Converter<O, I>,
        path: &[u8],
    ) -> Option<KeepPlan>
    where
        O: std::ops::Deref<Target = ferabido_odb::ObjectDatabase>,
        I: std::ops::Deref<Target = Index>,
    {
        let c = conv.conversion(path);
        (conv.driver(&c).is_none()
            && !c.attrs.ident
            && c.attrs.encoding == ferabido_convert::EncodingAttr::None)
            .then_some(KeepPlan {
                mode: c.eol.mode,
                crlf: c.eol.crlf,
            })
    }

    /// Whether a file with these `stats` is stored as it is.
    #[must_use]
    pub fn unchanged(&self, stats: &ferabido_convert::Stats) -> bool {
        use ferabido_convert::eol::Mode as EolMode;
        self.mode == EolMode::Off
            || (self.mode == EolMode::Auto && stats.is_binary())
            || (stats.crlf == 0 && (!self.crlf || stats.lone_lf == 0))
    }
}

impl Prehashed {
    /// Hashes the regular files at `jobs` (paths below `root`) on up to
    /// `threads` threads and stores their blobs, for each file whose
    /// conversion (`plans`, one per job) leaves it as it is. A thread
    /// holds one file at a time. Files above `core.bigFileThreshold`,
    /// files that need conversion and anything that fails are left out.
    #[must_use]
    pub fn compute(
        odb: &ferabido_odb::ObjectDatabase,
        root: &Path,
        jobs: &[&[u8]],
        plans: &[Option<KeepPlan>],
        threads: usize,
        trim: &(dyn Fn() + Sync),
    ) -> Prehashed {
        use std::sync::atomic::{AtomicUsize, Ordering};
        trim();
        let one = |i: usize| -> Option<Prehash> {
            let path = jobs[i];
            let plan = plans.get(i).copied().flatten()?;
            let full = os_path(root, path);
            let meta = std::fs::symlink_metadata(&full).ok()?;
            if !meta.file_type().is_file()
                || odb.is_big(meta.len())
                || meta.len() > PREHASH_FILE_MAX
            {
                return None;
            }
            let data = std::fs::read(&full).ok()?;
            let stats = ferabido_convert::Stats::new(&data);
            if !plan.unchanged(&stats) {
                return None;
            }
            let id = ferabido_hash::hash_object(odb.hash_kind(), "blob", &data).ok()?;
            // The write itself checks for certain whether the object is
            // there.
            let stored = odb.contains_cached(&id)
                || odb
                    .write_hashed(id, ferabido_object::ObjectKind::Blob, &data)
                    .is_ok();
            Some(Prehash {
                stat: ferabido_worktree::stat::stat_at(root, path, &meta),
                id,
                stored,
            })
        };
        let threads = threads.clamp(1, jobs.len().max(1));
        let results: Vec<Option<Prehash>> = if threads <= 1 {
            (0..jobs.len())
                .map(|i| {
                    if i > 0 && i % TRIM_EVERY == 0 {
                        trim();
                    }
                    one(i)
                })
                .collect()
        } else {
            // Small batches handed out in turn: the files worth hashing are
            // not spread evenly (new files come last).
            const BATCH: usize = 16;
            let next = AtomicUsize::new(0);
            let mut slots: Vec<Option<Prehash>> = Vec::new();
            slots.resize_with(jobs.len(), || None);
            let done: Vec<Vec<(usize, Prehash)>> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..threads)
                    .map(|_| {
                        let (one, next) = (&one, &next);
                        scope.spawn(move || {
                            let mut out = Vec::new();
                            loop {
                                let start = next.fetch_add(BATCH, Ordering::Relaxed);
                                if start >= jobs.len() {
                                    break;
                                }
                                if start > 0 && start % TRIM_EVERY < BATCH {
                                    trim();
                                }
                                let end = (start + BATCH).min(jobs.len());
                                for i in start..end {
                                    if let Some(h) = one(i) {
                                        out.push((i, h));
                                    }
                                }
                            }
                            out
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_default())
                    .collect()
            });
            for (i, h) in done.into_iter().flatten() {
                slots[i] = Some(h);
            }
            slots
        };
        let map = jobs
            .iter()
            .zip(results)
            .filter_map(|(p, r)| Some((p.to_vec(), r?)))
            .collect();
        Prehashed { map }
    }

    /// Takes the files hashed in `other` as well.
    pub fn extend(&mut self, other: Prehashed) {
        self.map.extend(other.map);
    }

    /// Whether nothing was hashed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// The stage-0 entry for the work tree file `path` below `root` as `git
/// add` makes it: the blob of its content (regular files go through the
/// conversion of `converter`, with `core.safecrlf` unless `quiet`),
/// stored in `odb` when `write`, and its file data. `old_mode` is the
/// mode of the entry it replaces (for `core.fileMode=false` and
/// `core.symlinks=false`). Files above `core.bigFileThreshold` that need
/// no conversion are hashed and stored as a stream.
///
/// `converter` is called only when a regular file is read.
/// `Ok(None)`: no file there (or nothing git can track).
///
/// # Errors
/// [`EntryError`]; the texts are git's (`open("<path>"): <reason>`, ...).
#[allow(clippy::too_many_arguments)]
pub fn worktree_entry<O, I, C, E>(
    odb: &ferabido_odb::ObjectDatabase,
    checker: &ferabido_worktree::stat::Checker,
    root: &Path,
    path: &[u8],
    old_mode: Option<ferabido_index::Mode>,
    write: bool,
    quiet: bool,
    converter: impl Fn() -> std::result::Result<C, E>,
) -> std::result::Result<Option<ferabido_index::Entry>, EntryError<E>>
where
    C: std::ops::Deref<Target = crate::worktree_content::Converter<O, I>>,
    O: std::ops::Deref<Target = ferabido_odb::ObjectDatabase>,
    I: std::ops::Deref<Target = Index>,
{
    worktree_entry_pre(
        odb, checker, root, path, old_mode, write, quiet, converter, None,
    )
}

/// [`worktree_entry`] that takes the blob from `pre` when the file was
/// hashed there and still has the same stat data, and its conversion
/// leaves the content unchanged without a word (no filter driver, no
/// `ident`, no encoding, no line ending to change or warn about).
#[allow(clippy::too_many_arguments)]
pub fn worktree_entry_pre<O, I, C, E>(
    odb: &ferabido_odb::ObjectDatabase,
    checker: &ferabido_worktree::stat::Checker,
    root: &Path,
    path: &[u8],
    old_mode: Option<ferabido_index::Mode>,
    write: bool,
    quiet: bool,
    converter: impl Fn() -> std::result::Result<C, E>,
    pre: Option<&Prehashed>,
) -> std::result::Result<Option<ferabido_index::Entry>, EntryError<E>>
where
    C: std::ops::Deref<Target = crate::worktree_content::Converter<O, I>>,
    O: std::ops::Deref<Target = ferabido_odb::ObjectDatabase>,
    I: std::ops::Deref<Target = Index>,
{
    use crate::large;
    use ferabido_messages::strerror;
    use ferabido_object::ObjectKind;
    let shown = String::from_utf8_lossy(path);
    let read_err = |what: &str, e: std::io::Error| {
        EntryError::Read(format!("{what}(\"{shown}\"): {}", strerror(&e)), Some(e))
    };
    let full = os_path(root, path);
    // Windows without `core.longpaths`: the file cannot be opened.
    ferabido_fs::longpath::check(ferabido_fs::longpath::Call::Open, &full)
        .map_err(|e| read_err("open", e))?;
    // A device name opens the device, not the file.
    if path
        .rsplit(|&b| b == b'/')
        .next()
        .is_some_and(ferabido_fs::path::is_reserved_device_name)
    {
        return Err(read_err("open", std::io::Error::from_raw_os_error(2)));
    }
    let Some(meta) = checker.lstat(path).map_err(|e| read_err("lstat", e))? else {
        return Ok(None);
    };
    let Some(mode) =
        ferabido_worktree::stat::mode_from_metadata(&meta, checker.options(), old_mode)
    else {
        return Ok(None);
    };
    let big = if mode.is_file() && large::streams_file(odb, &meta) {
        let conv = converter().map_err(EntryError::Converter)?;
        if conv.converts(path) {
            None
        } else {
            let id = large::blob_from_file(odb, odb.hash_kind(), &full, meta.len(), write)
                .map_err(|e| match e {
                    large::FileError::Read(e) => read_err("open", e),
                    large::FileError::Odb(e) => EntryError::Read(insert_failure(&e, &shown), None),
                })?;
            Some(id)
        }
    } else {
        None
    };
    let hashed = match pre.and_then(|p| p.map.get(path)) {
        Some(h) if big.is_none() && mode.is_file() && meta.file_type().is_file() => {
            if h.stat != ferabido_worktree::stat::stat_at(root, path, &meta) {
                None
            } else {
                let conv = converter().map_err(EntryError::Converter)?;
                // (A file that needs conversion was left out of the hashing
                // ahead.)
                if KeepPlan::of(&conv, path).is_some() && (!write || h.stored || odb.freshen(&h.id))
                {
                    Some(h.id)
                } else {
                    None
                }
            }
        }
        _ => None,
    };
    let id = if let Some(id) = big.or(hashed) {
        id
    } else {
        let data = if meta.file_type().is_symlink() {
            ferabido_fs::read_link_bytes(&full).map_err(|e| read_err("readlink", e))?
        } else {
            let raw = std::fs::read(&full).map_err(|e| read_err("open", e))?;
            if mode.is_file() {
                let conv = converter().map_err(EntryError::Converter)?;
                let c = conv.conversion(path);
                let opts = if quiet {
                    ferabido_convert::Options::QUIET
                } else {
                    conv.store_options()
                };
                conv.to_git_with(&c, path, raw, opts)
                    .map_err(EntryError::Convert)?
            } else {
                raw
            }
        };
        if write {
            odb.write(ObjectKind::Blob, &data)
                .map_err(|e| EntryError::Read(insert_failure(&e, &shown), None))?
        } else {
            ferabido_hash::hash_object(odb.hash_kind(), "blob", &data)
                .map_err(|e| EntryError::Read(e.to_string(), None))?
        }
    };
    let mut entry =
        ferabido_index::Entry::new(path.to_vec(), ferabido_index::Stage::MERGED, mode, id);
    entry.stat = ferabido_worktree::stat::stat_at(root, path, &meta);
    // The file was just read for this blob: a racy check of the entry
    // before the index is written need not read it again.
    checker.note_clean(&entry);
    Ok(Some(entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferabido_index::{AddOptions, Mode, Stage};
    use ferabido_pathspec::ParseOptions;

    fn walk_tree(
        root: &Path,
        index: &Index,
        threads: Option<usize>,
    ) -> (Vec<(Vec<u8>, bool)>, Vec<String>) {
        let pathspec = Pathspec::parse(Vec::<&str>::new(), &ParseOptions::default()).unwrap();
        let mut excludes = Excludes::new(root);
        excludes.set_per_directory(b".gitignore".to_vec());
        let mut walk = Walk {
            root: root.to_path_buf(),
            index,
            pathspec: &pathspec,
            matcher: |p: &[u8], _: Option<&mut [bool]>| pathspec.match_path(p),
            excludes,
            force: false,
            seen: Vec::new(),
            found: Vec::new(),
            ignored: Vec::new(),
            names: None,
            precompose: Precompose::default(),
            is_main_git_dir: &|_| false,
            unreadable: Vec::new(),
        };
        match threads {
            Some(n) => walk.walk_all(n),
            None => walk.walk(b"", false),
        }
        (walk.found, walk.excludes.take_warnings())
    }

    /// The walk with directories read ahead finds what the plain one
    /// finds, in the same order, and per-directory ignore files missing
    /// from a listing are not looked for (nor do they go unread when
    /// present).
    #[test]
    fn read_ahead_finds_the_same() {
        let root = std::env::temp_dir().join(format!("ferabido-add-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut index = Index::new(ferabido_hash::HashKind::Sha1);
        let id = ferabido_hash::HashKind::Sha1.null();
        let mut entries = Vec::new();
        for i in 0..(PREFETCH_MIN_DIRS + 40) {
            let dir = root.join(format!("d{i:03}")).join("sub");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("t"), b"t").unwrap();
            std::fs::write(dir.join(format!("u{i}")), b"u").unwrap();
            std::fs::write(dir.join("x.log"), b"l").unwrap();
            entries.push(Entry::new(
                format!("d{i:03}/sub/t").into_bytes(),
                Stage::MERGED,
                Mode::FILE,
                id,
            ));
            entries.push(Entry::new(
                format!("d{i:03}.t").into_bytes(),
                Stage::MERGED,
                Mode::FILE,
                id,
            ));
            std::fs::write(root.join(format!("d{i:03}.t")), b"t").unwrap();
        }
        std::fs::write(root.join(".gitignore"), b"*.log\n").unwrap();
        std::fs::write(root.join("d007/.gitignore"), b"u7\n").unwrap();
        std::fs::write(root.join("d009/sub/.gitignore"), b"!x.log\n").unwrap();
        std::fs::create_dir_all(root.join("new/deep")).unwrap();
        std::fs::write(root.join("new/deep/f"), b"f").unwrap();
        index.add_all(entries, AddOptions::default()).unwrap();

        let (plain, plain_warn) = walk_tree(&root, &index, None);
        let (ahead, ahead_warn) = walk_tree(&root, &index, Some(3));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(plain, ahead);
        assert_eq!(plain_warn, ahead_warn);
        let found: Vec<&[u8]> = plain.iter().map(|(p, _)| p.as_slice()).collect();
        assert!(found.contains(&&b"d008/sub/u8"[..]));
        assert!(!found.contains(&&b"d007/sub/u7"[..]));
        assert!(found.contains(&&b"d009/sub/x.log"[..]));
        assert!(!found.contains(&&b"d008/sub/x.log"[..]));
        assert!(found.contains(&&b"new/deep/f"[..]));
        assert_eq!(found.len(), PREFETCH_MIN_DIRS + 40 - 1 + 1 + 3 + 1);
    }

    #[test]
    fn tracked_dirs_lists_each_directory_once() {
        let mut index = Index::new(ferabido_hash::HashKind::Sha1);
        let id = ferabido_hash::HashKind::Sha1.null();
        let paths = [
            "a.b/x", "a/b/c/d", "a/b/e", "a/bc/f", "a/g", "top", "z/y/x/w",
        ];
        let entries = paths
            .iter()
            .map(|p| Entry::new(p.as_bytes().to_vec(), Stage::MERGED, Mode::FILE, id))
            .collect();
        index.add_all(entries, AddOptions::default()).unwrap();
        let pathspec = Pathspec::parse(Vec::<&str>::new(), &ParseOptions::default()).unwrap();
        let dirs = tracked_dirs(index.entries(), &pathspec);
        let want: Vec<&[u8]> = vec![
            b"", b"a.b/", b"a/", b"a/b/", b"a/b/c/", b"a/bc/", b"z/", b"z/y/", b"z/y/x/",
        ];
        assert_eq!(dirs, want);
    }
}
