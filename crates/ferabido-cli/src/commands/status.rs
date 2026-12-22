// SPDX-License-Identifier: MIT
//! `git status` (Documentation/git-status.adoc): the long format (branch
//! and upstream lines, sections with `advice.statusHints`, closing
//! summary), `-s`/`--short`, `--porcelain[=v1]` and `--porcelain=v2`, with
//! `-z`, `-b`, `--[no-]ahead-behind`, `--untracked-files=no|normal|all` and
//! `--ignored[=traditional|matching|no]` (the walk is in
//! [`crate::untracked`]) and staged renames (`status.renames`,
//! `--no-renames`, `-M`). Submodules show new commits, modified and
//! untracked content (`--ignore-submodules`, `submodule.<name>.ignore`,
//! `diff.ignoreSubmodules`). Not implemented yet: `status.submoduleSummary`,
//! colour, and the state banners other than merging.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use ferabido_hash::ObjectId;
use ferabido_index::Entry;
use ferabido_object::{Object, ObjectKind};
use ferabido_pathspec::{ParseOptions, Pathspec};
use ferabido_porcelain::status::{HeadEntry, type_bits};
use ferabido_worktree::ignore::Excludes;
use ferabido_worktree::stat::{Checker, FileStat, Status};

use super::ls_files::{ExcludeArg, build_excludes};
use crate::messages::status as msg;
use crate::prelude::*;
use crate::quote::{relative_to, write_quoted};
use crate::refs_support::Revs;
use crate::repo::Mode;
use crate::repository::{self, Repo};
use crate::untracked::{self, IgnoredMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Untracked {
    No,
    Normal,
    All,
}

pub(crate) use ferabido_porcelain::status::Change;

/// How submodules are inspected (see [`check_worktree`]).
pub(crate) struct SubContext<'a> {
    pub(crate) rules: &'a crate::submodules::IgnoreRules,
    /// Look for untracked files in submodules (not with `-uno`).
    pub(crate) untracked: bool,
}


fn index_letter(c: &Change) -> u8 {
    c.index_letter()
}

fn conflict_code(c: &Change) -> Option<&'static str> {
    c.conflict_code()
}

/// The untracked and the ignored paths of the work tree, as `status`
/// shows them.
pub(crate) fn untracked_and_ignored(
    repo: &Repo,
    work_tree: &Path,
    index: &ferabido_index::Index,
    pathspec: Option<&Pathspec>,
    mode: Untracked,
    ignored: IgnoredMode,
) -> Result<untracked::StatusLists, Die> {
    if mode == Untracked::No {
        return Ok((Vec::new(), Vec::new()));
    }
    let excludes = untracked_excludes(repo, index)?;
    Ok(walk_untracked(work_tree, index, excludes, pathspec, mode, ignored))
}

/// The exclude rules of the untracked walk.
fn untracked_excludes(repo: &Repo, index: &ferabido_index::Index) -> Result<Excludes, Die> {
    let mut excludes = build_excludes(repo, &[ExcludeArg::Standard])?;
    untracked::use_skip_worktree_ignores(repo, index, b".gitignore", &mut excludes);
    Ok(excludes)
}

/// The global exclude files the untracked cache watches.
fn untracked_cache_files(repo: &Repo) -> crate::untracked_cache::GlobalFiles {
    let env = ferabido_config::SystemEnv::default();
    let excludes_file = match repo.config.path("core.excludesfile", &env) {
        Ok(Some(p)) => Some(p),
        _ => ferabido_worktree::ignore::default_excludes_file(|k| std::env::var_os(k)),
    };
    crate::untracked_cache::GlobalFiles {
        info_exclude: ferabido_fs::path::join(&repo.setup.common_dir, "info/exclude"),
        excludes_file,
    }
}

/// The trace2 data of the untracked walk (the counters only when the
/// untracked cache was used), as git reports them.
fn trace_read_directory(stats: Option<crate::untracked_cache::Stats>) {
    let _status = ferabido_trace::trace2::region("status", "untracked", true);
    let _dir = ferabido_trace::trace2::region("dir", "read_directory", true);
    let data = |k: &str, v: String| ferabido_trace::trace2::data("read_directory", k, &v, true);
    data("path", String::new());
    if let Some(s) = stats {
        data("node-creation", s.node_creation.to_string());
        data("gitignore-invalidation", s.gitignore_invalidation.to_string());
        data("directory-invalidation", s.directory_invalidation.to_string());
        data("opendir", s.opendir.to_string());
    }
}

/// [`untracked_and_ignored`] with the exclude rules already read (needs no
/// repository, so it can run on a thread of its own).
fn walk_untracked(
    work_tree: &Path,
    index: &ferabido_index::Index,
    mut excludes: Excludes,
    pathspec: Option<&Pathspec>,
    mode: Untracked,
    ignored: IgnoredMode,
) -> untracked::StatusLists {
    let ignore_case = excludes.ignore_case();
    let roots = untracked::Walker {
        root: work_tree,
        index,
        excludes: Some(&mut excludes),
        pathspec,
        scan_excluded: ignored != IgnoredMode::No,
        ignore_case,
        typed_folds: true,
        trace: false,
    }
    .walk();
    untracked::status_lists(&roots, mode == Untracked::All, ignored)
}

pub(crate) struct Printer {
    pub(crate) nul: bool,
    pub(crate) quote_high: bool,
    /// The short format and porcelain v1 also quote paths containing a
    /// space.
    pub(crate) space_quote: bool,
    /// Show paths relative to this directory (empty or ending in `/`).
    pub(crate) prefix: Vec<u8>,
    pub(crate) out: Vec<u8>,
    /// `color.status`: the colours of the short format.
    pub(crate) colors: Option<StatusColors>,
}

/// The colours of `color.status.<slot>` (also `status.color.<slot>`;
/// Documentation/config/color.adoc). An empty colour prints plain text.
#[derive(Debug, Clone, Default)]
pub(crate) struct StatusColors {
    header: String,
    added: String,
    changed: String,
    untracked: String,
    ignored: String,
    branch: String,
    nobranch: String,
    unmerged: String,
    local: String,
    remote: String,
}

impl StatusColors {
    /// The colours when `color.status` (else `color.ui`) asks for them.
    pub(crate) fn load(config: &ferabido_config::ConfigSet) -> Result<Option<StatusColors>, Die> {
        if !crate::color::want(config, Some("color.status"), None)? {
            return Ok(None);
        }
        let slot = |names: &[&str], default: &str| -> Result<String, Die> {
            let mut value = default.to_owned();
            for name in names {
                for key in [format!("status.color.{name}"), format!("color.status.{name}")] {
                    if config.get(&key).is_some() {
                        value = crate::color::slot(config, &key, default)?;
                    }
                }
            }
            Ok(value)
        };
        let header = slot(&["header"], "")?;
        Ok(Some(StatusColors {
            added: slot(&["added", "updated"], "\x1b[32m")?,
            changed: slot(&["changed"], "\x1b[31m")?,
            untracked: slot(&["untracked"], "\x1b[31m")?,
            ignored: "\x1b[31m".to_owned(),
            branch: slot(&["branch"], &header)?,
            nobranch: slot(&["nobranch"], "\x1b[31m")?,
            unmerged: slot(&["unmerged"], "\x1b[31m")?,
            local: slot(&["localBranch"], "\x1b[32m")?,
            remote: slot(&["remoteBranch"], "\x1b[31m")?,
            header,
        }))
    }
}

/// `text` in `color` (plain when the colour is empty).
fn paint(out: &mut Vec<u8>, color: &str, text: &[u8]) {
    if color.is_empty() {
        out.extend_from_slice(text);
    } else {
        out.extend_from_slice(color.as_bytes());
        out.extend_from_slice(text);
        out.extend_from_slice(b"\x1b[m");
    }
}

/// Colour the long format in `out` up to `end` (the closing summary line
/// stays plain): headings and advice in the header colour, the entries of
/// each section in the colour of the section, the branch name in the
/// branch colour. Blank lines get the header colour too, except those
/// after the upstream lines and after the untracked and ignored files.
fn colorize_long(out: &[u8], end: usize, c: &StatusColors) -> Vec<u8> {
    #[derive(Clone, Copy, PartialEq)]
    enum Section {
        None,
        Tracking,
        Added,
        Unmerged,
        Changed,
        Untracked,
        Ignored,
    }
    let mut res = Vec::with_capacity(out.len() * 2);
    let mut section = Section::None;
    for (n, line) in out[..end].split_inclusive(|&b| b == b'\n').enumerate() {
        let (text, nl) = match line.strip_suffix(b"\n") {
            Some(t) => (t, true),
            None => (line, false),
        };
        if n == 0 {
            paint(&mut res, &c.header, b"");
            let on = msg::on_branch("");
            if let Some(b) = text.strip_prefix(on.as_bytes()) {
                paint(&mut res, &c.header, on.as_bytes());
                paint(&mut res, &c.branch, b);
            } else if let Some(split) = [msg::detached_at(""), msg::detached_from("")]
                .iter()
                .find(|p| text.starts_with(p.as_bytes()))
            {
                paint(&mut res, &c.nobranch, split.as_bytes());
                paint(&mut res, &c.branch, &text[split.len()..]);
            } else {
                paint(&mut res, &c.nobranch, text);
            }
        } else if text.is_empty() {
            match section {
                Section::Tracking | Section::Untracked | Section::Ignored => {}
                _ => paint(&mut res, &c.header, b""),
            }
        } else if let Some(entry) = text.strip_prefix(b"\t") {
            let color = match section {
                Section::Added => &c.added,
                Section::Unmerged => &c.unmerged,
                Section::Changed => &c.changed,
                Section::Untracked => &c.untracked,
                Section::Ignored => &c.ignored,
                _ => &c.header,
            };
            paint(&mut res, &c.header, b"\t");
            paint(&mut res, color, entry);
        } else {
            let heading = [
                (msg::STAGED_HEADER, Section::Added),
                (msg::UNMERGED_HEADER, Section::Unmerged),
                (msg::UNSTAGED_HEADER, Section::Changed),
                (msg::UNTRACKED_HEADER, Section::Untracked),
                (msg::IGNORED_HEADER, Section::Ignored),
            ]
            .iter()
            .find(|(h, _)| text == h.as_bytes())
            .map(|(_, s)| *s);
            if let Some(sec) = heading {
                section = sec;
            } else if text.starts_with(b"Your branch ")
                && matches!(section, Section::None | Section::Tracking)
            {
                section = Section::Tracking;
            } else if section == Section::Tracking && !text.starts_with(b"  (") && !text.starts_with(b"and have ") {
                section = Section::None;
            }
            paint(&mut res, &c.header, text);
        }
        if nl {
            res.push(b'\n');
        }
    }
    res.extend_from_slice(&out[end..]);
    res
}

