// SPDX-License-Identifier: MIT

//! Index entries.

use std::cmp::Ordering;
use std::fmt;

use ferabido_hash::ObjectId;

/// A `stat(2)` timestamp as stored in the index (both parts truncated to
/// 32 bits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Time {
    /// Seconds since the epoch.
    pub secs: u32,
    /// Nanosecond fraction.
    pub nsecs: u32,
}

/// The `stat(2)` data cached for an entry to detect worktree changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Stat {
    /// Last metadata change.
    pub ctime: Time,
    /// Last data change.
    pub mtime: Time,
    /// Device number.
    pub dev: u32,
    /// Inode number.
    pub ino: u32,
    /// Owner.
    pub uid: u32,
    /// Group.
    pub gid: u32,
    /// File size, truncated to 32 bits.
    pub size: u32,
}

/// The file mode of an entry (the 32-bit on-disk value).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mode(pub u32);

impl Mode {
    /// Regular, non-executable file (`100644`).
    pub const FILE: Mode = Mode(0o100644);
    /// Executable file (`100755`).
    pub const EXECUTABLE: Mode = Mode(0o100755);
    /// Symbolic link (`120000`).
    pub const SYMLINK: Mode = Mode(0o120000);
    /// Submodule commit (`160000`).
    pub const GITLINK: Mode = Mode(0o160000);
    /// Sparse directory entry (`040000`, sparse index only).
    pub const DIR: Mode = Mode(0o040000);

    /// The object type bits (`mode & 0o170000`).
    pub fn kind(self) -> u32 {
        self.0 & 0o170000
    }

    /// True for regular files (executable or not).
    pub fn is_file(self) -> bool {
        self.kind() == 0o100000
    }

    /// True for symbolic links.
    pub fn is_symlink(self) -> bool {
        self.kind() == 0o120000
    }

    /// True for gitlinks (submodules).
    pub fn is_gitlink(self) -> bool {
        self.kind() == 0o160000
    }

    /// True for sparse directory entries.
    pub fn is_dir(self) -> bool {
        self.kind() == 0o040000
    }
}

impl fmt::Debug for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Mode({:06o})", self.0)
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:06o}", self.0)
    }
}

/// The merge stage of an entry: 0 for a merged entry, 1 to 3 for the base,
/// "ours" and "theirs" versions of a conflict.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Stage(u8);

impl Stage {
    /// Merged (normal) entry.
    pub const MERGED: Stage = Stage(0);
    /// Common ancestor of a conflict.
    pub const BASE: Stage = Stage(1);
    /// Our side of a conflict.
    pub const OURS: Stage = Stage(2);
    /// Their side of a conflict.
    pub const THEIRS: Stage = Stage(3);

    /// Stage from a number; `None` unless `0..=3`.
    pub const fn new(n: u8) -> Option<Stage> {
        if n <= 3 { Some(Stage(n)) } else { None }
    }

    /// The stage number.
    pub const fn get(self) -> u8 {
        self.0
    }

