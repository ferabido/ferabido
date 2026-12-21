// SPDX-License-Identifier: MIT
//! `stash push` (bare `stash`, `save`) and `stash create`: recording the
//! index, the work tree and the untracked files as the commits of a stash
//! entry, then rolling the work tree back.

use ferabido_hash::ObjectId;
use ferabido_pathspec::{ParseOptions, Pathspec};
use ferabido_porcelain::stash::{self as ps, Out};

use super::child::{Git, TempIndex};
use super::{Head, commit_parts, do_store, head, open, parse, refresh_index, say, write_commit};
use crate::attributes::PathspecAttrs;
use crate::messages::reset as rmsg;
use crate::messages::stash as msg;
use crate::prelude::*;
use crate::repository::{self, Repo};

pub(crate) use ferabido_porcelain::stash::Untracked;

/// How `push` was invoked; failures exit with different codes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PushKind {
    /// `git stash [<options>]`.
    Implicit,
    /// `git stash push`.
    Push,
    /// `git stash save`.
    Save,
}

pub(crate) struct CreateOptions {
    pub(crate) message: Option<String>,
    pub(crate) untracked: Untracked,
    pub(crate) staged: bool,
    /// Pathspecs as passed to child commands (`:(prefix:<n>)...`).
    pub(crate) pathspec: Vec<String>,
    /// The pathspecs as messages show them.
    pub(crate) shown: Vec<String>,
    /// `--literal-pathspecs` and friends.
    pub(crate) globals: ferabido_pathspec::GlobalFlags,
    /// `-p`: the work tree state comes from selected hunks.
    pub(crate) patch: Option<PatchSpec>,
}

/// `-p` with its `-U` and `--inter-hunk-context`.
pub(crate) struct PatchSpec {
    pub(crate) context: i32,
    pub(crate) inter_hunk: i32,
    pub(crate) auto_advance: bool,
}

/// A step failed after printing its message; push exits with 1 (128
/// for an explicit `push`).
pub(crate) struct Failed;