impl Printer {
    pub(crate) fn path(&mut self, p: &[u8]) {
        let rel;
        let p = if self.prefix.is_empty() {
            p
        } else {
            rel = relative_to(p, &self.prefix);
            &rel[..]
        };
        if self.nul {
            self.out.extend_from_slice(p);
        } else {
            let start = self.out.len();
            write_quoted(&mut self.out, p, self.quote_high);
            if self.out.get(start) != Some(&b'"') && self.space_quote && p.contains(&b' ') {
                self.out.insert(start, b'"');
                self.out.push(b'"');
            }
        }
    }
    pub(crate) fn end(&mut self) {
        self.out.push(if self.nul { 0 } else { b'\n' });
    }
    pub(crate) fn text(&mut self, s: &str) {
        // Branch names that are not UTF-8 are printed as their bytes.
        self.out.extend_from_slice(&ferabido_bstr::to_bytes(s));
    }
}

pub(crate) use ferabido_porcelain::status::upstream::Tracking;

/// The branch header data.
pub(crate) struct BranchInfo {
    pub(crate) head: Option<ObjectId>,
    pub(crate) branch: Option<String>,
    /// Upstream short name and how the branch relates to it.
    pub(crate) upstream: Option<(String, Tracking)>,
    /// The comparisons of the long format (`status.compareBranches`).
    pub(crate) compare: Vec<crate::compare_branches::Item>,
}

pub(crate) fn branch_info(repo: &mut Repo, revs: &Revs, count: bool) -> Result<BranchInfo, Die> {
    let head = repo.resolve("HEAD");
    let target = repo.refs.head_target();
    let branch = target
        .as_deref()
        .map(|t| t.strip_prefix("refs/heads/").unwrap_or(t).to_string());
    let mut upstream = None;
    let mut upstream_full = None;
    if let Some(b) = &branch {
        let found = revs
            .with_resolver(|r| {
                ferabido_porcelain::status::upstream::upstream(r, |n| repo.refs.resolve(n), b, head, count)
            })
            .map_err(crate::repo_objects::die)?;
        if let Some(up) = found {
            upstream = Some((up.short, up.tracking));
            upstream_full = Some(up.full);
        }
    }
    let compare = match &branch {
        Some(b) => crate::compare_branches::plan(repo, b, head, upstream_full.as_deref(), count),
        None => Vec::new(),
    };
    Ok(BranchInfo {
        head,
        branch,
        upstream,
        compare,
    })
}

