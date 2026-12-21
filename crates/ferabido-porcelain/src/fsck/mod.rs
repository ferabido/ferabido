// SPDX-License-Identifier: MIT
//! `git fsck` (Documentation/git-fsck.adoc, fsck-msgids, config/fsck):
//! verify the objects of a repository and their connectivity (#733). The
//! command line and the facade `ferabido-lib` run this same checker.
//!
//! The checker prints nothing: everything it finds is handed to a
//! callback as an [`Event`], in the order git prints it, and the caller
//! renders it (the command line as git's lines, the facade as typed
//! findings). A run goes through these steps, each a method of
//! [`Checker`] ([`run`] does them all for the default heads):
//!
//! 1. [`Checker::check_references`]: the reference database.
//! 2. [`Checker::scan_objects`]: every object (loose objects, then packs;
//!    alternates too with [`Options::full`]) is read once and its hash
//!    verified, then checked with `ferabido_object::fsck` at the severities of
//!    `fsck.<msg-id>` (`strict` turns informational findings into errors).
//!    Its links are recorded. With `connectivity_only` only links are read.
//! 3. Heads: the objects named by the caller ([`Checker::head_argument`])
//!    or all refs, `HEAD` of every worktree and the reflogs
//!    ([`Checker::default_heads`]), and the indexes with their cache trees
//!    ([`Checker::index_heads`]).
//! 4. [`Checker::finish`]: everything reachable from the heads is marked;
//!    the pack, reverse index, bitmap and multi-pack index files are
//!    verified; all objects are reported in the order of git's object hash
//!    table (missing ones, unreachable or dangling ones; `lost_found`
//!    writes the dangling ones); the commit-graph is verified.
//!
//! The order of that report is the order of the slots of git's object
//! table (open addressing, a lookup of an object that is not in its first
//! slot swaps it with the one there). With `connectivity_only` the table is
//! replayed from the lookups git makes, as observed with git (#979): the
//! objects of each object directory (loose ones in directory order, then
//! the packs oldest first in index order), the heads, the walk from the
//! heads (the last first, all links of an object looked up together) and
//! the objects of the directories once more (`Checker::replay_lookups`).
//! The order of the other mode is an approximation, see
//! `Checker::insertion_order`.
//!
//! The objects live in flat arrays indexed by an object number (the
//! position in the sorted list of the objects found on disk; objects
//! that are only referred to get numbers after them), so the checker
//! allocates nothing per object besides its links.
//!
//! The exit code ([`Summary::exit_code`]) combines [`ERROR_OBJECT`],
//! [`ERROR_REACHABLE`], [`ERROR_PACK`], [`ERROR_REFS`] and
//! [`ERROR_COMMIT_GRAPH`] like git's.

mod links;
pub mod messages;
mod objects;
mod refs;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use ferabido_hash::{HashKind, ObjectId};
use ferabido_object::ObjectKind;
use ferabido_object::fsck::{MsgId, Severity, SpecialFile};
use ferabido_progress::Meters;

use crate::{Diagnostic, Error, Repo};
use links::{Links, Span};

pub use refs::ReadIndex;

/// Bad objects.
pub const ERROR_OBJECT: i32 = 1;
/// Missing objects or unreachable pointers.
pub const ERROR_REACHABLE: i32 = 2;
/// Bad pack, reverse index, bitmap or multi-pack index files.
pub const ERROR_PACK: i32 = 4;
/// Bad references or indexes.
pub const ERROR_REFS: i32 = 8;
/// A bad commit-graph.
pub const ERROR_COMMIT_GRAPH: i32 = 16;

/// What to check and report, as `git fsck` takes it.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// `--verbose`: report every step ([`Event::Step`]).
    pub verbose: bool,
    /// `--unreachable`: report every unreachable object
    /// ([`Event::Unreachable`]) instead of the dangling ones.
    pub unreachable: bool,
    /// `--dangling`: report dangling objects ([`Event::Dangling`]).
    pub dangling: bool,
    /// `--tags`: report tags ([`Event::Tagged`]).
    pub tags: bool,
    /// `--root`: report root commits ([`Event::Root`]).
    pub root: bool,
    /// `--cache`: the indexes are heads also when heads are named.
    pub cache: bool,
    /// `--reflogs`: reflog entries are heads.
    pub reflogs: bool,
    /// `--full`: check the objects of the alternates too.
    pub full: bool,
    /// `--connectivity-only`: read only what the links need.
    pub connectivity_only: bool,
    /// `--strict`: informational findings are errors.
    pub strict: bool,
    /// `--lost-found`: write the dangling objects to `lost-found`.
    pub lost_found: bool,
    /// `--name-objects`: name reachable objects in reports.
    pub name_objects: bool,
    /// `--references`: check the reference database.
    pub references: bool,
    /// Where progress meters are drawn (hidden: none).
    pub meters: Meters,
    /// Stop early when cancelled (checked between objects); the caller
    /// sees [`Checker::cancelled`] and must not trust the events since.
    pub cancel: Option<ferabido_progress::callback::Cancel>,
}

impl Options {
    /// git's defaults: dangling objects, reflogs, alternates and the
    /// reference database on, meters hidden.
    pub fn new() -> Options {
        Options {
            dangling: true,
            reflogs: true,
            full: true,
            references: true,
            ..Options::default()
        }
    }
}