pub(crate) fn push(ctx: &mut Context, args: &[String], kind: PushKind) -> CmdResult {
    let keep_index = Cell::new(-1);
    let staged = Cell::new(false);
    let patch = Cell::new(false);
    let auto_advance = Cell::new(-1);
    let unified = Cell::new(crate::interactive::patch::UNSET);
    let inter_hunk = Cell::new(crate::interactive::patch::UNSET);
    let quiet = Cell::new(0);
    let untracked = Cell::new(0);
    let message = RefCell::new(None);
    let from_file = RefCell::new(None);
    let file_nul = Cell::new(false);
    let mut opts = vec![
        Opt::bool('k', "keep-index", &keep_index, msg::HELP_KEEP_INDEX),
        Opt::flag('S', "staged", &staged, msg::HELP_STAGED),
        Opt::flag('p', "patch", &patch, msg::HELP_PATCH),
        Opt::bool(None, "auto-advance", &auto_advance, msg::HELP_AUTO_ADVANCE),
        Opt::integer('U', "unified", &unified, msg::HELP_UNIFIED).noneg(),
        Opt::integer(None, "inter-hunk-context", &inter_hunk, msg::HELP_INTER_HUNK).noneg(),
        Opt::quiet(&quiet, msg::HELP_QUIET_MODE),
        Opt::set_int('u', "include-untracked", &untracked, msg::HELP_INCLUDE_UNTRACKED, 1),
        Opt::set_int('a', "all", &untracked, msg::HELP_ALL, 2),
        Opt::string('m', "message", &message, "message", msg::HELP_MESSAGE),
    ];
    if kind != PushKind::Save {
        opts.push(Opt::string(
            None,
            "pathspec-from-file",
            &from_file,
            "file",
            msg::HELP_PATHSPEC_FROM_FILE,
        ));
        opts.push(Opt::flag(
            None,
            "pathspec-file-nul",
            &file_nul,
            msg::HELP_PATHSPEC_FILE_NUL,
        ));
    }
    let usage = if kind == PushKind::Save {
        msg::USAGE_SAVE
    } else {
        msg::USAGE_PUSH
    };
    // Without a subcommand, errors show the usage of every subcommand.
    let usage_list = if kind == PushKind::Implicit {
        super::usage_lines()
    } else {
        vec![usage]
    };
    let mut parser = Parser::new(&usage_list, opts).flags(ParseFlags {
        keep_dashdash: true,
        ..Default::default()
    });
    let mut argv: Vec<String> = Vec::new();
    if kind == PushKind::Implicit {
        argv.push("push".to_owned());
    }
    argv.extend(args.iter().cloned());
    let mut rest = match parse(&mut parser, &argv) {
        Ok(r) => r,
        Err(Die::Exit(0)) => return Ok(0),
        Err(e) => return Err(e),
    };
    drop(parser);
    let fail_code = if kind == PushKind::Push { 128 } else { 1 };
    crate::interactive::patch::check_options(
        patch.get(),
        unified.get(),
        inter_hunk.get(),
        auto_advance.get() == 0,
        "--patch",
    )?;

    let mut message = message.borrow().clone();
    match kind {
        PushKind::Implicit => {
            // Pathspecs need `--`, except with `-p` (git-stash.adoc).
            if let Some(first) = rest.first() {
                if first == "--" {
                    rest.remove(0);
                } else if !patch.get() {
                    return Err(Die::Fatal(msg::no_assumed_push(first)));
                }
            }
        }
        PushKind::Push => {
            if rest.first().is_some_and(|a| a == "--") {
                rest.remove(0);
            }
        }
        PushKind::Save => {
            // The `--` stays: it is part of the message.
            if !rest.is_empty() {
                message = Some(rest.join(" "));
            }
            rest.clear();
        }
    }

    let from_file = from_file.borrow().clone();
    if patch.get() && from_file.is_some() {
        return Err(Die::Fatal(rmsg::FROM_FILE_WITH_PATCH.to_owned()));
    }
    if let Some(file) = &from_file {
        if !rest.is_empty() {
            return Err(Die::Fatal(rmsg::FROM_FILE_WITH_ARGS.to_owned()));
        }
        let data = if file == "-" {
            let mut buf = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut buf).map_err(|e| {
                Die::Fatal(rmsg::could_not_open(file, &crate::global::strerror(&e)))
            })?;
            buf
        } else {
            std::fs::read(file).map_err(|e| {
                Die::Fatal(rmsg::could_not_open(file, &crate::global::strerror(&e)))
            })?
        };
        let items = ferabido_pathspec::parse_pathspec_file(&data, file_nul.get())
            .map_err(|e| Die::from_error(&e))?;
        rest = items
            .into_iter()
            .map(|p| String::from_utf8_lossy(&p).into_owned())
            .collect();
    } else if file_nul.get() {
        return Err(Die::Fatal(rmsg::FILE_NUL_WITHOUT_FROM_FILE.to_owned()));
    }

    let untracked = match untracked.get() {
        1 => Untracked::Normal,
        2 => Untracked::All,
        _ => Untracked::None,
    };
    if staged.get() && untracked != Untracked::None {
        eprintln!("{}", msg::STAGED_WITH_UNTRACKED);
        return Err(Die::Exit(fail_code));
    }

    let mut repo = open(ctx)?;
    repo.work_tree()?;
    let (pathspec, shown) = prefixed_pathspecs(&repo, &rest);
    let opts = CreateOptions {
        message,
        untracked,
        staged: staged.get(),
        pathspec,
        shown,
        globals: repository::pathspec_globals(ctx),
        patch: patch.get().then(|| PatchSpec {
            context: unified.get(),
            inter_hunk: inter_hunk.get(),
            auto_advance: auto_advance.get() != 0,
        }),
    };
    let quiet = quiet.get() > 0;
    // With -p the index is kept unless --no-keep-index is given.
    let keep = if patch.get() {
        keep_index.get() != 0
    } else {
        keep_index.get() > 0
    };
    let options = ps::PushOptions {
        message: opts.message.as_deref(),
        untracked: opts.untracked,
        keep_index: keep,
        staged: opts.staged,
        patch: opts.patch.is_some(),
        pathspec: !opts.pathspec.is_empty(),
        quiet,
    };
    let mut steps = Steps::new(ctx, &mut repo, &opts, quiet)?;
    match ps::push(&mut steps, &options) {
        Ok(_) => Ok(0),
        Err(Failed) => Err(Die::Exit(fail_code)),
    }
}

/// The pathspecs relative to the top of the work tree, and as git shows
/// them in messages (`:(prefix:<n>)<prefix><arg>`).
fn prefixed_pathspecs(repo: &Repo, args: &[String]) -> (Vec<String>, Vec<String>) {
    let prefix = String::from_utf8_lossy(&repo.prefix()).into_owned();
    let mut specs = Vec::new();
    let mut shown = Vec::new();
    for a in args {
        if a.starts_with(':') {
            shown.push(magic_shown(a, &prefix));
        } else {
            shown.push(format!(":(prefix:{}){prefix}{a}", prefix.len()));
        }
        if a.starts_with(':') {
            specs.push(prefix_magic(a, &prefix));
            continue;
        }
        match repo.prefix_path(a.as_bytes()) {
            Ok(p) if p.is_empty() => specs.push(".".to_owned()),
            Ok(p) => specs.push(String::from_utf8_lossy(&p).into_owned()),
            Err(()) => specs.push(a.clone()),
        }
    }
    (specs, shown)
}

/// A pathspec with magic, given in the subdirectory `prefix`, as a
/// pathspec relative to the top: the pattern gets the prefix and the
/// `prefix:<n>` magic (unless it is `top` magic, which already is).
fn prefix_magic(arg: &str, prefix: &str) -> String {
    if prefix.is_empty() {
        return arg.to_owned();
    }
    let Some((words, pattern)) = split_magic(arg) else {
        return arg.to_owned();
    };
    if words.iter().any(|w| w == "top" || w.starts_with("prefix:")) {
        return arg.to_owned();
    }
    format!(
        ":({}){prefix}{pattern}",
        with_prefix_word(words, prefix.len())
    )
}

