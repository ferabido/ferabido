// SPDX-License-Identifier: MIT
//! Content conversion in commands: the command line's side of
//! [`ferabido_porcelain::worktree_content::Converter`] (ferabido-convert): the
//! converter made the command line's way, its messages printed at once,
//! a failing `required` filter fatal on the spot, and the
//! [`Filters`] of the command.
//!
//! Attributes come from the work tree with the index as fall-back when
//! comparing or adding files ([`Converter::worktree`]) or checking out
//! single paths ([`Converter::paths`]), and from the index first when a
//! checkout switches trees ([`Converter::checkout`]), as gitattributes(5)
//! describes.
//!
//! All converters of one command share its [`Filters`] (one `process`
//! filter per command, as in git): [`filters`]. They are kept by the
//! thread that runs the command, handed to the main thread when it ends
//! ([`hand_over`]) and finished there ([`finish_filters`]), or by
//! [`die_now`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Deref;
use std::rc::Rc;
use std::sync::Arc;

use ferabido_attr::Order;
use ferabido_config::ConfigSet;
use ferabido_convert::{Conversion, Notice, Options};
use ferabido_hash::ObjectId;
use ferabido_index::{Index, ReadOptions};
use ferabido_odb::ObjectDatabase;
use ferabido_porcelain::worktree_content::{self as wc, Filters};

use crate::Die;
use crate::repo_objects::Repo;

thread_local! {
    /// The filters of the command running on this thread.
    static FILTERS: RefCell<Option<Rc<Filters>>> = const { RefCell::new(None) };
}

/// The filters of a command whose thread has ended, for
/// [`finish_filters`] on the main thread.
static HANDED_OVER: std::sync::Mutex<Option<Filters>> = std::sync::Mutex::new(None);

/// The filters of this command.
pub fn filters() -> Rc<Filters> {
    FILTERS.with(|f| {
        f.borrow_mut()
            .get_or_insert_with(|| Rc::new(Filters::new()))
            .clone()
    })
}

/// Tells `process` filters which ref (`ref=`) and commit or tree
/// (`treeish=`) the following checkout writes.
pub fn set_checkout_meta(refname: Option<String>, treeish: Option<&ObjectId>) {
    filters().set_checkout_meta(refname, treeish);
}

/// Prints a message of the library's conversion code.
fn print_diagnostic(d: ferabido_porcelain::Diagnostic) {
    eprintln!("{d}");
}

/// At the end of the thread that ran the command: hands its filters to
/// [`finish_filters`] (or ends them here if a converter still holds
/// them).
pub fn hand_over() {
    let Some(f) = FILTERS.with(|f| f.borrow_mut().take()) else {
        return;
    };
    match Rc::try_unwrap(f) {
        Ok(f) => *HANDED_OVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(f),
        Err(f) => f.finish(&mut print_diagnostic),
    }
}

/// Ends the `process` filters of this command, printing what git prints.
pub fn finish_filters() {
    if let Some(f) = FILTERS.with(|f| f.borrow().clone()) {
        f.finish(&mut print_diagnostic);
    }
    let handed = HANDED_OVER.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(f) = handed {
        f.finish(&mut print_diagnostic);
    }
}

/// Printed after the `fatal:` line of [`die_now`] (clone's "checkout
/// failed" warning).
static DIE_EPILOGUE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Sets (or clears) what [`die_now`] prints after its message.
pub fn set_die_epilogue(text: Option<String>) {
    *DIE_EPILOGUE.lock().unwrap_or_else(|e| e.into_inner()) = text;
}

/// Dies at once with `fatal: <message>` from inside a conversion that
/// cannot return an error (checkout, comparing with the index): removes
/// lock files and ends the filter processes first.
pub fn die_now(message: &str) -> ! {
    eprintln!("fatal: {message}");
    if let Some(text) = DIE_EPILOGUE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        eprint!("{text}");
    }
    ferabido_fs::remove_registered_files();
    finish_filters();
    ferabido_fs::exit(ferabido_messages::EXIT_FATAL);
}

/// Like [`die_now`] where git prints `error: ` and still ends with the
/// exit code of a fatal error.
pub fn exit_after_error(message: &str) -> ! {
    eprintln!("error: {message}");
    ferabido_fs::remove_registered_files();
    finish_filters();
    ferabido_fs::exit(ferabido_messages::EXIT_FATAL);
}

/// Prints a conversion message with git's prefix.
pub fn print_notice(n: Notice) {
    match n {
        Notice::Warning(m) => eprintln!("warning: {m}"),
        Notice::Hint(m) => eprintln!("hint: {m}"),
        Notice::Error(m) => eprintln!("error: {m}"),
        Notice::Fatal(m) => eprintln!("fatal: {m}"),
    }
}

/// The message of a conversion error, its diagnostics (a `hint:`)
/// printed first.
fn error_text(e: ferabido_porcelain::Error) -> String {
    let (kind, diagnostics) = e.into_parts();
    for d in diagnostics {
        print_diagnostic(d);
    }
    match kind {
        ferabido_porcelain::ErrorKind::Fatal(m) => m,
        other => ferabido_porcelain::Error::new(other).to_string(),
    }
}