/// A verbose step ([`Options::verbose`]).
#[derive(Clone, Copy, Debug)]
pub enum Step<'a> {
    /// `Checking ref database`.
    RefDatabase,
    /// `Checking references consistency`.
    RefsConsistency,
    /// `Checking <name>` (a reference).
    Ref(&'a str),
    /// `Checking packed-refs file <path>`.
    PackedRefs(&'a Path),
    /// `Checking object directory` (or `directories`).
    ObjectDirectories {
        /// More than one directory.
        several: bool,
    },
    /// `Checking <kind> <id>`.
    Object {
        /// The object.
        id: &'a ObjectId,
        /// Its type.
        kind: ObjectKind,
    },
    /// `Checking <id>`: an object of the table, after `Connectivity`.
    Id(&'a ObjectId),
    /// `Checking reflog <old>-><new>`.
    Reflog {
        /// The old value.
        old: &'a ObjectId,
        /// The new value.
        new: &'a ObjectId,
    },
    /// `Checking cache tree of <index>`.
    CacheTree(&'a str),
    /// `Checking connectivity (<n> objects)`.
    Connectivity {
        /// git's object table size.
        objects: usize,
    },
}

/// Something the checker found or does, in the order git reports it.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum Event<'a> {
    /// A verbose step.
    Step(Step<'a>),
    /// A finding about a reference file (`<level>: <name>: <id>: <detail>`).
    Reference {
        /// The reference.
        name: &'a str,
        /// The message id.
        id: MsgId,
        /// [`Severity::Error`] or [`Severity::Warn`].
        severity: Severity,
        /// What is wrong.
        detail: &'a str,
    },
    /// A loose object that cannot be read or does not hash to its name.
    CorruptLoose {
        /// The object.
        id: &'a ObjectId,
        /// Its file.
        path: &'a Path,
        /// Why.
        error: &'a ferabido_odb::Error,
    },
    /// A pack that cannot be read or whose checksums are wrong.
    BadPack {
        /// The pack.
        pack: &'a Path,
        /// Why.
        error: &'a ferabido_pack::Error,
    },
    /// A packed object whose content does not hash to its name.
    PackedHashMismatch {
        /// The object.
        id: &'a ObjectId,
        /// What it hashes to, when it could be read.
        actual: Option<ObjectId>,
        /// The pack.
        pack: &'a Path,
        /// The offset of the entry.
        offset: u64,
    },
    /// A packed object that cannot be read.
    PackedUnreadable {
        /// The object.
        id: &'a ObjectId,
        /// Why.
        error: &'a ferabido_pack::Error,
    },
    /// A tree that cannot be parsed for its links (`error: <cause>`).
    TreeError {
        /// The tree.
        id: &'a ObjectId,
        /// Why.
        cause: &'a str,
    },
    /// An object whose links are broken.
    BrokenLinks {
        /// The object.
        id: &'a ObjectId,
        /// Its type.
        kind: ObjectKind,
    },
    /// An object is referred to as another type than it has (or was
    /// referred to before).
    TypeMismatch {
        /// The object.
        id: &'a ObjectId,
        /// The type it has.
        is: ObjectKind,
        /// The type wanted.
        expected: ObjectKind,
    },
    /// A root commit ([`Options::root`]).
    Root {
        /// The commit.
        id: &'a ObjectId,
    },
    /// A tag ([`Options::tags`]).
    Tagged {
        /// The tag object.
        tag: &'a ObjectId,
        /// What it points to.
        target: &'a ObjectId,
        /// The type of the target.
        kind: ObjectKind,
        /// The tag name.
        name: &'a [u8],
    },
    /// The content of an object fails a check of fsck-msgids.
    Object {
        /// The object.
        id: &'a ObjectId,
        /// Its type.
        kind: ObjectKind,
        /// The message id.
        msg_id: MsgId,
        /// [`Severity::Error`] or [`Severity::Warn`].
        severity: Severity,
        /// What is wrong.
        detail: &'a str,
        /// The cause, printed on its own line before an error.
        cause: Option<&'a ferabido_object::Error>,
    },
    /// A head named by the caller that is not an object name.
    InvalidParameter {
        /// The argument.
        arg: &'a str,
    },
    /// A head (reference or argument) whose object does not exist.
    InvalidPointer {
        /// The head.
        name: &'a str,
        /// The object.
        id: &'a ObjectId,
    },
    /// A branch that does not point to a commit.
    NotACommit {
        /// The branch.
        name: &'a str,
    },
    /// A reflog entry whose object does not exist.
    InvalidReflogEntry {
        /// The reference of the reflog.
        name: &'a str,
        /// The object.
        id: &'a ObjectId,
    },
    /// An index that cannot be read.
    IndexUnreadable {
        /// The index file.
        path: &'a Path,
        /// Why.
        error: &'a ferabido_index::Error,
    },
    /// A cache tree entry of an index whose tree does not exist.
    InvalidCacheTree {
        /// The tree.
        id: &'a ObjectId,
        /// The index, as git names it.
        index: &'a str,
    },
    /// No heads were found.
    NoDefaultReferences,
    /// A reachable object refers to one that does not exist.
    BrokenLink {
        /// The referring object.
        from: &'a ObjectId,
        /// Its type.
        from_kind: Option<ObjectKind>,
        /// Its name ([`Options::name_objects`]).
        from_name: Option<&'a str>,
        /// The missing object.
        to: &'a ObjectId,
        /// Its type, as the link says.
        to_kind: ObjectKind,
        /// Its name ([`Options::name_objects`]).
        to_name: Option<&'a str>,
    },
    /// A problem of a multi-pack index.
    Midx(ferabido_pack::Notice<'a>),
    /// A multi-pack index that cannot be opened.
    MidxUnreadable {
        /// Why.
        error: &'a ferabido_pack::midx::OpenError,
    },
    /// A bad reverse index.
    RevIndexInvalid {
        /// The pack.
        pack: &'a Path,
        /// The problems found.
        problems: &'a [String],
    },
    /// A reverse index that cannot be read.
    RevIndexUnreadable {
        /// The pack.
        pack: &'a Path,
        /// Why.
        error: &'a str,
    },
    /// A bitmap with a bad checksum.
    BitmapChecksum {
        /// The bitmap file.
        path: &'a Path,
    },
    /// A reachable object that does not exist.
    Missing {
        /// The object.
        id: &'a ObjectId,
        /// Its type, as the links say.
        kind: Option<ObjectKind>,
        /// Its name ([`Options::name_objects`]).
        name: Option<&'a str>,
    },
    /// An unreachable object ([`Options::unreachable`]).
    Unreachable {
        /// The object.
        id: &'a ObjectId,
        /// Its type.
        kind: ObjectKind,
        /// No other object refers to it.
        dangling: bool,
    },
    /// A dangling object ([`Options::dangling`]).
    Dangling {
        /// The object.
        id: &'a ObjectId,
        /// Its type.
        kind: ObjectKind,
    },
    /// A line of the verification of the commit-graph.
    CommitGraph {
        /// The line.
        line: &'a str,
    },
}

/// The callback the events go to.
pub type Emit<'e> = dyn FnMut(Event<'_>) + 'e;

/// What a run found, in sum.
#[derive(Clone, Copy, Debug, Default)]
pub struct Summary {
    /// git's exit code: the `ERROR_*` bits.
    pub exit_code: i32,
    /// Objects that exist and were read.
    pub objects: u64,
}

// Flags per object.
const HAS: u8 = 1;
const USED: u8 = 2;
const REACHABLE: u8 = 4;
const PROMISOR: u8 = 16;
/// Entries of [`Checker::number`]'s cache (a power of two).
const NUM_CACHE: usize = 65536;
/// Where the kind starts in a flags byte.
const KIND_BITS: u8 = 5;

/// Link codes: the target's number with its type in the top two bits.
const KIND_SHIFT: u32 = 30;
const NUM_MASK: u32 = (1 << KIND_SHIFT) - 1;

/// The number of `id` among the sorted `ids` (`fan` as in
/// [`Checker::set_ids`]), if it is one of them.
fn num_in(fan: &[u32], ids: &[ObjectId], id: &ObjectId) -> Option<u32> {
    let b = id.as_bytes();
    let p = usize::from(b[0]) << 8 | usize::from(b[1]);
    let (mut lo, mut hi) = (fan[p] as usize, fan[p + 1] as usize);
    // Compare the leading eight bytes as a number first (ids are
    // sorted, so their leading bytes are too).
    let lead = |b: &[u8]| u64::from_be_bytes(b[..8].try_into().expect("ids are longer"));
    let want = lead(b);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let have = ids[mid].as_bytes();
        let order = match lead(have).cmp(&want) {
            std::cmp::Ordering::Equal => have.cmp(b),
            other => other,
        };
        match order {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal if ids[mid].kind() == id.kind() => {
                return Some(mid as u32);
            }
            std::cmp::Ordering::Equal => break,
        }
    }
    None
}

fn kind_code(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Commit => 0,
        ObjectKind::Tree => 1,
        ObjectKind::Blob => 2,
        ObjectKind::Tag => 3,
    }
}

fn code_kind(code: u8) -> ObjectKind {
    match code & 3 {
        0 => ObjectKind::Commit,
        1 => ObjectKind::Tree,
        2 => ObjectKind::Blob,
        _ => ObjectKind::Tag,
    }
}

/// One run of the checker.
pub struct Checker {
    opts: Options,
    hash: HashKind,
    errors: i32,
    severities: HashMap<MsgId, Severity>,
    skip: HashSet<ObjectId>,
    /// `fsck.largePathname` limit.
    max_pathname_len: usize,
    /// `core.bigFileThreshold`: larger blobs are checked as streams.
    big_file_threshold: u64,
    /// `.gitattributes` / `.gitmodules` blobs named by trees.
    special: Vec<(ObjectId, SpecialFile)>,
    /// The objects found on disk, sorted: their numbers.
    ids: std::sync::Arc<Vec<ObjectId>>,
    /// `fan[p]`: the first number whose id starts with more than the
    /// 16-bit prefix `p - 1`.
    fan: std::sync::Arc<Vec<u32>>,
    /// Objects only referred to, numbered after `ids`.
    extra: ferabido_hash::OidMap<u32>,
    extra_ids: Vec<ObjectId>,
    /// Recently numbered ids, see [`Checker::number`].
    num_cache: Box<[Option<(ObjectId, u32)>]>,
    /// Per number: the flags, and in the bits from [`KIND_BITS`] up 0
    /// (kind unknown) or the kind code + 1 (one array: both are looked at
    /// for every link).
    flags: Vec<u8>,
    /// Per number: where its links are in `links`.
    spans: Vec<Span>,
    links: Links,
    /// With `name_objects`: the end of each link's path in `path_bytes`.
    link_path_end: Vec<u32>,
    path_bytes: Vec<u8>,
    /// With `name_objects`: how reachable objects are named.
    names: Vec<Option<Box<str>>>,
    heads: Vec<u32>,
    default_refs: usize,
    any_promisor: bool,
    /// `connectivity_only`: the objects of the stores in the order git
    /// goes through them (with repeats).
    store_seq: Vec<u32>,
    /// Without `connectivity_only`: the objects in the order they are read.
    scan_seq: Vec<u32>,
    /// Whether the heads being added are looked up with their type known.
    typed_lookups: u8,
    /// The objects the refs name: looked up before the objects are read.
    ref_tips: Vec<u32>,
    /// `connectivity_only`: whether the lookups of the heads are logged,
    /// and the log.
    logging: bool,
    lookup_log: Vec<(u32, u8)>,
    /// `connectivity_only`: git's object table after all lookups: the
    /// objects in slot order, and the number of slots.
    table: Option<(Vec<u32>, usize)>,
    objects: u64,
}

impl Checker {
    /// A checker for `repo`, with the `fsck.*` configuration read.
    ///
    /// # Errors
    /// A bad `fsck.<msg-id>` setting or an unreadable `fsck.skipList`, as
    /// git dies on them.
    pub fn new(repo: &Repo, opts: Options) -> Result<Checker, Error> {
        let cfg = read_config(repo)?;
        Ok(Checker {
            hash: repo.hash,
            errors: 0,
            severities: cfg.severities,
            skip: cfg.skip,
            max_pathname_len: cfg.max_pathname_len,
            big_file_threshold: repo.odb.big_file_threshold(),
            special: Vec::new(),
            ids: std::sync::Arc::new(Vec::new()),
            fan: std::sync::Arc::new(Vec::new()),
            extra: ferabido_hash::OidMap::default(),
            extra_ids: Vec::new(),
            num_cache: vec![None; 256].into_boxed_slice(),
            flags: Vec::new(),
            spans: Vec::new(),
            links: Links::default(),
            link_path_end: Vec::new(),
            path_bytes: Vec::new(),
            names: Vec::new(),
            heads: Vec::new(),
            default_refs: 0,
            any_promisor: false,
            store_seq: Vec::new(),
            scan_seq: Vec::new(),
            typed_lookups: 0,
            ref_tips: Vec::new(),
            logging: false,
            lookup_log: Vec::new(),
            table: None,
            objects: 0,
            opts,
        })
    }

    /// The options of the run.
    pub fn options(&self) -> &Options {
        &self.opts
    }

    /// Whether [`Options::cancel`] was cancelled.
    pub fn cancelled(&self) -> bool {
        self.opts
            .cancel
            .as_ref()
            .is_some_and(ferabido_progress::callback::Cancel::is_cancelled)
    }

    /// The `ERROR_*` bits so far.
    pub fn exit_code(&self) -> i32 {
        self.errors
    }

    /// The severity of a finding, after configuration and `strict`.
    pub fn severity(&self, id: MsgId) -> Severity {
        severity_of(&self.severities, self.opts.strict, id)
    }

    /// Number the objects found on disk (`ids` must be sorted and
    /// without duplicates).
    fn set_ids(&mut self, ids: Vec<ObjectId>) {
        let n = ids.len();
        assert!(n < NUM_MASK as usize, "too many objects");
        // A cache of the size of the repository, up to NUM_CACHE entries
        // (40 bytes each: 2.6 MiB written at once for a small one).
        let size = n.next_power_of_two().clamp(256, NUM_CACHE);
        if self.num_cache.len() == size {
            self.num_cache.fill(None);
        } else {
            self.num_cache = vec![None; size].into_boxed_slice();
        }
        let mut fan = vec![0u32; 65537];
        for id in &ids {
            let b = id.as_bytes();
            fan[(usize::from(b[0]) << 8 | usize::from(b[1])) + 1] += 1;
        }
        for i in 1..fan.len() {
            fan[i] += fan[i - 1];
        }
        self.fan = std::sync::Arc::new(fan);
        self.ids = std::sync::Arc::new(ids);
        self.flags = vec![0; n];
        self.spans = vec![Span::default(); n];
        if self.opts.name_objects {
            self.names = vec![None; n];
        }
    }

    /// The number of `id`, if it has one.
    fn num(&self, id: &ObjectId) -> Option<u32> {
        num_in(&self.fan, &self.ids, id).or_else(|| self.extra.get(id).copied())
    }

    /// The number of `id`, given one if it has none.
    fn number(&mut self, id: &ObjectId) -> u32 {
        // Neighbouring trees in a pack are mostly versions of one
        // directory and name the same objects: a small cache that stays
        // in the processor's cache saves most of the searches in `ids`.
        let b = id.as_bytes();
        let slot = (usize::from(b[2]) << 8 | usize::from(b[3])) & (self.num_cache.len() - 1);
        if let Some((cached, n)) = &self.num_cache[slot] {
            if cached == id {
                return *n;
            }
        }
        if let Some(n) = self.num(id) {
            self.num_cache[slot] = Some((*id, n));
            return n;
        }
        let n = (self.ids.len() + self.extra_ids.len()) as u32;
        assert!(n < NUM_MASK, "too many objects");
        self.extra.insert(*id, n);
        self.extra_ids.push(*id);
        self.num_cache[slot] = Some((*id, n));
        self.flags.push(0);
        self.spans.push(Span::default());
        if self.opts.name_objects {
            self.names.push(None);
        }
        n
    }

    /// The number of `id`, entered into the object table on first use.
    fn touch(&mut self, id: &ObjectId) -> u32 {
        let n = self.number(id);
        if self.logging {
            self.lookup_log.push((n, self.typed_lookups));
        }
        n
    }

    fn id(&self, n: u32) -> &ObjectId {
        let n = n as usize;
        if n < self.ids.len() {
            &self.ids[n]
        } else {
            &self.extra_ids[n - self.ids.len()]
        }
    }

    fn has(&self, n: u32) -> bool {
        self.flags[n as usize] & HAS != 0
    }

    fn kind_of(&self, n: u32) -> Option<ObjectKind> {
        match self.flags[n as usize] >> KIND_BITS {
            0 => None,
            k => Some(code_kind(k - 1)),
        }
    }

    fn set_kind(&mut self, n: u32, kind: ObjectKind) {
        let f = &mut self.flags[n as usize];
        *f = (*f & ((1 << KIND_BITS) - 1)) | (kind_code(kind) + 1) << KIND_BITS;
    }

    /// Whether `id` exists.
    fn exists(&self, id: &ObjectId) -> bool {
        self.num(id).is_some_and(|n| self.has(n))
    }

    /// Whether `id` is missing but promised by a promisor remote.
    fn promised(&self, id: &ObjectId) -> bool {
        self.any_promisor
            && self
                .num(id)
                .is_some_and(|n| self.flags[n as usize] & (HAS | PROMISOR) == PROMISOR)
    }

    fn name(&self, n: u32) -> Option<&str> {
        if !self.opts.name_objects {
            return None;
        }
        self.names[n as usize].as_deref()
    }

    /// A head of the reachability walk, named `name`.
    fn push_head(&mut self, n: u32, name: impl FnOnce() -> String) {
        if self.opts.name_objects && self.names[n as usize].is_none() {
            self.names[n as usize] = Some(name().into_boxed_str());
        }
        self.heads.push(n);
    }

    /// A head named by the caller: `resolved` is its object, `None` when
    /// `arg` is not an object name.
    pub fn head_argument(&mut self, arg: &str, resolved: Option<ObjectId>, emit: &mut Emit<'_>) {
        let Some(oid) = resolved else {
            emit(Event::InvalidParameter { arg });
            self.errors |= ERROR_OBJECT;
            return;
        };
        let has = self.exists(&oid);
        if !has && self.promised(&oid) {
            self.default_refs += 1;
            return;
        }
        if !has {
            emit(Event::InvalidPointer {
                name: arg,
                id: &oid,
            });
            self.errors |= ERROR_REACHABLE;
            return;
        }
        self.default_refs += 1;
        let n = self.touch(&oid);
        self.push_head(n, || arg.to_owned());
    }

    /// Mark what the heads reach, verify the pack files, report the
    /// objects, write `lost-found` and verify the commit-graph.
    ///
    /// # Errors
    /// A `lost-found` file that cannot be written.
    pub fn finish(mut self, repo: &Repo, emit: &mut Emit<'_>) -> Result<Summary, Error> {
        if self.cancelled() {
            return Ok(Summary::default());
        }
        if self.default_refs == 0 {
            emit(Event::NoDefaultReferences);
        }
        self.walk(repo, emit);
        if self.cancelled() {
            return Ok(Summary::default());
        }
        if !self.opts.connectivity_only {
            self.errors |= verify_midx(repo, &self.opts.meters, emit);
            self.errors |= verify_rev_and_bitmaps(repo, emit);
        }
        self.report(repo, emit)?;
        if crate::commit_graph::enabled(&repo.config) {
            let objects = crate::maintenance::commit_graph::DbObjects { odb: &repo.odb };
            let load = crate::commit_graph::load_options(&repo.config, repo.hash);
            for dir in repo.object_dirs() {
                let mut dirs = vec![dir.clone()];
                dirs.extend(repo.object_dirs_env().resolve_alternates(&dir));
                let outcome = ferabido_commitgraph::verify::verify(
                    &objects,
                    &dir,
                    &dirs,
                    load,
                    false,
                    &self.opts.meters,
                    &mut |line| emit(Event::CommitGraph { line }),
                );
                if !matches!(outcome, ferabido_commitgraph::verify::Outcome::Exit(0)) {
                    self.errors |= ERROR_COMMIT_GRAPH;
                }
            }
        }
        Ok(Summary {
            exit_code: self.errors,
            objects: self.objects,
        })
    }

    /// Reachability: depth first, the last head first. Objects are marked
    /// (and named) when they are first met; a missing object is reported
    /// as a broken link of the object that met it first.
    fn walk(&mut self, repo: &Repo, emit: &mut Emit<'_>) {
        let mut stack: Vec<u32> = Vec::new();
        for i in 0..self.heads.len() {
            let n = self.heads[i];
            let f = &mut self.flags[n as usize];
            if *f & REACHABLE == 0 {
                *f |= REACHABLE;
                stack.push(n);
            }
        }
        let heads = std::mem::take(&mut self.heads);
        // Parents of shallow commits are not there by design.
        let shallow: HashSet<ObjectId> = std::fs::read(repo.setup.common_dir.join("shallow"))
            .map(|d| {
                d.split(|&b| b == b'\n')
                    .filter_map(|l| ObjectId::from_hex(self.hash, l).ok())
                    .collect()
            })
            .unwrap_or_default();
        let names = self.opts.name_objects;
        let mut steps = 0u32;
        // Out of `self` while the flags change.
        let links = std::mem::take(&mut self.links);
        let mut seen = Vec::new();
        while let Some(n) = stack.pop() {
            steps = steps.wrapping_add(1);
            if steps % 4096 == 0 && self.cancelled() {
                self.links = links;
                return;
            }
            if !self.has(n) {
                continue;
            }
            let kind = self.kind_of(n);
            let is_shallow = !shallow.is_empty() && shallow.contains(self.id(n));
            let span = self.spans[n as usize];
            if !names && !is_shallow {
                // No names to give and every link followed: a list of
                // pieces is followed piece by piece, each piece once.
                links.for_each_new(span, &mut seen, &mut |code| {
                    self.follow(n, kind, code, &mut stack, emit);
                });
                continue;
            }
            let mut parent_no = 0;
            let mut i = 0;
            links.for_each(span, &mut |code| {
                i += 1;
                let t = code & NUM_MASK;
                let link_kind = code_kind((code >> KIND_SHIFT) as u8);
                if is_shallow && kind == Some(ObjectKind::Commit) && link_kind == ObjectKind::Commit
                {
                    return;
                }
                if names {
                    let li = Links::raw_index(span, i - 1);
                    let child = self.names[n as usize].as_deref().and_then(|name| {
                        let from = if li == 0 {
                            0
                        } else {
                            self.link_path_end[li - 1]
                        };
                        let bytes =
                            &self.path_bytes[from as usize..self.link_path_end[li] as usize];
                        let path = (!bytes.is_empty()).then(|| String::from_utf8_lossy(bytes));
                        child_name(name, kind, link_kind, path.as_deref(), &mut parent_no)
                    });
                    if self.names[t as usize].is_none() {
                        self.names[t as usize] = child.map(String::into_boxed_str);
                    }
                }
                self.follow(n, kind, code, &mut stack, emit);
            });
        }
        self.links = links;
        // The order of git's object table only matters for what is
        // reported; replaying it looks up every link once more.
        self.table = Some(if self.reports_any() {
            self.replay_lookups(&heads, &shallow)
        } else {
            (Vec::new(), 0)
        });
    }

    /// Follow link `code` of `n` (of type `kind`) in the walk: as the
    /// loop of [`Checker::walk`] does without names.
    fn follow(
        &mut self,
        n: u32,
        kind: Option<ObjectKind>,
        code: u32,
        stack: &mut Vec<u32>,
        emit: &mut Emit<'_>,
    ) {
        let t = code & NUM_MASK;
        let link_kind = code_kind((code >> KIND_SHIFT) as u8);
        if self.flags[t as usize] >> KIND_BITS == 0 {
            self.set_kind(t, link_kind);
        }
        let tf = self.flags[t as usize];
        if tf & REACHABLE != 0 || tf & (HAS | PROMISOR) == PROMISOR {
            return;
        }
        self.flags[t as usize] |= REACHABLE;
        if tf & HAS != 0 {
            stack.push(t);
        } else {
            emit(Event::BrokenLink {
                from: self.id(n),
                from_kind: kind,
                from_name: self.name(n),
                to: self.id(t),
                to_kind: link_kind,
                to_name: self.name(t),
            });
            self.errors |= ERROR_REACHABLE;
        }
    }

    /// Whether [`Checker::report`] has anything to say (see there).
    fn reports_any(&self) -> bool {
        if self.opts.verbose {
            return true;
        }
        let dangling = self.opts.dangling || self.opts.lost_found;
        self.flags.iter().any(|&f| {
            if f & REACHABLE != 0 {
                f & (HAS | PROMISOR) == 0
            } else {
                f & HAS != 0 && (self.opts.unreachable || dangling && f & USED == 0)
            }
        })
    }

    /// git's object table after the lookups git makes, in the order
    /// observed (see [`Replay`]). Returns the objects in slot order and the
    /// table size.
    fn replay_lookups(&self, heads: &[u32], shallow: &HashSet<ObjectId>) -> (Vec<u32>, usize) {
        let mut r = Replay {
            c: self,
            shallow,
            table: ObjTable::default(),
            state: vec![0u8; self.flags.len()],
        };
        for &n in &self.ref_tips {
            r.parse_by_id(n);
        }
        if self.opts.connectivity_only {
            for &n in &self.store_seq {
                r.lookup(n);
            }
        } else {
            // Every object is read, parsed and its references looked up.
            for &n in &self.scan_seq {
                r.lookup_typed(n);
                match self.kind_of(n) {
                    Some(ObjectKind::Commit | ObjectKind::Tag) => {
                        if r.state[n as usize] & Replay::PARSED == 0 {
                            r.parse_references(n);
                        }
                    }
                    Some(ObjectKind::Tree) => {
                        self.links.for_each(self.spans[n as usize], &mut |code| {
                            r.lookup_typed(code & NUM_MASK);
                        });
                    }
                    _ => {}
                }
            }
        }
        for &(n, typed) in &self.lookup_log {
            match typed {
                1 => r.lookup_typed(n),
                2 => r.lookup(n),
                _ => r.parse_by_id(n),
            }
        }
        // Reachability: a list of objects to visit, the last first.
        let mut pending: Vec<u32> = Vec::with_capacity(heads.len());
        for &h in heads {
            if r.state[h as usize] & Replay::SEEN == 0 {
                r.state[h as usize] |= Replay::SEEN;
                pending.push(h);
            }
        }
        while let Some(n) = pending.pop() {
            if r.state[n as usize] & Replay::KNOWN == 0 {
                r.parse_by_id(n);
            }
            if !self.has(n) {
                continue;
            }
            match self.kind_of(n) {
                Some(ObjectKind::Commit) | Some(ObjectKind::Tag) => {
                    if r.state[n as usize] & Replay::PARSED == 0 {
                        r.parse_references(n);
                    }
                    self.links.for_each(self.spans[n as usize], &mut |code| {
                        if !r.skip_link(n, code) {
                            r.push(&mut pending, code & NUM_MASK);
                        }
                    });
                }
                Some(ObjectKind::Tree) => {
                    self.links.for_each(self.spans[n as usize], &mut |code| {
                        let t = code & NUM_MASK;
                        r.lookup_typed(t);
                        r.push(&mut pending, t);
                    });
                }
                _ => {}
            }
        }
        if self.opts.connectivity_only {
            // The second pass over the objects of the stores: what is not
            // reachable has its references looked up once.
            for &n in &self.store_seq {
                r.lookup(n);
                if r.state[n as usize] & Replay::SEEN != 0 {
                    continue;
                }
                match self.kind_of(n) {
                    Some(ObjectKind::Commit) | Some(ObjectKind::Tag) => {
                        if r.state[n as usize] & Replay::PARSED == 0 {
                            r.parse_references(n);
                        }
                    }
                    Some(ObjectKind::Tree) => {
                        self.links.for_each(self.spans[n as usize], &mut |code| {
                            r.lookup_typed(code & NUM_MASK);
                        });
                    }
                    _ => {}
                }
            }
        }
        let size = r.table.slots.len();
        let mut slots = r.table.slots;
        slots.retain(|&e| e != ObjTable::EMPTY);
        (slots, size)
    }

    /// Report missing objects and unreachable ones in hash table order.
    fn report(&mut self, repo: &Repo, emit: &mut Emit<'_>) -> Result<(), Error> {
        let (order, size) = self.table.take().unwrap_or_default();
        if self.opts.verbose {
            emit(Event::Step(Step::Connectivity { objects: size }));
        }
        let mut lost: Vec<(u32, ObjectKind)> = Vec::new();
        for n in order {
            let f = self.flags[n as usize];
            let id = self.id(n);
            if self.opts.verbose {
                emit(Event::Step(Step::Id(id)));
            }
            if f & REACHABLE != 0 {
                if f & HAS == 0 && f & PROMISOR == 0 {
                    emit(Event::Missing {
                        id,
                        kind: self.kind_of(n),
                        name: self.name(n),
                    });
                    self.errors |= ERROR_REACHABLE;
                }
                continue;
            }
            if f & HAS == 0 {
                continue;
            }
            let kind = self.kind_of(n).expect("existing objects have a type");
            let dangling = f & USED == 0;
            if self.opts.unreachable {
                emit(Event::Unreachable { id, kind, dangling });
            } else if dangling && self.opts.dangling {
                emit(Event::Dangling { id, kind });
            }
            if dangling && self.opts.lost_found {
                lost.push((n, kind));
            }
        }
        if !lost.is_empty() {
            self.write_lost_found(repo, &lost)?;
        }
        Ok(())
    }

    /// `lost_found`: dangling commits to `lost-found/commit/<id>`, other
    /// objects to `lost-found/other/<id>` (blobs with their content,
    /// others with their id).
    fn write_lost_found(&self, repo: &Repo, lost: &[(u32, ObjectKind)]) -> Result<(), Error> {
        let base: PathBuf = repo.setup.common_dir.join("lost-found");
        for &(n, kind) in lost {
            let oid = self.id(n);
            let dir = base.join(if kind == ObjectKind::Commit {
                "commit"
            } else {
                "other"
            });
            let _ = std::fs::create_dir_all(&dir);
            let path = dir.join(oid.to_string());
            let content = if kind == ObjectKind::Blob {
                match repo.odb.read_unreplaced(oid) {
                    Ok(Some(o)) => o.data,
                    _ => continue,
                }
            } else {
                format!("{oid}\n").into_bytes()
            };
            if std::fs::write(&path, content).is_err() {
                return Err(Error::fatal(messages::could_not_create_lost_found(
                    &path.display().to_string(),
                )));
            }
        }
        Ok(())
    }
}

/// The severity of finding `id` after the configured `severities` and
/// `strict` (fatal ones are errors, informational ones warnings).
fn severity_of(severities: &HashMap<MsgId, Severity>, strict: bool, id: MsgId) -> Severity {
    let sev = severities
        .get(&id)
        .copied()
        .unwrap_or_else(|| id.default_severity());
    match sev {
        Severity::Fatal => Severity::Error,
        Severity::Warn if strict => Severity::Error,
        Severity::Info => Severity::Warn,
        s => s,
    }
}

/// Everything [`Checker`] does for the default heads (all refs, the
/// reflogs, the indexes), with the reference database checked as git's
/// files backend is (a reftable stack is not checked here).
///
/// # Errors
/// As [`Checker::new`] and [`Checker::finish`].
pub fn run(
    repo: &Repo,
    opts: Options,
    read_index: &ReadIndex<'_>,
    emit: &mut Emit<'_>,
) -> Result<Summary, Error> {
    let mut c = Checker::new(repo, opts)?;
    c.check_references(repo, None, emit);
    c.scan_objects(repo, emit);
    c.default_heads(repo, emit);
    c.index_heads(repo, read_index, emit);
    c.finish(repo, emit)
}

/// The name of a link target of an object named `name`.
fn child_name(
    name: &str,
    kind: Option<ObjectKind>,
    link_kind: ObjectKind,
    path: Option<&str>,
    parent_no: &mut usize,
) -> Option<String> {
    match kind? {
        ObjectKind::Commit => match link_kind {
            ObjectKind::Tree => Some(format!("{name}:")),
            _ => {
                *parent_no += 1;
                if *parent_no == 1 {
                    Some(first_parent_name(name))
                } else {
                    Some(format!("{name}^{parent_no}"))
                }
            }
        },
        ObjectKind::Tag => Some(name.to_string()),
        ObjectKind::Tree => path.map(|p| format!("{name}{p}")),
        ObjectKind::Blob => None,
    }
}

/// `X` -> `X^`, `X^` -> `X~2`, `X~n` -> `X~(n+1)`.
fn first_parent_name(name: &str) -> String {
    if let Some(i) = name.rfind('~') {
        if let Ok(n) = name[i + 1..].parse::<u64>() {
            return format!("{}~{}", &name[..i], n + 1);
        }
    }
    if let Some(base) = name.strip_suffix('^') {
        return format!("{base}~2");
    }
    format!("{name}^")
}

/// The lookups git makes in its object table while fsck runs, replayed:
/// a lookup of an object enters it, or moves it to its first slot; "typed"
/// lookups (by a reference with a type) and a parse of an object by id
/// look the same, they only differ in how many there are.
struct Replay<'a> {
    c: &'a Checker,
    shallow: &'a HashSet<ObjectId>,
    table: ObjTable,
    /// Per number: [`Replay::KNOWN`], [`Replay::PARSED`], [`Replay::SEEN`].
    state: Vec<u8>,
}

