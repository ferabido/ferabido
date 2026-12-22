// SPDX-License-Identifier: MIT
//! `git commit` (Documentation/git-commit.adoc,
//! Documentation/config/commit.adoc), core slice of #45:
//!
//! - message from `-m` (repeatable), `-F <file>` (`-` for stdin) or the
//!   editor with the commented status template (`COMMIT_EDITMSG`,
//!   `--[no-]status`, `commit.status`); `--cleanup` / `commit.cleanup`,
//!   `core.commentChar` / `core.commentString`;
//! - `-a`, `<pathspec>...` with `-o` (default) and `-i`, `--allow-empty`,
//!   `--allow-empty-message`, `-u[<mode>]`;
//! - `--amend` (message and author reuse, `--no-edit`, `--reset-author`),
//!   `--author`, `--date`, `-q`;
//! - the summary (`[main (root-commit) abc1234] subject`, ` Author:`,
//!   ` Date:`, the change counts and create/delete/rename/mode lines), the
//!   "nothing to commit" status and the reflog entries;
//! - concluding a merge prepared by `git merge --no-commit` or a conflict
//!   (`MERGE_HEAD`, `MERGE_MSG`; reflog `commit (merge): ...`);
//! - concluding a cherry-pick or revert that stopped (#58):
//!   `CHERRY_PICK_HEAD` gives the author, `MERGE_MSG` the message, the
//!   reflog says `commit (cherry-pick): ...` (`GIT_REFLOG_ACTION`
//!   replaces the prefix), and the sequence ends after its last commit;
//! - linked worktrees (HEAD and its reflog in the worktree's git dir).
//!
//! - #128: `-t`/`commit.template`, `-s`, `--trailer`, `-C`/`-c`,
//!   `--fixup[=amend:|reword:]`, `--squash`, `-v`/`commit.verbose`,
//!   `--dry-run` with `--short`/`--porcelain`/`--long`/`-z`/`--branch`,
//!   `--pathspec-from-file`.
//!
//! Hooks (#76): `pre-commit` and `commit-msg` (skipped with
//! `--no-verify`), `prepare-commit-msg`, `post-commit` and `post-rewrite`
//! after `--amend`. `-S[<keyid>]`, `--no-gpg-sign` and `commit.gpgSign`
//! with OpenPGP ([`crate::signing`]). Not yet: the other signing formats
//! (#51), `-p`/`--interactive`, similarity renames in
//! the summary (#145), the implicit-committer notice.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use ferabido_commit::message::{self as cmsg, Cleanup};
use ferabido_config::SystemEnv;
use ferabido_date::{DateContext, DateMode};
use ferabido_hash::ObjectId;
use ferabido_ident::ident::{IdentConfig, Resolver, Role, Strictness};
use ferabido_index::{AddOptions, Entry, Index, Mode as IndexMode, Stage};
use ferabido_object::{Object, ObjectKind, Signature, SignatureRef};
use ferabido_pathspec::{ParseOptions, Pathspec};
use ferabido_worktree::stat::smudge_racy_entries;

use super::add::entry_for;
use super::status::Untracked;
use crate::messages::commit as msg;
use crate::messages::reset as rmsg;
use crate::prelude::*;
use crate::refs_support::{self, Objects, UpdateHooks};
use ferabido_hook::RunOptions;
use crate::repo::Mode;
use crate::repository::{self, Repo};
use crate::signing::{self, Sign, SignError};
use ferabido_porcelain::commit::RecordError;
use crate::tree_changes::{self, Flat, Pair};
use crate::wt_status::{self, Render};

#[path = "commit/dry_run.rs"]
mod dry_run;
#[path = "commit/verbose.rs"]
pub(crate) mod verbose;

/// A piece of the message in command-line order.
enum Piece {
    Message(String),
    File(String),
}

/// `--fixup=[(amend|reword):]<commit>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FixupKind {
    Fixup,
    Amend,
    Reword,
}

/// The status format of `--dry-run` (`--short`, `--porcelain`, `--long`).
const FORMAT_SHORT: i32 = 1;
const FORMAT_PORCELAIN: i32 = 2;
const FORMAT_LONG: i32 = 3;

/// The parsed command line.
struct Args {
    pieces: Vec<Piece>,
    edit: Option<bool>,
    all: bool,
    include: bool,
    only: bool,
    amend: bool,
    quiet: bool,
    allow_empty: bool,
    allow_empty_message: bool,
    reset_author: bool,
    no_verify: bool,
    no_post_rewrite: bool,
    author: Option<String>,
    date: Option<String>,
    cleanup: Option<String>,
    status: Option<bool>,
    untracked: Option<String>,
    /// `-v` count; `None` when neither `-v` nor `--no-verbose` was given.
    verbose: Option<i32>,
    /// `-C`/`--reuse-message`.
    reuse: Option<String>,
    /// `-c`/`--reedit-message`.
    reedit: Option<String>,
    fixup: Option<(FixupKind, String)>,
    squash: Option<String>,
    trailers: Vec<String>,
    signoff: bool,
    /// `-S[<keyid>]` (`Some(Some(_))`) or `--no-gpg-sign` (`Some(None)`).
    gpg_sign: Option<Option<Sign>>,
    template: Option<String>,
    dry_run: bool,
    /// `FORMAT_*`, 0 when not given.
    format: i32,
    branch: Option<bool>,
    ahead_behind: Option<bool>,
    nul: bool,
    /// `--pathspec-from-file` and `--pathspec-file-nul`.
    pathspec_file: Option<(String, bool)>,
    paths: Vec<String>,
    /// `-p`/`--interactive`: `-U` and `--inter-hunk-context`.
    patch: Option<(i32, i32)>,
    /// `--interactive` (the `add -i` menu) rather than `-p`.
    menu: bool,
}

/// `-p`/`--interactive`: the index with the hunks or files the user
/// selects, made in a temporary copy of the index.
fn patch_index(
    ctx: &Context,
    repo: &Repo,
    args: &Args,
    context: i32,
    inter_hunk: i32,
) -> Result<Index, Die> {
    let git_dir = repo.setup.cwd.join(&repo.setup.git_dir);
    let tmp = git_dir.join(format!("index.commit-patch.{}", std::process::id()));
    struct Remove<'a>(&'a Path);
    impl Drop for Remove<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0);
        }
    }
    let _cleanup = Remove(&tmp);
    let real = repo.setup.cwd.join(repo.index_path());
    if real.exists() {
        std::fs::copy(&real, &tmp).map_err(|e| Die::from_error(&e))?;
        // The copy keeps the index's time: racily clean entries are
        // judged against it.
        if let Ok(modified) = std::fs::metadata(&real).and_then(|m| m.modified()) {
            if let Ok(f) = std::fs::File::options().write(true).open(&tmp) {
                let _ = f.set_modified(modified);
            }
        }
    }
    let mut opts = crate::interactive::Options::new(crate::interactive::Mode::Stage);
    opts.index_file = Some(tmp.clone());
    opts.pathspec = args.paths.clone();
    opts.set_context(context, inter_hunk);
    if args.menu {
        crate::interactive::menu::run(ctx, repo, &opts)?;
    } else {
        crate::interactive::patch::run(ctx, repo, &opts)?;
    }
    if !tmp.exists() {
        return Ok(Index::new(repo.hash));
    }
    crate::sparse_index::read_file(&tmp, repo.hash, &ferabido_index::ReadOptions::default())
        .map_err(|e| Die::from_error(&e))
}

/// Split `--fixup=<value>` into its kind and commit; an unknown
/// `<word>:` prefix is an error.
fn parse_fixup(value: &str) -> Result<(FixupKind, String), Die> {
    if let Some((word, rest)) = value.split_once(':') {
        match word {
            "amend" => return Ok((FixupKind::Amend, rest.to_owned())),
            "reword" => return Ok((FixupKind::Reword, rest.to_owned())),
            w if !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphabetic()) => {
                return Err(fatal(msg::unknown_fixup(value)));
            }
            _ => {}
        }
    }
    Ok((FixupKind::Fixup, value.to_owned()))
}