/// A pathspec with magic as git names it in a message: the long form with
/// the `prefix:<n>` word last (`top` magic drops the prefix).
fn magic_shown(arg: &str, prefix: &str) -> String {
    let Some((words, pattern)) = split_magic(arg) else {
        return arg.to_owned();
    };
    if words.iter().any(|w| w.starts_with("prefix:")) {
        return arg.to_owned();
    }
    let (prefix, n) = if words.iter().any(|w| w == "top") {
        ("", 0)
    } else {
        (prefix, prefix.len())
    };
    format!(":({}){prefix}{pattern}", with_prefix_word(words, n))
}

/// The magic words and the pattern of a pathspec that starts with `:`.
fn split_magic(arg: &str) -> Option<(Vec<String>, &str)> {
    let rest = &arg[1..];
    Some(if let Some(long) = rest.strip_prefix('(') {
        let close = long.find(')')?;
        let words = long[..close].split(',').map(str::to_owned).collect();
        (words, &long[close + 1..])
    } else {
        let end = rest
            .find(|c: char| !matches!(c, '!' | '^' | '/'))
            .unwrap_or(rest.len());
        let mut words = Vec::new();
        for c in rest[..end].chars() {
            let w = if c == '/' { "top" } else { "exclude" };
            if !words.iter().any(|x| x == w) {
                words.push(w.to_owned());
            }
        }
        let pattern = &rest[end..];
        (words, pattern.strip_prefix(':').unwrap_or(pattern))
    })
}

fn with_prefix_word(words: Vec<String>, n: usize) -> String {
    let mut words: Vec<String> = words.into_iter().filter(|w| !w.is_empty()).collect();
    words.push(format!("prefix:{n}"));
    words.join(",")
}

fn parse_pathspec(repo: &Repo, opts: &CreateOptions) -> Result<Pathspec, Failed> {
    let parse = ParseOptions {
        root: repo
            .setup
            .work_tree
            .as_ref()
            .map(|w| w.as_os_str().as_encoded_bytes().to_vec()),
        globals: opts.globals,
        implicit_base: ferabido_pathspec::ImplicitBase::Top,
        ..Default::default()
    };
    let ps = Pathspec::parse(&opts.pathspec, &parse).map_err(|e| {
        eprintln!("fatal: {e}");
        Failed
    })?;
    Ok(crate::diff::without_index_gitlink_slashes(repo, ps))
}

/// Without `-u`/`-a`, every pathspec must match a tracked file.
fn check_pathspec_matches(repo: &Repo, opts: &CreateOptions) -> Result<(), Failed> {
    let ps = parse_pathspec(repo, opts)?;
    let mut seen = vec![false; ps.len()];
    let (index, _) = repo.read_index().map_err(|_| Failed)?;
    let attrs = RefCell::new(PathspecAttrs::new(repo, &index, None));
    for e in index.entries() {
        let _ = spec_matches(&ps, &attrs, e.path(), Some(&mut seen));
    }
    let mut bad = false;
    for item in ps.unmatched(&seen) {
        bad = true;
        let i = ps
            .items()
            .iter()
            .position(|x| std::ptr::eq(x, item))
            .unwrap_or(0);
        let shown = opts
            .shown
            .get(i)
            .cloned()
            .unwrap_or_else(|| String::from_utf8_lossy(item.original()).into_owned());
        eprintln!("error: {}", msg::pathspec_no_match(&shown));
    }
    if bad {
        eprintln!("{}", msg::FORGET_ADD);
        return Err(Failed);
    }
    Ok(())
}

/// Whether `path` is selected by `spec`, evaluating `attr:` magic.
fn spec_matches(
    spec: &Pathspec,
    attrs: &RefCell<PathspecAttrs<'_>>,
    path: &[u8],
    seen: Option<&mut [bool]>,
) -> bool {
    spec.match_path_with(path, seen, &mut |p, a| attrs.borrow_mut().check(p, a))
        .is_some()
}