impl Replay<'_> {
    /// The type of the object is known to git.
    const KNOWN: u8 = 1;
    /// The references of the commit or tag were looked up.
    const PARSED: u8 = 2;
    /// Reachable: on the list of objects to visit.
    const SEEN: u8 = 4;

    fn lookup(&mut self, n: u32) {
        let c = self.c;
        self.table.lookup(n, &|n| {
            let b = c.id(n).as_bytes();
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        });
    }

    fn lookup_typed(&mut self, n: u32) {
        self.lookup(n);
        self.state[n as usize] |= Self::KNOWN;
    }

    /// Parents of a shallow commit are not looked at.
    fn skip_link(&self, n: u32, code: u32) -> bool {
        !self.shallow.is_empty()
            && code_kind((code >> KIND_SHIFT) as u8) == ObjectKind::Commit
            && self.c.kind_of(n) == Some(ObjectKind::Commit)
            && self.shallow.contains(self.c.id(n))
    }

    /// Read a commit or tag: look up what it refers to (the tree and the
    /// parents in header order, the tagged object).
    fn parse_references(&mut self, n: u32) {
        self.state[n as usize] |= Self::PARSED;
        let c = self.c;
        c.links.for_each(c.spans[n as usize], &mut |code| {
            if !self.skip_link(n, code) {
                self.lookup_typed(code & NUM_MASK);
            }
        });
    }

    /// An object named by id, its type not known yet: one lookup, and for
    /// an object that exists, depending on its type, more.
    fn parse_by_id(&mut self, n: u32) {
        self.lookup(n);
        if !self.c.has(n) {
            return;
        }
        if self.state[n as usize] & Self::KNOWN != 0 {
            // The type is known: only the content is read.
            if matches!(
                self.c.kind_of(n),
                Some(ObjectKind::Commit | ObjectKind::Tag)
            ) && self.state[n as usize] & Self::PARSED == 0
            {
                self.parse_references(n);
            }
            return;
        }
        match self.c.kind_of(n) {
            Some(ObjectKind::Blob) => {
                self.lookup(n);
                self.lookup(n);
            }
            Some(kind) => {
                self.lookup(n);
                if matches!(kind, ObjectKind::Commit | ObjectKind::Tag) {
                    self.parse_references(n);
                }
            }
            None => {}
        }
        self.state[n as usize] |= Self::KNOWN;
    }

    /// Put a referenced object on the list when it is not on it and exists.
    fn push(&mut self, pending: &mut Vec<u32>, t: u32) {
        if self.state[t as usize] & Self::SEEN == 0 && self.c.has(t) {
            self.state[t as usize] |= Self::SEEN;
            pending.push(t);
        }
    }
}