    /// True for stages 1 to 3.
    pub const fn is_conflict(self) -> bool {
        self.0 != 0
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Per-entry flags besides the stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Flags {
    /// "Assume valid" (`git update-index --assume-unchanged`).
    pub assume_valid: bool,
    /// Skip the worktree file (sparse checkout); needs an extended entry.
    pub skip_worktree: bool,
    /// Intent to add (`git add -N`); needs an extended entry.
    pub intent_to_add: bool,
}

/// On-disk flag bits.
pub(crate) mod bits {
    pub const ASSUME_VALID: u16 = 0x8000;
    pub const EXTENDED: u16 = 0x4000;
    pub const STAGE_MASK: u16 = 0x3000;
    pub const STAGE_SHIFT: u16 = 12;
    pub const NAME_MASK: u16 = 0x0fff;
    pub const SKIP_WORKTREE: u16 = 0x4000;
    pub const INTENT_TO_ADD: u16 = 0x2000;
    /// Every bit of the extended flags ferabido understands.
    pub const EXTENDED_KNOWN: u16 = SKIP_WORKTREE | INTENT_TO_ADD;
}

impl Flags {
    /// True when the entry must be written with extended flags (and the
    /// index therefore as version 3 or later).
    pub fn needs_extended(self) -> bool {
        self.skip_worktree || self.intent_to_add
    }

    pub(crate) fn extended_bits(self) -> u16 {
        let mut v = 0;
        if self.skip_worktree {
            v |= bits::SKIP_WORKTREE;
        }
        if self.intent_to_add {
            v |= bits::INTENT_TO_ADD;
        }
        v
    }
}

/// One index entry: a path at a stage with its object id, mode and cached
/// stat data.
///
/// The path and stage determine the entry's position in the index, so they
/// can only be set when the entry is created.
#[derive(Clone)]
pub struct Entry {
    /// Cached `stat(2)` data.
    pub stat: Stat,
    /// File mode.
    pub mode: Mode,
    /// Object id of the blob, gitlink commit or (sparse index) tree.
    pub id: ObjectId,
    /// Flags besides the stage.
    pub flags: Flags,
    pub(crate) stage: Stage,
    /// Shared: copies of an entry (a merge keeps most entries as they
    /// are) share the path instead of allocating it again.
    pub(crate) path: std::sync::Arc<[u8]>,
    /// Split index: 1 + the position of the shared index entry this one
    /// came from, 0 for an entry the shared index does not have. Not part
    /// of the entry's value (ignored by `==`).
    pub(crate) base: u32,
    /// `CE_FSMONITOR_VALID`: the file system monitor reported no change
    /// since the entry was last checked. Not part of the entry's value.
    pub(crate) fsm_valid: bool,
    /// A signature of the stat data the entry was read with (0 for an
    /// entry made in memory): an entry whose stat data was filled anew
    /// counts as checked. A signature, not the data, since this is a
    /// third of an entry's size and an expanded index has an entry per file.
    pub(crate) read_stat: u32,
    /// The in-core "up to date" mark (see [`Entry::mark_uptodate`]): a
    /// signature of the marker's key with the blob, mode and stat data
    /// the entry had when it was marked, 0 for none. Not part of the
    /// entry's value.
    pub(crate) uptodate: u64,
}

/// A non-zero signature of `stat`: its fields as five words, each mixed
/// in with one wide multiplication (a byte-wise hash cost 50 ms for each
/// read of an index with 845,000 entries, where this costs a few).
pub(crate) fn stat_signature(stat: &Stat) -> u32 {
    const K1: u64 = 0xa076_1d64_78bd_642f;
    const K2: u64 = 0xe703_7ed1_a0b4_28db;
    let pair = |a: u32, b: u32| u64::from(a) | (u64::from(b) << 32);
    let mut h: u64 = K2;
    for w in [
        pair(stat.ctime.secs, stat.ctime.nsecs),
        pair(stat.mtime.secs, stat.mtime.nsecs),
        pair(stat.dev, stat.ino),
        pair(stat.uid, stat.gid),
        u64::from(stat.size),
    ] {
        let r = u128::from(h ^ w) * u128::from(K1);
        h = (r as u64) ^ ((r >> 64) as u64);
    }
    ((h >> 32) as u32 ^ h as u32) | 1
}

/// Mixes `w` into `h` with one wide multiplication (as [`stat_signature`]).
fn mix(h: u64, w: u64) -> u64 {
    const K1: u64 = 0xa076_1d64_78bd_642f;
    let r = u128::from(h ^ w) * u128::from(K1);
    (r as u64) ^ ((r >> 64) as u64)
}

impl PartialEq for Entry {
    fn eq(&self, other: &Entry) -> bool {
        self.stat == other.stat
            && self.mode == other.mode
            && self.id == other.id
            && self.flags == other.flags
            && self.stage == other.stage
            && self.path == other.path
    }
}

impl Eq for Entry {}

impl std::hash::Hash for Entry {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        self.stat.hash(h);
        self.mode.hash(h);
        self.id.hash(h);
        self.flags.hash(h);
        self.stage.hash(h);
        self.path.hash(h);
    }
}

impl Entry {
    /// A new entry with empty stat data and no flags.
    pub fn new(path: impl Into<Vec<u8>>, stage: Stage, mode: Mode, id: ObjectId) -> Entry {
        Entry {
            stat: Stat::default(),
            mode,
            id,
            flags: Flags::default(),
            stage,
            path: path.into().into(),
            base: 0,
            fsm_valid: false,
            read_stat: 0,
            uptodate: 0,
        }
    }