fn parse_args(argv: &[String]) -> Result<Args, Die> {
    let pieces: RefCell<Vec<Piece>> = RefCell::new(Vec::new());
    let edit = Cell::new(-1);
    let status = Cell::new(-1);
    let verify = Cell::new(-1);
    let post_rewrite = Cell::new(-1);
    let verbose = Cell::new(-1);
    let quiet = Cell::new(false);
    let all = Cell::new(false);
    let include = Cell::new(false);
    let only = Cell::new(false);
    let amend = Cell::new(false);
    let allow_empty = Cell::new(false);
    let allow_empty_message = Cell::new(false);
    let reset_author = Cell::new(false);
    let no_verify = Cell::new(false);
    let no_post_rewrite = Cell::new(false);
    let signoff = Cell::new(false);
    let dry_run = Cell::new(false);
    let nul = Cell::new(false);
    let interactive = Cell::new(false);
    let patch = Cell::new(false);
    let format = Cell::new(0);
    let branch = Cell::new(-1);
    let ahead_behind = Cell::new(-1);
    let context = Cell::new(crate::interactive::patch::UNSET);
    let interhunk = Cell::new(crate::interactive::patch::UNSET);
    let author = RefCell::new(None);
    let date = RefCell::new(None);
    let cleanup = RefCell::new(None);
    let untracked = RefCell::new(None);
    let reuse = RefCell::new(None);
    let reedit = RefCell::new(None);
    let fixup: RefCell<Option<String>> = RefCell::new(None);
    let squash = RefCell::new(None);
    let template = RefCell::new(None);
    let gpg_sign: RefCell<Option<Option<Sign>>> = RefCell::new(None);
    let trailers = RefCell::new(Vec::new());
    let from_file = RefCell::new(None);
    let file_nul = Cell::new(false);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::flag('q', "quiet", &quiet, msg::HELP_QUIET),
            Opt::countup('v', "verbose", &verbose, msg::HELP_VERBOSE),
            Opt::group(msg::GROUP_MESSAGE),
            Opt::callback('F', "file", Some("file"), msg::HELP_FILE, |v, _| {
                pieces
                    .borrow_mut()
                    .push(Piece::File(v.unwrap_or_default().to_string()));
                Ok(())
            }),
            Opt::string(None, "author", &author, "author", msg::HELP_AUTHOR),
            Opt::string(None, "date", &date, "date", msg::HELP_DATE),
            Opt::callback('m', "message", Some("message"), msg::HELP_MESSAGE, |v, _| {
                pieces
                    .borrow_mut()
                    .push(Piece::Message(v.unwrap_or_default().to_string()));
                Ok(())
            }),
            Opt::string('c', "reedit-message", &reedit, "commit", msg::HELP_REEDIT),
            Opt::string('C', "reuse-message", &reuse, "commit", msg::HELP_REUSE),
            Opt::string(None, "fixup", &fixup, msg::ARGH_FIXUP, msg::HELP_FIXUP).literal_argh(),
            Opt::string(None, "squash", &squash, "commit", msg::HELP_SQUASH),
            Opt::flag(None, "reset-author", &reset_author, msg::HELP_RESET_AUTHOR),
            Opt::string_list(None, "trailer", &trailers, "trailer", msg::HELP_TRAILER),
            Opt::flag('s', "signoff", &signoff, msg::HELP_SIGNOFF),
            Opt::string('t', "template", &template, "file", msg::HELP_TEMPLATE),
            Opt::bool('e', "edit", &edit, msg::HELP_EDIT),
            Opt::string(None, "cleanup", &cleanup, "mode", msg::HELP_CLEANUP),
            Opt::bool(None, "status", &status, msg::HELP_STATUS),
            Opt::callback('S', "gpg-sign", Some("key-id"), msg::HELP_GPG_SIGN, |v, unset| {
                *gpg_sign.borrow_mut() = Some((!unset).then(|| Sign::from_arg(v)));
                Ok(())
            })
            .optional(None),
            Opt::group(msg::GROUP_CONTENTS),
            Opt::flag('a', "all", &all, msg::HELP_ALL),
            Opt::flag('i', "include", &include, msg::HELP_INCLUDE),
            Opt::flag(None, "interactive", &interactive, msg::HELP_INTERACTIVE),
            Opt::flag('p', "patch", &patch, msg::HELP_PATCH),
            Opt::integer('U', "unified", &context, msg::HELP_UNIFIED).noneg(),
            Opt::integer(None, "inter-hunk-context", &interhunk, msg::HELP_INTER_HUNK)
                .noneg(),
            Opt::flag('o', "only", &only, msg::HELP_ONLY),
            Opt::flag('n', "no-verify", &no_verify, msg::HELP_NO_VERIFY).noneg(),
            Opt::bool(None, "verify", &verify, msg::HELP_VERIFY).noneg(),
            Opt::flag(None, "dry-run", &dry_run, msg::HELP_DRY_RUN),
            Opt::set_int(None, "short", &format, msg::HELP_SHORT, FORMAT_SHORT),
            Opt::bool(None, "branch", &branch, msg::HELP_BRANCH),
            Opt::bool(None, "ahead-behind", &ahead_behind, msg::HELP_AHEAD_BEHIND),
            Opt::set_int(None, "porcelain", &format, msg::HELP_PORCELAIN, FORMAT_PORCELAIN),
            Opt::set_int(None, "long", &format, msg::HELP_LONG, FORMAT_LONG),
            Opt::flag('z', "null", &nul, msg::HELP_NULL),
            Opt::flag(None, "amend", &amend, msg::HELP_AMEND),
            Opt::flag(None, "no-post-rewrite", &no_post_rewrite, msg::HELP_NO_POST_REWRITE)
                .noneg(),
            Opt::bool(None, "post-rewrite", &post_rewrite, msg::HELP_POST_REWRITE).noneg(),
            Opt::string('u', "untracked-files", &untracked, "mode", msg::HELP_UNTRACKED)
                .optional(Some("all")),
            Opt::flag(None, "allow-empty", &allow_empty, msg::HELP_ALLOW_EMPTY).hidden(),
            Opt::flag(
                None,
                "allow-empty-message",
                &allow_empty_message,
                msg::HELP_ALLOW_EMPTY_MESSAGE,
            )
            .hidden(),
            Opt::string(
                None,
                "pathspec-from-file",
                &from_file,
                "file",
                rmsg::HELP_PATHSPEC_FROM_FILE,
            ),
            Opt::flag(None, "pathspec-file-nul", &file_nul, rmsg::HELP_PATHSPEC_FILE_NUL),
        ],
    );
    let paths = parser.parse(argv)?.args;
    drop(parser);
    let from_file = from_file.into_inner();
    if from_file.is_some() {
        if interactive.get() || patch.get() {
            return Err(fatal(msg::incompatible(
                "--pathspec-from-file",
                "--interactive/--patch",
            )));
        }
        if all.get() {
            return Err(fatal(msg::incompatible("--pathspec-from-file", "-a")));
        }
        if !paths.is_empty() {
            return Err(fatal(rmsg::FROM_FILE_WITH_ARGS));
        }
    } else if file_nul.get() {
        return Err(fatal(rmsg::FILE_NUL_WITHOUT_FROM_FILE));
    }
    crate::interactive::patch::check_options(
        interactive.get() || patch.get(),
        context.get(),
        interhunk.get(),
        false,
        "--interactive/--patch",
    )?;
    let fixup = match fixup.into_inner() {
        Some(v) => Some(parse_fixup(&v)?),
        None => None,
    };
    Ok(Args {
        pieces: pieces.into_inner(),
        edit: (edit.get() >= 0).then(|| edit.get() == 1),
        all: all.get(),
        include: include.get(),
        only: only.get(),
        amend: amend.get(),
        quiet: quiet.get(),
        allow_empty: allow_empty.get(),
        allow_empty_message: allow_empty_message.get(),
        reset_author: reset_author.get(),
        no_verify: if verify.get() >= 0 { verify.get() == 0 } else { no_verify.get() },
        no_post_rewrite: if post_rewrite.get() >= 0 {
            post_rewrite.get() == 0
        } else {
            no_post_rewrite.get()
        },
        author: author.into_inner(),
        date: date.into_inner(),
        cleanup: cleanup.into_inner(),
        status: (status.get() >= 0).then(|| status.get() == 1),
        untracked: untracked.into_inner(),
        verbose: (verbose.get() >= 0).then(|| verbose.get()),
        reuse: reuse.into_inner(),
        reedit: reedit.into_inner(),
        fixup,
        squash: squash.into_inner(),
        trailers: trailers.into_inner(),
        signoff: signoff.get(),
        gpg_sign: gpg_sign.into_inner(),
        template: template.into_inner(),
        dry_run: dry_run.get(),
        format: format.get(),
        branch: (branch.get() >= 0).then(|| branch.get() == 1),
        ahead_behind: (ahead_behind.get() >= 0).then(|| ahead_behind.get() == 1),
        nul: nul.get(),
        pathspec_file: from_file.map(|f| (f, file_nul.get())),
        paths,
        patch: (interactive.get() || patch.get()).then(|| (context.get(), interhunk.get())),
        menu: interactive.get() && !patch.get(),
    })
}

fn fatal(s: impl Into<String>) -> Die {
    Die::Fatal(s.into())
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn config_bool(repo: &Repo, key: &str) -> Option<bool> {
    repo.config.bool(key).ok().flatten()
}

/// The deprecation warning for `core.commentChar=auto` (or
/// `core.commentString`), with the commands that change the settings in
/// the configuration files (none for `-c`).
pub(crate) fn warn_comment_char_auto(repo: &Repo) {
    use ferabido_config::Scope;
    let entries: Vec<_> = repo
        .config
        .entries()
        .iter()
        .filter(|e| e.name == "core.commentchar" || e.name == "core.commentstring")
        .collect();
    let Some(last) = entries.last() else {
        return;
    };
    if last.value.as_ref().map(|v| v.as_slice()) != Some(b"auto".as_slice()) {
        return;
    }
    let key = |e: &ferabido_config::Entry| {
        if e.name == "core.commentchar" {
            "core.commentChar"
        } else {
            "core.commentString"
        }
    };
    // The option that names an entry's file: the scope for its standard
    // file, `--file <path>` (with `~` for the home directory) for an
    // included one; nothing for the command line.
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let shown = |p: &std::path::Path| -> String {
        match home.as_deref().and_then(|h| p.strip_prefix(h).ok()) {
            Some(rest) => format!("~/{}", rest.display()),
            None => p.display().to_string(),
        }
    };
    let same = |a: &std::path::Path, b: &std::path::Path| {
        a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
    };
    let local = repo.setup.cwd.join(&repo.setup.git_dir).join("config");
    let scope = |e: &ferabido_config::Entry| -> Option<String> {
        let ferabido_config::Origin::File(path) = &e.source.origin else {
            return None;
        };
        let standard = match e.source.scope {
            Scope::Local => same(path, &local),
            Scope::Global => {
                home.as_ref()
                    .is_some_and(|h| same(path, &h.join(".gitconfig")))
                    || path.ends_with("git/config")
            }
            Scope::Worktree => return Some("--worktree ".to_owned()),
            Scope::System => return Some("--system ".to_owned()),
            _ => return None,
        };
        Some(match (standard, e.source.scope) {
            (true, Scope::Global) => "--global ".to_owned(),
            (true, _) => String::new(),
            (false, _) => {
                // Quoted for the shell when it needs it (a Windows path with
                // backslashes does).
                let name = shown(path);
                let plain = |c: char| c.is_ascii_alphanumeric() || "_-./~:@%+=,".contains(c);
                if name.chars().all(plain) {
                    format!("--file {name} ")
                } else {
                    format!("--file {} ", crate::context::sq_quote(&name))
                }
            }
        })
    };
    let mut out = format!("warning: {}\n", msg::comment_auto_deprecated(key(last)));
    let in_files: Vec<(String, &str)> = entries
        .iter()
        .filter_map(|e| scope(e).map(|s| (s, key(e))))
        .collect();
    if let Some(set) = in_files.last() {
        // One line per file and key, `--all` for several values.
        let mut groups: Vec<(&(String, &str), usize)> = Vec::new();
        for item in &in_files {
            match groups.iter_mut().find(|(g, _)| *g == item) {
                Some((_, n)) => *n += 1,
                None => groups.push((item, 1)),
            }
        }
        let mut unset = String::new();
        for ((option, k), n) in &groups {
            let all = if *n > 1 { "--all " } else { "" };
            unset.push_str(&format!("    git config unset {option}{all}{k}\n"));
        }
        let set = format!("{}{}", set.0, set.1);
        for line in msg::comment_auto_hint(&unset, &set).lines() {
            if line.is_empty() {
                out.push_str("hint:\n");
            } else {
                out.push_str(&format!("hint: {line}\n"));
            }
        }
    }
    eprint!("{out}");
}

fn config_str(repo: &Repo, key: &str) -> Option<String> {
    repo.config
        .string(key)
        .ok()
        .flatten()
        .map(|v| String::from_utf8_lossy(v).into_owned())
}

fn untracked_mode(value: &str) -> Option<Untracked> {
    Some(match value {
        "no" => Untracked::No,
        "normal" => Untracked::Normal,
        "all" => Untracked::All,
        _ => match ferabido_config::value::parse_bool(Some(value.as_bytes())) {
            Some(true) => Untracked::Normal,
            Some(false) => Untracked::No,
            None => return None,
        },
    })
}

/// The parsed identity line `Name <email> <time> <tz>`.
pub(crate) fn signature_from(raw: &[u8]) -> Result<Signature, Die> {
    SignatureRef::parse(raw)
        .and_then(|s| s.to_owned())
        .ok_or_else(|| fatal(lossy(raw)))
}

fn ident_line(name: &[u8], email: &[u8], time: u64, tz: i32) -> Vec<u8> {
    let mut v = name.to_vec();
    v.extend_from_slice(b" <");
    v.extend_from_slice(email);
    v.extend_from_slice(b"> ");
    v.extend_from_slice(ferabido_date::format_raw(time, tz).as_bytes());
    v
}

/// Seconds and `±hhmm` of a signature.
fn sig_time(s: &Signature) -> (u64, i32) {
    let mins = s.time.offset_minutes.abs();
    let mut tz = mins / 60 * 100 + mins % 60;
    if s.time.negative || s.time.offset_minutes < 0 {
        tz = -tz;
    }
    (s.time.seconds.max(0) as u64, tz)
}

pub(crate) fn show_date(s: &Signature) -> String {
    let (t, tz) = sig_time(s);
    ferabido_date::show_date(t, tz, &DateMode::default(), &DateContext::from_env()).unwrap_or_default()
}

pub(crate) fn name_email(s: &Signature) -> String {
    format!("{} <{}>", lossy(&s.name), lossy(&s.email))
}

/// [`name_email`] as the new commit holds it, for its summary: bytes that
/// are not UTF-8 read as ISO-8859-1.
pub(crate) fn stored_name_email(s: &Signature) -> String {
    let shown = |b: &[u8]| lossy(&ferabido_commit::message::fix_utf8(b));
    format!("{} <{}>", shown(&s.name), shown(&s.email))
}

/// `--date=<date>`: a strict date, else an approximate one in the local
/// zone.
fn parse_force_date(d: &str) -> Result<(u64, i32), Die> {
    let ctx = DateContext::from_env();
    if let Some(r) = ferabido_date::parse_date(d, &ctx) {
        return Ok(r);
    }
    let (t, err) = ferabido_date::approxidate_careful(d, &ctx);
    if err {
        return Err(fatal(msg::invalid_date(d)));
    }
    Ok((t, ctx.local_tz(t as i64)))
}

/// The author of the most recent reachable commit whose `Name <email>`
/// (mapped through the mailmap) matches `pattern` (case-insensitive
/// regular expression).
fn find_author(
    repo: &Repo,
    mailmap: &crate::history::mailmap::Mailmap,
    pattern: &str,
) -> Option<(Vec<u8>, Vec<u8>)> {
    let re = regex::bytes::RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .ok();
    let mut starts: Vec<ObjectId> = repo.refs.list("refs/").into_iter().map(|(_, o)| o).collect();
    starts.extend(repo.refs.resolve("HEAD"));
    let mut seen = std::collections::HashSet::new();
    let mut stack = starts;
    let mut best: Option<(i64, Vec<u8>, Vec<u8>)> = None;
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(Object::Commit(c)) = repo.read_object(&id) else {
            continue;
        };
        if let Some(a) = c.author() {
            let (name, email) = mailmap.map(a.name, a.email);
            let mut ne = name.to_vec();
            ne.extend_from_slice(b" <");
            ne.extend_from_slice(email);
            ne.push(b'>');
            let hit = match &re {
                Some(re) => re.is_match(&ne),
                None => lossy(&ne)
                    .to_lowercase()
                    .contains(&pattern.to_lowercase()),
            };
            let when = c.committer().and_then(|s| s.time()).map_or(0, |t| t.seconds);
            if hit && best.as_ref().is_none_or(|b| when > b.0) {
                best = Some((when, name.to_vec(), email.to_vec()));
            }
        }
        stack.extend(c.parents().unwrap_or_default());
    }
    best.map(|(_, n, e)| (n, e))
}