/// "HEAD detached at/from <name>": the target of the last checkout in the
/// HEAD reflog. `None` when there is no such entry.
fn detached_from(repo: &Repo, revs: &Revs, head: ObjectId) -> Option<(String, bool)> {
    revs.with_resolver(|r| {
        let log = r.repo().refs.reflog("HEAD").ok()??;
        let entry = log.iter().rev().find_map(|e| {
            let rest = e.message.strip_prefix("checkout: moving from ")?;
            let pos = rest.rfind(" to ")?;
            Some((e, rest[pos + 4..].to_string()))
        })?;
        let (e, target) = entry;
        let by_name = r.dwim_ref(&target).ok().filter(|d| {
            d.count > 0
                && d.full_name.starts_with("refs/")
                && d.oid
                    .and_then(|o| r.peel_to_commit(&o).ok())
                    .is_some_and(|c| c == e.new)
        });
        let _ = r.take_diagnostics();
        let name = match by_name {
            Some(d) => d
                .full_name
                .strip_prefix("refs/tags/")
                .or_else(|| d.full_name.strip_prefix("refs/remotes/"))
                .unwrap_or(&d.full_name)
                .to_string(),
            None => repo.abbrev(&e.new, repo.default_abbrev()),
        };
        Some((name, head == e.new))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Long,
    Short,
    Porcelain(u8),
}

/// No format option given (`--no-short` etc. set 0).
const F_UNSET: i32 = -1;
const F_LONG: i32 = 1;
const F_SHORT: i32 = 2;
const F_PORCELAIN: i32 = 3;

fn config_bool(repo: &Repo, key: &str) -> Result<Option<bool>, Die> {
    repo.config.bool(key).map_err(|e| Die::from_error(&e))
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    crate::keep_small_pages();
    let branch = Cell::new(-1);
    let nul = Cell::new(false);
    let format = Cell::new(F_UNSET);
    let porcelain: RefCell<Option<String>> = RefCell::new(None);
    let untracked: RefCell<Option<String>> = RefCell::new(None);
    let ignored: RefCell<Option<String>> = RefCell::new(None);
    let ahead_behind = Cell::new(-1);
    let show_stash = Cell::new(-1);
    let no_renames = Cell::new(-1);
    let find_renames: RefCell<Option<Option<String>>> = RefCell::new(None);
    let ignore_submodules: RefCell<Option<String>> = RefCell::new(None);
    let column: RefCell<Option<String>> = RefCell::new(None);
    let verbose = Cell::new(0);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::countup('v', "verbose", &verbose, msg::HELP_VERBOSE),
            Opt::set_int('s', "short", &format, msg::HELP_SHORT, F_SHORT),
            Opt::bool('b', "branch", &branch, msg::HELP_BRANCH),
            Opt::bool(None, "show-stash", &show_stash, msg::HELP_SHOW_STASH),
            Opt::bool(None, "ahead-behind", &ahead_behind, msg::HELP_AHEAD_BEHIND),
            Opt::callback(
                None,
                "porcelain",
                Some("version"),
                msg::HELP_PORCELAIN,
                |v, unset| {
                    if unset {
                        format.set(0);
                    } else {
                        format.set(F_PORCELAIN);
                        porcelain.replace(Some(v.unwrap_or("v1").to_string()));
                    }
                    Ok(())
                },
            )
            .optional(None),
            Opt::set_int(None, "long", &format, msg::HELP_LONG, F_LONG),
            Opt::flag('z', "null", &nul, msg::HELP_Z),
            Opt::string('u', "untracked-files", &untracked, "mode", msg::HELP_UNTRACKED)
                .optional(Some("all")),
            Opt::string(None, "ignored", &ignored, "mode", msg::HELP_IGNORED)
                .optional(Some("traditional")),
            Opt::string(
                None,
                "ignore-submodules",
                &ignore_submodules,
                "when",
                crate::messages::submodule::HELP_IGNORE_SUBMODULES,
            )
            .optional(Some("all")),
            Opt::callback(None, "column", Some("style"), msg::HELP_COLUMN, |v, unset| {
                *column.borrow_mut() = Some(if unset {
                    "never".to_owned()
                } else {
                    v.unwrap_or("always").to_owned()
                });
                Ok(())
            })
            .optional(None),
            Opt::bool(None, "no-renames", &no_renames, msg::HELP_NO_RENAMES),
            Opt::callback(
                'M',
                "find-renames",
                Some("n"),
                msg::HELP_FIND_RENAMES,
                |v, _| {
                    find_renames.replace(Some(v.map(str::to_string)));
                    Ok(())
                },
            )
            .optional(None)
            .noneg(),
        ],
    );
    let args = parser.parse(argv)?.args;
    drop(parser);
    let find_renames = find_renames.into_inner();

    let porcelain_version = match porcelain.borrow().as_deref() {
        None | Some("v1" | "1") => 1,
        Some("v2" | "2") => 2,
        Some(v) => return Err(Die::Fatal(msg::unsupported_porcelain(v))),
    };

    crate::memstat::mark("status: start");
    let mut repo = Repo::open(ctx, Mode::RequiredQuiet)?;
    repo.read_grafts();
    let advisor = ctx.advisor(&repo.config)?;
    // column.ui and column.status, then --column (long format only).
    let mut columns = crate::column::Mode::from_config(&repo.config, Some("status"))?;
    if let Some(c) = column.borrow().as_deref() {
        if let Err(tok) = columns.apply(c) {
            return Err(Die::Error(crate::messages::column::unsupported_option(&tok), 129));
        }
    }
    let columns = columns.active().then_some(columns);
    let format = match format.get() {
        F_PORCELAIN => Format::Porcelain(porcelain_version),
        F_SHORT => Format::Short,
        F_LONG if nul.get() => return Err(Die::Fatal(msg::LONG_AND_Z.to_owned())),
        F_LONG => Format::Long,
        F_UNSET if config_bool(&repo, "status.short")? == Some(true) => Format::Short,
        _ if nul.get() => Format::Porcelain(1),
        _ => Format::Long,
    };
    let show_branch = match branch.get() {
        // The configuration does not apply to the porcelain formats.
        -1 if matches!(format, Format::Porcelain(_)) => false,
        -1 => config_bool(&repo, "status.branch")?.unwrap_or(false),
        b => b != 0,
    };
    let show_stash = match show_stash.get() {
        -1 => config_bool(&repo, "status.showstash")?.unwrap_or(false),
        b => b != 0,
    };
    let count = match ahead_behind.get() {
        -1 if matches!(format, Format::Porcelain(_)) => true,
        -1 => config_bool(&repo, "status.aheadbehind")?.unwrap_or(true),
        b => b != 0,
    };
    let parse_mode = |m: &str| match m {
        "normal" => Some(Untracked::Normal),
        "all" => Some(Untracked::All),
        "no" => Some(Untracked::No),
        _ => None,
    };
    // The mode the configuration asks for (the untracked cache is kept for
    // it; another mode on the command line bypasses the cache).
    let config_mode = match repo.config.get("status.showuntrackedfiles") {
        None => Some(Untracked::Normal),
        Some(e) => match e.value.as_ref().map(|v| v.to_string()) {
            None => Some(Untracked::Normal),
            Some(m) => parse_mode(&m).or_else(|| {
                ferabido_config::value::parse_bool(Some(m.as_bytes()))
                    .map(|b| if b { Untracked::Normal } else { Untracked::No })
            }),
        },
    };
    let mode = match untracked.borrow().as_deref() {
        Some(m) => parse_mode(m)
            .or_else(|| {
                ferabido_config::value::parse_bool(Some(m.as_bytes()))
                    .map(|b| if b { Untracked::Normal } else { Untracked::No })
            })
            .ok_or_else(|| Die::Fatal(msg::invalid_untracked(m)))?,
        None => match repo.config.get("status.showuntrackedfiles") {
            None => Untracked::Normal,
            Some(e) => {
                let v = e.value.as_ref().map(|v| v.to_string());
                let parsed = match v.as_deref() {
                    Some(m) => parse_mode(m).or_else(|| {
                        ferabido_config::value::parse_bool(Some(m.as_bytes()))
                            .map(|b| if b { Untracked::Normal } else { Untracked::No })
                    }),
                    None => Some(Untracked::Normal),
                };
                match parsed {
                    Some(m) => m,
                    None => {
                        crate::messages::print_error(&msg::invalid_untracked(
                            v.as_deref().unwrap_or_default(),
                        ));
                        return Err(Die::Fatal(crate::revisions::unable_to_parse(
                            "status.showuntrackedfiles",
                            e,
                        )));
                    }
                }
            }
        },
    };

    crate::memstat::mark("status: config done");
    let work_tree = repo.work_tree()?;
    let revs = Revs::from_config(ctx, &repo.setup, repo.config.clone())?;
    crate::memstat::mark("status: revs ready");
    let info = branch_info(&mut repo, &revs, count)?;
    crate::memstat::mark("status: branch info");
    let mut base_tree = ObjectId::empty_tree(repo.hash);
    if let Some(h) = info.head {
        base_tree = repo
            .peel_to(h, ObjectKind::Tree)
            .ok_or_else(|| Die::Fatal(crate::messages::ls_tree::NOT_A_TREE.to_string()))?;
    }
    crate::memstat::mark("status: base tree");
    let root = work_tree.as_os_str().as_encoded_bytes().to_vec();
    let opts = ParseOptions {
        prefix: repo.prefix(),
        root: Some(root),
        globals: repository::pathspec_globals(ctx),
        implicit_base: ferabido_pathspec::ImplicitBase::Top,
        ..Default::default()
    };
    let pathspec = Pathspec::parse(&args, &opts).map_err(|e| Die::from_error(&e))?;
    let pathspec = crate::diff::without_index_gitlink_slashes(&repo, pathspec);
    let attr_tree = crate::attributes::PathspecAttrs::prepare(ctx, &mut repo, &pathspec)?;
    let stash_count = if show_stash { stash_entries(&mut repo) } else { 0 };
    let repo = repo;
    // The refreshed index is written back under this lock; quietly
    // skipped when the index is locked or cannot be written.
    let lock = if !ctx.no_optional_locks && std::env::var("GIT_OPTIONAL_LOCKS").as_deref() != Ok("0") {
        let index_path = repo.setup.cwd.join(repo.index_path());
        index_path
            .exists()
            .then(|| ferabido_fs::LockFile::acquire(&index_path, &repo.index_lock_options()).ok())
            .flatten()
    } else {
        None
    };
    crate::memstat::mark("status: before index");
    let (mut index, index_mtime) = repo.read_index_sparse()?;
    // Sparse directory entries stay when they hold what HEAD has there:
    // nothing below them is staged, and their files are not in the work
    // tree.
    if verbose.get() > 0 || info.head.is_none() {
        crate::sparse_index::expand(&repo, &mut index)?;
    } else {
        crate::sparse_index::expand_unless_same(&repo, &mut index, Some(base_tree))?;
    }
    crate::memstat::mark("status: index read");
    let checker = repo.checker(index_mtime)?;
    let ignored_mode = match ignored.borrow().as_deref() {
        None | Some("no") => Ok(IgnoredMode::No),
        Some("traditional") => Ok(IgnoredMode::Traditional),
        Some("matching") => Ok(IgnoredMode::Matching),
        Some(m) => Err(Die::Fatal(msg::invalid_ignored(m))),
    };
    // The untracked walk runs on a thread of its own while the tracked
    // files are compared (invalid options end the command later, after
    // the index is written, as before).
    let walk_mode = match ignored_mode {
        Ok(m) if mode != Untracked::No => Some(m),
        _ => None,
    };
    let excludes = match walk_mode {
        Some(_) => Some(untracked_excludes(&repo, &index)?),
        None => None,
    };
    // The untracked cache serves the plain listing in the configured mode.
    crate::memstat::mark("status: excludes ready");
    let original_uc = index.untracked_cache().cloned();
    let mut cache = None;
    if walk_mode == Some(IgnoredMode::No)
        && pathspec.is_empty()
        && Some(mode) == config_mode
        && let Some(uc) = index.untracked_cache()
    {
        if uc.ident != crate::index_config::untracked_ident(&work_tree) {
            eprintln!("warning: {}", crate::messages::update_index::UNTRACKED_CACHE_DISABLED);
        } else {
            let flags = if mode == Untracked::All {
                crate::index_config::UNTRACKED_FLAGS_ALL
            } else {
                crate::index_config::UNTRACKED_FLAGS_NORMAL
            };
            let mut uc = index.take_untracked_cache().expect("checked");
            if uc.dir_flags != flags {
                uc = ferabido_index::UntrackedCache::new(repo.hash, uc.ident, flags);
            }
            cache = Some((uc, untracked_cache_files(&repo)));
        }
    }
    // With `attr:` magic the walk sees every path and the attributes
    // decide afterwards.
    let walk_pathspec = (!pathspec.is_empty() && attr_tree.is_none()).then_some(&pathspec);
    // On an unborn branch everything in the index is new.
    let unborn = info.head.is_none();
    crate::memstat::mark("status: before walk");
    let (metas, statuses, heads, walked) = std::thread::scope(|s| {
        let index = &index;
        let work_tree = &work_tree;
        let fold_names = repo.ignore_case();
        let walker = walk_mode.zip(excludes).map(|(ignored, mut excludes)| {
            let cache = cache.take();
            s.spawn(move || {
                let started = std::time::Instant::now();
                let (lists, cache) = match cache {
                    Some((mut uc, files)) => {
                        let names = fold_names.then(|| ferabido_index::NameHash::new(index));
                        let mut w = crate::untracked_cache::CachedWalk {
                            root: work_tree,
                            index,
                            names: names.as_ref(),
                            excludes: &mut excludes,
                            all: mode == Untracked::All,
                            stats: Default::default(),
                            out: Vec::new(),
                        };
                        w.run(&mut uc, &files);
                        let stats = w.stats;
                        ((w.out, Vec::new()), Some((uc, stats)))
                    }
                    None => (
                        walk_untracked(work_tree, index, excludes, walk_pathspec, mode, ignored),
                        None,
                    ),
                };
                (lists, started.elapsed().as_secs_f64(), cache)
            })
        });
        let threads = preload_threads(&repo);
        let (metas, heads) = if !unborn && reads_many_trees(index, &base_tree) {
            // The comparison with `HEAD` has trees to read: it runs while
            // the files are examined, not after.
            let preloader = checker.preloader();
            let stats = s.spawn(move || preloader.run_checked(index.entries(), threads));
            let heads = head_changes(&repo, &base_tree, index);
            let metas = match stats.join() {
                Ok(metas) => metas,
                Err(panic) => std::panic::resume_unwind(panic),
            };
            (metas, heads)
        } else {
            let metas = checker.preload_checked(index.entries(), threads);
            let heads = if unborn {
                Ok(Vec::new())
            } else {
                head_changes(&repo, &base_tree, index)
            };
            (metas, heads)
        };
        let (metas, clean) = metas;
        let statuses = compare_worktree(index, &checker, &metas, &clean);
        let walked = walker.map(|h| match h.join() {
            Ok(r) => r,
            Err(panic) => std::panic::resume_unwind(panic),
        });
        (metas, statuses, heads, walked)
    });
    crate::memstat::mark("status: walked");
    // Like git, status refreshes the stat data of the index and writes it
    // back when that changed something or when entries are racily clean.
    let (walked, cached) = match walked {
        Some((lists, secs, cached)) => (Some((lists, secs)), cached),
        None => (None, None),
    };
    if walk_mode.is_some() {
        trace_read_directory(cached.as_ref().map(|c| c.1));
    }
    let mut uc_changed = repo.untracked_toggled.get();
    if let Some((uc, _)) = cached {
        uc_changed = original_uc.as_ref() != Some(&uc)
            || std::env::var_os("GIT_FORCE_UNTRACKED_CACHE").is_some();
        index.set_untracked_cache(Some(uc));
    }
    for &pos in &statuses.refresh {
        if let (Some(meta), Some(entry)) = (metas[pos].as_ref(), index.entry_mut(pos)) {
            checker.refresh_stat(entry, meta);
            // New stat data would make the monitor vouch for the entry;
            // not for one it has just reported.
            if checker.options().fsmonitor && repo.fsmonitor_reported.borrow().contains(entry.path()) {
                entry.set_fsmonitor_valid(false);
            }
        }
    }
    // A file system monitor need not look at clean files again. A file it
    // reported during this command, even when found unchanged, is vouched
    // for by the next command only.
    let mut fsm_changed = repo.fsmonitor_changed.get();
    if checker.options().fsmonitor {
        let reported = repo.fsmonitor_reported.borrow();
        for (pos, st) in statuses.status.iter().enumerate() {
            if matches!(st, Some(Status::Unchanged | Status::StatOnly)) {
                if let Some(e) = index.entry_mut(pos) {
                    if !e.fsmonitor_valid()
                        && !e.flags.skip_worktree
                        && !e.flags.assume_valid
                        && !reported.contains(e.path())
                    {
                        e.set_fsmonitor_valid(true);
                        fsm_changed = true;
                    }
                }
            }
        }
    }
    if let Some(lock) = lock {
        let racy = index.entries().iter().any(|e| checker.is_racy(e));
        if racy {
            if let Some(reference) = index_mtime {
                let _ = ferabido_worktree::stat::smudge_racy_entries(&mut index, reference, &checker);
            }
        }
        let converted = repo.sparse_converted.get();
        let split_toggled = repo.split_toggled.get();
        if racy
            || !statuses.refresh.is_empty()
            || uc_changed
            || fsm_changed
            || converted
            || split_toggled
        {
            let _ = crate::switch_branch::write_index(&repo, &index, lock);
        }
    }
    crate::memstat::mark("status: index written");
    let index = index;
    let mut heads = heads?;
    heads.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let attrs = attr_tree.map(|t| RefCell::new(crate::attributes::PathspecAttrs::new(&repo, &index, t)));
    let ignore_cli = ignore_submodules
        .borrow()
        .as_deref()
        .map(crate::submodules::parse_ignore_arg)
        .transpose()?;
    let rules = if index.entries().iter().any(|e| e.mode.is_gitlink()) {
        Some(crate::submodules::IgnoreRules::load(
            &repo,
            Some(&index),
            ignore_cli,
            true,
            // `-uno` leaves out untracked files in submodules too, unless
            // an `ignore` setting asks for them.
            if mode == Untracked::No {
                ferabido_submodule::Ignore::Untracked
            } else {
                ferabido_submodule::Ignore::None
            },
        )?)
    } else {
        None
    };
    let sub_ctx = rules.as_ref().map(|rules| SubContext {
        rules,
        untracked: true,
    });
    // Only paths with something to show get a `Change`: those that differ
    // from HEAD, conflicts, intent-to-add entries, submodules and files
    // changed in the work tree.
    let file_mode = trust_file_mode(&repo);
    let mut changes = ferabido_porcelain::status::assemble(
        &index,
        &heads,
        unborn,
        |pos, e| metas[pos].as_ref().map(|meta| wt_mode_with(file_mode, meta, e.mode.0)),
        |pos, e, wt| {
            let meta = metas[pos].as_ref();
            let status = statuses.status[pos].unwrap_or(Status::Modified);
            if meta.is_none() && checker.fsmonitor_valid(e) && !e.flags.intent_to_add {
                // Not examined: the file system monitor saw no change.
                wt.wt_mode = Some(e.mode.0);
                Ok(())
            } else {
                check_worktree_with(&repo, &work_tree, e, wt, sub_ctx.as_ref(), meta, file_mode, || {
                    Ok(status)
                })
            }
        },
    )?;

    // `--ignore-submodules=all` also hides staged submodule changes.
    if ignore_cli == Some(ferabido_submodule::Ignore::All) {
        for c in changes.values_mut() {
            if let (Some((0o160000, _)), Some((0o160000, id, _))) = (c.head, c.index) {
                c.head = Some((0o160000, id));
            }
        }
    }
    let core = rename_options(&repo, no_renames.get(), find_renames.as_ref())?;
    staged_renames(&repo, &mut changes, &core);
    worktree_renames(&repo, &work_tree, &mut changes, &core)?;

    let wanted = |p: &[u8]| {
        pathspec.is_empty()
            || match &attrs {
                Some(a) => pathspec
                    .match_path_with(p, None, &mut |p, s| a.borrow_mut().check(p, s))
                    .is_some(),
                None => pathspec.match_path(p).is_some(),
            }
    };

    let ignored_mode = ignored_mode?;
    if ignored_mode == IgnoredMode::Matching && mode == Untracked::No {
        return Err(Die::Fatal(msg::IGNORED_UNTRACKED_COMBINATION.to_string()));
    }
    let ((mut untracked_paths, mut ignored_paths), walk_seconds) =
        walked.unwrap_or_else(|| ((Vec::new(), Vec::new()), 0.0));
    if attrs.is_some() {
        untracked_paths.retain(|p| wanted(p));
        ignored_paths.retain(|p| wanted(p));
    }
    // advice.statusUoption: looking for untracked files took long
    // (GIT_TEST_UF_DELAY_WARNING pretends 3.25 seconds).
    let seconds = if std::env::var_os("GIT_TEST_UF_DELAY_WARNING").is_some() {
        3.25
    } else {
        walk_seconds
    };
    let uf_delay = (format == Format::Long
        && mode != Untracked::No
        && seconds > 2.0
        && advisor.enabled(Advice::StatusUoption).map_err(Die::Fatal)?)
    .then(|| {
        let cached = config_bool(&repo, "core.untrackedcache").ok().flatten() == Some(true)
            && config_bool(&repo, "core.fsmonitor").ok().flatten() == Some(true);
        msg::untracked_delay(seconds, cached)
    });

    let relative = !matches!(format, Format::Porcelain(_))
        && !nul.get()
        && config_bool(&repo, "status.relativepaths")?.unwrap_or(true);
    let mut p = Printer {
        nul: nul.get(),
        quote_high: repo.quote_path(),
        space_quote: format != Format::Long && format != Format::Porcelain(2),
        prefix: if relative { repo.prefix() } else { Vec::new() },
        out: Vec::new(),
        colors: match format {
            Format::Long | Format::Short => StatusColors::load(&repo.config)?,
            Format::Porcelain(_) => None,
        },
    };
    let zero = ObjectId::null(repo.hash);
    let entries: Vec<(&Vec<u8>, &Change)> = changes.iter().filter(|(p, _)| wanted(p)).collect();
    match format {
        Format::Long => {
            let detached = match (&info.branch, info.head) {
                (None, Some(h)) => Some(detached_from(&repo, &revs, h)),
                _ => None,
            };
            let ctx = LongContext {
                info: &info,
                detached,
                hints: advisor
                    .enabled(Advice::StatusHints)
                    .map_err(Die::Fatal)?,
                merging: ferabido_porcelain::status::operation::merging(&repo.setup.git_dir),
                sequencing: crate::wt_status::sequencing(&repo),
                rebasing: crate::wt_status::rebasing(&repo),
                am: crate::wt_status::am_session(&repo),
                bisecting: crate::wt_status::bisecting(&repo),
                mode,
                columns,
                uf_delay,
                summary: submodule_summary(&repo, &entries, rules.as_ref()),
                sparse_percent: sparse_percent(&repo, &index),
            };
            let mut summary = long(&mut p, &ctx, &entries, &untracked_paths, &ignored_paths);
            if let Some(c) = &p.colors {
                let end = summary.unwrap_or(p.out.len());
                let colored = colorize_long(&p.out, end, c);
                let grown = colored.len() - p.out.len();
                p.out = colored;
                summary = summary.map(|s| s + grown);
            }
            let old_len = p.out.len();
            if config_bool(&repo, "status.displaycommentprefix")? == Some(true) {
                // Every line but the summary as a comment, like the commit
                // template.
                let cm = crate::comment::comment(&repo.config)?.or_hash();
                let end = summary.unwrap_or(p.out.len());
                let mut out = Vec::with_capacity(p.out.len() * 2);
                for line in p.out[..end].split_inclusive(|&b| b == b'\n') {
                    out.extend_from_slice(&cm);
                    if !matches!(line.first(), Some(b'\n' | b'\t') | None) {
                        out.push(b' ');
                    }
                    out.extend_from_slice(line);
                }
                out.extend_from_slice(&p.out[end..]);
                p.out = out;
            }
            // -v: the diffs go before the summary line.
            let tail = summary.map_or(0, |s| old_len - s);
            if verbose.get() > 0 {
                let diff =
                    super::commit::verbose::status_diff(&repo, &base_tree, &index, verbose.get())?;
                let at = p.out.len() - tail;
                p.out.splice(at..at, diff);
            }
            if stash_count > 0 {
                p.text(&msg::stash_count(stash_count));
                p.text("\n");
            }
        }
        Format::Short | Format::Porcelain(1) => {
            if show_branch {
                header(&mut p, 1, &info);
            }
            short(
                &mut p,
                &entries,
                &untracked_paths,
                &ignored_paths,
                format == Format::Short,
            );
        }
        Format::Porcelain(_) => {
            if show_branch {
                header(&mut p, 2, &info);
            }
            if stash_count > 0 {
                p.text(&format!("# stash {stash_count}"));
                p.end();
            }
            porcelain_v2(&mut p, &entries, &untracked_paths, &ignored_paths, zero);
        }
    }
    let mut o = ferabido_fs::stdio::stdout().lock();
    let _ = o.write_all(&p.out);
    let _ = o.flush();
    Ok(0)
}