    /// [`Entry::new`] with a path shared with its other holders (no copy).
    #[must_use]
    pub fn new_shared(path: std::sync::Arc<[u8]>, stage: Stage, mode: Mode, id: ObjectId) -> Entry {
        Entry {
            stat: Stat::default(),
            mode,
            id,
            flags: Flags::default(),
            stage,
            path,
            base: 0,
            fsm_valid: false,
            read_stat: 0,
            uptodate: 0,
        }
    }

    /// Whether the file system monitor vouches for the entry
    /// (`CE_FSMONITOR_VALID`): marked valid, or given stat data from the
    /// work tree since it was read or created.
    pub fn fsmonitor_valid(&self) -> bool {
        self.fsm_valid
            || match self.read_stat {
                0 => self.stat != Stat::default(),
                sig => sig != stat_signature(&self.stat),
            }
    }

    /// Marks the entry as up to date for the holder of `key` (git's
    /// in-core `CE_UPTODATE`): its work tree file was just found
    /// unchanged, or written. The mark holds while the entry keeps its
    /// blob, mode and stat data; copies of the entry carry it. `key` tells
    /// the markers apart (a mark of another key does not count); it is not
    /// 0.
    pub fn mark_uptodate(&mut self, key: u64) {
        self.uptodate = self.uptodate_signature(key);
    }

    /// Whether the entry has a mark of [`Entry::mark_uptodate`] for `key`
    /// and still the blob, mode and stat data it had then.
    #[must_use]
    pub fn is_marked_uptodate(&self, key: u64) -> bool {
        self.uptodate != 0 && self.uptodate == self.uptodate_signature(key)
    }

    /// A non-zero signature of `key` with the blob, mode and stat data: a
    /// change of any of them changes it but by a chance of one in 2^64,
    /// where keeping the data itself for a check would add a third to
    /// the size of each entry (or a map by path of every file).
    fn uptodate_signature(&self, key: u64) -> u64 {
        let st = &self.stat;
        let pair = |a: u32, b: u32| u64::from(a) | (u64::from(b) << 32);
        let mut h = mix(key, pair(st.ctime.secs, st.ctime.nsecs));
        for w in [
            pair(st.mtime.secs, st.mtime.nsecs),
            pair(st.dev, st.ino),
            pair(st.uid, st.gid),
            pair(st.size, self.mode.0),
        ] {
            h = mix(h, w);
        }
        let id = self.id.as_bytes();
        for chunk in id.chunks(8) {
            let mut b = [0u8; 8];
            b[..chunk.len()].copy_from_slice(chunk);
            h = mix(h, u64::from_le_bytes(b));
        }
        mix(h, id.len() as u64) | 1
    }

    /// Marks the entry valid or invalid for the file system monitor.
    pub fn set_fsmonitor_valid(&mut self, valid: bool) {
        self.fsm_valid = valid;
        self.read_stat = stat_signature(&self.stat);
    }

    /// Path relative to the top of the worktree, `/` separated.
    pub fn path(&self) -> &[u8] {
        &self.path
    }

    /// The path, shared with this entry (no copy).
    #[must_use]
    pub fn shared_path(&self) -> std::sync::Arc<[u8]> {
        std::sync::Arc::clone(&self.path)
    }

    /// The same entry under another path (`core.ignoreCase`: a new entry
    /// takes the spelling the index already uses for its directory).
    #[must_use]
    pub fn with_path(mut self, path: impl Into<Vec<u8>>) -> Entry {
        self.path = path.into().into();
        self
    }

    /// Merge stage.
    pub fn stage(&self) -> Stage {
        self.stage
    }

    /// The flags as `git ls-files --debug` prints them (in hex): the
    /// on-disk 16-bit flags without the name length, plus the extended
    /// flags in the upper 16 bits.
    pub fn debug_flags(&self) -> u32 {
        let mut v = u32::from(self.stage.0) << bits::STAGE_SHIFT;
        if self.flags.assume_valid {
            v |= u32::from(bits::ASSUME_VALID);
        }
        if self.flags.needs_extended() {
            v |= u32::from(bits::EXTENDED);
        }
        v | (u32::from(self.flags.extended_bits()) << 16)
    }