/// The comment string (`core.commentString`, `core.commentChar`); `auto`
/// picks a character the message does not use.
pub(crate) fn comment_string(repo: &Repo, text: &[u8]) -> Result<String, Die> {
    // The last of core.commentChar and core.commentString wins.
    let v = repo
        .config
        .entries()
        .iter()
        .rev()
        .find(|e| e.name == "core.commentchar" || e.name == "core.commentstring")
        .and_then(|e| e.value.as_ref())
        .map(|v| String::from_utf8_lossy(v).into_owned());
    Ok(match v.as_deref() {
        Some("auto") => cmsg::auto_comment_char(&without_conflicts(text))
            .map(|c| (c as char).to_string())
            .ok_or_else(|| fatal(msg::NO_COMMENT_CHAR))?,
        Some(s) if !s.is_empty() => s.to_owned(),
        _ => "#".into(),
    })
}

/// `text` without the commented-out list of conflicted paths a merge or
/// a pick leaves in the message (`<c> Conflicts:` and the `<c>\t<path>`
/// lines below it), which does not count for `core.commentChar=auto`.
fn without_conflicts(text: &[u8]) -> Vec<u8> {
    let heading = crate::messages::merge::CONFLICTS.as_bytes();
    let mut out = Vec::with_capacity(text.len());
    let mut block: Option<u8> = None;
    for line in text.split_inclusive(|&b| b == b'\n') {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        if let Some(c) = block {
            if body.len() > 1 && body[0] == c && body[1] == b'\t' {
                continue;
            }
            block = None;
        }
        if let Some((&c, rest)) = body.split_first()
            && rest.strip_prefix(b" ") == Some(heading)
        {
            block = Some(c);
            continue;
        }
        out.extend_from_slice(line);
    }
    out
}

fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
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

/// Index entries for the blobs of a flat tree.
fn index_from_flat(hash: ferabido_hash::HashKind, flat: &Flat) -> Result<Index, Die> {
    let mut index = Index::new(hash);
    for (path, side) in flat {
        index
            .add(
                Entry::new(path.clone(), Stage::MERGED, IndexMode(side.mode), side.oid),
                crate::index_config::add_options(),
            )
            .map_err(|e| Die::from_error(&e))?;
    }
    Ok(index)
}

fn write_index(repo: &Repo, index: &mut Index, mtime: Option<ferabido_index::Time>) -> Result<(), Die> {
    if let Some(reference) = mtime {
        if let Ok(checker) = repo.checker(mtime) {
            let _ = smudge_racy_entries(index, reference, &checker);
        }
    }
    let path = repo.setup.cwd.join(repo.index_path());
    let opts = crate::index_config::write_options(&repo.config, index)?;
    crate::sparse_index::write_file(index, &path, &repo.index_lock_options(), &opts)
        .map_err(|e| Die::from_error(&e))
}

/// Take the work tree state of `path` into `index`: re-hash it, or drop
/// it when it is gone.
fn update_path(
    repo: &Repo,
    checker: &ferabido_worktree::stat::Checker,
    root: &Path,
    index: &mut Index,
    path: &[u8],
) -> Result<(), Die> {
    let old = index.get(path, Stage::MERGED).cloned();
    if let Some(o) = &old {
        if o.mode.is_gitlink() {
            // A submodule: record the commit checked out there.
            let full = os_path(root, path);
            if let Some(head) = repository::submodule_head(&full, repo.hash) {
                if head != o.id {
                    let mut n = Entry::new(path.to_vec(), Stage::MERGED, IndexMode::GITLINK, head);
                    if let Ok(m) = std::fs::symlink_metadata(&full) {
                        n.stat = ferabido_worktree::stat::stat_from_metadata(&m);
                    }
                    n.flags = o.flags;
                    index
                        .add(
                            n,
                            AddOptions {
                                paths: crate::index_config::path_options(),
                                ok_to_replace: true,
                                ..Default::default()
                            },
                        )
                        .map_err(|err| Die::from_error(&err))?;
                    index.invalidate_path(path);
                }
            } else if repository::submodule_of_other_hash(&full, repo.hash) {
                super::add::report_failure(path, crate::messages::add::DIFFERENT_HASH);
                return Err(fatal(crate::messages::add::UPDATING_FAILED.to_string()));
            }
            return Ok(());
        }
    }
    {
        // A file replaced by a repository: record it as a submodule.
        let full = os_path(root, path);
        if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) {
            if let Some(head) = repository::submodule_head(&full, repo.hash) {
                let mut n = Entry::new(path.to_vec(), Stage::MERGED, IndexMode::GITLINK, head);
                if let Ok(m) = std::fs::symlink_metadata(&full) {
                    n.stat = ferabido_worktree::stat::stat_from_metadata(&m);
                }
                index.remove_path(path);
                index
                    .add(
                        n,
                        AddOptions {
                            paths: crate::index_config::path_options(),
                            ok_to_replace: true,
                            ..Default::default()
                        },
                    )
                    .map_err(|err| Die::from_error(&err))?;
                index.invalidate_path(path);
                return Ok(());
            }
        }
    }
    let unmerged = index
        .entries_for_path(path)
        .iter()
        .any(|e| e.stage().is_conflict());
    let entry = match entry_for(repo, checker, root, path, old.as_ref(), false, false) {
        Ok(e) => e,
        Err(super::add::EntryError::Read(err)) => {
            // Like `add -u`: the file's problem, then git's summary.
            super::add::report_failure(path, &err);
            return Err(fatal(crate::messages::add::UPDATING_FAILED.to_string()));
        }
        Err(e) => return Err(e.into()),
    };
    match entry {
        Some(e) => {
            if unmerged {
                // The resolution replaces the conflict stages.
                index.remove_path(path);
            }
            index
                .add(
                    e,
                    AddOptions {
                        paths: crate::index_config::path_options(),
                        ok_to_replace: true,
                        ..Default::default()
                    },
                )
                .map_err(|err| Die::from_error(&err))?;
            index.invalidate_path(path);
        }
        None => {
            // Gone, beyond a symbolic link, or replaced by a directory
            // (an embedded repository was handled above).
            let gone = !matches!(checker.lstat(path), Ok(Some(m)) if !m.is_dir());
            if gone {
                index.remove_path(path);
            }
        }
    }
    Ok(())
}

/// `git add -u` over the whole index (for `-a`).
fn update_all(
    repo: &Repo,
    checker: &ferabido_worktree::stat::Checker,
    root: &Path,
    index: &mut Index,
) -> Result<bool, Die> {
    use ferabido_worktree::stat::Status;
    let mut paths = Vec::new();
    let mut gitlinks = Vec::new();
    for e in index.entries() {
        if e.stage() != Stage::MERGED {
            // A conflicted path takes the work tree file (or goes away).
            if paths.last().map(Vec::as_slice) != Some(e.path()) {
                paths.push(e.path().to_vec());
            }
            continue;
        }
        if e.mode.is_gitlink() {
            // A submodule: record the commit checked out there.
            let full = os_path(root, e.path());
            if let Some(head) = repository::submodule_head(&full, repo.hash) {
                if head != e.id {
                    let mut n = Entry::new(e.path().to_vec(), Stage::MERGED, IndexMode::GITLINK, head);
                    if let Ok(m) = std::fs::symlink_metadata(&full) {
                        n.stat = ferabido_worktree::stat::stat_from_metadata(&m);
                    }
                    n.flags = e.flags;
                    gitlinks.push(n);
                }
            } else if repository::submodule_of_other_hash(&full, repo.hash) {
                super::add::report_failure(e.path(), crate::messages::add::DIFFERENT_HASH);
                return Err(fatal(crate::messages::add::UPDATING_FAILED.to_string()));
            }
            continue;
        }
        let st = checker
            .check(e)
            .map_err(|err| fatal(format!("{}: {err}", lossy(e.path()))))?;
        // Racily clean files are converted again, as git does.
        if st != Status::Unchanged || (checker.is_racy(e) && repo.converter()?.converts(e.path())) {
            paths.push(e.path().to_vec());
        }
    }
    super::add::hide_removed_attributes(repo, checker, index, &paths);
    for p in &paths {
        update_path(repo, checker, root, index, p)?;
    }
    let changed = !paths.is_empty() || !gitlinks.is_empty();
    for n in gitlinks {
        let path = n.path().to_vec();
        index
            .add(
                n,
                AddOptions {
                    paths: crate::index_config::path_options(),
                    ok_to_replace: true,
                    ..Default::default()
                },
            )
            .map_err(|err| Die::from_error(&err))?;
        index.invalidate_path(&path);
    }
    Ok(changed)
}