/// The number of entries of the stash (its reflog).
fn stash_entries(repo: &mut Repo) -> usize {
    if repo.resolve("refs/stash").is_none() {
        return 0;
    }
    // The log file, or in a reftable repository the log in the stack.
    let logs = ferabido_refs::reflog::FilesReflog::new(
        repo.setup.git_dir.clone(),
        repo.setup.common_dir.clone(),
        repo.hash,
    );
    match logs.read("refs/stash") {
        Ok(Some(entries)) => entries.len(),
        _ => 0,
    }
}

/// How many threads look at the work tree files: `core.preloadIndex`
/// (default on) spreads the `lstat` calls over up to 20 threads.
pub(crate) fn preload_threads(repo: &Repo) -> usize {
    if config_bool(repo, "core.preloadindex").ok().flatten() == Some(false) {
        return 1;
    }
    std::thread::available_parallelism().map_or(1, |n| n.get().min(20))
}

/// The work tree state of the index entries (see [`compare_worktree`]).
struct WorktreeStatus {
    /// By index position: the state of each stage-0 entry that is not a
    /// submodule or intent-to-add (`None` for the others).
    status: Vec<Option<Status>>,
    /// The positions of the entries that get new stat data: files found
    /// unchanged in content.
    refresh: Vec<usize>,
}