fn hex_line(out: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(out).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

/// `<branch>: <abbrev> <subject>`.
fn base_message(repo: &Repo, head: &Head) -> String {
    let objects = crate::refs_support::Objects::open(&repo.setup);
    let abbrev = repo.abbrev(&head.commit, repo.default_abbrev());
    let subject = crate::switch_branch::subject(&objects, &head.commit);
    format!("{}: {abbrev} {subject}", head.branch)
}

/// `-p`: the tree of `HEAD` with the hunks the user selects.
fn patch_tree(
    repo: &Repo,
    git: &Git,
    head: &Head,
    opts: &CreateOptions,
    spec: &PatchSpec,
) -> Result<ObjectId, Failed> {
    use crate::interactive::{Mode as PatchMode, Options};
    let tmp = TempIndex::new(repo, "index.stash");
    let read = git
        .cmd(&["read-tree", "HEAD"])
        .index(&tmp.path)
        .status()
        .map_err(|_| Failed)?;
    if read != 0 {
        eprintln!("{}", msg::CANNOT_SAVE_WORKTREE);
        return Err(Failed);
    }
    let mut po = Options::new(PatchMode::Stash);
    po.index_file = Some(tmp.path.clone());
    po.pathspec = opts.pathspec.clone();
    po.top_relative = true;
    po.set_context(spec.context, spec.inter_hunk);
    po.auto_advance = spec.auto_advance;
    crate::interactive::patch::run_with(git, repo, &po).map_err(report)?;
    let (code, out) = git
        .cmd(&["write-tree"])
        .index(&tmp.path)
        .output()
        .map_err(|_| Failed)?;
    let tree = (code == 0)
        .then(|| hex_line(&out))
        .flatten()
        .and_then(|t| ObjectId::from_hex(repo.hash, t.as_bytes()).ok());
    let Some(tree) = tree else {
        eprintln!("{}", msg::CANNOT_SAVE_WORKTREE);
        return Err(Failed);
    };
    if commit_parts(repo, &head.commit).map(|(t, _)| t) == Some(tree) {
        eprintln!("{}", msg::NO_CHANGES_SELECTED);
        return Err(Failed);
    }
    Ok(tree)
}

fn report(e: Die) -> Failed {
    match e {
        Die::Fatal(m) => eprintln!("fatal: {m}"),
        Die::Error(m, _) => eprintln!("error: {m}"),
        _ => {}
    }
    Failed
}

/// The command line's side of [`ferabido_porcelain::stash::push`]: every
/// step runs in this process (the commands `reset`, `read-tree` and
/// `restore` through their entry points), except the hunk selection of
/// `-p`.
pub(crate) struct Steps<'a> {
    ctx: &'a mut Context,
    repo: &'a mut Repo,
    opts: &'a CreateOptions,
    quiet: bool,
    /// For `-p` only.
    git: Option<Git>,
    head: Option<Head>,
    /// The tracked paths whose work tree state differs ([`ps::Changes`]).
    changed: Vec<Vec<u8>>,
}

impl<'a> Steps<'a> {
    pub(crate) fn new(
        ctx: &'a mut Context,
        repo: &'a mut Repo,
        opts: &'a CreateOptions,
        quiet: bool,
    ) -> Result<Steps<'a>, Die> {
        let git = match opts.patch {
            Some(_) => Some(Git::new(ctx, repo)?),
            None => None,
        };
        Ok(Steps {
            ctx,
            repo,
            opts,
            quiet,
            git,
            head: None,
            changed: Vec::new(),
        })
    }

    /// Runs one of ferabido's commands in this process; `Failed` when it
    /// fails (after its messages).
    fn run(
        &mut self,
        command: fn(&mut Context, &[String]) -> CmdResult,
        argv: &[&str],
    ) -> Result<(), Failed> {
        let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
        match command(self.ctx, &argv) {
            Ok(0) => Ok(()),
            Ok(_) => Err(Failed),
            Err(e) => {
                e.emit();
                Err(Failed)
            }
        }
    }

    fn git(&self) -> Result<&Git, Failed> {
        self.git.as_ref().ok_or(Failed)
    }

    /// `restore --source=<source> --staged --worktree` (`--staged` only
    /// without `worktree`) for exactly `paths`.
    fn restore_paths(&mut self, source: ObjectId, paths: &[Vec<u8>], worktree: bool) -> Result<(), Failed> {
        if paths.is_empty() {
            return Ok(());
        }
        crate::recurse_submodules::declare(None);
        let objects = crate::refs_support::Objects::open(&self.repo.setup);
        let tree = crate::commands::restore::tree_of(self.repo, &objects, &source).ok_or(Failed)?;
        let what = crate::commands::restore::PathCheckout {
            how: ferabido_porcelain::restore::PathCheckout {
                source: Some(tree),
                worktree,
                index: true,
                overlay: false,
                stage: None,
                ignore_unmerged: false,
                ignore_skip_worktree: false,
                quiet: false,
                merge: None,
            },
            report: false,
        };
        let globals = ferabido_pathspec::GlobalFlags {
            literal: true,
            ..Default::default()
        };
        // The paths are relative to the top of the work tree.
        let prefix = self.repo.setup.prefix.take();
        let r = crate::commands::restore::checkout_paths(globals, self.repo, &objects, paths, &what);
        self.repo.setup.prefix = prefix;
        match r {
            Ok(0) => Ok(()),
            Ok(_) => Err(Failed),
            Err(e) => {
                e.emit();
                Err(Failed)
            }
        }
    }
}