/// git's object table with the lookups of objects as git makes them:
/// open addressing, a power of two slots; an object found away from its
/// first slot swaps places with the object there.
#[derive(Default)]
struct ObjTable {
    slots: Vec<u32>,
    count: usize,
}

impl ObjTable {
    const EMPTY: u32 = u32::MAX;

    /// Look `n` up and enter it when it is not in the table yet. `key`
    /// gives the first four bytes of the id of an object.
    fn lookup(&mut self, n: u32, key: &impl Fn(u32) -> u32) {
        if !self.slots.is_empty() {
            let mask = self.slots.len() - 1;
            let first = key(n) as usize & mask;
            let mut i = first;
            while self.slots[i] != Self::EMPTY {
                if self.slots[i] == n {
                    if i != first {
                        self.slots.swap(i, first);
                    }
                    return;
                }
                i = (i + 1) & mask;
            }
        }
        if self.slots.is_empty() || self.slots.len() - 1 <= self.count * 2 {
            let size = if self.slots.len() < 32 {
                32
            } else {
                self.slots.len() * 2
            };
            let old = std::mem::replace(&mut self.slots, vec![Self::EMPTY; size]);
            for e in old.into_iter().filter(|&e| e != Self::EMPTY) {
                self.put(e, key);
            }
        }
        self.put(n, key);
        self.count += 1;
    }