/// Compares the stage-0 entries of `index` with their work tree files
/// (`metas`, the `lstat` data by index position; `clean`, the entries
/// the stat threads found certainly unchanged). A file that cannot be
/// read counts as modified.
fn compare_worktree(
    index: &ferabido_index::Index,
    checker: &Checker,
    metas: &[Option<FileStat>],
    clean: &[bool],
) -> WorktreeStatus {
    let mut out = WorktreeStatus {
        status: vec![None; index.len()],
        refresh: Vec::new(),
    };
    for (pos, ((e, meta), &clean)) in index.entries().iter().zip(metas).zip(clean).enumerate() {
        if e.stage().is_conflict() || e.flags.intent_to_add || e.mode.is_gitlink() {
            continue;
        }
        // The stat threads found the file unchanged (what `check_stat`
        // would say, without looking at every entry again here).
        let status = if clean
            || e.flags.skip_worktree
            || e.flags.assume_valid
            || checker.fsmonitor_valid(e)
        {
            Status::Unchanged
        } else {
            match meta {
                Some(meta) => checker.check_stat(e, meta).unwrap_or(Status::Modified),
                None => Status::Deleted,
            }
        };
        if status == Status::StatOnly {
            out.refresh.push(pos);
        }
        out.status[pos] = Some(status);
    }
    out
}

/// The paths whose `HEAD` entry and index entry differ (see
/// [`ferabido_porcelain::status::head_changes`]).
/// Whether [`head_changes`] has many trees of `HEAD` (`tree`) to read: the
/// cache tree of the index does not vouch for that many directories
/// (staged changes all over the tree), or it knows nothing about a large
/// index. A few trees are read faster than a thread starts.
fn reads_many_trees(index: &ferabido_index::Index, tree: &ObjectId) -> bool {
    /// Directories to read from which on a thread of its own pays off.
    const MANY: usize = 64;
    /// Without a cache tree: index entries that stand for that many.
    const MANY_ENTRIES: usize = 2048;
    fn invalid(node: &ferabido_index::TreeNode, left: &mut usize) {
        if *left == 0 {
            return;
        }
        if !node.is_valid() {
            *left -= 1;
        }
        for child in &node.children {
            invalid(child, left);
        }
    }
    let unknown = || index.entries().len() >= MANY_ENTRIES;
    match index.cache_tree().map(|cache| &cache.root) {
        Some(root) if root.id() == Some(tree) => false,
        // Nothing is recorded below a root that was never written.
        Some(root) if !root.is_valid() && root.children.is_empty() => unknown(),
        Some(root) => {
            let mut left = MANY;
            invalid(root, &mut left);
            left == 0
        }
        None => unknown(),
    }
}

fn head_changes(
    repo: &Repo,
    tree: &ObjectId,
    index: &ferabido_index::Index,
) -> Result<Vec<(Vec<u8>, HeadEntry)>, Die> {
    use ferabido_porcelain::status::{UnreadableTree, head_changes, head_changes_flat};
    let unreadable = |UnreadableTree(id): UnreadableTree| {
        Die::Fatal(crate::messages::ls_tree::could_not_read(&id.to_hex()))
    };
    let mut read = |id: &ObjectId| repo.read_tree_data(id);
    if let Some(out) = head_changes(repo.hash, &mut read, tree, index).map_err(unreadable)? {
        return Ok(out);
    }
    // A tree with duplicate names: like a map from path to entry, the
    // last entry for a path counts.
    let expanded;
    let index = if index.is_sparse() {
        let mut copy = index.clone();
        crate::sparse_index::expand(repo, &mut copy)?;
        expanded = copy;
        &expanded
    } else {
        index
    };
    head_changes_flat(repo.hash, &mut read, tree, index).map_err(unreadable)
}

/// Rename detection for the staged changes: `--no-renames`,
/// `-M[<n>]`, `status.renames` (else `diff.renames`, default on) and
/// `status.renameLimit` (else `diff.renameLimit`).
pub(crate) fn rename_options(
    repo: &Repo,
    no_renames: i32,
    find: Option<&Option<String>>,
) -> Result<ferabido_diff::diffcore::Options, Die> {
    let no_renames = match no_renames {
        1 => Some(true),
        0 => Some(false),
        _ => None,
    };
    ferabido_porcelain::status::renames::options(&repo.config, no_renames, find.map(Option::as_deref))
        .map_err(crate::repo_objects::die)
}

/// The content of blob `id`, empty when it cannot be read.
fn blob_data(repo: &Repo, id: &ObjectId) -> Vec<u8> {
    match repo.read_object(id) {
        Some(Object::Blob(b)) => b.data,
        _ => Vec::new(),
    }
}

/// Find staged renames and copies (HEAD against the index).
pub(crate) fn staged_renames(
    repo: &Repo,
    changes: &mut BTreeMap<Vec<u8>, Change>,
    core: &ferabido_diff::diffcore::Options,
) {
    ferabido_porcelain::status::renames::staged(changes, core, |id| blob_data(repo, id));
}

/// Find work tree renames: a file deleted from the work tree whose
/// content reappears at an intent-to-add path (index against the work
/// tree). The source then shows no work tree change; the new path shows
/// `R`.
fn worktree_renames(
    repo: &Repo,
    work_tree: &Path,
    changes: &mut BTreeMap<Vec<u8>, Change>,
    core: &ferabido_diff::diffcore::Options,
) -> Result<(), Die> {
    // The blob form of the work tree files.
    let mut conv = None;
    let read = |path: &[u8], mode: u32| -> Result<Option<(ObjectId, Vec<u8>)>, Die> {
        if conv.is_none() {
            let c = repo.converter()?;
            let opts = ferabido_convert::Options::inspect(c.config());
            conv = Some((c, opts));
        }
        let (conv, opts) = conv.as_ref().expect("set above");
        let file = crate::diff::collect::os_path(work_tree, path);
        let data = if type_bits(mode) == 0o120000 {
            match ferabido_fs::read_link_bytes(&file) {
                Ok(t) => t,
                Err(_) => return Ok(None),
            }
        } else {
            match std::fs::read(&file) {
                Ok(d) => conv.to_git(path, d, *opts)?,
                Err(_) => return Ok(None),
            }
        };
        let oid = ferabido_hash::hash_object(repo.hash, "blob", &data)
            .map_err(|e| Die::from_error(&e))?;
        Ok(Some((oid, data)))
    };
    ferabido_porcelain::status::renames::worktree(changes, core, |id| blob_data(repo, id), read)
}