/// The index files the commit hooks see while the command holds
/// `index.lock`: the updated index in the lock file, and for a partial
/// commit the index to be committed in a temporary file. Both go away on
/// drop.
#[derive(Default)]
struct HookIndex {
    lock: Option<ferabido_fs::LockFile>,
    temp: Option<PathBuf>,
}

impl HookIndex {
    /// Writes the files and returns the one the hooks get as
    /// `GIT_INDEX_FILE` (absolute).
    fn prepare(&mut self, repo: &Repo, index: &Index, commit: Option<&Index>) -> Result<PathBuf, Die> {
        let opts = crate::index_config::write_options(&repo.config, index)?;
        let path = ferabido_fs::path::join(&repo.setup.cwd, repo.index_path());
        let mut lock = ferabido_fs::LockFile::acquire(&path, &repo.index_lock_options())
            .map_err(|e| Die::from_error(&e))?;
        lock.file_mut()
            .write_all(&index.to_bytes(&opts))
            .map_err(|e| Die::from_error(&e))?;
        let lock_path = lock.lock_path().to_path_buf();
        self.lock = Some(lock);
        let Some(commit) = commit else {
            return Ok(lock_path);
        };
        let temp = ferabido_fs::path::join(
            ferabido_fs::path::join(&repo.setup.cwd, &repo.setup.git_dir),
            format!("next-index-{}.lock", std::process::id()),
        );
        std::fs::write(&temp, commit.to_bytes(&opts)).map_err(|e| Die::from_error(&e))?;
        self.temp = Some(temp.clone());
        Ok(temp)
    }
}

impl Drop for HookIndex {
    fn drop(&mut self) {
        if let Some(t) = self.temp.take() {
            let _ = std::fs::remove_file(t);
        }
        if let Some(l) = self.lock.take() {
            l.rollback();
        }
    }
}

/// Lines of a blob for the change counts; `None` for binary content.
fn blob_text(repo: &Repo, side: Option<tree_changes::Side>) -> Option<Vec<u8>> {
    let Some(s) = side else {
        return Some(Vec::new());
    };
    if s.mode & 0o170000 == 0o160000 {
        return Some(format!("Subproject commit {}\n", s.oid.to_hex()).into_bytes());
    }
    let data = match repo.read_object(&s.oid) {
        Some(Object::Blob(b)) => b.data,
        _ => Vec::new(),
    };
    (!ferabido_diff::is_binary(&data)).then_some(data)
}

/// The change counts and create/delete/rename/mode lines of the summary.
pub(crate) fn diff_summary(repo: &Repo, pairs: &[Pair], quote_high: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if pairs.is_empty() {
        return out;
    }
    let (mut ins, mut del) = (0, 0);
    for p in pairs {
        if p.is_rename() && p.old == p.new {
            continue;
        }
        let (Some(a), Some(b)) = (blob_text(repo, p.old), blob_text(repo, p.new)) else {
            continue;
        };
        let d = ferabido_diff::diff_text(&a, &b, &ferabido_diff::DiffOptions::default());
        ins += d.stats.insertions;
        del += d.stats.deletions;
    }
    out.extend_from_slice(msg::files_changed(pairs.len(), ins, del).as_bytes());
    out.push(b'\n');
    let q = |p: &[u8]| {
        let mut v = Vec::new();
        crate::quote::write_quoted(&mut v, p, quote_high);
        v
    };
    for p in pairs {
        match (p.old, p.new) {
            (None, Some(n)) => {
                out.extend_from_slice(format!(" create mode {:06o} ", n.mode).as_bytes());
                out.extend_from_slice(&q(&p.path));
                out.push(b'\n');
            }
            (Some(o), None) => {
                out.extend_from_slice(format!(" delete mode {:06o} ", o.mode).as_bytes());
                out.extend_from_slice(&q(&p.path));
                out.push(b'\n');
            }
            (Some(o), Some(n)) => {
                if let Some(old) = &p.old_path {
                    out.extend_from_slice(b" rename ");
                    out.extend_from_slice(&tree_changes::rename_text(&q(old), &q(&p.path)));
                    out.extend_from_slice(
                        format!(" ({}%)\n", p.score * 100 / ferabido_diff::diffcore::MAX_SCORE)
                            .as_bytes(),
                    );
                } else if o.mode != n.mode {
                    out.extend_from_slice(
                        format!(" mode change {:06o} => {:06o} ", o.mode, n.mode).as_bytes(),
                    );
                    out.extend_from_slice(&q(&p.path));
                    out.push(b'\n');
                }
            }
            (None, None) => {}
        }
    }
    out
}

/// A commit named on the command line (`-C`, `-c`, `--fixup`, `--squash`).
fn lookup_commit(repo: &mut Repo, name: &str) -> Result<(ObjectId, ferabido_object::Commit), Die> {
    let id = repo
        .resolve(name)
        .and_then(|i| repo.peel_to(i, ObjectKind::Commit))
        .ok_or_else(|| fatal(msg::could_not_lookup(name)))?;
    match repo.read_object(&id) {
        // Its message is reused in the commit encoding.
        Some(Object::Commit(c)) => Ok((
            id,
            crate::history::recode::for_new_commit(&repo.config, repo.hash, c),
        )),
        _ => Err(fatal(msg::could_not_lookup(name))),
    }
}

/// The template file: `-t` or `commit.template` (`~` expanded); `None`
/// for none or a missing `:(optional)` one.
fn template_path(repo: &Repo, args: &Args, root: &Path, prefix: &[u8]) -> Result<Option<PathBuf>, Die> {
    let env = SystemEnv::default();
    let raw: Vec<u8> = match &args.template {
        Some(t) => t.as_bytes().to_vec(),
        None => match repo.config.get("commit.template") {
            None => return Ok(None),
            Some(e) => match &e.value {
                Some(v) => v.to_vec(),
                None => {
                    return Err(crate::comment::bad_entry(
                        e,
                        &crate::messages::comment::missing_value("commit.template"),
                    ));
                }
            },
        },
    };
    if raw.is_empty() {
        // `-t ''` means no template; an empty `commit.template` names the
        // file ''.
        return Ok(args.template.is_none().then(PathBuf::new));
    }
    let path = ferabido_config::value::interpolate_path(&raw, &env)
        .map_err(|_| fatal(msg::could_not_read_template(&lossy(&raw), "")))?;
    Ok(path.map(|p| {
        if ferabido_fs::path::is_absolute(&p) || args.template.is_none() {
            p
        } else {
            os_path(root, prefix).join(p)
        }
    }))
}

/// The message without its first line and the empty lines after it (the
/// body of an `amend!` message).
fn without_first_line(text: &[u8]) -> &[u8] {
    let mut rest = match text.iter().position(|&b| b == b'\n') {
        Some(p) => &text[p + 1..],
        None => &[][..],
    };
    while let Some(r) = rest.strip_prefix(b"\n") {
        rest = r;
    }
    rest
}