    fn put(&mut self, n: u32, key: &impl Fn(u32) -> u32) {
        let mask = self.slots.len() - 1;
        let mut i = key(n) as usize & mask;
        while self.slots[i] != Self::EMPTY {
            i = (i + 1) & mask;
        }
        self.slots[i] = n;
    }
}

/// The parsed `fsck.*` configuration.
struct Config {
    severities: HashMap<MsgId, Severity>,
    skip: HashSet<ObjectId>,
    max_pathname_len: usize,
}

/// `fsck.<msg-id>` severities (validated like git does), `fsck.skipList`
/// and the limit of `fsck.largePathname=<severity>:<length>`.
fn read_config(repo: &Repo) -> Result<Config, Error> {
    let mut cfg = Config {
        severities: HashMap::new(),
        skip: HashSet::new(),
        max_pathname_len: ferabido_object::fsck::Options::default().max_pathname_len,
    };
    for entry in repo.config.entries() {
        let name = String::from_utf8_lossy(&entry.name).into_owned();
        let Some(key) = name.strip_prefix("fsck.") else {
            continue;
        };
        if key.contains('.') {
            continue;
        }
        let value = match &entry.value {
            Some(v) => String::from_utf8_lossy(v).into_owned(),
            None => {
                return Err(Error::fatal(messages::unable_to_parse_config(&name))
                    .with_diagnostics(vec![Diagnostic::error(messages::missing_config_value(
                        &name,
                    ))]));
            }
        };
        if key == "skiplist" {
            cfg.skip = read_skiplist(repo.hash, &value)?;
            continue;
        }
        let large = MsgId::from_name(key) == Some(MsgId::LargePathname);
        let (sev_name, limit) = match value.split_once(':') {
            Some((s, n)) if large => (s, n.parse::<usize>().ok()),
            _ => (value.as_str(), None),
        };
        let key = key.to_ascii_lowercase();
        let Some((id, sev)) =
            ferabido_object::fsck::check_setting(&key, sev_name).map_err(Error::fatal)?
        else {
            continue;
        };
        if let Some(n) = limit {
            cfg.max_pathname_len = n;
        }
        cfg.severities.insert(id, sev);
    }
    Ok(cfg)
}