    /// Index order: by path bytes, then by stage.
    pub fn cmp_key(&self, path: &[u8], stage: Stage) -> Ordering {
        (*self.path).cmp(path).then(self.stage.cmp(&stage))
    }
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entry")
            .field("path", &String::from_utf8_lossy(&self.path))
            .field("stage", &self.stage.0)
            .field("mode", &self.mode)
            .field("id", &self.id)
            .field("flags", &self.flags)
            .field("stat", &self.stat)
            .finish()
    }
}

/// The longest path [`verify_path`] accepts unless set otherwise.
pub const DEFAULT_MAX_PATH_LEN: usize = 1_073_740_799;

/// The longest path an index entry can name at all: its length has to fit
/// 32 bits. Longer paths of a tree are refused before they are used.
pub const MAX_ENTRY_PATH_LEN: usize = u32::MAX as usize;

/// The settings of the path checks ([`verify_path`], [`verify_path_mode`],
/// [`Index::add`]): `index.maxPathLen`, `core.protectNTFS` and
/// `core.protectHFS` of a repository.
///
/// The default is git's: [`DEFAULT_MAX_PATH_LEN`], NTFS protection on every
/// platform, HFS+ protection on macOS.
///
/// ```
/// use ferabido_index::{PathOptions, verify_path};
///
/// let strict = PathOptions::default();
/// assert!(!verify_path(b"GIT~1/config", &strict));
/// assert!(!verify_path(b"a/b", &PathOptions { max_len: 2, ..strict }));
/// ```
///
/// [`Index::add`]: crate::Index::add
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathOptions {
    /// `index.maxPathLen`: the longest path accepted, in bytes.
    pub max_len: usize,
    /// `core.protectNTFS`: refuse names NTFS takes for `.git`.
    pub protect_ntfs: bool,
    /// `core.protectHFS`: refuse names HFS+ takes for `.git`.
    pub protect_hfs: bool,
}

impl PathOptions {
    /// git's defaults (see [`PathOptions`]).
    pub const DEFAULT: PathOptions = PathOptions {
        max_len: DEFAULT_MAX_PATH_LEN,
        protect_ntfs: true,
        protect_hfs: cfg!(target_os = "macos"),
    };
}

impl Default for PathOptions {
    fn default() -> PathOptions {
        PathOptions::DEFAULT
    }
}

/// Checks a path for the index: not empty, no leading or trailing `/`, no
/// empty, `.`, `..` or `.git` (any case) component, not longer than
/// [`PathOptions::max_len`], and no component that NTFS or HFS+ would take
/// for `.git` when `opts` asks for that check.
pub fn verify_path(path: &[u8], opts: &PathOptions) -> bool {
    verify_path_with(path, None, opts)
}

/// [`verify_path`] for an entry of `mode`: a symbolic link may not be named
/// `.gitmodules` (or what NTFS or HFS+ take for it) in any directory.
pub fn verify_path_mode(path: &[u8], mode: Mode, opts: &PathOptions) -> bool {
    verify_path_with(path, Some(mode), opts)
}