impl ps::PushSteps for Steps<'_> {
    type Error = Failed;

    fn say(&mut self, to: Out, text: &str) {
        match to {
            Out::Stdout => say(text),
            Out::Stderr => eprintln!("{text}"),
            Out::Error => eprintln!("error: {text}"),
        }
    }

    fn fail(&mut self, _failure: ps::Failure) -> Failed {
        Failed
    }

    fn refresh(&mut self) -> Result<bool, Failed> {
        Ok(refresh_index(self.repo).is_ok())
    }

    fn head(&mut self) -> Result<Option<ps::Head>, Failed> {
        let Some(h) = head(self.repo) else {
            return Ok(None);
        };
        let tree = commit_parts(self.repo, &h.commit).map(|(t, _)| t).ok_or(Failed)?;
        let out = ps::Head {
            commit: h.commit,
            tree,
            branch: h.branch.clone(),
        };
        self.head = Some(h);
        Ok(Some(out))
    }

    fn check_pathspec(&mut self) -> Result<(), Failed> {
        check_pathspec_matches(self.repo, self.opts)
    }

    fn changes(&mut self, untracked: Untracked) -> Result<ps::Changes, Failed> {
        use crate::diff::collect::{self, WorkTree};
        let head = self.head.as_ref().ok_or(Failed)?.commit;
        let tree = commit_parts(self.repo, &head).map(|(t, _)| t).ok_or(Failed)?;
        // Sparse directory entries holding what `HEAD` has there are
        // skipped by the comparison.
        let (mut index, mtime) = self.repo.read_index_sparse().map_err(report)?;
        crate::sparse_index::expand_unless_same(self.repo, &mut index, Some(tree)).map_err(report)?;
        let index = index;
        let die = |e: ferabido_porcelain::diff::DiffError| report(e.into());
        // Staged: `diff-index --cached HEAD`.
        let spec = parse_pathspec(self.repo, self.opts)?;
        let (spec, filter) = crate::diff::attr_split(self.ctx, self.repo, spec).map_err(report)?;
        let mut staged = collect::index(&*self.repo, &tree, &index, &spec, None, false).map_err(die)?;
        crate::submodules::IgnoreRules::drop_ignored(self.repo, &mut staged, None, false).map_err(report)?;
        crate::diff::attr_retain(self.repo, &mut staged, filter).map_err(report)?;
        // Unstaged: `diff-files`.
        let spec = parse_pathspec(self.repo, self.opts)?;
        let (spec, filter) = crate::diff::attr_split(self.ctx, self.repo, spec).map_err(report)?;
        let root = self.repo.work_tree().map_err(report)?;
        let checker = self.repo.checker(mtime).map_err(report)?;
        let rules = crate::submodules::IgnoreRules::for_index(self.repo, &index, None, false).map_err(report)?;
        let wt = WorkTree {
            root: &root,
            checker: &checker,
            hash: self.repo.hash,
            submodules: &crate::diff::Submodules::new(rules.as_ref(), self.repo.hash),
            dirty: Default::default(),
            stat_only: Default::default(),
            preload: 1,
        };
        let mut unstaged = collect::files(&index, &spec, &wt, false).map_err(die)?;
        crate::submodules::IgnoreRules::drop_ignored(self.repo, &mut unstaged, None, false).map_err(report)?;
        crate::diff::attr_retain(self.repo, &mut unstaged, filter).map_err(report)?;
        // The work tree state records the modified files and the files
        // removed from the index that are still in `HEAD`.
        let mut changed: Vec<Vec<u8>> = unstaged.iter().map(|p| p.path.clone()).collect();
        changed.extend(
            staged
                .iter()
                .filter(|p| p.new.is_none() && !p.unmerged)
                .map(|p| p.path.clone()),
        );
        changed.sort();
        changed.dedup();
        self.changed = changed;
        let untracked = match untracked {
            Untracked::None => Vec::new(),
            u => untracked_files(self.repo, self.opts, &index, &root, u == Untracked::All)?,
        };
        // Whether there is anything to save leaves a changed submodule
        // out (`diff-index`/`diff-files --ignore-submodules`).
        let real = |p: &collect::Pair| {
            let link = |s: &Option<collect::Side>| {
                s.as_ref().is_some_and(|s| s.mode & 0o170000 == 0o160000)
            };
            !(link(&p.old) && link(&p.new))
        };
        Ok(ps::Changes {
            staged: staged.iter().any(&real),
            unstaged: unstaged.iter().any(&real),
            untracked,
        })
    }

    fn base(&mut self, _head: &ps::Head) -> String {
        match &self.head {
            Some(h) => base_message(self.repo, h),
            None => String::new(),
        }
    }

    fn index_tree(&mut self) -> Option<ObjectId> {
        let (index, _) = self.repo.read_index_sparse().ok()?;
        ferabido_commit::write_tree(self.repo.odb(), &index, &Default::default()).ok()
    }

    fn untracked_tree(&mut self, files: &[Vec<u8>]) -> Option<ObjectId> {
        untracked_tree(self.repo, files)
    }

    fn worktree_tree(&mut self) -> Result<ObjectId, Failed> {
        work_tree_state(self.repo, &self.changed)
    }

    fn patch_tree(&mut self, _head: &ps::Head) -> Result<ObjectId, Failed> {
        let (Some(spec), Some(head)) = (&self.opts.patch, &self.head) else {
            return Err(Failed);
        };
        patch_tree(self.repo, self.git()?, head, self.opts, spec)
    }

    fn write_commit(&mut self, tree: ObjectId, parents: &[ObjectId], message: &[u8]) -> Result<ObjectId, Failed> {
        write_commit(self.repo, tree, parents, message).map_err(report)
    }

    fn store(&mut self, w: ObjectId, message: &str) -> Result<(), Failed> {
        do_store(self.repo, w, message, self.quiet).map_err(|e| {
            if let Die::Fatal(m) = e {
                eprintln!("fatal: {m}");
            }
            Failed
        })
    }

    fn reset_hard(&mut self) -> Result<(), Failed> {
        self.run(
            crate::commands::reset::run,
            &["reset", "--hard", "-q", "--no-recurse-submodules"],
        )
    }

    fn clean(&mut self, _untracked: Untracked, files: &[Vec<u8>]) -> Result<(), Failed> {
        let root = self.repo.work_tree().map_err(|_| Failed)?;
        ps::remove_untracked(&root, files);
        let (index, _) = self.repo.read_index_sparse().map_err(|_| Failed)?;
        ps::remove_empty_dirs(&root, &index);
        Ok(())
    }

    fn reset_to_index(&mut self, i: ObjectId) -> Result<(), Failed> {
        let hex = i.to_hex();
        self.run(crate::commands::read_tree::run, &["read-tree", "--reset", "-u", &hex])
    }

    fn restore(&mut self, source: ObjectId, head: ObjectId) -> Result<(), Failed> {
        let paths = tracked_matches(self.repo, self.opts, head)?;
        self.restore_paths(source, &paths, true)
    }

    fn remove_untracked(&mut self, files: &[Vec<u8>]) -> Result<(), Failed> {
        let root = self.repo.work_tree().map_err(|_| Failed)?;
        ps::remove_untracked(&root, files);
        Ok(())
    }

    fn revert_staged(&mut self, created: &ps::Created) -> Result<(), Failed> {
        revert_staged(self, created)
    }

    fn revert_patch(&mut self, created: &ps::Created, keep_index: bool) -> Result<(), Failed> {
        let git = self.git()?;
        let ps_args = &self.opts.pathspec;
        // The stashed hunks leave the work tree; the index stays unless
        // --no-keep-index.
        let mut args = vec![
            "diff-tree".to_owned(),
            "-p".to_owned(),
            "-U1".to_owned(),
            created.head.to_hex(),
            created.w.to_hex(),
            "--".to_owned(),
        ];
        args.extend(ps_args.iter().cloned());
        let (code, diff) = git.cmd(&args).output().map_err(|_| Failed)?;
        if code != 0 {
            return Err(Failed);
        }
        if !diff.is_empty() {
            match git.cmd(&["apply", "-R"]).stdin(diff).status() {
                Ok(0) => {}
                _ => {
                    eprintln!("{}", msg::CANNOT_REMOVE_WORKTREE);
                    return Err(Failed);
                }
            }
        }
        if !keep_index {
            let mut args = vec!["reset".to_owned(), "-q".to_owned(), "--".to_owned()];
            args.extend(ps_args.iter().cloned());
            let _ = git.cmd(&args).status();
            super::refresh_after(self.repo);
        }
        // With the index kept it is not written again: `apply -R` leaves
        // it alone, and a refresh here would smudge the entries whose
        // files the reverse apply rewrote within the index's timestamp
        // granularity (racily clean), which git does not do.
        Ok(())
    }

    fn refresh_after(&mut self) {
        super::refresh_after(self.repo);
    }
}

