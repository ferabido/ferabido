// SPDX-License-Identifier: MIT
//! Work tree content (ADR 0005, step 3, #725): the attributes of paths
//! (gitattributes(5)) and the conversions between the content of a file in
//! the work tree and its blob ("Checking-out and checking-in": `text`,
//! `eol`, `core.autocrlf`, `working-tree-encoding`, `ident` and filter
//! drivers).
//!
//! The pieces the command line and the library share:
//!
//! - [`attribute_options`]: which attribute files outside the work tree
//!   apply (system, global, `info/attributes`) and `core.ignoreCase`;
//! - [`conversion_config`]: `core.autocrlf`, `core.eol`, `core.safecrlf`,
//!   `core.checkRoundtripEncoding`;
//! - [`filter_driver`] and [`filter_failed`]: the configured
//!   `filter.<name>.*` driver and git's message when a `required` one
//!   fails;
//! - [`Converter`]: everything above for one operation, with its own
//!   attribute stack and its own [`FilterSession`] (the `process` filters
//!   it started). Nothing is kept per process.
//!
//! Order (gitattributes(5), "Interaction between checkin/checkout
//! attributes"): on the way into the repository the filter driver runs
//! first, then `working-tree-encoding`, line endings and `ident`; on the
//! way out the other way round.
//!
//! ```no_run
//! use std::sync::Arc;
//! use ferabido_attr::Order;
//! use ferabido_porcelain::worktree_content::{Converter, attribute_options};
//!
//! # fn demo(repo: &ferabido_porcelain::Repo, env: &dyn ferabido_config::Environment) -> ferabido_porcelain::Result<()> {
//! let opts = attribute_options(&repo.config, Some(&repo.setup.common_dir), env);
//! let conv = Converter::new(
//!     &repo.config,
//!     &opts,
//!     repo.setup.work_tree.clone(),
//!     &repo.setup.git_dir,
//!     repo.odb(),
//!     None::<Arc<ferabido_index::Index>>,
//!     Order::WorkTreeFirst,
//! )?;
//! let blob = conv.to_git(b"a.txt", b"line\r\n".to_vec(), conv.store_options())?;
//! conv.finish();
//! # Ok(()) }
//! ```

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ferabido_attr::{AttrId, Attributes, Order, Outcome, Source};
use ferabido_config::{ConfigSet, Environment, ValueError};
use ferabido_convert::filter::{self, Direction, Driver, FilterSession, Meta};
use ferabido_convert::{AutoCrlf, Config, Conversion, Eol, Notice, Options, SafeCrlf, Stats};
use ferabido_hash::ObjectId;
use ferabido_index::{Index, Stage};
use ferabido_object::ObjectKind;
use ferabido_odb::ObjectDatabase;

use crate::{Diagnostic, Error, Level, Result};

/// The compiled-in system attributes file.
pub const SYSTEM_ATTRIBUTES: &str = "/etc/gitattributes";

/// The attribute files outside the work tree and `core.ignoreCase`, as
/// git reads them: the system file unless `GIT_ATTR_NOSYSTEM` is true,
/// `core.attributesFile` (else `$XDG_CONFIG_HOME/git/attributes`, else
/// `$HOME/.config/git/attributes`) and, with `common_dir`,
/// `<common_dir>/info/attributes`. Variables come from `env`.
#[must_use]
pub fn attribute_options(
    config: &ConfigSet,
    common_dir: Option<&Path>,
    env: &dyn Environment,
) -> ferabido_attr::Options {
    let shown = |p: PathBuf| {
        let s = p.display().to_string();
        (p, s)
    };
    let nosystem = env
        .var("GIT_ATTR_NOSYSTEM")
        .and_then(|v| ferabido_config::value::parse_bool(Some(v.as_encoded_bytes())))
        .unwrap_or(false);
    let var = |name: &str| env.var(name).filter(|v| !v.is_empty());
    let global = match config.path("core.attributesfile", env) {
        Ok(Some(p)) => Some(p),
        _ => var("XDG_CONFIG_HOME")
            .map(|x| PathBuf::from(x).join("git").join("attributes"))
            .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".config/git/attributes"))),
    };
    ferabido_attr::Options {
        system: (!nosystem).then(|| shown(ferabido_config::sources::default_system_attributes())),
        global: global.map(shown),
        info: common_dir.map(|d| shown(ferabido_fs::path::join(d, "info/attributes"))),
        ignore_case: config
            .bool("core.ignorecase")
            .ok()
            .flatten()
            .unwrap_or(false),
    }
}

/// `core.autocrlf`, `core.eol`, `core.safecrlf` and
/// `core.checkRoundtripEncoding`.
///
/// # Errors
/// Values git rejects: `core.autocrlf` and `core.safecrlf` must be
/// booleans or `input` / `warn`.
pub fn conversion_config(cfg: &ConfigSet) -> std::result::Result<Config, ValueError> {
    let mut out = Config::default();
    if let Some(e) = cfg.get("core.autocrlf") {
        out.autocrlf = if e.value.as_deref().map(|v| v.as_slice()) == Some(b"input".as_slice()) {
            AutoCrlf::Input
        } else if e.bool()? {
            AutoCrlf::True
        } else {
            AutoCrlf::False
        };
    }
    if let Ok(Some(v)) = cfg.string("core.eol") {
        // Unlike the `eol` attribute, `core.eol` ignores case.
        match v.to_ascii_lowercase().as_slice() {
            b"native" => out.eol = Eol::native(),
            v => {
                if let Some(e) = Eol::parse(v) {
                    out.eol = e;
                }
            }
        }
    }
    if let Some(e) = cfg.get("core.safecrlf") {
        out.safecrlf = if e.value.as_deref().map(|v| v.as_slice()) == Some(b"warn".as_slice()) {
            SafeCrlf::Warn
        } else if e.bool()? {
            SafeCrlf::Fail
        } else {
            SafeCrlf::False
        };
    }
    if let Ok(Some(v)) = cfg.string("core.checkroundtripencoding") {
        out.roundtrip = String::from_utf8_lossy(v.as_ref())
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
    }
    Ok(out)
}