/// The `Signed-off-by` line of the committer.
fn signoff_line(committer: &Signature) -> Vec<u8> {
    ferabido_porcelain::commit::signoff_line(committer)
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    // As `status` and `add`: a large index does not switch huge pages
    // back on. On nixpkgs (57,000 files) they made 75 of the 80 MB of
    // heap of a commit huge pages and its peak 20 MB higher, without
    // saving time.
    crate::keep_small_pages();
    let mut args = parse_args(argv)?;
    let mut repo = Repo::open(ctx, Mode::Required)?;
    let advisor = ctx.advisor(&repo.config)?;
    advisor.check_env().map_err(Die::Fatal)?;
    if let Some((name, nul)) = &args.pathspec_file {
        args.paths = super::restore::read_pathspec_file(&repo, name, *nul)?
            .iter()
            .map(|p| lossy(p))
            .collect();
    }
    let head = repo.resolve("HEAD").filter(|_| repo.refs.resolve("HEAD").is_some());
    let head = head.and_then(|h| repo.peel_to(h, ObjectKind::Commit));
    // The configuration is read before the options are checked.
    let template_file = {
        let root = repo.work_tree()?;
        template_path(&repo, &args, &root, &repo.prefix())?
    };

    // The status format of a dry run.
    if args.format == FORMAT_LONG && args.nul {
        return Err(fatal(msg::incompatible("--long", "-z")));
    }
    if args.nul && args.format == 0 {
        args.format = FORMAT_PORCELAIN;
    }
    if args.format != 0 {
        args.dry_run = true;
    }
    let show_branch = args.branch.unwrap_or(false);
    let branch_info = if args.dry_run && show_branch && matches!(args.format, FORMAT_SHORT | FORMAT_PORCELAIN) {
        let revs = crate::refs_support::Revs::from_config(ctx, &repo.setup, repo.config.clone())?;
        let count = args.ahead_behind.unwrap_or(true);
        Some(super::status::branch_info(&mut repo, &revs, count)?)
    } else {
        None
    };

    // Option checks, in git's order.
    if args.amend && head.is_none() {
        return Err(fatal(msg::NOTHING_TO_AMEND));
    }
    let has_m = args.pieces.iter().any(|p| matches!(p, Piece::Message(_)));
    let has_f = args.pieces.iter().any(|p| matches!(p, Piece::File(_)));
    if has_m && has_f {
        return Err(fatal(msg::M_AND_F));
    }
    if args.squash.is_some() && args.fixup.is_some() {
        return Err(fatal(msg::incompatible("--squash", "--fixup")));
    }
    let sources: Vec<&str> = [
        (args.reuse.is_some(), "-C"),
        (args.reedit.is_some(), "-c"),
        (has_f, "-F"),
        (args.fixup.is_some(), "--fixup"),
    ]
    .into_iter()
    .filter_map(|(set, name)| set.then_some(name))
    .collect();
    if sources.len() > 1 {
        return Err(fatal(msg::incompatible(sources[0], sources[1])));
    }
    if has_m {
        if args.reuse.is_some() {
            return Err(fatal(msg::incompatible("-m", "-C")));
        }
        if args.reedit.is_some() {
            return Err(fatal(msg::incompatible("-m", "-c")));
        }
    }
    if matches!(args.fixup, Some((FixupKind::Reword, _))) {
        if args.patch.is_some() || args.all || args.include || args.only {
            return Err(fatal(msg::REWORD_WITH_CONTENTS));
        }
        if let Some(p) = args.paths.first() {
            return Err(fatal(msg::reword_with_path(p)));
        }
        // A reword commit takes only a message.
        args.only = true;
    }
    // amend! and reword commits may leave the tree alone.
    if matches!(args.fixup, Some((FixupKind::Amend | FixupKind::Reword, _))) {
        args.allow_empty = true;
    }
    if args.reset_author && args.author.is_some() {
        return Err(fatal(msg::RESET_AUTHOR_AND_AUTHOR));
    }
    let picking = ferabido_refs::read_root_ref_text(
        &repo.setup.cwd.join(&repo.setup.git_dir),
        "CHERRY_PICK_HEAD",
    )
    .ok()
        .and_then(|s| ObjectId::from_hex(repo.hash, s.trim_end().as_bytes()).ok())
        .is_some();
    if args.reset_author
        && !(args.amend || args.reuse.is_some() || args.reedit.is_some() || picking)
    {
        return Err(fatal(msg::RESET_AUTHOR_ONLY_WITH));
    }
    if args.include && args.only {
        return Err(fatal(msg::INCLUDE_AND_ONLY));
    }
    if args.all && args.include {
        return Err(fatal(msg::INCLUDE_AND_ALL));
    }
    if args.all && args.only {
        return Err(fatal(msg::ONLY_AND_ALL));
    }
    if args.paths.is_empty()
        && (args.include || (args.only && !(args.amend || args.allow_empty)))
    {
        return Err(fatal(msg::NO_PATHS));
    }
    if args.all && !args.paths.is_empty() {
        return Err(fatal(msg::paths_with_all(&args.paths[0])));
    }
    let sign = signing::resolve(&repo.config, args.gpg_sign.clone());
    let cleanup_cfg = args
        .cleanup
        .clone()
        .or_else(|| config_str(&repo, "commit.cleanup"));
    let cleanup = match cleanup_cfg.as_deref() {
        None => Cleanup::Default,
        Some(m) => Cleanup::parse(m).ok_or_else(|| fatal(msg::invalid_cleanup(m)))?,
    };
    let untracked = match args
        .untracked
        .clone()
        .or_else(|| config_str(&repo, "status.showuntrackedfiles"))
    {
        None => Untracked::Normal,
        Some(m) => untracked_mode(&m).ok_or_else(|| fatal(msg::invalid_untracked(&m)))?,
    };
    warn_comment_char_auto(&repo);
    // The commits named on the command line.
    let reuse_name = args.reuse.clone().or_else(|| args.reedit.clone());
    let reused = match &reuse_name {
        Some(n) => Some(lookup_commit(&mut repo, n)?),
        None => None,
    };
    // git looks these up only once the index is prepared.
    let fixup_lookup = match &args.fixup {
        Some((kind, n)) => lookup_commit(&mut repo, n).map(|c| Some((*kind, c.1))),
        None => Ok(None),
    };
    let squash_lookup = match &args.squash {
        Some(n) => lookup_commit(&mut repo, n).map(Some),
        None => Ok(None),
    };
    let repo = repo;
    let verbose = args.verbose.unwrap_or_else(|| {
        repo.config
            .get("commit.verbose")
            .and_then(|e| e.value.as_ref())
            .map_or(0, |v| {
                // A boolean or an integer (git_config_bool_or_int).
                ferabido_config::value::parse_int(v, ferabido_config::value::IntWidth::I32)
                    .ok()
                    .and_then(|n| i32::try_from(n).ok())
                    .or_else(|| ferabido_config::value::parse_bool(Some(v)).map(i32::from))
                    .unwrap_or(0)
            })
    });
    let git_dir = repo.setup.cwd.join(&repo.setup.git_dir);
    // Concluding a cherry-pick: CHERRY_PICK_HEAD names the picked commit,
    // whose author the commit keeps.
    let pseudo_head = |name: &str| -> Option<ObjectId> {
        ferabido_refs::read_root_ref_text(&git_dir, name)
            .ok()
            .and_then(|s| ObjectId::from_hex(repo.hash, s.trim_end().as_bytes()).ok())
    };
    let cherry_pick_head = pseudo_head("CHERRY_PICK_HEAD");
    let reverting = pseudo_head("REVERT_HEAD").is_some();
    let rebasing = crate::rebase::in_progress(&git_dir);
    if cherry_pick_head.is_some() && args.amend {
        return Err(fatal(if rebasing {
            msg::AMEND_DURING_REBASE
        } else {
            msg::AMEND_DURING_CHERRY_PICK
        }));
    }
    if cherry_pick_head.is_some() && !args.paths.is_empty() && !args.include {
        return Err(fatal(if rebasing {
            msg::PARTIAL_DURING_REBASE
        } else {
            msg::PARTIAL_DURING_CHERRY_PICK
        }));
    }
    let picked_commit = match cherry_pick_head {
        Some(id) => match repo.read_object(&id) {
            Some(Object::Commit(c)) => Some(c),
            _ => None,
        },
        None => None,
    };
    // Concluding a merge: MERGE_HEAD names the other parents.
    let merge_heads: Vec<ObjectId> = std::fs::read(git_dir.join("MERGE_HEAD"))
        .map(|d| {
            d.split(|&b| b == b'\n')
                .filter_map(|l| ObjectId::from_hex(repo.hash, l.trim_ascii()).ok())
                .collect()
        })
        .unwrap_or_default();
    let merging = !merge_heads.is_empty();
    if merging && args.amend {
        return Err(fatal(msg::AMEND_DURING_MERGE));
    }
    if merging && !args.paths.is_empty() && !args.include {
        return Err(fatal(msg::PARTIAL_DURING_MERGE));
    }

    // The commit being replaced (amend) and the parents.
    let old_commit = match (args.amend, head) {
        (true, Some(h)) => match repo.read_object(&h) {
            Some(Object::Commit(c)) => Some(c),
            _ => return Err(fatal(msg::NOTHING_TO_AMEND)),
        },
        _ => None,
    };
    let parents: Vec<ObjectId> = match &old_commit {
        Some(c) => c.parents().unwrap_or_default(),
        None => head.into_iter().chain(merge_heads.iter().copied()).collect(),
    };
    let tree_id_of = |id: &ObjectId| -> Option<ObjectId> {
        match repo.read_object(id) {
            Some(Object::Commit(c)) => c.tree().ok(),
            _ => None,
        }
    };
    // The files of a commit's tree; the directories `sparse` (an index
    // read with `read_index_sparse`) holds as sparse directory entries
    // are kept whole, as the index has them.
    let tree_of = |id: &ObjectId, sparse: Option<&Index>| -> Result<Flat, Die> {
        let mut flat = Flat::new();
        if let Some(t) = tree_id_of(id) {
            match sparse.filter(|i| i.is_sparse()) {
                Some(i) => tree_changes::flatten_tree_sparse(&repo, &t, i, &mut flat)?,
                None => tree_changes::flatten_tree(&repo, &t, &mut flat)?,
            }
        }
        Ok(flat)
    };
    let base_tree = parents
        .first()
        .and_then(tree_id_of)
        .unwrap_or_else(|| ObjectId::empty_tree(repo.hash));

    // Identities. The author comes from the amended commit or the one of
    // -C/-c, unless --reset-author.
    let env = SystemEnv::default();
    let icfg = IdentConfig::from_config(&repo.config).map_err(|p| {
        eprint!("{}", p.stderr_text());
        Die::Exit(ferabido_options::EXIT_FATAL)
    })?;
    let resolver = Resolver::new(&icfg, &env);
    // A dry run only shows the status: no identity is needed for it.
    let strictness = if args.dry_run {
        Strictness::Lenient
    } else {
        Strictness::Strict
    };
    let ident = |role| {
        resolver.ident(role, strictness).map_err(|e| {
            eprint!("{}", e.stderr_text());
            Die::Exit(ferabido_options::EXIT_FATAL)
        })
    };
    // git resolves the author first unless it is given or reused.
    let author_from_env = args.author.is_none()
        && (args.reset_author || (reused.is_none() && old_commit.is_none() && picked_commit.is_none()));
    if author_from_env {
        ident(Role::Author)?;
    }
    let committer_ident = ident(Role::Committer)?;
    let committer_implicit = !resolver.is_explicit(Role::Committer);
    let committer = signature_from(&committer_ident.to_bstring())?;
    // `--fixup` makes a new commit even with `--amend`: the author is not
    // taken over (observed with the git binary).
    let author_commit = reused
        .as_ref()
        .map(|(_, c)| c)
        .or(old_commit.as_ref().filter(|_| args.fixup.is_none()))
        .or(picked_commit.as_ref());
    let author_from_commit = author_commit.is_some() && !args.reset_author;
    let mut author_parts: (Vec<u8>, Vec<u8>, u64, i32) = match author_commit {
        Some(c) if !args.reset_author => {
            let a = c
                .author()
                .and_then(|a| a.to_owned())
                .ok_or_else(|| fatal(msg::NOTHING_TO_AMEND))?;
            if a.name.is_empty() {
                return Err(fatal(ferabido_ident::messages::empty_ident_name(&lossy(&a.email))));
            }
            let (t, tz) = sig_time(&a);
            (a.name, a.email, t, tz)
        }
        _ => {
            let a = ident(Role::Author)?;
            (a.name.to_vec(), a.email.to_vec(), a.time, a.tz)
        }
    };
    if let Some(a) = &args.author {
        let raw = crate::argv::bytes(a);
        let parsed = raw
            .iter()
            .position(|&b| b == b'<')
            .and_then(|lt| raw[lt..].iter().position(|&b| b == b'>').map(|gt| (lt, lt + gt)))
            .map(|(lt, gt)| {
                (
                    ferabido_ident::ident::sanitize(&raw[..lt]).to_vec(),
                    ferabido_ident::ident::sanitize(&raw[lt + 1..gt]).to_vec(),
                )
            });
        let (n, e) = match parsed {
            Some(p) => p,
            None => {
                let mailmap = crate::history::mailmap::Mailmap::load_for(ctx)?;
                find_author(&repo, &mailmap, a).ok_or_else(|| fatal(msg::no_existing_author(a)))?
            }
        };
        author_parts.0 = n;
        author_parts.1 = e;
    }
    // A bad --date fails only after the trees are written (as in git).
    let forced_date = args.date.as_deref().map(parse_force_date);
    if let Some(Ok((t, tz))) = &forced_date {
        author_parts.2 = *t;
        author_parts.3 = *tz;
    }
    let plain_fixup = matches!(args.fixup, Some((FixupKind::Fixup, _)));
    let use_editor = args
        .edit
        .unwrap_or(!(has_m || has_f || args.reuse.is_some() || plain_fixup));
    // The hooks see the author and, without an editor, `GIT_EDITOR=:`.
    let git_hooks = crate::hooks::for_repo(ctx, &repo.setup, &repo.config)?;
    let mut hook_env: Vec<(String, String)> = vec![
        ("GIT_AUTHOR_NAME".into(), lossy(&author_parts.0)),
        ("GIT_AUTHOR_EMAIL".into(), lossy(&author_parts.1)),
        (
            "GIT_AUTHOR_DATE".into(),
            format!("@{}", ferabido_date::format_raw(author_parts.2, author_parts.3)),
        ),
    ];
    if !use_editor {
        hook_env.push(("GIT_EDITOR".into(), ":".into()));
    }
    let hook_opts = |index_file: &Path, hook_args: &[&str]| {
        let mut o = RunOptions::with_args(hook_args.iter().copied());
        o.env = hook_env
            .iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        o.env.push(("GIT_INDEX_FILE".into(), index_file.into()));
        o
    };
    // The index to commit.
    let root = repo.work_tree()?;
    let (mut index, index_mtime) = repo.read_index_sparse()?;
    // Sparse directory entries stay when they hold what the parent has
    // there and no paths are picked file by file.
    if args.patch.is_some() || !args.paths.is_empty() || args.only {
        crate::sparse_index::expand(&repo, &mut index)?;
    } else {
        crate::sparse_index::expand_unless_same(&repo, &mut index, Some(base_tree))?;
    }
    // The parent's tree as a flat list, read only when needed (the
    // status, an empty commit, the summary): with a sparse index at once,
    // as its sparse directories stand then.
    let base_sparse = index.is_sparse();
    let mut base: Option<Flat> = match parents.first() {
        Some(p) if base_sparse => Some(tree_of(p, Some(&index))?),
        Some(_) => None,
        None => Some(Flat::new()),
    };
    macro_rules! base {
        () => {{
            if base.is_none() {
                base = Some(match parents.first() {
                    Some(p) => tree_of(p, None)?,
                    None => Flat::new(),
                });
            }
            base.as_ref().expect("loaded")
        }};
    }
    let head_flat = match head {
        Some(h) if !args.paths.is_empty() || args.only => tree_of(&h, None)?,
        _ => Flat::new(),
    };
    let checker = repo.checker(index_mtime)?;
    let mut commit_index: Option<Index> = None;
    // With -a, -i and -o the updated index is only written once the
    // commit is made (git keeps it locked until then).
    let mut deferred = false;
    if let Some((context, inter_hunk)) = args.patch {
        // The hunks are selected into a copy of the index, which replaces
        // the index once the commit is made.
        index = patch_index(ctx, &repo, &args, context, inter_hunk)?;
        args.paths.clear();
        deferred = true;
    }
    if args.all {
        deferred = update_all(&repo, &checker, &root, &mut index)?;
    } else if !args.paths.is_empty() {
        let opts = ParseOptions {
            prefix: repo.prefix(),
            root: Some(root.as_os_str().as_encoded_bytes().to_vec()),
            globals: repository::pathspec_globals(ctx),
            implicit_base: ferabido_pathspec::ImplicitBase::Top,
            ..Default::default()
        };
        let pathspec = Pathspec::parse(&args.paths, &opts).map_err(|e| Die::from_error(&e))?;
        let pathspec = pathspec.strip_gitlink_slashes(|p| {
            index
                .entries()
                .iter()
                .any(|e| e.mode.is_gitlink() && e.path() == p)
        });
        let mut candidates: BTreeSet<Vec<u8>> = index
            .entries()
            .iter()
            .map(|e| e.path().to_vec())
            .collect();
        candidates.extend(head_flat.keys().cloned());
        let mut seen = vec![false; pathspec.items().len()];
        let matched: Vec<Vec<u8>> = candidates
            .into_iter()
            .filter(|p| pathspec.match_path_seen(p, &mut seen).is_some())
            // Skip-worktree entries match but are not committed.
            .filter(|p| {
                !index
                    .get(p, ferabido_index::Stage::MERGED)
                    .is_some_and(|e| e.flags.skip_worktree)
            })
            .collect();
        if let Some(item) = pathspec.unmatched(&seen).next() {
            return Err(Die::Error(
                ferabido_pathspec::messages::did_not_match_known_to_git(item.original()),
                if args.include { 128 } else { 1 },
            ));
        }
        for p in &matched {
            update_path(&repo, &checker, &root, &mut index, p)?;
        }
        deferred = true;
        if !args.include {
            let trust_exec = repo.stat_options().file_mode;
            let mut temp = index_from_flat(repo.hash, &head_flat)?;
            for p in &matched {
                temp.remove_path(p);
                for e in index.entries_for_path(p) {
                    let mut e = e.clone();
                    // The path is added to the temporary index afresh, as
                    // from the work tree: without `core.fileMode` the
                    // executable bit is that of the entry in HEAD, not of
                    // the real index.
                    if !trust_exec && e.mode.is_file() {
                        e.mode = match head_flat.get(p) {
                            Some(h) if IndexMode(h.mode).is_file() => IndexMode(h.mode),
                            _ => IndexMode::FILE,
                        };
                    }
                    temp.add(e, crate::index_config::add_options())
                        .map_err(|err| Die::from_error(&err))?;
                }
            }
            commit_index = Some(temp);
        }
    } else if args.only {
        commit_index = Some(index_from_flat(repo.hash, &head_flat)?);
        // git writes the (refreshed) index too, once the commit is made.
        deferred = true;
    }
    // git writes the trees of the index it keeps and records them in its
    // cache tree (rev-list --indexed-objects and later write-trees use it).
    if !index.has_conflicts() {
        // The valid parts of the old cache tree move into the new one.
        let old = index.take_cache_tree();
        let cached =
            ferabido_commit::write_tree_cached_from(repo.odb(), &index, old, &Default::default())
                .ok()
                .and_then(|(_, c)| c);
        index.set_cache_tree(cached);
    }
    if commit_index.is_none()
        && index.has_conflicts()
        && args.dry_run
        && !matches!(args.format, FORMAT_SHORT | FORMAT_PORCELAIN)
    {
        // A dry run shows the long status with the unmerged paths, as
        // `git status` does, and fails.
        let mut argv = vec!["status".to_owned()];
        if let Some(mode) = &args.untracked {
            argv.push(format!("--untracked-files={mode}"));
        }
        let _ = super::status::run(ctx, &argv)?;
        return Ok(1);
    }
    if commit_index.as_ref().unwrap_or(&index).has_conflicts() {
        let mut listed = Vec::new();
        let mut last: Option<&[u8]> = None;
        for e in commit_index.as_ref().unwrap_or(&index).entries() {
            if e.stage().get() != 0 && last != Some(e.path()) {
                listed.extend_from_slice(b"U\t");
                listed.extend_from_slice(&crate::quote::relative_to(e.path(), &repo.prefix()));
                listed.push(b'\n');
                last = Some(e.path());
            }
        }
        let _ = ferabido_fs::stdio::stdout().write_all(&listed);
        let _ = ferabido_fs::stdio::stdout().flush();
        eprintln!("error: {}", msg::UNMERGED);
        advisor
            .advise_without_footer(Advice::ResolveConflict, msg::UNMERGED_HINT)
            .map_err(Die::Fatal)?;
        return Err(fatal(msg::UNRESOLVED));
    }

    // git writes the index (refreshed, racy entries smudged) and the trees
    // before it looks for changes and asks for the message, and before it
    // rejects `-m` with `--fixup=amend:`/`reword:`; a --fixup or --squash
    // target that does not exist fails only after that.
    if !deferred && !args.all && !args.only {
        write_index(&repo, &mut index, index_mtime)?;
    } else if deferred || args.all {
        // git locks the index before it does anything else with the
        // result (the lock is taken again when the index is written), so
        // a lock that cannot be taken fails first.
        let path = ferabido_fs::path::join(&repo.setup.cwd, repo.index_path());
        let probe = ferabido_fs::LockFile::acquire(&path, &repo.index_lock_options())
            .map_err(|e| Die::from_error(&e))?;
        probe.rollback();
    }
    // An amend! message comes from the target commit (checked once the
    // index is prepared, as in git).
    if has_m {
        match &args.fixup {
            Some((FixupKind::Amend, _)) => {
                return Err(fatal(msg::incompatible("-m", "--fixup:amend")));
            }
            Some((FixupKind::Reword, _)) => {
                return Err(fatal(msg::incompatible("-m", "--fixup:reword")));
            }
            _ => {}
        }
    }
    let fixup_target = fixup_lookup?;
    let squash_target = squash_lookup?;

    let renames_key = if repo.config.get("status.renames").is_some() {
        "status.renames"
    } else {
        "diff.renames"
    };
    let renames = !matches!(config_bool(&repo, renames_key), Some(false));
    let hints = advisor.enabled(Advice::StatusHints).map_err(Die::Fatal)?;
    // The status header (branch, tracking, detached-at name) is only
    // worked out when something shows it.
    let header_cell = std::cell::OnceCell::new();
    let header = || -> &wt_status::Header {
        header_cell.get_or_init(|| {
            let mut header = wt_status::header(&repo, head);
            header.merging = merging;
            header.amend = args.amend;
            // Amending a root commit compares with nothing, like a first commit.
            header.initial |= args.amend && parents.is_empty();
            header
        })
    };
    let prefix = repo.prefix();
    let quote_high = repo.quote_path();

    if args.dry_run {
        let commit_index = commit_index.as_ref().unwrap_or(&index);
        let base = base!();
        let staged = tree_changes::diff(&repo, base, &wt_status::index_flat(commit_index), renames);
        let committable = !staged.is_empty() || parents.len() > 1;
        let collected =
            wt_status::collect(&repo, base, commit_index, index_mtime, untracked, renames)?;
        let mut out = Vec::new();
        if args.format == FORMAT_SHORT || args.format == FORMAT_PORCELAIN {
            let relative = args.format == FORMAT_SHORT
                && !args.nul
                && config_bool(&repo, "status.relativepaths").unwrap_or(true);
            out = dry_run::short(
                &collected,
                branch_info.as_ref(),
                args.nul,
                quote_high,
                if relative { prefix.clone() } else { Vec::new() },
            );
        } else {
            let last = (!committable).then(|| {
                wt_status::nothing_line(&collected, header(), untracked, args.amend, hints)
            });
            out.extend_from_slice(&wt_status::render(
                &collected,
                header(),
                &Render {
                    hints,
                    branch_hints: hints,
                    comment: None,
                    prefix: &prefix,
                    quote_high,
                    last,
                    untracked_not_listed: untracked == Untracked::No,
                    sparse: super::status::sparse_percent(&repo, commit_index),
                },
            ));
            if verbose > 0 {
                out.extend_from_slice(&verbose::staged_diff(
                    &repo,
                    &base_tree,
                    commit_index,
                    false,
                )?);
            }
        }
        let mut o = ferabido_fs::stdio::stdout().lock();
        let _ = o.write_all(&out);
        let _ = o.flush();
        return Ok(if committable { 0 } else { 1 });
    }

    // The hooks read (and may change) the index being committed: the
    // index file itself, or, while the command holds `index.lock`, a copy
    // of the updated index in the lock file (`-a`, `-i`) or a temporary
    // index of the partial commit (`-o`).
    let verify = !args.no_verify;
    let wants = |e: &str| git_hooks.exists(e);
    let need_index = (verify && (wants("pre-commit") || wants("commit-msg")))
        || wants("prepare-commit-msg");
    let mut hook_index = HookIndex::default();
    let hook_index_file = if need_index && (deferred || commit_index.is_some()) {
        hook_index.prepare(&repo, &index, commit_index.as_ref())?
    } else {
        repo.index_path()
    };
    if verify {
        let outcome = crate::hooks::run(&git_hooks, "pre-commit", &hook_opts(&hook_index_file, &[]))?;
        if outcome.ran > 0 {
            if !outcome.ok() {
                return Ok(1);
            }
            // Take over what the hook changed.
            let reread = |p: &Path| {
                crate::sparse_index::read_file(p, repo.hash, &Default::default())
                    .map_err(|e| Die::from_error(&e))
            };
            if let Some(temp) = &hook_index.temp {
                commit_index = Some(reread(temp)?);
            } else if hook_index.lock.is_some() {
                index = reread(&hook_index_file)?;
            } else {
                index = repo.read_index()?.0;
            }
            // The index the hook left is compared file by file.
            if let Some(p) = parents.first().filter(|_| base_sparse && !index.is_sparse()) {
                base = Some(tree_of(p, None)?);
            }
        }
    }

    // The message, from the first source that has one.
    let mut message: Vec<u8> = Vec::new();
    // The second and third argument of prepare-commit-msg.
    let mut source: Vec<String> = Vec::new();
    let mut template: Option<Vec<u8>> = None;
    if let Some((_, sq)) = &squash_target {
        message.extend_from_slice(b"squash! ");
        message.extend_from_slice(&cmsg::subject(sq.message()));
        message.extend_from_slice(b"\n\n");
        source.push("message".into());
    }
    match &fixup_target {
        Some((FixupKind::Fixup, c)) => {
            message.extend_from_slice(b"fixup! ");
            message.extend_from_slice(&cmsg::subject(c.message()));
            message.extend_from_slice(b"\n\n");
            source.push("message".into());
        }
        Some((_, c)) => {
            message.extend_from_slice(b"amend! ");
            message.extend_from_slice(&cmsg::subject(c.message()));
            message.extend_from_slice(b"\n\n");
            let body = c.message();
            if body.starts_with(b"amend! ") {
                message.extend_from_slice(without_first_line(body));
            } else {
                message.extend_from_slice(body);
            }
            source.push("message".into());
        }
        None => {}
    }
    let mut given: Vec<u8> = Vec::new();
    for piece in &args.pieces {
        match piece {
            Piece::Message(m) => {
                if !given.is_empty() {
                    given.push(b'\n');
                }
                given.extend_from_slice(&crate::argv::bytes(m));
                if !given.is_empty() && !given.ends_with(b"\n") {
                    given.push(b'\n');
                }
            }
            Piece::File(f) => {
                if f == "-" {
                    std::io::stdin()
                        .read_to_end(&mut given)
                        .map_err(|_| fatal(msg::COULD_NOT_READ_STDIN))?;
                } else {
                    let path = Path::new(f);
                    let path = if ferabido_fs::path::is_absolute(path) {
                        path.to_path_buf()
                    } else {
                        os_path(&root, &prefix).join(path)
                    };
                    let data = std::fs::read(ferabido_fs::path::native_open_path(&path)).map_err(|e| {
                        fatal(msg::could_not_read_log(f, &crate::global::strerror(&e)))
                    })?;
                    given.extend_from_slice(&data);
                }
            }
        }
    }
    if !args.pieces.is_empty() {
        message.extend_from_slice(&given);
        if source.is_empty() {
            source.push("message".into());
        }
    } else if let Some((id, c)) = &reused {
        // `--squash X -C X` does not repeat the message.
        if squash_target.as_ref().is_none_or(|(sq, _)| sq != id) {
            message.extend_from_slice(c.message());
        }
        if source.is_empty() {
            source = vec!["commit".into(), reuse_name.clone().unwrap_or_default()];
        }
    } else if fixup_target.is_some() {
    } else if let Some(c) = &old_commit {
        message.extend_from_slice(c.message());
        source = vec!["commit".into(), "HEAD".into()];
    } else if merging {
        message.extend(std::fs::read(git_dir.join("MERGE_MSG")).unwrap_or_default());
        source.push("merge".into());
    } else if let Ok(squash) = std::fs::read(git_dir.join("SQUASH_MSG")) {
        // `merge --squash` left the message (and, after conflicts, the
        // "Conflicts:" block in MERGE_MSG).
        message.extend(squash);
        message.extend(std::fs::read(git_dir.join("MERGE_MSG")).unwrap_or_default());
        source.push("squash".into());
    } else if let Ok(data) = std::fs::read(git_dir.join("MERGE_MSG")) {
        // A cherry-pick or revert left its message.
        message.extend(data);
        source.push("merge".into());
    } else if use_editor {
        if let Some(path) = &template_file {
            let data = std::fs::read(path).map_err(|e| {
                let shown = match &args.template {
                    Some(t) => t.clone(),
                    None => path.display().to_string(),
                };
                fatal(msg::could_not_read_template(
                    &shown,
                    &crate::global::strerror(&e),
                ))
            })?;
            message.extend_from_slice(&data);
            if source.is_empty() {
                source.push("template".into());
            }
            template = Some(data);
        }
    }

    let commit_index = commit_index.as_ref().unwrap_or(&index);
    let tree = super::write_tree::write_tree_or(&repo, commit_index, false, None, || {
        Die::Error(msg::ERROR_BUILDING_TREES.into(), 1)
    })?;
    if let Some(Err(e)) = forced_date {
        return Err(e);
    }

    let author = signature_from(&ident_line(
        &author_parts.0,
        &author_parts.1,
        author_parts.2,
        author_parts.3,
    ))?;

    // An amended or reused commit keeps its author date; it is shown like
    // a differing one (observed with the git binary).
    let show_author_date = author_from_commit || args.date.is_some();

    // Something is staged when the tree differs from the parent's (the
    // tree leaves intent-to-add entries out, as the comparison does). A
    // merge (new or amended) is made even when its tree equals the first
    // parent's.
    let committable = tree != base_tree || parents.len() > 1;


    let mode = cleanup.resolve(use_editor);
    if use_editor && cleanup != Cleanup::Verbatim && template.is_none() {
        message = cmsg::stripspace(&message, None);
    }
    let comment = if use_editor {
        comment_string(&repo, &message)?
    } else {
        comment_string(&repo, b"")?
    };
    let trailer_conf = if args.signoff || !args.trailers.is_empty() {
        let (conf, warnings) = ferabido_trailer::Config::from_config(&repo.config).map_err(|entry| {
            let name = String::from_utf8_lossy(&entry.name).into_owned();
            crate::comment::bad_entry(&entry, &crate::messages::comment::missing_value(&name))
        })?;
        for w in warnings {
            eprintln!("warning: {w}");
        }
        conf
    } else {
        ferabido_trailer::Config::default()
    };
    if args.signoff {
        message = ferabido_trailer::append_signoff(
            &message,
            &signoff_line(&committer),
            &trailer_conf,
            comment.as_bytes(),
        );
    }
    let editmsg = git_dir.join("COMMIT_EDITMSG");

    let include_status = args
        .status
        .or_else(|| config_bool(&repo, "commit.status"))
        .unwrap_or(true);
    if use_editor {
        let mut file = message.clone();
        let notice = if merging {
            Some(msg::MERGE_NOTICE)
        } else if cherry_pick_head.is_some() {
            Some(msg::CHERRY_PICK_NOTICE)
        } else {
            None
        };
        if let (true, Some(notice)) = (include_status, notice) {
            for l in notice.lines() {
                file.extend_from_slice(comment.as_bytes());
                if !l.is_empty() && !l.starts_with('\t') {
                    file.push(b' ');
                }
                file.extend_from_slice(l.as_bytes());
                file.push(b'\n');
            }
            file.push(b'\n');
        }
        if include_status {
            file.push(b'\n');
            let mut lines: Vec<String> = Vec::new();
            if cleanup == Cleanup::Scissors {
                lines.push(cmsg::SCISSORS.trim_start().to_owned());
                lines.extend(msg::SCISSORS_HELP.lines().map(str::to_owned));
            } else if mode == Cleanup::Strip {
                lines.extend(msg::instructions_strip(&comment, args.allow_empty_message).lines().map(str::to_owned));
            } else {
                lines.extend(msg::instructions_keep(&comment, args.allow_empty_message).lines().map(str::to_owned));
            }
            let mut idents = Vec::new();
            if author.name != committer.name || author.email != committer.email {
                idents.push(msg::template_author(&name_email(&author)));
            }
            if show_author_date {
                idents.push(msg::template_date(&show_date(&author)));
            }
            if committer_implicit {
                idents.push(msg::template_committer(&name_email(&committer)));
            }
            if !idents.is_empty() {
                lines.push(String::new());
                lines.extend(idents);
            }
            lines.push(String::new());
            for l in lines {
                file.extend_from_slice(comment.as_bytes());
                if !l.is_empty() {
                    file.push(b' ');
                }
                file.extend_from_slice(l.as_bytes());
                file.push(b'\n');
            }
            let collected =
                wt_status::collect(&repo, base!(), commit_index, index_mtime, untracked, renames)?;
            file.extend_from_slice(&wt_status::render(
                &collected,
                header(),
                &Render {
                    hints: false,
                    branch_hints: hints,
                    comment: Some(&comment),
                    prefix: &prefix,
                    quote_high,
                    // Amending to an empty commit says so.
                    last: (args.amend && !committable).then(|| {
                        wt_status::nothing_line(&collected, header(), untracked, true, false)
                    }),
                    untracked_not_listed: untracked == Untracked::No,
                    sparse: super::status::sparse_percent(&repo, commit_index),
                },
            ));
            if verbose > 0 {
                // With --cleanup=scissors the line is already at the top.
                if cleanup != Cleanup::Scissors {
                    file.extend_from_slice(cmsg::scissors_line(&comment).as_bytes());
                    file.push(b'\n');
                    for l in msg::SCISSORS_HELP.lines() {
                        file.extend_from_slice(comment.as_bytes());
                        file.push(b' ');
                        file.extend_from_slice(l.as_bytes());
                        file.push(b'\n');
                    }
                }
                file.extend_from_slice(&verbose::template_diff(
                    &repo,
                    &base_tree,
                    commit_index,
                    verbose,
                    &comment,
                )?);
            }
        }
        std::fs::write(&editmsg, &file).map_err(|e| Die::from_error(&e))?;
    } else {
        // Comment lines go only once the message is read back (git
        // writes them, e.g. the "Conflicts:" block of a cherry-pick).
        let written = match mode {
            Cleanup::Strip | Cleanup::Scissors => cmsg::stripspace(&message, None),
            m => cmsg::cleanup(&message, m, &comment),
        };
        std::fs::write(&editmsg, &written).map_err(|e| Die::from_error(&e))?;
    }
    if !args.trailers.is_empty() {
        let data = std::fs::read(&editmsg).map_err(|e| Die::from_error(&e))?;
        let new: Vec<ferabido_trailer::NewTrailer> = args
            .trailers
            .iter()
            .map(|t| ferabido_trailer::NewTrailer::new(&crate::argv::bytes(t)[..]))
            .collect();
        let opts = ferabido_trailer::Options {
            no_divider: true,
            comment: comment.as_bytes().into(),
            ..Default::default()
        };
        let mut on_error = |m: &str| eprintln!("error: {m}");
        let mut out = ferabido_trailer::process(&data, &trailer_conf, &opts, &new, &mut on_error);
        // A message without a final newline (`--cleanup=verbatim`) gets
        // the trailers on the next line, without the empty line before
        // them (observed with the git binary).
        if !data.is_empty() && !data.ends_with(b"\n") {
            let mut ended = data.clone();
            ended.push(b'\n');
            let mut separated = ended.clone();
            separated.push(b'\n');
            if out.starts_with(&separated) {
                let rest = out.split_off(separated.len());
                out = ended;
                out.extend_from_slice(&rest);
            }
        }
        std::fs::write(&editmsg, &out).map_err(|e| Die::from_error(&e))?;
    }
    // Nothing to commit: git has written COMMIT_EDITMSG by now.
    if !committable && !args.allow_empty {
        let collected =
            wt_status::collect(&repo, base!(), commit_index, index_mtime, untracked, renames)?;
        if args.amend {
            eprintln!("{}", msg::AMEND_EMPTY);
        }
        if cherry_pick_head.is_some() {
            // A pick of the rebase (REBASE_HEAD names the same commit),
            // not a cherry-pick run during one.
            let rebase_pick = pseudo_head("REBASE_HEAD") == cherry_pick_head;
            let skip = if rebase_pick && crate::rebase::in_progress(&git_dir) {
                crate::messages::rebase::EMPTY_SKIP
            } else {
                msg::EMPTY_CHERRY_PICK_SKIP
            };
            eprintln!("{}\n{}", msg::EMPTY_CHERRY_PICK, skip);
        }
        let last = wt_status::nothing_line(&collected, header(), untracked, args.amend, hints);
        let text = wt_status::render(
            &collected,
            header(),
            &Render {
                hints,
                branch_hints: hints,
                comment: None,
                prefix: &prefix,
                quote_high,
                last: Some(last),
                untracked_not_listed: false,
                sparse: super::status::sparse_percent(&repo, commit_index),
            },
        );
        let mut o = ferabido_fs::stdio::stdout().lock();
        let _ = o.write_all(&text);
        let _ = o.flush();
        return Ok(1);
    }
    let editmsg_shown = ferabido_fs::path::join(&repo.setup.git_dir, "COMMIT_EDITMSG");
    let editmsg_arg = editmsg_shown.to_string_lossy().into_owned();
    {
        let mut pcm_args = vec![editmsg_arg.as_str()];
        pcm_args.extend(source.iter().map(String::as_str));
        let outcome = crate::hooks::run(
            &git_hooks,
            "prepare-commit-msg",
            &hook_opts(&hook_index_file, &pcm_args),
        )?;
        if !outcome.ok() {
            return Ok(1);
        }
    }
    if use_editor {
        let editor = ferabido_ident::editor::editor(&repo.config, &env).map_err(|p| {
            eprint!("{}", p.stderr_text());
            Die::Exit(ferabido_options::EXIT_FATAL)
        })?;
        let opts = ferabido_ident::editor::LaunchOptions {
            hint: advisor
                .enabled(Advice::WaitingForEditor)
                .map_err(Die::Fatal)?,
            env: ctx.child_env(),
            cwd: None,
        };
        if let Err(e) = crate::callbacks::launch_editor(editor.as_deref(), &editmsg, &opts) {
            eprint!("{}", e.stderr_text());
            eprintln!("{}", msg::SUPPLY_MESSAGE);
            return Ok(1);
        }
    }
    if verify {
        let outcome = crate::hooks::run(
            &git_hooks,
            "commit-msg",
            &hook_opts(&hook_index_file, &[editmsg_arg.as_str()]),
        )?;
        if !outcome.ok() {
            return Ok(1);
        }
    }
    let message = std::fs::read(&editmsg).map_err(|e| Die::from_error(&e))?;
    drop(hook_index);

    let mut cleaned = message.clone();
    if use_editor && (cleanup == Cleanup::Scissors || (verbose > 0 && include_status)) {
        cmsg::cut_at_scissors(&mut cleaned, &comment);
    }
    let cleaned = cmsg::cleanup(&cleaned, mode, &comment);
    let strip_comments = (mode == Cleanup::Strip).then_some(comment.as_bytes());
    if let Some(t) = &template {
        if cleanup != Cleanup::Verbatim {
            let t = cmsg::cleanup(t, mode, &comment);
            if let Some(rest) = cleaned.strip_prefix(&t[..]) {
                if cmsg::is_empty(rest, strip_comments) {
                    eprintln!("{}", msg::TEMPLATE_UNTOUCHED);
                    return Ok(1);
                }
            }
        }
    }
    // A verbatim message counts as empty only when it has no bytes at all.
    let empty = if mode == Cleanup::Verbatim {
        cleaned.is_empty()
    } else {
        cmsg::is_empty(&cleaned, strip_comments)
    };
    if !args.allow_empty_message && empty {
        eprintln!("{}", msg::EMPTY_MESSAGE);
        return Ok(1);
    }
    if matches!(fixup_target, Some((FixupKind::Amend | FixupKind::Reword, _)))
        && !args.allow_empty_message
        && cleaned.starts_with(b"amend! ")
        && cmsg::is_empty(without_first_line(&cleaned), strip_comments)
    {
        eprintln!("{}", msg::EMPTY_BODY);
        return Ok(1);
    }

    // The objects and the ref update.
    let encoding = ferabido_porcelain::commit::commit_encoding(&repo.config);
    let new = ferabido_commit::NewCommit {
        tree,
        parents: &parents,
        author: &author,
        committer: &committer,
        encoding: encoding.as_deref(),
        message: &cleaned,
    };
    let prepared = ferabido_porcelain::commit::prepare(&new).map_err(crate::repo_objects::die)?;
    if prepared.not_utf8 {
        eprintln!("{}", ferabido_commit::messages::NOT_UTF8_WARNING);
    }
    // The summary shows the message as stored (converted to UTF-8).
    let stored_subject = cmsg::subject(prepared.commit.message());
    let concludes = ferabido_porcelain::commit::Concludes {
        amend: args.amend,
        merge: merging,
        cherry_pick: cherry_pick_head.is_some(),
        revert: reverting,
        rebase: cherry_pick_head.is_some() && crate::rebase::in_progress(&git_dir),
        initial: parents.is_empty(),
    };
    // GIT_REFLOG_ACTION replaces the "commit (...)" prefix (the sequencer
    // sets it when it lets `git commit` edit a picked commit).
    let action_env = crate::argv::env_string("GIT_REFLOG_ACTION").filter(|a| !a.is_empty());
    let mut sign_payload = |payload: &[u8]| -> Result<Vec<u8>, SignError> {
        let sign = sign.as_ref().expect("signing asked for");
        let settings = signing::Settings::from_config(&repo.config).map_err(SignError::Die)?;
        let ident = format!(
            "{} <{}>",
            String::from_utf8_lossy(&committer.name),
            String::from_utf8_lossy(&committer.email)
        );
        let key = signing::signing_key(&settings, sign, &ident)?;
        signing::sign_buffer(&settings, payload, &key)
    };
    let setup = &repo.setup;
    let config = refs_support::load_config(ctx, setup)?;
    let store = refs_support::ref_store(setup, &config);
    let objects = Objects::open(setup);
    let mut hooks = UpdateHooks::new(setup, &config, &objects);
    let recorded = ferabido_porcelain::commit::record(
        repo.odb(),
        &store,
        &mut hooks,
        prepared.commit,
        ferabido_porcelain::commit::Record {
            git_dir: &git_dir,
            head,
            concludes,
            reflog_kind: action_env.as_deref(),
            subject: Some(&prepared.subject),
            sign: if sign.is_some() {
                Some(&mut sign_payload)
            } else {
                None
            },
        },
    );
    let oid = match recorded {
        Ok(oid) => oid,
        Err(RecordError::Sign(SignError::Failed)) => {
            return Err(fatal(crate::messages::signing::FAILED_TO_WRITE_COMMIT));
        }
        Err(RecordError::Sign(SignError::Die(d))) => return Err(d),
        Err(RecordError::Write(e)) => return Err(Die::from_error(&e)),
        Err(RecordError::Ref(e)) => return Err(Die::from_error(&e)),
    };
    if deferred {
        write_index(&repo, &mut index.clone(), index_mtime)?;
    }
    ferabido_porcelain::commit::after_commit(
        &mut AfterSteps {
            ctx,
            repo: &repo,
            hooks: &git_hooks,
            hook_opts: &hook_opts(&repo.index_path(), &[]),
            author: &author,
            quiet: args.quiet,
        },
        head.filter(|_| args.amend),
        oid,
        args.no_post_rewrite,
    )?;
    if args.quiet {
        super::merge::apply_merge_autostash(ctx, &git_dir)?;
        return Ok(0);
    }
    let mut out = Vec::new();
    let branch = match repo.refs.head_target() {
        Some(target) => target.strip_prefix("refs/heads/").unwrap_or(&target).to_string(),
        None => msg::DETACHED_HEAD.to_owned(),
    };
    out.push(b'[');
    out.extend_from_slice(branch.as_bytes());
    if head.is_none() {
        out.extend_from_slice(msg::ROOT_COMMIT.as_bytes());
    }
    out.push(b' ');
    out.extend_from_slice(repo.abbrev(&oid, repo.default_abbrev()).as_bytes());
    out.extend_from_slice(b"] ");
    out.extend_from_slice(&stored_subject);
    out.push(b'\n');
    if author.name != committer.name || author.email != committer.email {
        out.extend_from_slice(msg::summary_author(&stored_name_email(&author)).as_bytes());
        out.push(b'\n');
    }
    if show_author_date {
        out.extend_from_slice(msg::summary_date(&show_date(&author)).as_bytes());
        out.push(b'\n');
    }
    if committer_implicit {
        out.extend_from_slice(msg::summary_committer(&stored_name_email(&committer)).as_bytes());
        out.push(b'\n');
        if advisor.enabled(Advice::ImplicitIdentity).map_err(Die::Fatal)? {
            out.extend_from_slice(msg::IMPLICIT_IDENT_ADVICE.as_bytes());
        }
    }
    if parents.len() < 2 {
        // The summary detects renames even with diff.renames=false. Without
        // a sparse index only the parts of the trees that differ are read.
        let pairs = if base_sparse {
            tree_changes::diff(&repo, base!(), &wt_status::index_flat(commit_index), true)
        } else {
            let (old, new) = tree_changes::changed_flats(&repo, &base_tree, &tree)?;
            tree_changes::diff(&repo, &old, &new, true)
        };
        out.extend_from_slice(&diff_summary(&repo, &pairs, quote_high));
    }
    let mut o = ferabido_fs::stdio::stdout().lock();
    let _ = o.write_all(&out);
    let _ = o.flush();
    drop(o);
    // The commit concludes a merge made with --autostash.
    super::merge::apply_merge_autostash(ctx, &git_dir)?;
    Ok(0)
}