/// The untracked files `opts` selects (`ls-files --others`, with
/// `--exclude-standard` unless `all`), sorted; an embedded repository as
/// `<path>/`.
fn untracked_files(
    repo: &Repo,
    opts: &CreateOptions,
    index: &ferabido_index::Index,
    root: &std::path::Path,
    all: bool,
) -> Result<Vec<Vec<u8>>, Failed> {
    let spec = parse_pathspec(repo, opts)?;
    let attrs = RefCell::new(PathspecAttrs::new(repo, index, None));
    let names = repo
        .ignore_case()
        .then(|| ferabido_index::NameHash::new(index));
    let mut walk = ferabido_porcelain::add::Walk {
        root: root.to_path_buf(),
        index,
        pathspec: &spec,
        matcher: |p: &[u8], seen: Option<&mut [bool]>| {
            spec.match_path_with(p, seen, &mut |p, a| attrs.borrow_mut().check(p, a))
        },
        excludes: crate::commands::add::build_excludes(repo, root),
        force: all,
        seen: vec![false; spec.items().len()],
        found: Vec::new(),
        ignored: Vec::new(),
        names: names.as_ref(),
        precompose: crate::index_config::precompose(),
        is_main_git_dir: &crate::repo::is_main_git_dir,
        unreadable: Vec::new(),
    };
    if walk.names.is_some() {
        walk.walk_typed_directories();
    }
    walk.walk(b"", false);
    let mut files: Vec<Vec<u8>> = walk
        .found
        .into_iter()
        .map(|(mut p, repository)| {
            if repository {
                p.push(b'/');
            }
            p
        })
        .collect();
    files.sort();
    Ok(files)
}