/// Short format and porcelain v1: `XY <path>`.
fn short(
    p: &mut Printer,
    entries: &[(&Vec<u8>, &Change)],
    untracked: &[Vec<u8>],
    ignored: &[Vec<u8>],
    is_short: bool,
) {
    let colors = p.colors.clone();
    let paint_to = |p: &mut Printer, color: fn(&StatusColors) -> &String, text: &[u8]| match &colors {
        Some(c) => paint(&mut p.out, color(c), text),
        None => p.out.extend_from_slice(text),
    };
    for (path, c) in entries {
        if let Some(code) = conflict_code(c) {
            paint_to(p, |c| &c.unmerged, code.as_bytes());
            p.text(" ");
            p.path(path);
            p.end();
            continue;
        }
        let x = index_letter(c);
        let mut y = if c.wt == 0 { b' ' } else { c.wt };
        if x == b' ' && y == b' ' {
            continue;
        }
        // The short format tells what changed in a submodule.
        if let (true, b'M', Some(st)) = (is_short, y, &c.sub) {
            if !st.new_commits {
                y = if st.modified { b'm' } else { b'?' };
            }
        }
        if x == b' ' {
            p.out.push(x);
        } else {
            paint_to(p, |c| &c.added, &[x]);
        }
        if y == b' ' {
            p.out.push(y);
        } else {
            paint_to(p, |c| &c.changed, &[y]);
        }
        p.out.push(b' ');
        let old = c.rename.as_ref().map(|r| &r.0).or(c.wt_rename.as_ref().map(|r| &r.from));
        match old {
            Some(old) if p.nul => {
                p.path(path);
                p.end();
                p.path(old);
            }
            Some(old) => {
                p.path(old);
                p.text(" -> ");
                p.path(path);
            }
            None => p.path(path),
        }
        p.end();
    }
    for u in untracked {
        paint_to(p, |c| &c.untracked, b"??");
        p.text(" ");
        p.path(u);
        p.end();
    }
    for u in ignored {
        paint_to(p, |c| &c.ignored, b"!!");
        p.text(" ");
        p.path(u);
        p.end();
    }
}

fn porcelain_v2(
    p: &mut Printer,
    entries: &[(&Vec<u8>, &Change)],
    untracked: &[Vec<u8>],
    ignored: &[Vec<u8>],
    zero: ObjectId,
) {
    // Ordinary entries first, then unmerged ones (like git).
    let (unmerged, ordinary): (Vec<_>, Vec<_>) = entries
        .iter()
        .partition(|(_, c)| conflict_code(c).is_some());
    for (path, c) in ordinary.into_iter().chain(unmerged) {
        if let Some(code) = conflict_code(c) {
            let m = |s: &Option<(u32, ObjectId)>| s.map_or(0, |x| x.0);
            let h = |s: &Option<(u32, ObjectId)>| s.map_or(zero, |x| x.1);
            p.text(&format!(
                "u {code} N... {:06o} {:06o} {:06o} {:06o} {} {} {} ",
                m(&c.stages[0]),
                m(&c.stages[1]),
                m(&c.stages[2]),
                c.wt_mode.unwrap_or(0),
                h(&c.stages[0]).to_hex(),
                h(&c.stages[1]).to_hex(),
                h(&c.stages[2]).to_hex(),
            ));
            p.path(path);
            p.end();
            continue;
        }
        let x = index_letter(c);
        let y = if c.wt == 0 { b' ' } else { c.wt };
        if x == b' ' && y == b' ' {
            continue;
        }
        let xy = [
            if x == b' ' { b'.' } else { x },
            if y == b' ' { b'.' } else { y },
        ];
        let (hm, hid) = c.head.unwrap_or((0, zero));
        let (im, iid) = match c.index {
            Some((m, id, false)) => (m, id),
            _ => (0, zero),
        };
        let sub = sub_field(c, hm, im);
        if let Some(r) = &c.wt_rename {
            let ((hm, hid), (im, iid)) = (r.head, r.index);
            p.text(&format!(
                "2 {} {sub} {hm:06o} {im:06o} {:06o} {} {} R{} ",
                String::from_utf8_lossy(&xy),
                c.wt_mode.unwrap_or(0),
                hid.to_hex(),
                iid.to_hex(),
                r.score,
            ));
            p.path(path);
            if p.nul {
                p.end();
            } else {
                p.text("\t");
            }
            p.path(&r.from);
            p.end();
            continue;
        }
        if let Some((old, letter, score, hm, hid)) = &c.rename {
            p.text(&format!(
                "2 {} {sub} {hm:06o} {im:06o} {:06o} {} {} {}{score} ",
                String::from_utf8_lossy(&xy),
                c.wt_mode.unwrap_or(0),
                hid.to_hex(),
                iid.to_hex(),
                char::from(*letter),
            ));
            p.path(path);
            if p.nul {
                p.end();
            } else {
                p.text("\t");
            }
            p.path(old);
            p.end();
            continue;
        }
        p.text(&format!(
            "1 {} {sub} {hm:06o} {im:06o} {:06o} {} {} ",
            String::from_utf8_lossy(&xy),
            c.wt_mode.unwrap_or(0),
            hid.to_hex(),
            iid.to_hex(),
        ));
        p.path(path);
        p.end();
    }
    for u in untracked {
        p.text("? ");
        p.path(u);
        p.end();
    }
    for u in ignored {
        p.text("! ");
        p.path(u);
        p.end();
    }
}

/// The `<sub>` field of porcelain v2: `N...` for files, `S<c><m><u>` for
/// submodules.
fn sub_field(c: &Change, head_mode: u32, index_mode: u32) -> String {
    let gitlink = |m: u32| type_bits(m) == 0o160000;
    if !gitlink(head_mode) && !gitlink(index_mode) && !c.wt_mode.is_some_and(gitlink) {
        return "N...".to_owned();
    }
    let st = c.sub.unwrap_or_default();
    let flag = |on: bool, ch: char| if on { ch } else { '.' };
    format!(
        "S{}{}{}",
        flag(st.new_commits, 'C'),
        flag(st.modified, 'M'),
        flag(st.untracked, 'U')
    )
}

struct LongContext<'a> {
    info: &'a BranchInfo,
    /// For a detached HEAD: the checkout target and whether HEAD is still
    /// there (`None`: no checkout in the reflog).
    detached: Option<Option<(String, bool)>>,
    hints: bool,
    merging: bool,
    sequencing: Option<crate::wt_status::Sequencing>,
    rebasing: Option<crate::wt_status::Rebasing>,
    /// An `am` session: whether its current patch is empty.
    am: Option<bool>,
    bisecting: Option<Option<String>>,
    mode: Untracked,
    /// `--column` / `column.status`: untracked files in columns.
    columns: Option<crate::column::Mode>,
    /// The advice that looking for untracked files took long.
    uf_delay: Option<String>,
    /// `status.submoduleSummary`: the blocks for the staged and the
    /// unstaged submodule changes.
    summary: (Vec<u8>, Vec<u8>),
    /// In a sparse checkout: the share of index entries present in the
    /// work tree, in percent.
    sparse_percent: Option<String>,
}

fn label_of(letter: u8) -> &'static str {
    match letter {
        b'A' => msg::LABEL_NEW,
        b'D' => msg::LABEL_DELETED,
        b'T' => msg::LABEL_TYPECHANGE,
        b'R' => msg::LABEL_RENAMED,
        b'C' => msg::LABEL_COPIED,
        _ => msg::LABEL_MODIFIED,
    }
}

fn conflict_label(code: &str) -> &'static str {
    match code {
        "DD" => msg::LABEL_BOTH_DELETED,
        "AU" => msg::LABEL_ADDED_BY_US,
        "UD" => msg::LABEL_DELETED_BY_THEM,
        "UA" => msg::LABEL_ADDED_BY_THEM,
        "DU" => msg::LABEL_DELETED_BY_US,
        "AA" => msg::LABEL_BOTH_ADDED,
        _ => msg::LABEL_BOTH_MODIFIED,
    }
}

/// The long format (Documentation/git-status.adoc, "OUTPUT"). Returns
/// where the closing summary line ("nothing to commit", ...) starts.
/// `core.sparseCheckout`: the line about the sparse checkout, with 100
/// minus the share of skip-worktree entries (rounded down), or without a
/// number for a sparse index.
pub(crate) fn sparse_percent(repo: &Repo, index: &ferabido_index::Index) -> Option<String> {
    if !crate::sparse::enabled(&repo.config) || index.is_empty() {
        return None;
    }
    if crate::sparse_index::is_sparse() {
        return Some(msg::SPARSE_INDEX.to_owned());
    }
    let skipped = index.entries().iter().filter(|e| e.flags.skip_worktree).count();
    Some(msg::sparse_checkout_percent(100 - skipped * 100 / index.len()))
}