/// The command line's error for a conversion error: its diagnostics (a
/// `hint:`) printed, then `fatal: <message>`.
pub fn conversion_die(e: ferabido_porcelain::Error) -> Die {
    Die::Fatal(error_text(e))
}

/// The library's converter as the command line uses it.
pub type Inner = wc::Converter<Arc<ObjectDatabase>, Rc<Index>>;

/// Reads the repository's index file for [`Converter::worktree`] (and
/// [`wc::Converter::reload_index_with`]). Sparse directory entries stay
/// (their `.gitattributes` are read when a path below them is looked up).
pub fn index_loader(repo: &Repo) -> impl FnOnce() -> Option<Index> + 'static {
    let path = repo
        .setup
        .cwd
        .join(crate::index_config::index_path(&repo.setup.git_dir));
    let hash = repo.hash;
    move || {
        crate::sparse_index::read_file(
            path,
            hash,
            &ReadOptions {
                keep_sparse: true,
                ..ReadOptions::default()
            },
        )
        .ok()
    }
}

/// A shared [`Converter`] that derefs to the library's converter (for
/// library functions that take one).
pub struct Shared(pub Rc<Converter>);

impl Deref for Shared {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        &self.0.0
    }
}

/// Applies the conversions of a repository: the library's converter
/// (reached through `Deref`) with the command's filters, its messages
/// printed and its failures fatal.
pub struct Converter(Inner, ferabido_unpack::ParallelConfig);

impl Deref for Converter {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl Converter {
    fn base(repo: &Repo, order: Order, work_tree: bool) -> Result<Converter, Die> {
        let root = if work_tree {
            repo.setup.work_tree.clone()
        } else {
            None
        };
        // Filters run with `GIT_PREFIX` and, when they were given,
        // absolute `GIT_DIR` / `GIT_WORK_TREE`.
        let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> = vec![(
            "GIT_PREFIX".into(),
            repo.setup.prefix.clone().unwrap_or_default(),
        )];
        if repo.setup.explicit {
            env.push(("GIT_DIR".into(), repo.setup.absolute_git_dir().into()));
            if let Some(r) = &root {
                env.push(("GIT_WORK_TREE".into(), r.clone().into()));
            }
        }
        let mut inner = Inner::new(
            &repo.config,
            &crate::attributes::options(repo),
            root,
            &repo.setup.git_dir,
            Arc::clone(&repo.odb),
            None,
            order,
        )
        .map_err(|e| Die::Fatal(error_text(e)))?
        .share_filters(filters())
        .report_to(Box::new(|line| eprintln!("{line}")));
        inner.set_filter_env(env);
        Ok(Converter(inner, parallel_config(&repo.config)))
    }

    /// For files in the work tree (adding, comparing): `.gitattributes`
    /// from the work tree, else from the index file.
    ///
    /// # Errors
    /// Invalid configuration.
    pub fn worktree(repo: &Repo) -> Result<Converter, Die> {
        let c = Converter::base(repo, Order::WorkTreeFirst, true)?;
        Ok(Converter(c.0.load_index_with(index_loader(repo)), c.1))
    }

    /// For checking out the entries of `index` while switching trees
    /// (`read-tree -u`, `switch`, `reset --hard`, `clone`):
    /// `.gitattributes` from `index` first.
    ///
    /// # Errors
    /// Invalid configuration.
    pub fn checkout(repo: &Repo, index: &Index) -> Result<Converter, Die> {
        let c = Converter::base(repo, Order::IndexFirst, true)?;
        Ok(Converter(c.0.attributes_from_index(index), c.1))
    }

    /// For checking out single paths (`checkout-index`, `checkout --`,
    /// `restore`): `.gitattributes` from the work tree, `index` as the
    /// fall-back (checked with t0020 "in-tree .gitattributes" and t0028).
    ///
    /// # Errors
    /// Invalid configuration.
    pub fn paths(repo: &Repo, index: &Index) -> Result<Converter, Die> {
        let c = Converter::base(repo, Order::WorkTreeFirst, true)?;
        Ok(Converter(c.0.attributes_from_index(index), c.1))
    }

    /// For commands that never read the index (`log`, `show`, `diff
    /// <commit> <commit>`): `.gitattributes` from the work tree only.
    ///
    /// # Errors
    /// Invalid configuration.
    pub fn without_index(repo: &Repo) -> Result<Converter, Die> {
        let c = Converter::base(repo, Order::WorkTreeFirst, true)?;
        Ok(Converter(c.0.attribute_files(HashMap::new()), c.1))
    }

    /// For `archive`: `.gitattributes` from `files` (the contents of the
    /// archived tree's `.gitattributes` by path) only.
    ///
    /// # Errors
    /// Invalid configuration.
    pub fn with_attribute_files(
        repo: &Repo,
        files: HashMap<Vec<u8>, Vec<u8>>,
    ) -> Result<Converter, Die> {
        let c = Converter::base(repo, Order::IndexFirst, false)?;
        Ok(Converter(c.0.attribute_files(files), c.1))
    }