/// The filter driver `filter.<name>.*` (`clean`, `smudge`, `process`,
/// `required`), `None` when none of them is set.
#[must_use]
pub fn filter_driver(cfg: &ConfigSet, name: &[u8]) -> Option<Driver> {
    let shown = String::from_utf8_lossy(name);
    filter::driver(
        &shown,
        |key| {
            cfg.get(format!("filter.{shown}.{key}"))
                .map(|e| e.value.as_ref().map(|v| v.to_vec()))
        },
        cfg.bool(format!("filter.{shown}.required")).ok().flatten(),
    )
}

/// git's message when the `required` driver `driver` did not filter
/// `path` in direction `dir`.
#[must_use]
pub fn filter_failed(dir: Direction, path: &[u8], driver: &str) -> String {
    let shown = String::from_utf8_lossy(path);
    match dir {
        Direction::Clean => ferabido_convert::messages::clean_filter_failed(&shown, driver),
        Direction::Smudge => ferabido_convert::messages::smudge_filter_failed(&shown, driver),
    }
}

/// A message of the conversion code as a [`Diagnostic`]. `fatal:` lines
/// that do not end the operation (a filter program that cannot be
/// started) keep their level.
fn diagnostic(n: Notice) -> Diagnostic {
    let (level, text) = match n {
        Notice::Warning(m) => (Level::Warning, m),
        Notice::Hint(m) => (Level::Hint, m),
        Notice::Error(m) => (Level::Error, m),
        Notice::Fatal(m) => (Level::Fatal, m),
    };
    Diagnostic {
        level,
        text,
        permission_path: None,
    }
}

/// A warning of the attribute code (whole lines, some with `warning: `).
fn attr_warning(w: String) -> Diagnostic {
    match w.strip_prefix("warning: ") {
        Some(rest) => Diagnostic::warning(rest),
        None => Diagnostic::warning(w),
    }
}

/// A digest of work tree content, to recognise a file that is exactly
/// what a filter driver just produced or consumed.
fn content_digest(data: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut h);
    h.finish()
}

/// The `process` filters of one operation and what they did, shared by
/// the [`Converter`]s of the operation ([`Converter::share_filters`]): a
/// checkout and the comparison after it use the same filter process, and
/// a file a filter driver just wrote is not cleaned again when it is
/// compared with its blob.
///
/// Dropping it ends the filters without reporting;
/// [`Filters::finish`] reports.
#[derive(Debug, Default)]
pub struct Filters {
    session: RefCell<FilterSession>,
    /// Files converted with a filter driver: path, digest of the work
    /// tree content, blob.
    written: RefCell<HashMap<Vec<u8>, (u64, ObjectId)>>,
    /// What `process` filters are told about the checkout.
    meta: RefCell<Meta>,
}

impl Filters {
    /// No filters running yet.
    #[must_use]
    pub fn new() -> Filters {
        Filters::default()
    }

    /// The filter processes (to set the environment they inherit,
    /// [`FilterSession::set_base_env_with`]).
    pub fn session(&self) -> std::cell::RefMut<'_, FilterSession> {
        self.session.borrow_mut()
    }

    /// Tells `process` filters which ref (`ref=`) and commit or tree
    /// (`treeish=`) the blobs smudged from now on come from.
    pub fn set_checkout_meta(&self, refname: Option<String>, treeish: Option<&ObjectId>) {
        let mut m = self.meta.borrow_mut();
        m.refname = refname;
        m.treeish = treeish.map(ObjectId::to_hex);
    }

    /// Ends the `process` filters (closes their input and waits for
    /// them); a filter that died of a signal is passed to `report`. Later
    /// conversions start them again.
    pub fn finish(&self, report: &mut dyn FnMut(Diagnostic)) {
        self.session
            .borrow_mut()
            .finish(&mut |n| report(diagnostic(n)));
    }

    fn remember(&self, path: &[u8], digest: u64, id: ObjectId) {
        self.written
            .borrow_mut()
            .insert(path.to_vec(), (digest, id));
    }
}

/// The attribute stack of a [`Converter`] and the ids of the conversion
/// attributes, with the outcome buffer reused across paths.
struct Lookup {
    attrs: Attributes<'static>,
    ids: [AttrId; 6],
    out: Outcome,
}

/// `.gitattributes` files of the index that an operation removes from it
/// while it converts files (`add` staging their deletion from the work
/// tree), and which paths still see them. git reads such a file from the
/// index only while it is there: the files `add` takes in after the
/// removal do not see it, unless the attributes of its directory were
/// read before (by a path of that directory converted earlier, and kept
/// while the paths stayed in it).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HiddenIndexAttributes {
    /// The files (paths in the index), at most 64.
    pub files: Vec<Vec<u8>>,
    /// The paths that see some of them: bit `i` for `files[i]`. Other
    /// paths see none of those in their directories.
    pub visible: HashMap<Vec<u8>, u64>,
}