fn long(
    p: &mut Printer,
    ctx: &LongContext,
    entries: &[(&Vec<u8>, &Change)],
    untracked: &[Vec<u8>],
    ignored: &[Vec<u8>],
) -> Option<usize> {
    let info = ctx.info;
    let hint = |p: &mut Printer, text: &str| {
        if ctx.hints {
            p.text("  (");
            p.text(text);
            p.text(")\n");
        }
    };
    match (&info.branch, &ctx.detached) {
        (Some(b), _) => p.text(&msg::on_branch(b)),
        (None, _) if ctx.rebasing.is_some() => p.text(&crate::wt_status::rebasing_head_line(
            ctx.rebasing.as_ref().expect("rebasing"),
        )),
        (None, Some(Some((name, true)))) => p.text(&msg::detached_at(name)),
        (None, Some(Some((name, false)))) => p.text(&msg::detached_from(name)),
        (None, _) => p.text(msg::NOT_ON_BRANCH),
    }
    p.text("\n");
    let unborn = info.head.is_none();
    if !unborn {
        let push_shown = crate::compare_branches::has_push(&info.compare);
        for item in &info.compare {
            match item {
                crate::compare_branches::Item::Upstream => {
                    if let Some((up, state)) = &info.upstream {
                        tracking(p, up, *state, ctx.hints, push_shown);
                        p.text("\n");
                    }
                }
                crate::compare_branches::Item::PushMissing => {}
                crate::compare_branches::Item::Push(push) => {
                    for (text, advice) in crate::compare_branches::push_lines(push) {
                        if advice {
                            hint(p, &text);
                        } else {
                            p.text(&text);
                            p.text("\n");
                        }
                    }
                    p.text("\n");
                }
            }
        }
    }
    type Staged<'a> = (&'a Vec<u8>, u8, Option<&'a Vec<u8>>);
    let staged: Vec<Staged<'_>> = entries
        .iter()
        .filter(|(_, c)| conflict_code(c).is_none())
        .map(|(path, c)| (*path, index_letter(c), c.rename.as_ref().map(|r| &r.0)))
        .filter(|(_, x, _)| *x != b' ')
        .collect();
    let unmerged: Vec<(&Vec<u8>, &str)> = entries
        .iter()
        .filter_map(|(path, c)| conflict_code(c).map(|code| (*path, code)))
        .collect();
    type Changed<'a> = (&'a Vec<u8>, u8, Option<crate::submodules::WtState>, Option<&'a Vec<u8>>);
    let changed: Vec<Changed<'_>> = entries
        .iter()
        .filter(|(_, c)| conflict_code(c).is_none() && c.wt != 0 && c.wt != b' ')
        .map(|(path, c)| (*path, c.wt, c.sub, c.wt_rename.as_ref().map(|r| &r.from)))
        .collect();
    if ctx.merging {
        if unmerged.is_empty() {
            p.text(msg::ALL_CONFLICTS_FIXED);
            p.text("\n");
            hint(p, msg::HINT_CONCLUDE_MERGE);
        } else {
            p.text(msg::UNMERGED_PATHS);
            p.text("\n");
            hint(p, msg::HINT_FIX_CONFLICTS);
            hint(p, msg::HINT_MERGE_ABORT);
        }
        p.text("\n");
    }
    // A cherry-pick or revert that stopped has no unstage hints either.
    let picking = ctx
        .sequencing
        .as_ref()
        .is_some_and(|s| s.commit.is_some() && !s.revert);
    if let Some(empty) = ctx.am {
        for l in crate::wt_status::am_lines(empty, ctx.hints) {
            p.text(&l);
            p.text("\n");
        }
        p.text("\n");
    }
    if let Some(seq) = &ctx.sequencing {
        for l in crate::wt_status::sequencing_lines(seq, !unmerged.is_empty(), ctx.hints) {
            p.text(&l);
            p.text("\n");
        }
        p.text("\n");
    }
    if let Some(rb) = &ctx.rebasing {
        let split = !changed.is_empty();
        for l in crate::wt_status::rebasing_lines(rb, !unmerged.is_empty(), split, ctx.hints) {
            p.text(&l);
            p.text("\n");
        }
        p.text("\n");
    }
    if let Some(start) = &ctx.bisecting {
        for l in crate::wt_status::bisecting_lines(start, ctx.hints) {
            p.text(&l);
            p.text("\n");
        }
        p.text("\n");
    }
    if let Some(line) = &ctx.sparse_percent {
        p.text(line);
        p.text("\n\n");
    }
    if unborn {
        p.text("\n");
        p.text(msg::NO_COMMITS_YET);
        p.text("\n\n");
    }
    if !staged.is_empty() {
        p.text(msg::STAGED_HEADER);
        p.text("\n");
        if ctx.merging || picking {
            // No unstage hint while merging.
        } else if unborn {
            hint(p, msg::HINT_UNSTAGE_INITIAL);
        } else {
            hint(p, msg::HINT_UNSTAGE);
        }
        for (path, x, old) in &staged {
            p.text(&format!("\t{:<12}", label_of(*x)));
            if let Some(old) = old {
                p.path(old);
                p.text(" -> ");
            }
            p.path(path);
            p.text("\n");
        }
        p.text("\n");
    }
    if !unmerged.is_empty() {
        p.text(msg::UNMERGED_HEADER);
        p.text("\n");
        if !ctx.merging && !picking {
            hint(p, msg::HINT_UNSTAGE);
        }
        if unmerged.iter().all(|(_, c)| *c == "UU" || *c == "AA") {
            hint(p, msg::HINT_MARK_RESOLUTION);
        } else if unmerged.iter().all(|(_, c)| *c == "DD") {
            hint(p, msg::HINT_MARK_RESOLUTION_RM_ONLY);
        } else {
            hint(p, msg::HINT_MARK_RESOLUTION_RM);
        }
        for (path, code) in &unmerged {
            p.text(&format!("\t{:<17}", conflict_label(code)));
            p.path(path);
            p.text("\n");
        }
        p.text("\n");
    }
    if !changed.is_empty() {
        p.text(msg::UNSTAGED_HEADER);
        p.text("\n");
        if changed.iter().any(|(_, y, ..)| *y == b'D') {
            hint(p, msg::HINT_ADD_RM);
        } else {
            hint(p, msg::HINT_ADD);
        }
        hint(p, msg::HINT_RESTORE);
        if changed.iter().any(|(_, _, s, _)| s.is_some_and(|s| s.dirty())) {
            hint(p, crate::messages::submodule::HINT_SUBMODULE_CONTENT);
        }
        for (path, y, sub, old) in &changed {
            p.text(&format!("\t{:<12}", label_of(*y)));
            if let Some(old) = old {
                p.path(old);
                p.text(" -> ");
            }
            p.path(path);
            if let (b'M', Some(st)) = (*y, sub) {
                use crate::messages::submodule as sm;
                let parts: Vec<&str> = [
                    (st.new_commits, sm::NEW_COMMITS),
                    (st.modified, sm::MODIFIED_CONTENT),
                    (st.untracked, sm::UNTRACKED_CONTENT),
                ]
                .iter()
                .filter(|(on, _)| *on)
                .map(|(_, t)| *t)
                .collect();
                if !parts.is_empty() {
                    p.text(&format!(" ({})", parts.join(", ")));
                }
            }
            p.text("\n");
        }
        p.text("\n");
    }
    for (header, text) in [
        (msg::SUBMODULE_SUMMARY_STAGED, &ctx.summary.0),
        (msg::SUBMODULE_SUMMARY_UNSTAGED, &ctx.summary.1),
    ] {
        if !text.is_empty() {
            p.text(header);
            p.text("\n\n");
            p.out.extend_from_slice(text);
        }
    }
    if !untracked.is_empty() {
        p.text(msg::UNTRACKED_HEADER);
        p.text("\n");
        hint(p, msg::HINT_INCLUDE);
        match ctx.columns {
            Some(mode) => {
                // The quoted paths as cells, laid out after a tab.
                let mut cells = Vec::new();
                for u in untracked {
                    let at = p.out.len();
                    p.path(u);
                    cells.push(String::from_utf8_lossy(&p.out[at..]).into_owned());
                    p.out.truncate(at);
                }
                let mut opts = crate::column::Options::new(mode);
                opts.indent = "\t".into();
                p.text(&crate::column::format(&cells, &opts));
            }
            None => {
                for u in untracked {
                    p.text("\t");
                    p.path(u);
                    p.text("\n");
                }
            }
        }
        p.text("\n");
    }
    if let Some(text) = &ctx.uf_delay {
        p.text("\n");
        p.text(text);
        p.text("\n\n");
    }
    if !ignored.is_empty() {
        p.text(msg::IGNORED_HEADER);
        p.text("\n");
        hint(p, msg::HINT_INCLUDE_IGNORED);
        for u in ignored {
            p.text("\t");
            p.path(u);
            p.text("\n");
        }
        p.text("\n");
    }
    let (text, hint_text) = if !staged.is_empty() {
        if ctx.mode != Untracked::No {
            return None;
        }
        msg::UNTRACKED_NOT_LISTED
    } else if !changed.is_empty() || !unmerged.is_empty() {
        msg::NOTHING_ADDED
    } else if !untracked.is_empty() {
        msg::UNTRACKED_ONLY
    } else if unborn {
        msg::NOTHING_INITIAL
    } else if ctx.mode == Untracked::No {
        msg::NOTHING_NO_UNTRACKED
    } else {
        msg::NOTHING_CLEAN
    };
    let at = p.out.len();
    p.text(text);
    if ctx.hints {
        p.text(hint_text);
    }
    p.text("\n");
    Some(at)
}