/// [`verify_path`] (`mode` is `None`) or [`verify_path_mode`].
///
/// - NTFS ([`PathOptions::protect_ntfs`]): `.git` followed only by spaces
///   and dots, `.git` followed by an alternate data stream
///   (`.git::$INDEX_ALLOCATION`), the 8.3 short name `git~1`, and any of
///   these behind a backslash (NTFS separates directories with
///   backslashes too). On Windows every backslash is refused: it is a
///   separator there, never part of a name.
/// - HFS+ ([`PathOptions::protect_hfs`]): `.git` with code points HFS+
///   ignores when it compares names (zero-width joiners, direction marks,
///   ...).
pub fn verify_path_with(path: &[u8], mode: Option<Mode>, opts: &PathOptions) -> bool {
    let (ntfs, hfs) = (opts.protect_ntfs, opts.protect_hfs);
    if path.is_empty() || path.len() > opts.max_len || path.contains(&0) {
        return false;
    }
    // A drive prefix (`C:/x`, `C:x`) names a place outside the work tree on
    // Windows.
    if cfg!(windows) && matches!(path, [d, b':', ..] if d.is_ascii_alphabetic()) {
        return false;
    }
    let mut comps = path.split(|&b| b == b'/').peekable();
    // Where the component starts in `path`.
    let mut start = 0;
    while let Some(c) = comps.next() {
        if c.is_empty() || c == b"." || c == b".." || c.eq_ignore_ascii_case(b".git") {
            return false;
        }
        // Git for Windows takes `\` for a separator even without
        // `core.protectNTFS`: `x\.git`, `x\.\y` and `x\..\y` are refused.
        if cfg!(windows)
            && c.split(|&b| b == b'\\')
                .any(|p| p == b"." || p == b".." || p.eq_ignore_ascii_case(b".git"))
        {
            return false;
        }
        if ntfs && c.split(|&b| b == b'\\').any(ntfs_dot_git) {
            return false;
        }
        if cfg!(windows) && !windows_name_valid(c, ntfs) {
            return false;
        }
        // Where `\` separates directories, a name with one is never valid.
        if cfg!(windows) && ntfs && c.contains(&b'\\') {
            return false;
        }
        if hfs && hfs_equivalent(c, b".git") {
            return false;
        }
        let last = comps.peek().is_none();
        if !last && mode.is_some_and(Mode::is_symlink) {
            // git refuses a symbolic link below a directory of that name
            // as well. Its NTFS check reads on from where a name starts
            // (also behind a backslash), so a stream name hides the `/`
            // that follows.
            let rest = &path[start..];
            let ntfs_name = |at: usize| ntfs_dot_gitmodules(&rest[at..]);
            if c.eq_ignore_ascii_case(b".gitmodules")
                || (ntfs
                    && (ntfs_name(0) || (0..c.len()).any(|i| c[i] == b'\\' && ntfs_name(i + 1))))
                || (hfs && hfs_equivalent(c, b".gitmodules"))
            {
                return false;
            }
        }
        if last && mode.is_some_and(Mode::is_symlink) {
            // NTFS also separates directories with backslashes.
            let file = c.rsplit(|&b| b == b'\\').next().unwrap_or(c);
            let gitmodules = c.eq_ignore_ascii_case(b".gitmodules")
                // `\` separates directories on Windows whatever core.protectNTFS says.
                || (cfg!(windows) && file.eq_ignore_ascii_case(b".gitmodules"))
                || (ntfs
                    && (file.eq_ignore_ascii_case(b".gitmodules") || ntfs_dot_gitmodules(file)))
                || (hfs && hfs_equivalent(c, b".gitmodules"));
            if gitmodules {
                return false;
            }
        }
        start += c.len() + 1;
    }
    true
}

/// What Git for Windows refuses in a name besides `.git`, with
/// `core.protectNTFS`: `* ? " < > | :`, a trailing dot or space, and the
/// DOS device names (`con`, `aux`, `nul`, `prn`, `com1`..`com9`,
/// `lpt0`..`lpt9`, `conin$`, `conout$`, with any extension).
fn windows_name_valid(c: &[u8], ntfs: bool) -> bool {
    if !ntfs {
        return true;
    }
    if c.iter().any(|&b| b < 0x20 || b"*?\"<>|:".contains(&b))
        || matches!(c.last(), Some(b'.' | b' '))
    {
        return false;
    }
    let stem = c.split(|&b| b == b'.').next().unwrap_or(c);
    let end = stem.iter().rposition(|&b| b != b' ').map_or(0, |i| i + 1);
    let stem = &stem[..end];
    let lower = stem.to_ascii_lowercase();
    // `lpt0` is a device too, `com0` is not (observed with Git for Windows).
    let numbered = |prefix: &[u8], first: u8| {
        lower.len() == 4 && lower.starts_with(prefix) && (first..=b'9').contains(&lower[3])
    };
    !(matches!(
        lower.as_slice(),
        b"con" | b"aux" | b"nul" | b"prn" | b"conin$" | b"conout$"
    ) || numbered(b"com", b'1')
        || numbered(b"lpt", b'0'))
}

/// NTFS ignores trailing dots and spaces, and `:` starts a stream name.
fn ntfs_tail_is_empty(tail: &[u8]) -> bool {
    for &b in tail {
        match b {
            b'.' | b' ' => {}
            b':' => return true,
            _ => return false,
        }
    }
    true
}