impl HiddenIndexAttributes {
    /// Which of the files `path` sees: a bit for each, also set for the
    /// files of other directories (they do not matter to it). `None` when
    /// it sees all of them.
    fn mask(&self, path: &[u8]) -> Option<u64> {
        let n = self.files.len().min(64);
        if n == 0 {
            return None;
        }
        let full = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
        let mut mask = self.visible.get(path).copied().unwrap_or(0);
        for (i, f) in self.files.iter().take(n).enumerate() {
            let dir = &f[..f.len().saturating_sub(b".gitattributes".len())];
            if !path.starts_with(dir) {
                mask |= 1 << i;
            }
        }
        (mask & full != full).then_some(mask & full)
    }
}

/// Where the index of a [`Converter`] comes from.
enum IndexSlot<I> {
    /// Loaded on first use.
    Lazy(Option<Box<dyn FnOnce() -> Option<Index>>>),
    /// Given by the caller.
    Given(I),
    /// Lent by the caller ([`Converter::lend_index`]); the loader to go
    /// back to when it is returned.
    Lent(I, Option<Box<dyn FnOnce() -> Option<Index>>>),
    /// Taken with [`Converter::use_index`] or loaded.
    Owned(Box<Index>),
    /// None.
    None,
}

/// A blob a `process` filter delayed.
struct Delayed {
    path: Vec<u8>,
    driver: Driver,
    meta: Meta,
    id: Option<ObjectId>,
}

/// Where the messages of a [`Converter`] go: each line as git prints it.
pub type Report = Box<dyn Fn(&str)>;

/// The conversions of one operation: attributes, configuration, filter
/// drivers and the `process` filters started so far.
///
/// `O` is how the object database is held (`&ObjectDatabase`,
/// `Arc<ObjectDatabase>`), `I` how the index is (`&Index`, `Rc<Index>`):
/// the converter borrows or shares them as the caller does, at no cost per
/// path. Attributes are read on first use.
///
/// Messages (`warning: CRLF will be replaced by LF ...`, `error: external
/// filter 'x' failed 1`) collect in the converter
/// ([`Converter::take_diagnostics`]) unless [`Converter::report_to`] sends
/// them on at once.
/// Not `Send`: an operation keeps its converter on its thread.
pub struct Converter<O, I> {
    cfg: Config,
    attr_options: ferabido_attr::Options,
    root: Option<PathBuf>,
    order: Order,
    lookup: RefCell<Option<Lookup>>,
    /// [`Converter::hide_index_attributes`].
    hidden: RefCell<Option<HiddenIndexAttributes>>,
    /// The attribute stacks without some of the hidden files, by the mask
    /// of those they keep.
    hidden_lookups: RefCell<HashMap<u64, Lookup>>,
    /// The configured filter drivers by name.
    drivers: HashMap<Vec<u8>, Driver>,
    odb: O,
    index: RefCell<IndexSlot<I>>,
    /// The `.gitattributes` blobs of the index by path, once read.
    snapshot: RefCell<Option<HashMap<Vec<u8>, Vec<u8>>>>,
    /// The sparse directory entries of the index (path with trailing
    /// `/`, tree): their `.gitattributes` files join the snapshot when a
    /// path below them is looked up.
    sparse_dirs: RefCell<Vec<(Vec<u8>, ObjectId)>>,
    /// The directories below sparse directory entries whose
    /// `.gitattributes` has been read into the snapshot.
    sparse_read: RefCell<HashSet<Vec<u8>>>,
    filters: Rc<Filters>,
    ctx: filter::Context,
    delayed: RefCell<Vec<Delayed>>,
    renormalize: Cell<bool>,
    /// Paths a warning was given for (git warns once per path).
    warned: RefCell<HashSet<Vec<u8>>>,
    report: Option<Report>,
    diagnostics: RefCell<Vec<Diagnostic>>,
    /// The first failure met where no error can be returned
    /// ([`ferabido_worktree::stat::ContentFilter`]), with its path.
    failed: RefCell<Option<(Vec<u8>, Error)>>,
}

impl<O, I> std::fmt::Debug for Converter<O, I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Converter")
            .field("cfg", &self.cfg)
            .field("drivers", &self.drivers)
            .finish_non_exhaustive()
    }
}

/// The sparse directory entries of `index`: path (with trailing `/`) and
/// tree.
fn sparse_dirs(index: &Index) -> Vec<(Vec<u8>, ObjectId)> {
    index
        .entries()
        .iter()
        .filter(|e| e.mode.is_dir())
        .map(|e| (e.path().to_vec(), e.id))
        .collect()
}