    /// Normalizes line endings even of files whose index blob has CR LF,
    /// without `core.safecrlf` checks (`add --renormalize`).
    pub fn set_renormalize(&self) {
        self.0.set_renormalize(true);
    }

    /// Turns [`Converter::set_renormalize`] on or off.
    pub fn set_renormalize_to(&self, on: bool) {
        self.0.set_renormalize(on);
    }

    /// The blob form of the work tree content `data` of `path`.
    ///
    /// # Errors
    /// A fatal conversion problem (its hint is printed first).
    pub fn to_git(&self, path: &[u8], data: Vec<u8>, opts: Options) -> Result<Vec<u8>, Die> {
        let conv = self.0.conversion(path);
        self.to_git_with(&conv, path, data, opts)
    }

    /// [`Converter::to_git`] with a conversion already looked up.
    ///
    /// # Errors
    /// A fatal conversion problem (its hint is printed first).
    pub fn to_git_with(
        &self,
        conv: &Conversion,
        path: &[u8],
        data: Vec<u8>,
        opts: Options,
    ) -> Result<Vec<u8>, Die> {
        self.0
            .to_git_with(conv, path, data, opts)
            .map_err(|e| Die::Fatal(error_text(e)))
    }

    /// The work tree form of the blob `id` (content `data`) of `path`.
    pub fn to_worktree(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Vec<u8> {
        self.to_worktree_delayable(path, id, data, false)
            .unwrap_or_default()
    }

    /// [`Converter::to_worktree`]; with `can_delay` `None` when a
    /// `process` filter delayed the blob (`finish_delayed`).
    pub fn to_worktree_delayable(
        &self,
        path: &[u8],
        id: &ObjectId,
        data: Vec<u8>,
        can_delay: bool,
    ) -> Option<Vec<u8>> {
        match self
            .0
            .to_worktree_delayable(path, data, Some(id), can_delay)
        {
            Ok(d) => d,
            Err(e) => die_now(&error_text(e)),
        }
    }
}

impl ferabido_worktree::stat::ContentFilter for Converter {
    fn to_git(&self, path: &[u8], data: Vec<u8>) -> Vec<u8> {
        // Quietly: problems are reported instead of failing; only a
        // required filter driver is fatal.
        let out = ferabido_worktree::stat::ContentFilter::to_git(&self.0, path, data);
        if let Some((_, e)) = self.0.take_failure() {
            die_now(&error_text(e));
        }
        out
    }

    fn converts(&self, path: &[u8]) -> bool {
        self.0.converts(path)
    }
}

impl ferabido_unpack::Filter for Converter {
    fn passes_unchanged(&self, path: &[u8]) -> bool {
        !self.0.converts(path)
    }

    fn to_worktree(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Vec<u8> {
        Converter::to_worktree(self, path, id, data)
    }

    fn to_worktree_delayable(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Option<Vec<u8>> {
        Converter::to_worktree_delayable(self, path, id, data, true)
    }

    fn finish_delayed(&self, ready: &mut dyn FnMut(&[u8], Vec<u8>)) -> Vec<String> {
        self.0.finish_delayed(ready)
    }

    fn parallel_conversion(
        &self,
        path: &[u8],
        id: &ObjectId,
    ) -> Option<ferabido_unpack::Conversion> {
        let conv = self.0.conversion(path);
        if self.0.driver(&conv).is_some() {
            return None;
        }
        if conv.is_identity() {
            return Some(Box::new(|data| data));
        }
        let shown = String::from_utf8_lossy(path).into_owned();
        let hex = id.to_hex();
        Some(Box::new(move |data| {
            ferabido_convert::to_worktree(&shown, data, &conv, &hex, &mut print_notice)
        }))
    }

    fn parallel_config(&self) -> ferabido_unpack::ParallelConfig {
        self.1
    }
}

/// `checkout.workers` and `checkout.thresholdForParallelism` (default 1
/// and 100); `GIT_TEST_CHECKOUT_WORKERS` overrides both (threshold 0).
pub fn parallel_config(cfg: &ConfigSet) -> ferabido_unpack::ParallelConfig {
    if let Some(n) = std::env::var("GIT_TEST_CHECKOUT_WORKERS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
    {
        return ferabido_unpack::ParallelConfig::new(n, 0);
    }
    // Without `checkout.workers`: 1 (git), or
    // `ferabido.performance.checkoutWorkers` (0: one per CPU).
    let workers = cfg
        .int("checkout.workers")
        .ok()
        .flatten()
        .unwrap_or_else(
            || match crate::modes::get(cfg).performance.checkout_workers {
                1 => 1,
                n => i64::try_from(ferabido_config::Performance::threads(n)).unwrap_or(1),
            },
        );
    let threshold = cfg
        .int("checkout.thresholdForParallelism")
        .ok()
        .flatten()
        .unwrap_or(100);
    ferabido_unpack::ParallelConfig::new(workers, threshold)
}