/// The submodule summary of the long format (`status.submoduleSummary`):
/// staged gitlink changes, then submodules whose `HEAD` moved; nothing for
/// submodules with `ignore=all`.
fn submodule_summary(
    repo: &Repo,
    entries: &[(&Vec<u8>, &Change)],
    rules: Option<&crate::submodules::IgnoreRules>,
) -> (Vec<u8>, Vec<u8>) {
    let (mut staged, mut unstaged) = (Vec::new(), Vec::new());
    let (Some(limit), Some(rules)) = (crate::submodules::summary_limit(&repo.config), rules) else {
        return (staged, unstaged);
    };
    let gitlink = |mode: u32| mode == 0o160000;
    for (path, c) in entries {
        if rules.for_path(path) == ferabido_submodule::Ignore::All || conflict_code(c).is_some() {
            continue;
        }
        let head = c.head.filter(|(m, _)| gitlink(*m)).map(|(_, id)| id);
        let index = c.index.filter(|(m, ..)| gitlink(*m)).map(|(_, id, _)| id);
        if (head.is_some() || index.is_some()) && head != index {
            crate::submodules::status_summary(&mut staged, repo, path, head, index, limit);
        }
        if let (Some(i), Some(h)) = (index, c.sub.and_then(|s| s.head)) {
            if i != h {
                crate::submodules::status_summary(&mut unstaged, repo, path, Some(i), Some(h), limit);
            }
        }
    }
    (staged, unstaged)
}

/// The upstream lines of the long format.
/// With `push_shown`, the advice about pushing and `--ahead-behind` goes
/// with the push comparison instead.
fn tracking(p: &mut Printer, up: &str, state: Tracking, hints: bool, push_shown: bool) {
    let hint = |p: &mut Printer, text: &str| {
        if hints {
            p.text("  (");
            p.text(text);
            p.text(")\n");
        }
    };
    let line = |p: &mut Printer, text: &str| {
        p.text(text);
        p.text("\n");
    };
    match state {
        Tracking::Gone => {
            line(p, &msg::upstream_gone(up));
            hint(p, msg::HINT_UNSET_UPSTREAM);
        }
        Tracking::Counts(0, 0) => {
            line(p, &msg::up_to_date(up));
        }
        Tracking::Counts(a, 0) => {
            line(p, &msg::ahead(up, a));
            if !push_shown {
                hint(p, msg::HINT_PUSH);
            }
        }
        Tracking::Counts(0, b) => {
            line(p, &msg::behind(up, b));
            hint(p, msg::HINT_PULL_FF);
        }
        Tracking::Counts(a, b) => {
            line(p, &msg::diverged(up, a, b));
            hint(p, msg::HINT_PULL_MERGE);
        }
        Tracking::Different => {
            line(p, &msg::different(up));
            if !push_shown {
                hint(p, msg::HINT_AHEAD_BEHIND);
            }
        }
    }
}

/// The work tree side of the stage-0 entry `e`. Submodules are inspected
/// with `subs` (their `ignore` setting, untracked files); without it only
/// a different `HEAD` counts. `file_mode` is [`trust_file_mode`].
pub(crate) fn check_worktree(
    repo: &Repo,
    checker: &Checker,
    work_tree: &Path,
    e: &Entry,
    c: &mut Change,
    subs: Option<&SubContext<'_>>,
    file_mode: bool,
) -> Result<(), Die> {
    let meta = checker.lstat(e.path()).ok().flatten();
    let meta = meta.as_ref().map(FileStat::from_metadata);
    check_worktree_with(repo, work_tree, e, c, subs, meta.as_ref(), file_mode, || checker.check(e))
}

/// [`check_worktree`] with the `lstat` data `meta` of the file and its
/// state (`status`, asked for regular files only); `file_mode` is
/// `core.fileMode` ([`trust_file_mode`], looked up once per command).
#[allow(clippy::too_many_arguments)]
fn check_worktree_with(
    repo: &Repo,
    work_tree: &Path,
    e: &Entry,
    c: &mut Change,
    subs: Option<&SubContext<'_>>,
    meta: Option<&FileStat>,
    file_mode: bool,
    status: impl FnOnce() -> std::io::Result<Status>,
) -> Result<(), Die> {
    // Outside a sparse checkout the file is missing on purpose: it counts
    // as unchanged.
    if e.flags.skip_worktree && e.stage() == ferabido_index::Stage::MERGED {
        c.wt_mode = Some(e.mode.0);
        return Ok(());
    }
    let Some(meta) = meta else {
        c.wt = b'D';
        c.wt_mode = None;
        return Ok(());
    };
    c.wt_mode = Some(wt_mode_with(file_mode, meta, e.mode.0));
    if e.flags.intent_to_add {
        c.wt = b'A';
        return Ok(());
    }
    if e.mode.is_gitlink() {
        let dir = crate::diff::collect::os_path(work_tree, e.path());
        match subs {
            Some(s) => {
                let ignore = s.rules.for_path(e.path());
                let st = crate::submodules::worktree_state(&dir, &e.id, repo.hash, ignore, s.untracked);
                if st.changed() {
                    c.wt = b'M';
                }
                c.sub = Some(st);
            }
            None => {
                if repository::submodule_head_or_other(&dir, repo.hash).is_some_and(|h| h != e.id) {
                    c.wt = b'M';
                }
            }
        }
        return Ok(());
    }
    c.wt = match status() {
        Ok(Status::Unchanged | Status::StatOnly) => b' ',
        Ok(Status::TypeChanged) => b'T',
        Ok(Status::Deleted) => {
            c.wt_mode = None;
            b'D'
        }
        _ => b'M',
    };
    Ok(())
}

/// `core.fileMode` (default true).
pub(crate) fn trust_file_mode(repo: &Repo) -> bool {
    repo.config.bool("core.filemode").ok().flatten().unwrap_or(true)
}

/// The mode of the work tree file `meta` for an index entry of mode
/// `index_mode`; `file_mode` is `core.fileMode`, looked up once by the
/// caller (this is asked for every index entry).
fn wt_mode_with(file_mode: bool, meta: &FileStat, index_mode: u32) -> u32 {
    // Without `core.fileMode` a regular file keeps the index mode (git's
    // `ce_mode_from_stat`); the executable bit of the file is not looked at.
    if !file_mode && meta.is_file() && type_bits(index_mode) == 0o100000 {
        return index_mode;
    }
    if meta.is_symlink() {
        0o120000
    } else if meta.is_dir() {
        if type_bits(index_mode) == 0o160000 {
            0o160000
        } else {
            0o040000
        }
    } else if meta.executable {
        0o100755
    } else {
        0o100644
    }
}


/// The `-b` header of the short format and the porcelain formats.
pub(crate) fn header(p: &mut Printer, version: u8, info: &BranchInfo) {
    if version == 1 {
        let c = p.colors.clone().unwrap_or_default();
        let out = &mut p.out;
        paint(out, &c.header, b"## ");
        match (&info.branch, info.head) {
            (Some(b), None) => {
                paint(out, &c.header, b"No commits yet on ");
                paint(out, &c.local, b.as_bytes());
            }
            (Some(b), Some(_)) => paint(out, &c.local, b.as_bytes()),
            (None, _) => paint(out, &c.nobranch, b"HEAD (no branch)"),
        }
        if let Some((up, state)) = &info.upstream {
            paint(out, &c.header, b"...");
            paint(out, &c.remote, up.as_bytes());
            let (ahead, behind) = match *state {
                Tracking::Gone => {
                    paint(out, &c.header, b" [gone]");
                    (None, None)
                }
                Tracking::Different => {
                    paint(out, &c.header, b" [different]");
                    (None, None)
                }
                Tracking::Counts(0, 0) => (None, None),
                Tracking::Counts(a, 0) => (Some(a), None),
                Tracking::Counts(0, b) => (None, Some(b)),
                Tracking::Counts(a, b) => (Some(a), Some(b)),
            };
            if ahead.is_some() || behind.is_some() {
                paint(out, &c.header, b" [");
                if let Some(a) = ahead {
                    paint(out, &c.header, b"ahead ");
                    paint(out, &c.local, a.to_string().as_bytes());
                }
                if ahead.is_some() && behind.is_some() {
                    paint(out, &c.header, b", ");
                }
                if let Some(b) = behind {
                    paint(out, &c.header, b"behind ");
                    paint(out, &c.remote, b.to_string().as_bytes());
                }
                paint(out, &c.header, b"]");
            }
        }
        p.end();
        return;
    }
    let oid = info.head.map_or("(initial)".to_string(), |h| h.to_hex());
    p.text(&format!("# branch.oid {oid}"));
    p.end();
    p.text(&format!(
        "# branch.head {}",
        info.branch.as_deref().unwrap_or("(detached)")
    ));
    p.end();
    if let Some((up, state)) = &info.upstream {
        p.text(&format!("# branch.upstream {up}"));
        p.end();
        match *state {
            Tracking::Gone => {}
            Tracking::Different => {
                p.text("# branch.ab +? -?");
                p.end();
            }
            Tracking::Counts(a, b) => {
                p.text(&format!("# branch.ab +{a} -{b}"));
                p.end();
            }
        }
    }
}