/// The ids of the skip list file `path` (relative to the current
/// directory, as git reads it), with git's messages for a missing file or
/// a bad line.
///
/// # Errors
/// The file cannot be read or has a bad line.
pub fn read_skiplist(hash: HashKind, path: &str) -> Result<HashSet<ObjectId>, Error> {
    let data =
        std::fs::read(path).map_err(|_| Error::fatal(messages::could_not_open_skiplist(path)))?;
    let ids = ferabido_object::fsck::parse_skiplist(hash, &data).map_err(Error::fatal)?;
    Ok(ids.into_iter().collect())
}

/// Check the `.rev` files and the trailing checksums of the `.bitmap`
/// files of the repository's packs and multi-pack index.
fn verify_rev_and_bitmaps(repo: &Repo, emit: &mut Emit<'_>) -> i32 {
    let pack_dir = ferabido_fs::path::join(&repo.object_dirs()[0], "pack");
    let mut names: Vec<String> = std::fs::read_dir(&pack_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    let mut errors = 0;
    for name in &names {
        let path = ferabido_fs::path::join(&pack_dir, name);
        if let Some(stem) = name.strip_suffix(".rev")
            && stem.starts_with("pack-")
        {
            let idx = ferabido_fs::path::join(&pack_dir, format!("{stem}.idx"));
            let Ok(index) = ferabido_pack::PackIndex::open(&idx, repo.hash) else {
                continue;
            };
            let pack = ferabido_fs::path::join(&pack_dir, format!("{stem}.pack"));
            match ferabido_pack::revindex::verify(&path, &index) {
                Ok(problems) if problems.is_empty() => {}
                Ok(problems) => {
                    emit(Event::RevIndexInvalid {
                        pack: &pack,
                        problems: &problems,
                    });
                    errors |= ERROR_PACK;
                }
                Err(e) => {
                    emit(Event::RevIndexUnreadable {
                        pack: &pack,
                        error: &e,
                    });
                    errors |= ERROR_PACK;
                }
            }
        } else if name.ends_with(".bitmap") {
            let Ok(data) = std::fs::read(&path) else {
                continue;
            };
            if !ferabido_pack::revindex::trailer_ok(&data, repo.hash) {
                emit(Event::BitmapChecksum { path: &path });
                errors |= ERROR_PACK;
            }
        }
    }
    errors
}

/// Verify the multi-pack index of the object directory and of every
/// alternate, as `git multi-pack-index verify` does (unless
/// `core.multiPackIndex` is off).
fn verify_midx(repo: &Repo, meters: &Meters, emit: &mut Emit<'_>) -> i32 {
    let enabled = repo
        .config
        .bool("core.multiPackIndex")
        .ok()
        .flatten()
        .unwrap_or(true);
    if !enabled {
        return 0;
    }
    let mut errors = 0;
    for dir in repo.object_dirs() {
        let mut notice = |n: ferabido_pack::Notice<'_>| emit(Event::Midx(n));
        let result =
            ferabido_pack::midx::verify::verify(&dir.join("pack"), repo.hash, meters, &mut notice);
        match result {
            Ok(r) if r.failed() => errors |= ERROR_PACK,
            Ok(_) => {}
            Err(e) => {
                emit(Event::MidxUnreadable { error: &e });
                errors |= ERROR_PACK;
            }
        }
    }
    errors
}