/// What `git commit` does after the commit
/// ([`ferabido_porcelain::commit::after_commit`]).
struct AfterSteps<'a> {
    ctx: &'a Context,
    repo: &'a Repo,
    hooks: &'a ferabido_hook::Hooks,
    hook_opts: &'a RunOptions<'a>,
    author: &'a Signature,
    quiet: bool,
}

impl ferabido_porcelain::commit::AfterCommit for AfterSteps<'_> {
    type Error = Die;

    fn rerere(&mut self) -> Result<(), Die> {
        crate::rerere::auto_in(self.ctx, self.repo, None)
    }

    fn post_commit(&mut self) -> Result<(), Die> {
        crate::hooks::run(self.hooks, "post-commit", self.hook_opts).map(|_| ())
    }

    fn copy_notes(&mut self, old: &ObjectId, new: &ObjectId) -> Result<(), Die> {
        crate::notes::rewrite_after(
            self.ctx,
            "amend",
            &[(*old, *new)],
            &crate::messages::notes::added_by("commit --amend"),
            Some(self.author),
        )
    }

    fn post_rewrite(&mut self, input: &[u8]) -> Result<(), Die> {
        crate::hooks::run(
            self.hooks,
            "post-rewrite",
            &RunOptions::with_args(["amend"]).stdin(ferabido_hook::Input::Data(input)),
        )
        .map(|_| ())
    }

    fn auto_gc(&mut self) {
        crate::maintenance::run_auto_quiet(self.ctx, self.quiet);
    }
}