/// `.git` on NTFS: the name itself or its 8.3 short name `git~1`, compared
/// without case, with nothing but an ignored tail behind it.
fn ntfs_dot_git(c: &[u8]) -> bool {
    let tail = if c.len() >= 4 && c[0] == b'.' && c[1..4].eq_ignore_ascii_case(b"git") {
        &c[4..]
    } else if c.len() >= 5 && c[..5].eq_ignore_ascii_case(b"git~1") {
        &c[5..]
    } else {
        return false;
    };
    ntfs_tail_is_empty(tail)
}

/// `.gitmodules` on NTFS: the name itself or one of its 8.3 short names
/// (`gitmod~1` to `gitmod~4`, or the hashed form NTFS uses once four
/// names with that prefix exist: as much of `gi7eba` as the number leaves
/// room for in eight characters, `gi7eba~1`, `gi7eb~10`, ... `~1000000`).
fn ntfs_dot_gitmodules(c: &[u8]) -> bool {
    const NAME: &[u8] = b"gitmodules";
    const HASH: &[u8] = b"gi7eba";
    if c.len() > NAME.len() && c[0] == b'.' && c[1..=NAME.len()].eq_ignore_ascii_case(NAME) {
        return ntfs_tail_is_empty(&c[NAME.len() + 1..]);
    }
    if c.len() < 8 {
        return false;
    }
    let (short, tail) = c.split_at(8);
    let plain = short[6] == b'~'
        && short[..6].eq_ignore_ascii_case(b"gitmod")
        && (b'1'..=b'4').contains(&short[7]);
    let hashed = short.iter().position(|&b| b == b'~').is_some_and(|tilde| {
        let (start, number) = (&short[..tilde], &short[tilde + 1..]);
        tilde <= HASH.len()
            && start.eq_ignore_ascii_case(&HASH[..tilde])
            && number.first().is_some_and(|&d| d != b'0')
            && number.iter().all(u8::is_ascii_digit)
    });
    (plain || hashed) && ntfs_tail_is_empty(tail)
}

/// Code points HFS+ ignores when comparing names.
fn hfs_ignorable(ch: char) -> bool {
    matches!(ch as u32,
        0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff)
}

fn hfs_equivalent(c: &[u8], name: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(c) else {
        return false;
    };
    let folded: String = s.chars().filter(|&ch| !hfs_ignorable(ch)).collect();
    folded.as_bytes().eq_ignore_ascii_case(name)
}

#[cfg(test)]
mod signature_tests {
    use super::*;

    #[test]
    fn uptodate_mark_holds_while_the_entry_is_unchanged() {
        let id = ObjectId::from_hex_any(b"0123456789abcdef0123456789abcdef01234567").expect("hex");
        let mut e = Entry::new("a", Stage::MERGED, Mode::FILE, id);
        e.stat.size = 3;
        e.stat.mtime.secs = 1_700_000_000;
        assert!(!e.is_marked_uptodate(7), "not marked");
        e.mark_uptodate(7);
        assert!(e.is_marked_uptodate(7));
        assert!(!e.is_marked_uptodate(8), "another marker's key");
        assert!(e.clone().is_marked_uptodate(7), "copies carry the mark");
        let unchanged = e.clone();
        let mut changed = [e.clone(), e.clone(), e.clone(), e.clone(), e.clone()];
        changed[0].stat.size = 4;
        changed[1].stat.mtime.nsecs = 1;
        changed[2].stat.ino = 9;
        changed[3].mode = Mode::EXECUTABLE;
        changed[4].id =
            ObjectId::from_hex_any(b"1123456789abcdef0123456789abcdef01234567").expect("hex");
        for c in &changed {
            assert!(!c.is_marked_uptodate(7), "{:?}", c.stat);
            assert!(*c != unchanged);
        }
        assert!(e == unchanged, "the mark is not part of the value");
    }

    #[test]
    fn fsmonitor_valid_follows_the_stat_data() {
        let id = ObjectId::null(ferabido_hash::HashKind::Sha1);
        let mut e = Entry::new("a", Stage::MERGED, Mode::FILE, id);
        assert!(!e.fsmonitor_valid(), "made in memory, no stat data");
        e.stat.size = 3;
        assert!(e.fsmonitor_valid(), "stat data filled anew");
        e.set_fsmonitor_valid(false);
        assert!(!e.fsmonitor_valid());
        e.stat.mtime.secs = 9;
        assert!(e.fsmonitor_valid(), "changed since it was marked");
    }
}