/// The tree of the untracked files `files` (`update-index --add` into an
/// empty index); embedded repositories are left out.
fn untracked_tree(repo: &Repo, files: &[Vec<u8>]) -> Option<ObjectId> {
    use ferabido_index::{AddOptions, Index};
    let root = repo.work_tree().ok()?;
    let checker = repo.checker(None).ok()?;
    let mut index = Index::new(repo.hash);
    let opts = AddOptions {
        paths: crate::index_config::path_options(),
        ok_to_replace: true,
        ..Default::default()
    };
    for p in files {
        if p.ends_with(b"/") {
            eprintln!("{}", ferabido_porcelain::messages::stash::ignoring_path(&String::from_utf8_lossy(p)));
            continue;
        }
        match crate::commands::add::entry_for(repo, &checker, &root, p, None, false, false) {
            Ok(Some(e)) => index.add(e, opts).ok()?,
            Ok(None) => {}
            Err(crate::commands::add::EntryError::Read(m)) => {
                eprintln!("error: {m}");
                return None;
            }
            Err(crate::commands::add::EntryError::Fatal(d)) => {
                report(d);
                return None;
            }
        }
    }
    // The blobs were just written.
    let opts = ferabido_commit::WriteTreeOptions {
        missing_ok: true,
        prefix: None,
    };
    ferabido_commit::write_tree(repo.odb(), &index, &opts).ok()
}

/// The tree of the index with the work tree versions of the tracked
/// files `changed` (modified, or removed from the index but still in
/// `HEAD`). A file replaced by a directory counts as deleted.
fn work_tree_state(repo: &Repo, changed: &[Vec<u8>]) -> Result<ObjectId, Failed> {
    use ferabido_index::{AddOptions, Stage};
    let (mut index, mtime) = repo.read_index_sparse().map_err(|_| Failed)?;
    for p in changed {
        if let Some(e) = index.get(p, Stage::MERGED) {
            if e.flags.intent_to_add {
                eprintln!(
                    "error: {}",
                    msg::entry_not_uptodate(&String::from_utf8_lossy(p))
                );
                eprintln!("{}", msg::CANNOT_SAVE_WORKTREE);
                return Err(Failed);
            }
        }
    }
    let root = repo.work_tree().map_err(|_| Failed)?;
    let checker = repo.checker(mtime).map_err(|_| Failed)?;
    let add = AddOptions {
        paths: crate::index_config::path_options(),
        ok_to_replace: true,
        ..Default::default()
    };
    crate::commands::add::hide_removed_attributes(repo, &checker, &index, changed);
    for p in changed {
        let old = index.get(p, Stage::MERGED).cloned();
        if old
            .as_ref()
            .is_some_and(|e| e.mode.is_gitlink() || e.flags.skip_worktree)
        {
            continue;
        }
        let is_dir = checker
            .lstat(p)
            .ok()
            .flatten()
            .is_some_and(|m| m.is_dir());
        let entry = if is_dir {
            None
        } else {
            // Not quiet: core.safecrlf warns (or refuses) as with add.
            match crate::commands::add::entry_for(repo, &checker, &root, p, old.as_ref(), false, false) {
                Ok(e) => e,
                Err(crate::commands::add::EntryError::Read(m)) => {
                    eprintln!("error: {m}");
                    eprintln!("{}", msg::CANNOT_SAVE_WORKTREE);
                    return Err(Failed);
                }
                Err(crate::commands::add::EntryError::Fatal(d)) => {
                    report(d);
                    eprintln!("{}", msg::CANNOT_SAVE_WORKTREE);
                    return Err(Failed);
                }
            }
        };
        index.remove_path(p);
        if let Some(e) = entry {
            if index.add(e, add).is_err() {
                eprintln!("{}", msg::CANNOT_SAVE_WORKTREE);
                return Err(Failed);
            }
        }
    }
    index.set_cache_tree(None);
    // The index tree (`I`) already checked that its blobs exist; the
    // others were just written.
    let opts = ferabido_commit::WriteTreeOptions {
        missing_ok: true,
        prefix: None,
    };
    match ferabido_commit::write_tree(repo.odb(), &index, &opts) {
        Ok(t) => Ok(t),
        Err(_) => {
            eprintln!("{}", msg::CANNOT_RECORD_WORKTREE);
            Err(Failed)
        }
    }
}