impl<O, I> Converter<O, I>
where
    O: Deref<Target = ObjectDatabase>,
    I: Deref<Target = Index>,
{
    /// A converter for the repository with configuration `config`, the
    /// attribute files `attr_options` ([`attribute_options`]), the work
    /// tree `work_tree` (`None`: bare) and the git directory `git_dir`.
    ///
    /// `.gitattributes` files come from the work tree and from the
    /// stage-0 entries of `index`, in `order` (`WorkTreeFirst` for adding
    /// and comparing, `IndexFirst` while a checkout switches trees). The
    /// index also answers whether a file has CR LF in its blob (then
    /// `text=auto` leaves it alone). Its `.gitattributes` blobs are read
    /// once, on first use.
    ///
    /// Filters run in the top of the work tree with `GIT_DIR` and
    /// `GIT_WORK_TREE` set to this repository, so a filter that calls
    /// `git` reaches it whatever the environment of the process is
    /// ([`Converter::set_filter_env`] changes that). They belong to a
    /// [`Filters`] of this converter's own unless
    /// [`Converter::share_filters`] is used.
    ///
    /// # Errors
    /// Invalid `core.autocrlf` or `core.safecrlf`.
    pub fn new(
        config: &ConfigSet,
        attr_options: &ferabido_attr::Options,
        work_tree: Option<PathBuf>,
        git_dir: &Path,
        odb: O,
        index: Option<I>,
        order: Order,
    ) -> Result<Self> {
        let cfg = conversion_config(config).map_err(|e| Error::from_source(&e))?;
        let mut drivers = HashMap::new();
        for name in config.subsections("filter") {
            if let Some(d) = filter_driver(config, &name) {
                drivers.insert(name.to_vec(), d);
            }
        }
        let mut env: Vec<(OsString, OsString)> = vec![("GIT_PREFIX".into(), OsString::new())];
        env.push(("GIT_DIR".into(), git_dir.as_os_str().to_owned()));
        if let Some(root) = &work_tree {
            env.push(("GIT_WORK_TREE".into(), root.as_os_str().to_owned()));
        }
        Ok(Converter {
            cfg,
            attr_options: attr_options.clone(),
            root: work_tree.clone(),
            order,
            lookup: RefCell::new(None),
            hidden: RefCell::new(None),
            hidden_lookups: RefCell::new(HashMap::new()),
            drivers,
            odb,
            index: RefCell::new(index.map_or(IndexSlot::None, IndexSlot::Given)),
            snapshot: RefCell::new(None),
            sparse_dirs: RefCell::new(Vec::new()),
            sparse_read: RefCell::new(HashSet::new()),
            filters: Rc::new(Filters::new()),
            ctx: filter::Context {
                cwd: work_tree,
                env,
                child_env: ferabido_config::ChildEnv::inherit(),
            },
            delayed: RefCell::new(Vec::new()),
            renormalize: Cell::new(false),
            warned: RefCell::new(HashSet::new()),
            report: None,
            diagnostics: RefCell::new(Vec::new()),
            failed: RefCell::new(None),
        })
    }

    /// Start filter drivers from the environment `env` (a library passes
    /// [`crate::Repo::child_env`]) instead of the process environment.
    #[must_use]
    pub fn child_env(mut self, env: ferabido_config::ChildEnv) -> Self {
        self.ctx.child_env = env;
        self
    }

    /// Runs the `process` filters in `filters`, shared with other
    /// converters of the same operation.
    #[must_use]
    pub fn share_filters(mut self, filters: Rc<Filters>) -> Self {
        self.filters = filters;
        self
    }

    /// The filters this converter runs.
    #[must_use]
    pub fn filters(&self) -> &Rc<Filters> {
        &self.filters
    }

    /// Sends every message to `report` the moment it happens (a whole
    /// line as git prints it, without the line feed) instead of
    /// collecting it for [`Converter::take_diagnostics`].
    #[must_use]
    pub fn report_to(mut self, report: Report) -> Self {
        self.report = Some(report);
        self
    }

    /// The index (for the `.gitattributes` fall-backs and the CR LF check)
    /// is what `load` returns, called on first use.
    #[must_use]
    pub fn load_index_with(self, load: impl FnOnce() -> Option<Index> + 'static) -> Self {
        *self.index.borrow_mut() = IndexSlot::Lazy(Some(Box::new(load)));
        self
    }

    /// Reads `index` instead of loading the index with the loader of
    /// [`Converter::load_index_with`], until [`Converter::return_index`]:
    /// for a caller that holds the very index the loader would read (and
    /// does not change it meanwhile), so that it is not read twice. Does
    /// nothing unless the index is still to be loaded.
    pub fn lend_index(&self, index: I) {
        let mut slot = self.index.borrow_mut();
        if let IndexSlot::Lazy(load) = &mut *slot {
            let load = load.take();
            *slot = IndexSlot::Lent(index, load);
        }
    }

    /// Gives an index lent with [`Converter::lend_index`] back: the loader
    /// reads it again if it is needed later. What was read from it (the
    /// `.gitattributes` blobs) is kept.
    pub fn return_index(&self) {
        let mut slot = self.index.borrow_mut();
        if let IndexSlot::Lent(_, load) = &mut *slot {
            let load = load.take();
            *slot = IndexSlot::Lazy(load);
        }
    }

    /// `.gitattributes` from `index` (with the work tree in the order of
    /// the converter), without taking `index` for the CR LF check: for
    /// checking out the entries of an index that is not written yet.
    #[must_use]
    pub fn attributes_from_index(self, index: &Index) -> Self {
        *self.snapshot.borrow_mut() = Some(ferabido_attr::snapshot(index, &*self.odb));
        *self.sparse_dirs.borrow_mut() = sparse_dirs(index);
        self
    }

    /// `.gitattributes` from `files` (their contents by path) instead of
    /// an index, e.g. the files of a tree being archived; an empty map
    /// leaves the work tree as the only source.
    #[must_use]
    pub fn attribute_files(self, files: HashMap<Vec<u8>, Vec<u8>>) -> Self {
        *self.snapshot.borrow_mut() = Some(files);
        *self.index.borrow_mut() = IndexSlot::None;
        self
    }

    /// The environment filters get on top of the process's (replacing
    /// `GIT_PREFIX`, `GIT_DIR` and `GIT_WORK_TREE` of
    /// [`Converter::new`]).
    pub fn set_filter_env(&mut self, env: Vec<(OsString, OsString)>) {
        self.ctx.env = env;
    }

    /// Takes `index` as the index from now on (after an operation changed
    /// the index and the work tree): `.gitattributes` and the CR LF check
    /// are read afresh.
    pub fn use_index(&self, index: &Index) {
        *self.index.borrow_mut() = IndexSlot::Owned(Box::new(index.clone()));
        self.forget_index_reads();
    }

    /// [`Converter::use_index`] without a copy: `index` is shared with the
    /// caller until [`Converter::reload_index_with`], which a caller that
    /// is to change the index calls first (copying the index of 845,000
    /// entries a fast-forward has just built cost 100 MB and 50 ms).
    pub fn share_index(&self, index: I) {
        *self.index.borrow_mut() = IndexSlot::Given(index);
        self.forget_index_reads();
    }

    /// Loads the index with `load`, on first use, from now on: for a
    /// caller about to write the index file the converter is to read
    /// (see [`Converter::share_index`]). `.gitattributes` and the CR LF
    /// check are read afresh.
    pub fn reload_index_with(&self, load: impl FnOnce() -> Option<Index> + 'static) {
        *self.index.borrow_mut() = IndexSlot::Lazy(Some(Box::new(load)));
        self.forget_index_reads();
    }

    /// Forgets what was read from the index in use (after it changed).
    fn forget_index_reads(&self) {
        *self.snapshot.borrow_mut() = None;
        self.sparse_read.borrow_mut().clear();
        *self.lookup.borrow_mut() = None;
        self.hidden_lookups.borrow_mut().clear();
    }

    /// The `.gitattributes` files of the index in `hidden` count only for
    /// the paths it names (see [`HiddenIndexAttributes`]): for `add`,
    /// which removes them from the index while it adds files. The files
    /// of the work tree are not affected.
    pub fn hide_index_attributes(&self, hidden: HiddenIndexAttributes) {
        let same = self
            .hidden
            .borrow()
            .as_ref()
            .is_some_and(|h| h.files == hidden.files);
        if !same {
            self.hidden_lookups.borrow_mut().clear();
        }
        *self.hidden.borrow_mut() = Some(hidden);
    }

    /// Tells `process` filters which ref (`ref=`) and commit or tree
    /// (`treeish=`) the blobs smudged from now on come from (on the
    /// [`Filters`] of the converter).
    pub fn set_checkout_meta(&self, refname: Option<String>, treeish: Option<&ObjectId>) {
        self.filters.set_checkout_meta(refname, treeish);
    }

    /// Normalizes line endings even of files whose index blob has CR LF,
    /// without `core.safecrlf` checks (`add --renormalize`).
    pub fn set_renormalize(&self, on: bool) {
        self.renormalize.set(on);
    }

    /// The configuration in use.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// [`Options`] for storing content (`add`, `hash-object -w`):
    /// `core.safecrlf` as configured, problems fatal.
    #[must_use]
    pub fn store_options(&self) -> Options {
        Options::store(&self.cfg)
    }

    fn emit(&self, d: Diagnostic) {
        match &self.report {
            Some(r) => r(&d.to_string()),
            None => self.diagnostics.borrow_mut().push(d),
        }
    }

    fn emit_attr(&self, w: String) {
        match &self.report {
            Some(r) => r(&w),
            None => self.diagnostics.borrow_mut().push(attr_warning(w)),
        }
    }

    /// Calls `f` with the index, loading it first if needed.
    fn with_index<R>(&self, f: impl FnOnce(&Index) -> R) -> Option<R> {
        {
            let mut slot = self.index.borrow_mut();
            if let IndexSlot::Lazy(load) = &mut *slot {
                *slot = match load.take().and_then(|l| l()) {
                    Some(i) => IndexSlot::Owned(Box::new(i)),
                    None => IndexSlot::None,
                };
            }
        }
        match &*self.index.borrow() {
            IndexSlot::Given(i) | IndexSlot::Lent(i, _) => Some(f(i)),
            IndexSlot::Owned(i) => Some(f(i)),
            _ => None,
        }
    }

    /// Reads the `.gitattributes` blobs of the index unless done.
    fn ensure_snapshot(&self) {
        if self.snapshot.borrow().is_some() {
            return;
        }
        let s = self
            .with_index(|i| {
                *self.sparse_dirs.borrow_mut() = sparse_dirs(i);
                ferabido_attr::snapshot(i, &*self.odb)
            })
            .unwrap_or_default();
        *self.snapshot.borrow_mut() = Some(s);
    }

    /// Adds the `.gitattributes` files of the directories above `path`
    /// inside a sparse directory entry to the snapshot, as an expanded
    /// index would have them. True if the snapshot changed.
    fn read_sparse_attributes(&self, path: &[u8]) -> bool {
        use ferabido_attr::ObjectReader;
        self.ensure_snapshot();
        let found = self
            .sparse_dirs
            .borrow()
            .iter()
            .find(|(d, _)| path.len() > d.len() && path.starts_with(d))
            .cloned();
        let Some((mut dir, mut tree)) = found else {
            return false;
        };
        let odb: &ObjectDatabase = &self.odb;
        let mut changed = false;
        loop {
            let entries = odb.tree(&tree).unwrap_or_default();
            if self.sparse_read.borrow_mut().insert(dir.clone()) {
                let file = entries.iter().find(|e| {
                    e.name == b".gitattributes" && e.mode.canonical().bits() & 0o170000 == 0o100000
                });
                if let Some(data) = file.and_then(|e| odb.blob(&e.oid)) {
                    let mut key = dir.clone();
                    key.extend_from_slice(b".gitattributes");
                    if let Some(s) = self.snapshot.borrow_mut().as_mut() {
                        s.insert(key, data);
                        changed = true;
                    }
                }
            }
            let rest = &path[dir.len()..];
            let Some(slash) = rest.iter().position(|&b| b == b'/') else {
                return changed;
            };
            let name = &rest[..slash];
            let Some(sub) = entries.iter().find(|e| e.name == name && e.mode.is_tree()) else {
                return changed;
            };
            tree = sub.oid;
            dir.extend_from_slice(name);
            dir.push(b'/');
        }
    }

    /// Runs `f` on the attribute stack, set up first if needed, and
    /// passes on its warnings.
    fn with_lookup<R>(&self, path: &[u8], f: impl FnOnce(&mut Lookup) -> R) -> R {
        if self.read_sparse_attributes(path) {
            *self.lookup.borrow_mut() = None;
            self.hidden_lookups.borrow_mut().clear();
        }
        let mask = self.hidden.borrow().as_ref().and_then(|h| h.mask(path));
        let (r, warnings) = match mask {
            None => {
                let mut slot = self.lookup.borrow_mut();
                let l = slot.get_or_insert_with(|| self.new_lookup(None));
                let r = f(l);
                (r, l.attrs.take_warnings())
            }
            Some(mask) => {
                let mut lookups = self.hidden_lookups.borrow_mut();
                let l = lookups
                    .entry(mask)
                    .or_insert_with(|| self.new_lookup(Some(mask)));
                let r = f(l);
                (r, l.attrs.take_warnings())
            }
        };
        for w in warnings {
            self.emit_attr(w);
        }
        r
    }

    /// A fresh attribute stack; with `keep`, of the hidden files only
    /// those whose bit is set are read from the index.
    fn new_lookup(&self, keep: Option<u64>) -> Lookup {
        let mut index = self.snapshot.borrow().clone().unwrap_or_default();
        if let (Some(keep), Some(hidden)) = (keep, self.hidden.borrow().as_ref()) {
            for (i, f) in hidden.files.iter().take(64).enumerate() {
                if keep & (1 << i) == 0 {
                    index.remove(f);
                }
            }
        }
        let source = Source::Snapshot {
            root: self.root.clone(),
            index,
            order: self.order,
        };
        let mut attrs = Attributes::new(&self.attr_options, source);
        let ids = ferabido_convert::ATTRIBUTES.map(|name| attrs.id(name));
        Lookup {
            attrs,
            ids,
            out: Outcome::default(),
        }
    }

    /// The conversion attributes of `path` (relative to the top, `/`
    /// separated).
    pub fn attrs(&self, path: &[u8]) -> ferabido_convert::Attrs {
        self.with_lookup(path, |l| {
            l.attrs.lookup_into(path, false, &mut l.out);
            ferabido_convert::Attrs::from_states(l.ids.map(|id| l.out.get(id)))
        })
    }

    /// The state of attribute `name` for `path`, from the same files as
    /// the conversion attributes (e.g. `diff`).
    pub fn attr(&self, path: &[u8], name: &[u8]) -> ferabido_attr::State {
        self.with_lookup(path, |l| {
            let id = l.attrs.id(name);
            l.attrs.lookup_into(path, false, &mut l.out);
            l.out.get(id).clone()
        })
    }

    /// The conversion of `path`.
    pub fn conversion(&self, path: &[u8]) -> Conversion {
        Conversion::new(self.attrs(path), &self.cfg)
    }

    /// The configured filter driver `conv` names, if any.
    #[must_use]
    pub fn driver(&self, conv: &Conversion) -> Option<&Driver> {
        self.drivers.get(conv.attrs.filter.as_deref()?)
    }

    /// Whether the content of `path` may change on its way in or out.
    pub fn converts(&self, path: &[u8]) -> bool {
        let conv = self.conversion(path);
        !conv.is_identity() || self.driver(&conv).is_some()
    }

    /// The regular file `path` inside a sparse directory entry of `index`
    /// (the entry an expanded index would have).
    fn sparse_file(&self, index: &Index, path: &[u8]) -> Option<ObjectId> {
        use ferabido_attr::ObjectReader;
        let pos = index.entries().partition_point(|e| e.path() <= path);
        let dir = index.entries()[..pos].last()?;
        if !dir.mode.is_dir() || !path.starts_with(dir.path()) {
            return None;
        }
        let mut tree = dir.id;
        let mut comps = path[dir.path().len()..].split(|&b| b == b'/').peekable();
        while let Some(name) = comps.next() {
            let e = self.odb.tree(&tree)?.into_iter().find(|e| e.name == name)?;
            if comps.peek().is_none() {
                let file = e.mode.canonical().bits() & 0o170000 == 0o100000;
                return file.then_some(e.oid);
            }
            tree = e.oid;
        }
        None
    }

    /// Whether the stage-0 index blob of `path` is text with CR LF.
    fn index_has_crlf(&self, path: &[u8]) -> bool {
        if self.renormalize.get() {
            return false;
        }
        let id = self.with_index(|index| match index.get(path, Stage::MERGED) {
            Some(e) if e.mode.is_file() => Some(e.id),
            Some(_) => None,
            None => self.sparse_file(index, path),
        });
        let Some(id) = id.flatten() else {
            return false;
        };
        match self.odb.read(&id) {
            Ok(Some(raw)) if raw.kind == ObjectKind::Blob => {
                Stats::new(&raw.data).is_text_with_crlf()
            }
            _ => false,
        }
    }

    /// Runs `driver` over `data`; with `can_delay` a `process` filter may
    /// delay the blob (`Ok(None)`, kept for [`Converter::finish_delayed`]).
    fn run_filter(
        &self,
        driver: &Driver,
        dir: Direction,
        path: &[u8],
        data: Vec<u8>,
        blob: Option<&ObjectId>,
        can_delay: bool,
    ) -> Result<Option<Vec<u8>>> {
        let mut meta = self.filters.meta.borrow().clone();
        if dir == Direction::Smudge {
            meta.blob = blob.map(ObjectId::to_hex);
        }
        // Bound first: the session is not borrowed while the result is
        // used.
        let out = self.filters.session.borrow_mut().apply(
            driver,
            dir,
            path,
            &data,
            &meta,
            &self.ctx,
            can_delay,
            &mut |n| self.emit(diagnostic(n)),
        );
        match out {
            filter::Outcome::Filtered(d) => Ok(Some(d)),
            filter::Outcome::Delayed => {
                self.delayed.borrow_mut().push(Delayed {
                    path: path.to_vec(),
                    driver: driver.clone(),
                    meta,
                    id: blob.copied(),
                });
                Ok(None)
            }
            _ if driver.required => Err(Error::fatal(filter_failed(dir, path, &driver.name))),
            _ => Ok(Some(data)),
        }
    }

    /// The blob form of `data`, the work tree content of `path`: the
    /// filter driver, then `working-tree-encoding`, line endings and
    /// `ident`. Use [`Converter::store_options`] for content that is
    /// stored, [`Options::QUIET`] for comparisons.
    ///
    /// # Errors
    /// A `required` filter driver that failed; with `opts.die` an
    /// encoding problem; with `core.safecrlf=true` semantics a line
    /// ending conversion that would not survive a round trip. A `hint:`
    /// that git prints first is a diagnostic of the error.
    pub fn to_git(&self, path: &[u8], data: Vec<u8>, opts: Options) -> Result<Vec<u8>> {
        let conv = self.conversion(path);
        self.to_git_with(&conv, path, data, opts)
    }

    /// [`Converter::to_git`] with the conversion of `path` already looked
    /// up.
    ///
    /// # Errors
    /// See [`Converter::to_git`].
    pub fn to_git_with(
        &self,
        conv: &Conversion,
        path: &[u8],
        data: Vec<u8>,
        opts: Options,
    ) -> Result<Vec<u8>> {
        let Some(driver) = self.driver(conv) else {
            return self.convert_to_git(conv, path, data, opts);
        };
        let digest = content_digest(&data);
        let data = self
            .run_filter(driver, Direction::Clean, path, data, None, false)?
            .unwrap_or_default();
        let out = self.convert_to_git(conv, path, data, opts)?;
        if let Ok(id) = ferabido_hash::hash_object(self.odb.hash_kind(), "blob", &out) {
            self.filters.remember(path, digest, id);
        }
        Ok(out)
    }

    /// [`Converter::to_git_with`] after the filter driver.
    fn convert_to_git(
        &self,
        conv: &Conversion,
        path: &[u8],
        data: Vec<u8>,
        mut opts: Options,
    ) -> Result<Vec<u8>> {
        if conv.is_identity() {
            return Ok(data);
        }
        if self.renormalize.get() {
            opts.safecrlf = SafeCrlf::False;
        }
        let shown = String::from_utf8_lossy(path);
        ferabido_convert::to_git(
            &shown,
            data,
            conv,
            &self.cfg,
            opts,
            || self.index_has_crlf(path),
            &mut |n| {
                // git warns once per path.
                if matches!(n, Notice::Warning(_))
                    && !self.warned.borrow_mut().insert(path.to_vec())
                {
                    return;
                }
                self.emit(diagnostic(n));
            },
        )
        .map_err(|f| {
            let hint = f.hint.map(|h| Diagnostic {
                level: Level::Hint,
                text: h,
                permission_path: None,
            });
            Error::fatal(f.message).with_diagnostics(hint.into_iter().collect())
        })
    }

    /// The work tree form of `data`, the blob `id` of `path`: `ident`,
    /// line endings and `working-tree-encoding`, then the filter driver.
    /// Without `id` the blob's id is computed when `ident` or a `process`
    /// filter needs it.
    ///
    /// # Errors
    /// A `required` filter driver that failed.
    pub fn to_worktree(
        &self,
        path: &[u8],
        data: Vec<u8>,
        id: Option<&ObjectId>,
    ) -> Result<Vec<u8>> {
        self.to_worktree_delayable(path, data, id, false)
            .map(Option::unwrap_or_default)
    }

    /// [`Converter::to_worktree`]; with `can_delay` a `process` filter
    /// that supports `delay` may keep the blob for later (`Ok(None)`):
    /// [`Converter::finish_delayed`] fetches it.
    ///
    /// # Errors
    /// A `required` filter driver that failed.
    pub fn to_worktree_delayable(
        &self,
        path: &[u8],
        data: Vec<u8>,
        id: Option<&ObjectId>,
        can_delay: bool,
    ) -> Result<Option<Vec<u8>>> {
        let conv = self.conversion(path);
        let driver = self.driver(&conv);
        if conv.is_identity() && driver.is_none() {
            return Ok(Some(data));
        }
        let computed;
        let id = match id {
            Some(id) => Some(id),
            None if conv.attrs.ident || driver.is_some_and(|d| d.process.is_some()) => {
                computed = ferabido_hash::hash_object(self.odb.hash_kind(), "blob", &data).ok();
                computed.as_ref()
            }
            None => None,
        };
        let data = if conv.is_identity() {
            data
        } else {
            // The path is shown only by an encoding, the id only put in by
            // `ident`: neither is spelled out for the others.
            let shown = if conv.attrs.encoding == ferabido_convert::EncodingAttr::None {
                std::borrow::Cow::Borrowed("")
            } else {
                String::from_utf8_lossy(path)
            };
            let hex = match id {
                Some(id) if conv.attrs.ident => id.to_hex(),
                _ => String::new(),
            };
            ferabido_convert::to_worktree(&shown, data, &conv, &hex, &mut |n| {
                self.emit(diagnostic(n));
            })
        };
        let Some(driver) = driver else {
            return Ok(Some(data));
        };
        let out = self.run_filter(driver, Direction::Smudge, path, data, id, can_delay)?;
        if let (Some(d), Some(id)) = (&out, id) {
            self.filters.remember(path, content_digest(d), *id);
        }
        Ok(out)
    }

    /// Fetches the blobs `process` filters delayed
    /// ([`Converter::to_worktree_delayable`]) and hands each to `ready`
    /// with its path; returns git's error messages for those that never
    /// came.
    pub fn finish_delayed(&self, ready: &mut dyn FnMut(&[u8], Vec<u8>)) -> Vec<String> {
        let mut pending = std::mem::take(&mut *self.delayed.borrow_mut());
        let mut errors = Vec::new();
        // Each filter is asked until it answers with an empty list.
        let mut active: Vec<String> = Vec::new();
        for d in &pending {
            let cmd = d.driver.process.clone().unwrap_or_default();
            if !active.contains(&cmd) {
                active.push(cmd);
            }
        }
        while !active.is_empty() {
            let mut still = Vec::new();
            for cmd in active {
                let of_cmd = |d: &Delayed| d.driver.process.as_deref() == Some(cmd.as_str());
                let list = self
                    .filters
                    .session
                    .borrow_mut()
                    .list_available(&cmd, &mut |n| self.emit(diagnostic(n)));
                let list = match list {
                    Ok(l) if !l.is_empty() => l,
                    _ => continue,
                };
                let mut fetched = false;
                let mut bad = false;
                for p in list {
                    let Some(i) = pending.iter().position(|d| of_cmd(d) && d.path == p) else {
                        errors.push(ferabido_convert::messages::not_delayed_earlier(
                            &cmd,
                            &String::from_utf8_lossy(&p),
                        ));
                        bad = true;
                        continue;
                    };
                    fetched = true;
                    let d = pending.remove(i);
                    let out = self.filters.session.borrow_mut().apply(
                        &d.driver,
                        Direction::Smudge,
                        &d.path,
                        &[],
                        &d.meta,
                        &self.ctx,
                        false,
                        &mut |n| self.emit(diagnostic(n)),
                    );
                    match out {
                        filter::Outcome::Filtered(c) => {
                            if let Some(id) = d.id {
                                self.filters.remember(&d.path, content_digest(&c), id);
                            }
                            ready(&d.path, c);
                        }
                        _ => errors.push(ferabido_convert::messages::not_filtered_properly(
                            &String::from_utf8_lossy(&d.path),
                        )),
                    }
                }
                // A filter that names a blob it did not delay is not asked
                // again.
                if !bad && (fetched || pending.iter().any(of_cmd)) {
                    still.push(cmd);
                }
            }
            active = still;
        }
        for d in pending {
            errors.push(ferabido_convert::messages::not_filtered_properly(
                &String::from_utf8_lossy(&d.path),
            ));
        }
        errors
    }

    /// The blob just checked out to or added from `path` with a filter
    /// driver if `data` is exactly what was converted (git does not clean
    /// such files again).
    fn just_written(&self, path: &[u8], data: &[u8]) -> Option<Vec<u8>> {
        let id = {
            let w = self.filters.written.borrow();
            let (digest, id) = w.get(path)?;
            if *digest != content_digest(data) {
                return None;
            }
            *id
        };
        let raw = self.odb.read(&id).ok().flatten()?;
        Some(raw.data)
    }

    /// The messages collected so far, oldest first.
    pub fn take_diagnostics(&self) -> Vec<Diagnostic> {
        std::mem::take(&mut *self.diagnostics.borrow_mut())
    }

    /// The first failure met while the converter served as a
    /// [`ferabido_worktree::stat::ContentFilter`] (which cannot return
    /// errors), with the path it happened on.
    pub fn take_failure(&self) -> Option<(Vec<u8>, Error)> {
        self.failed.borrow_mut().take()
    }

    /// Ends the `process` filters of the converter's [`Filters`] (closes
    /// their input and waits for them; a filter that died of a signal is
    /// reported). The converter stays usable: a later conversion starts
    /// them again. Dropping the last owner of the [`Filters`] ends them
    /// too, without the messages.
    pub fn finish(&self) {
        self.filters.finish(&mut |d| self.emit(d));
    }
}

/// For comparing work tree files with the index: quietly (no
/// `core.safecrlf` checks, problems as diagnostics); a file a filter
/// driver of the same [`Filters`] just wrote is not filtered again. A
/// `required` filter that fails gives empty content and is kept for
/// [`Converter::take_failure`].
impl<O, I> ferabido_worktree::stat::ContentFilter for Converter<O, I>
where
    O: Deref<Target = ObjectDatabase>,
    I: Deref<Target = Index>,
{
    fn to_git(&self, path: &[u8], data: Vec<u8>) -> Vec<u8> {
        let conv = self.conversion(path);
        if self.driver(&conv).is_some() {
            if let Some(blob) = self.just_written(path, &data) {
                return blob;
            }
        }
        match self.to_git_with(&conv, path, data, Options::QUIET) {
            Ok(d) => d,
            Err(e) => {
                self.failed
                    .borrow_mut()
                    .get_or_insert_with(|| (path.to_vec(), e));
                Vec::new()
            }
        }
    }

    fn converts(&self, path: &[u8]) -> bool {
        Converter::converts(self, path)
    }
}