/// Tracked paths (in the index or in `HEAD`) that the pathspec selects.
fn tracked_matches(
    repo: &Repo,
    opts: &CreateOptions,
    head: ObjectId,
) -> Result<Vec<Vec<u8>>, Failed> {
    let spec = parse_pathspec(repo, opts)?;
    let mut paths = std::collections::BTreeSet::new();
    let (index, _) = repo.read_index().map_err(|_| Failed)?;
    let attrs = RefCell::new(PathspecAttrs::new(repo, &index, None));
    for e in index.entries() {
        if spec_matches(&spec, &attrs, e.path(), None) {
            paths.insert(e.path().to_vec());
        }
    }
    if let Some((tree, _)) = commit_parts(repo, &head) {
        let mut files = Vec::new();
        super::flatten(repo, &tree, b"", &mut files).map_err(|_| Failed)?;
        for (p, _, _) in files {
            if spec_matches(&spec, &attrs, &p, None) {
                paths.insert(p);
            }
        }
    }
    Ok(paths.into_iter().collect())
}

/// `--staged`: takes the staged changes out of the work tree
/// ([`ps::unapply_staged`], what `diff-tree -p HEAD <I> | apply -R`
/// does, whatever the pathspecs say), then resets the index (`reset -q`,
/// with pathspecs only their paths).
fn revert_staged(steps: &mut Steps<'_>, created: &ps::Created) -> Result<(), Failed> {
    let repo = &*steps.repo;
    let root = repo.work_tree().map_err(|_| Failed)?;
    let tree = |c: &ObjectId| commit_parts(repo, c).map(|(t, _)| t).ok_or(Failed);
    let (head_tree, i_tree) = (tree(&created.head)?, tree(&created.i)?);
    let mut read = |p: &[u8]| std::fs::read(crate::diff::collect::os_path(&root, p)).ok();
    let changes = match ps::unapply_staged(repo.odb(), &head_tree, &i_tree, &mut read) {
        Ok(c) => c,
        Err(e) => {
            for l in e.lines {
                eprintln!("error: {l}");
            }
            eprintln!("{}", msg::CANNOT_REMOVE_WORKTREE);
            return Err(Failed);
        }
    };
    for change in changes {
        let ok = match change {
            ps::WorktreeChange::Write { path, data, mode } => {
                let full = crate::diff::collect::os_path(&root, &path);
                if let Some(dir) = full.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let ok = std::fs::write(&full, data).is_ok();
                set_executable(&full, mode);
                ok
            }
            ps::WorktreeChange::Remove(path) => {
                let ok = std::fs::remove_file(crate::diff::collect::os_path(&root, &path)).is_ok();
                ferabido_unpack::remove_empty_parents(&root, &path);
                ok
            }
        };
        if !ok {
            eprintln!("{}", msg::CANNOT_REMOVE_WORKTREE);
            return Err(Failed);
        }
    }
    if steps.opts.pathspec.is_empty() {
        return steps.run(crate::commands::reset::run, &["reset", "-q"]);
    }
    let paths = tracked_matches(steps.repo, steps.opts, created.head)?;
    steps.restore_paths(created.head, &paths, false)
}

#[cfg(unix)]
fn set_executable(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perm = meta.permissions();
        let old = perm.mode();
        let new = if mode == 0o100755 {
            old | ((old & 0o444) >> 2)
        } else {
            old & !0o111
        };
        if new != old {
            perm.set_mode(new);
            let _ = std::fs::set_permissions(path, perm);
        }
    }
}

#[cfg(not(unix))]
fn set_executable(_path: &std::path::Path, _mode: u32) {}

/// `git stash create [<message>]`: prints the commit of a new entry
/// without storing it.
pub(crate) fn create(ctx: &mut Context, args: &[String]) -> CmdResult {
    let message = args[1..].join(" ");
    let mut repo = open(ctx)?;
    repo.work_tree()?;
    if refresh_index(&repo).is_err() {
        eprintln!("error: {}", msg::COULD_NOT_WRITE_INDEX);
        return Err(Die::Exit(1));
    }
    let opts = CreateOptions {
        message: (!message.is_empty()).then_some(message),
        untracked: Untracked::None,
        staged: false,
        pathspec: Vec::new(),
        shown: Vec::new(),
        globals: repository::pathspec_globals(ctx),
        patch: None,
    };
    let options = ps::PushOptions {
        message: opts.message.as_deref(),
        ..Default::default()
    };
    let mut steps = Steps::new(ctx, &mut repo, &opts, false)?;
    let Ok(Some(head)) = ps::PushSteps::head(&mut steps) else {
        eprintln!("{}", msg::NO_INITIAL_COMMIT);
        return Err(Die::Exit(128));
    };
    match ps::create(&mut steps, &head, &options) {
        Ok(Some(c)) => {
            say(&c.w.to_hex());
            Ok(0)
        }
        Ok(None) => Ok(0),
        Err(Failed) => Err(Die::Exit(1)),
    }
}
