// SPDX-License-Identifier: MIT
//! `git merge` (Documentation/git-merge.adoc, merge-options.adoc,
//! config/merge.adoc, git-fmt-merge-msg.adoc), part of #57.
//!
//! - Fast-forward (`--ff`, `--no-ff`, `--ff-only`, `merge.ff`), "Already
//!   up to date.", merges into an unborn branch;
//! - true merges with the `ort` engine of `ferabido-merge` (also as `-s
//!   recursive`, and as `-s subtree` with the trees shifted), `-s ours`,
//!   `-s resolve` and the trivial in-index merge (`merge/resolve.rs`),
//!   custom strategies (`git-merge-<name>` programs), trying several
//!   strategies and keeping the best result, `-X ours|theirs|
//!   diff-algorithm=...|ignore-*|subtree[=<path>]`,
//!   `--allow-unrelated-histories`; the index and work tree move from
//!   `HEAD` to the result with a two-way merge (`ferabido-unpack`), refusing
//!   with git's messages when local changes or untracked files would be
//!   lost, then the conflicted paths get their stages 1 to 3;
//! - the merge commit with git's default message (fmt-merge-msg rules,
//!   `merge.log`/`--log`, `merge.suppressDest`, `--into-name`), `-m`,
//!   `-F`, `-e`/`--no-edit`, `--cleanup`, `--signoff`, `--no-commit`,
//!   `--squash` (`SQUASH_MSG`);
//! - the state files `MERGE_HEAD`, `MERGE_MSG` (with the "Conflicts:"
//!   block), `MERGE_MODE`, `AUTO_MERGE`, `ORIG_HEAD`; `--abort` (a
//!   `reset --merge`), `--continue` (a `commit`), `--quit`;
//! - the diffstat (`--stat`, `-n`, `--compact-summary`, `merge.stat`),
//!   the reflog entries ("merge <name>: Fast-forward", "... Merge made by
//!   the 'ort' strategy.", `GIT_REFLOG_ACTION`),
//!   `branch.<name>.mergeOptions`, merging the upstream without
//!   arguments (`merge.defaultToUpstream`), `FETCH_HEAD`, suggestions of
//!   remote-tracking branches for unknown names;
//! - several heads: heads contained in `HEAD` or in another head are
//!   dropped; the rest is merged with a simple `octopus` (one head after
//!   the other, fast-forwarding while nothing was merged, conflicts only
//!   in the last one), the strategy from `-s`, `pull.twohead` or
//!   `pull.octopus`;
//! - hooks `pre-merge-commit`, `prepare-commit-msg`, `commit-msg`
//!   (`--no-verify`) and `post-merge`;
//! - `--autostash` (`merge.autoStash`): local changes are stashed before
//!   the index and work tree move (`MERGE_AUTOSTASH`) and applied when
//!   the merge is done; a merge that stops before its commit leaves the
//!   stash to the `commit` that concludes it, `--abort` applies it,
//!   `--quit` keeps it in the stash list.
//!
//! The behaviour was checked against the `git` binary with differential
//! tests (`tests/merge.rs`).
//!
//! `-S`/`commit.gpgSign` sign the merge commit and `--verify-signatures`
//! checks the merged commits ([`crate::signing`]).
//!
//! Not yet: `-X renormalize` and merge attributes (#153).
//! The octopus messages are ferabido's own approximation.

#[path = "merge/attrs.rs"]
pub(crate) mod attrs;
#[path = "merge/message.rs"]
pub(crate) mod message;
#[path = "merge/resolve.rs"]
pub(crate) mod resolve;

use std::io::Write as _;
use std::path::{Path, PathBuf};

use ferabido_commit::message::Cleanup;
use ferabido_config::SystemEnv;
use ferabido_fs::LockFile;
use ferabido_hash::ObjectId;
use ferabido_hook::RunOptions;
use ferabido_ident::ident::{IdentConfig, Resolver as IdentResolver, Role, Strictness};
use ferabido_index::{AddOptions, Entry, Index, Stage};
use ferabido_merge::MergeResult;
use ferabido_porcelain::merge::session;
use ferabido_object::{ObjectKind, Signature};
use ferabido_unpack::{Merge, Porcelain, Worktree};
use ferabido_worktree::stat::smudge_racy_entries;

use self::message::Head;
use crate::commands::read_tree::{lock_failed, path_options, unpack_failed};
use crate::diff::collect::TreeDiff;
use crate::diff::options::{DiffOpts, Formats};
use crate::diff::output::Output;
use crate::messages::merge as msg;
use crate::prelude::*;
use crate::refs_support::{self, Objects, UpdateHooks};
use crate::repo::Mode;
use crate::repository::Repo;


const FF_NO: i32 = 0;
const FF_ALLOW: i32 = 1;
const FF_ONLY: i32 = 2;

/// `--log` without a number (and `merge.log=true`).
const DEFAULT_LOG: usize = 20;

/// The command line.
struct Args {
    stat: i32,
    compact: i32,
    log: i32,
    squash: bool,
    commit: i32,
    edit: i32,
    cleanup: Option<String>,
    ff: i32,
    strategies: Vec<String>,
    xopts: Vec<String>,
    messages: Vec<String>,
    file: Option<String>,
    into_name: Option<String>,
    quiet: bool,
    abort: bool,
    quit: bool,
    cont: bool,
    allow_unrelated: bool,
    /// `-S[<key>]` (`Some(Some(_))`) or `--no-gpg-sign` (`Some(None)`).
    gpg_sign: Option<Option<crate::signing::Sign>>,
    /// The resolved signing request (with `commit.gpgSign`).
    sign: Option<crate::signing::Sign>,
    verify_signatures: i32,
    /// `--[no-]rerere-autoupdate`.
    rerere: Option<bool>,
    autostash: i32,
    overwrite_ignore: bool,
    signoff: bool,
    verify: bool,
    heads: Vec<String>,
}

fn parse_args(argv: &[String]) -> Result<Args, Die> {
    let stat = Cell::new(-1);
    let compact = Cell::new(-1);
    let log = Cell::new(-1);
    let squash = Cell::new(-1);
    let commit = Cell::new(-1);
    let edit = Cell::new(-1);
    let cleanup = RefCell::new(None);
    let ff = Cell::new(-1);
    let rerere = Cell::new(-1);
    let verify_signatures = Cell::new(-1);
    let strategies = RefCell::new(Vec::new());
    let xopts = RefCell::new(Vec::new());
    let messages = RefCell::new(Vec::new());
    let file = RefCell::new(None);
    let into_name = RefCell::new(None);
    let verbose = Cell::new(0);
    let quiet = Cell::new(0);
    let abort = Cell::new(0);
    let quit = Cell::new(0);
    let cont = Cell::new(0);
    let allow_unrelated = Cell::new(0);
    let progress = Cell::new(-1);
    let gpg_sign: RefCell<Option<Option<crate::signing::Sign>>> = RefCell::new(None);
    let autostash = Cell::new(-1);
    let overwrite_ignore = Cell::new(1);
    let signoff = Cell::new(false);
    let verify = Cell::new(1);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::set_int('n', None, &stat, msg::HELP_N, 0).noneg(),
            Opt::bool(None, "stat", &stat, msg::HELP_STAT),
            Opt::bool(None, "summary", &stat, msg::HELP_SUMMARY),
            Opt::bool(None, "compact-summary", &compact, msg::HELP_COMPACT_SUMMARY),
            Opt::callback(None, "log", Some("n"), msg::HELP_LOG, |v, unset| {
                let n = match (v, unset) {
                    (_, true) => 0,
                    (None, false) => DEFAULT_LOG as i32,
                    (Some(v), false) => v
                        .parse::<i32>()
                        .map_err(|_| CallbackError::Error(msg::LOG_NOT_A_NUMBER.to_owned()))?,
                };
                log.set(n);
                Ok(())
            })
            .optional(None),
            Opt::bool(None, "squash", &squash, msg::HELP_SQUASH),
            Opt::bool(None, "commit", &commit, msg::HELP_COMMIT),
            Opt::bool('e', "edit", &edit, msg::HELP_EDIT),
            Opt::string(None, "cleanup", &cleanup, "mode", msg::HELP_CLEANUP),
            Opt::set_int(None, "ff", &ff, msg::HELP_FF, FF_ALLOW),
            Opt::set_int(None, "ff-only", &ff, msg::HELP_FF_ONLY, FF_ONLY).noneg(),
            Opt::bool(None, "rerere-autoupdate", &rerere, msg::HELP_RERERE),
            Opt::bool(
                None,
                "verify-signatures",
                &verify_signatures,
                msg::HELP_VERIFY_SIGNATURES,
            ),
            Opt::string_list('s', "strategy", &strategies, "strategy", msg::HELP_STRATEGY),
            Opt::string_list(
                'X',
                "strategy-option",
                &xopts,
                "option=value",
                msg::HELP_STRATEGY_OPTION,
            ),
            Opt::string_list('m', "message", &messages, "message", msg::HELP_MESSAGE),
            Opt::string('F', "file", &file, "path", msg::HELP_FILE).noneg(),
            Opt::string(None, "into-name", &into_name, "name", msg::HELP_INTO_NAME),
            Opt::verbose(&verbose, msg::HELP_VERBOSE),
            Opt::quiet(&quiet, msg::HELP_QUIET),
            Opt::bool(None, "abort", &abort, msg::HELP_ABORT),
            Opt::bool(None, "quit", &quit, msg::HELP_QUIT),
            Opt::bool(None, "continue", &cont, msg::HELP_CONTINUE),
            Opt::bool(
                None,
                "allow-unrelated-histories",
                &allow_unrelated,
                msg::HELP_ALLOW_UNRELATED,
            ),
            Opt::bool(None, "progress", &progress, msg::HELP_PROGRESS),
            Opt::callback('S', "gpg-sign", Some("key-id"), msg::HELP_GPG_SIGN, |v, unset| {
                *gpg_sign.borrow_mut() = Some((!unset).then(|| crate::signing::Sign::from_arg(v)));
                Ok(())
            })
            .optional(None),
            Opt::bool(None, "autostash", &autostash, msg::HELP_AUTOSTASH),
            Opt::bool(
                None,
                "overwrite-ignore",
                &overwrite_ignore,
                msg::HELP_OVERWRITE_IGNORE,
            ),
            Opt::flag(None, "signoff", &signoff, msg::HELP_SIGNOFF),
            Opt::set_int(None, "no-verify", &verify, msg::HELP_NO_VERIFY, 0).noneg(),
            Opt::set_int(None, "verify", &verify, msg::HELP_VERIFY, 1).noneg(),
        ],
    );
    let heads = parser.parse(argv)?.args;
    let usage_error = |m: &str| Die::from(parser.usage_msg(m));
    let (abort, quit, cont) = (abort.get() == 1, quit.get() == 1, cont.get() == 1);
    for (set, name) in [(abort, "--abort"), (quit, "--quit"), (cont, "--continue")] {
        if set && !heads.is_empty() {
            return Err(usage_error(&msg::expects_no_arguments(name)));
        }
    }
    if abort as u8 + quit as u8 + cont as u8 > 1 {
        let name = if abort { "--abort" } else { "--quit" };
        return Err(usage_error(&msg::expects_no_arguments(name)));
    }
    drop(parser);
    Ok(Args {
        stat: stat.get(),
        compact: compact.get(),
        log: log.get(),
        squash: squash.get() == 1,
        commit: commit.get(),
        edit: edit.get(),
        cleanup: cleanup.into_inner(),
        ff: ff.get(),
        strategies: strategies.into_inner(),
        xopts: xopts.into_inner(),
        messages: messages.into_inner(),
        file: file.into_inner(),
        into_name: into_name.into_inner(),
        quiet: quiet.get() > 0,
        abort,
        quit,
        cont,
        allow_unrelated: allow_unrelated.get() == 1,
        gpg_sign: gpg_sign.into_inner(),
        sign: None,
        verify_signatures: verify_signatures.get(),
        rerere: crate::rerere::flag(rerere.get()),
        autostash: autostash.get(),
        overwrite_ignore: overwrite_ignore.get() != 0,
        signoff: signoff.get(),
        verify: verify.get() != 0,
        heads,
    })
}

/// `@{-<n>}` at the start of `name` replaced by the branch it stands for,
/// as git names the merged commit (`@{-1}~1` is merged as `other~1`).
fn expand_previous(repo: &Repo, name: &str) -> String {
    let Some(rest) = name.strip_prefix("@{-") else {
        return name.to_owned();
    };
    let Some((n, tail)) = rest.split_once('}') else {
        return name.to_owned();
    };
    match n
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
        .and_then(|n| crate::switch_branch::previous_checkout(repo, n))
    {
        Some(branch) => format!("{branch}{tail}"),
        None => name.to_owned(),
    }
}

fn fatal(s: impl Into<String>) -> Die {
    Die::Fatal(s.into())
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Everything a merge needs besides the arguments; the command line's
/// [`session::Host`].
struct Session<'a> {
    ctx: &'a Context,
    repo: Repo,
    args: Args,
    git_dir: PathBuf,
    /// `HEAD`'s branch (full name), `None` when detached.
    branch: Option<String>,
    /// The options of the merge session (head and action set later).
    opts: session::Options,
}

/// The stash of a merge with `--autostash` that is over: `MERGE_AUTOSTASH`
/// is applied (kept in the stash list on conflicts) and removed.
pub(crate) fn apply_merge_autostash(ctx: &Context, git_dir: &Path) -> Result<(), Die> {
    match take_merge_autostash(git_dir) {
        Some(stash) => crate::rebase::apply_autostash(ctx, &stash),
        None => Ok(()),
    }
}

/// The stash recorded in `MERGE_AUTOSTASH`, which is removed.
pub(crate) fn take_merge_autostash(git_dir: &Path) -> Option<String> {
    session::take_autostash(git_dir)
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    if argv.len() == 2 && (argv[1] == "-h" || argv[1] == "--help-all") {
        parse_args(argv)?;
    }
    let repo = Repo::open(ctx, Mode::Required)?;
    let branch = repo.refs.head_target();
    // branch.<name>.mergeOptions come before the command line.
    let mut full = vec![argv[0].clone()];
    if let Some(b) = branch.as_deref().and_then(|b| b.strip_prefix("refs/heads/")) {
        let key = crate::tracking::branch_key(b, "mergeoptions");
        if let Some(v) = repo.config.get(&key).and_then(|e| e.value.as_ref()) {
            full.extend(lossy(v).split_whitespace().map(str::to_owned));
        }
    }
    full.extend(argv.iter().skip(1).cloned());
    let args = parse_args(&full)?;
    repo.work_tree()?;
    let git_dir = repo.setup.cwd.join(&repo.setup.git_dir);

    if args.abort {
        if !git_dir.join("MERGE_HEAD").exists() {
            return Err(fatal(msg::NO_MERGE_TO_ABORT));
        }
        drop(repo);
        // The autostash is applied after the reset (which would otherwise
        // keep it in the stash list).
        let stash = take_merge_autostash(&git_dir);
        let code = super::reset::run(ctx, &["reset".to_owned(), "--merge".to_owned()])?;
        if let Some(stash) = stash {
            if code == 0 {
                crate::rebase::apply_autostash(ctx, &stash)?;
            } else {
                // Not applied: the stash is kept like before.
                let _ = std::fs::write(git_dir.join("MERGE_AUTOSTASH"), format!("{stash}\n"));
            }
        }
        return Ok(code);
    }
    if args.quit {
        for f in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "MERGE_RR", "AUTO_MERGE"] {
            let _ = ferabido_refs::remove_root_ref_file(&git_dir, f);
        }
        if let Ok(data) = ferabido_refs::read_root_ref_text(&git_dir, "MERGE_AUTOSTASH") {
            let _ = ferabido_refs::remove_root_ref_file(&git_dir, "MERGE_AUTOSTASH");
            if !data.trim().is_empty() {
                crate::rebase::store_autostash(ctx, data.trim())?;
            }
        }
        return Ok(0);
    }
    if args.cont {
        if !git_dir.join("MERGE_HEAD").exists() {
            return Err(fatal(msg::NO_MERGE_IN_PROGRESS));
        }
        drop(repo);
        return super::commit::run(ctx, &["commit".to_owned()]);
    }

    let ff_config = match repo.config.get("merge.ff").and_then(|e| e.value.as_ref()) {
        Some(v) if v.eq_ignore_ascii_case(b"only") => FF_ONLY,
        Some(v) => match ferabido_config::value::parse_bool(Some(v)) {
            Some(false) => FF_NO,
            _ => FF_ALLOW,
        },
        None => FF_ALLOW,
    };
    let mut args = args;
    if args.ff < 0 {
        args.ff = ff_config;
    }
    if args.squash {
        if args.ff == FF_NO {
            return Err(fatal(msg::incompatible("--squash", "--no-ff")));
        }
        if args.commit == 1 {
            return Err(fatal(msg::incompatible("--squash", "--commit")));
        }
    }
    args.sign = crate::signing::resolve(&repo.config, args.gpg_sign.clone());
    if args.verify_signatures == -1 {
        args.verify_signatures = i32::from(
            repo.config
                .bool("merge.verifysignatures")
                .ok()
                .flatten()
                .unwrap_or(false),
        );
    }
    let autostash = match args.autostash {
        -1 => repo
            .config
            .bool("merge.autostash")
            .ok()
            .flatten()
            .unwrap_or(false),
        v => v == 1,
    };

    // A merge or cherry-pick in progress, or conflicts in the index. The
    // index read stays for the merge's own read of it.
    if repo.peek_index_sparse(Index::has_conflicts)? {
        eprintln!("error: {}", msg::UNMERGED);
        ctx.advisor(&repo.config)?
            .advise_without_footer(Advice::ResolveConflict, crate::messages::commit::UNMERGED_HINT)
            .map_err(Die::Fatal)?;
        return Err(fatal(crate::messages::commit::UNRESOLVED));
    }
    if git_dir.join("MERGE_HEAD").exists() {
        return Err(fatal(msg::NOT_CONCLUDED));
    }
    if ferabido_refs::root_ref_exists(&git_dir, "CHERRY_PICK_HEAD") {
        return Err(fatal(msg::NOT_CONCLUDED_CHERRY_PICK));
    }

    // The strategy.
    check_strategies(ctx, &args.strategies)?;

    // Any value but a false one shows the diffstat, "compact" the compact
    // summary (config/merge.adoc).
    let (stat_config, compact_config) =
        match repo.config.get("merge.stat").and_then(|e| e.value.as_ref()) {
            Some(v) if v.eq_ignore_ascii_case(b"compact") => (true, true),
            Some(v) => (
                !matches!(ferabido_config::value::parse_bool(Some(v)), Some(false)),
                false,
            ),
            None => (true, false),
        };
    let (mut show_stat, mut compact) = match args.stat {
        -1 => (stat_config, compact_config),
        v => (v == 1, false),
    };
    match args.compact {
        1 => (show_stat, compact) = (true, true),
        0 => compact = false,
        _ => {}
    }
    let log = match args.log {
        -1 => ferabido_porcelain::merge::message::log_limit(&repo.config, &["merge.log"]),
        v => usize::try_from(v).unwrap_or(0),
    };

    let cleanup = match args
        .cleanup
        .clone()
        .or_else(|| {
            repo.config
                .get("commit.cleanup")
                .and_then(|e| e.value.as_ref())
                .map(|v| lossy(v))
        })
        .as_deref()
    {
        None => Cleanup::Default,
        Some(m) => {
            Cleanup::parse(m).ok_or_else(|| fatal(crate::messages::commit::invalid_cleanup(m)))?
        }
    };
    let opts = session::Options {
        head: None,
        branch: branch.clone(),
        action: String::new(),
        fast_forward: match args.ff {
            FF_NO => session::FastForward::Never,
            FF_ONLY => session::FastForward::Only,
            _ => session::FastForward::Allow,
        },
        squash: args.squash,
        commit: args.commit != 0,
        allow_unrelated: args.allow_unrelated,
        strategies: args.strategies.clone(),
        strategy_options: args.xopts.clone(),
        quiet: args.quiet,
        show_stat,
        compact,
        cleanup,
        log,
        signoff: args.signoff,
        verify: args.verify,
        edit: use_editor(&args),
        autostash,
        verify_signatures: args.verify_signatures == 1,
        into_name: args.into_name.clone(),
        message_given: !args.messages.is_empty(),
    };
    let mut s = Session {
        ctx,
        repo,
        args,
        git_dir,
        branch,
        opts,
    };
    s.merge()
}

/// Whether the merge commit is edited: `-e`/`--no-edit`, else when
/// no message was given and standard input and output are terminals
/// (unless `GIT_MERGE_AUTOEDIT=no`).
fn use_editor(args: &Args) -> bool {
    match args.edit {
        -1 => {
            use std::io::IsTerminal as _;
            args.messages.is_empty()
                && args.file.is_none()
                && std::io::stdin().is_terminal()
                && ferabido_fs::stdio::is_terminal()
                && std::env::var("GIT_MERGE_AUTOEDIT").as_deref() != Ok("no")
        }
        v => v == 1,
    }
}

impl Session<'_> {
    /// The commits named on the command line (or the upstream).
    fn heads(&mut self) -> Result<Vec<Head>, Die> {
        let names = if self.args.heads.is_empty() {
            vec![self.upstream()?]
        } else {
            self.args.heads.clone()
        };
        let mut heads = Vec::new();
        for name in names {
            if name == "FETCH_HEAD" {
                heads.extend(self.fetch_heads()?);
                continue;
            }
            let given = name;
            let name = self.expand_upstream(&given)?;
            let name = expand_previous(&self.repo, &name);
            let mut r = crate::revision::resolver(&mut self.repo);
            let found = r.resolve(&name).ok().and_then(|res| {
                r.peel_to(res.oid, ObjectKind::Commit, Some(&name))
                    .map(|c| (res.oid, c))
            });
            let Some((object, commit)) = found else {
                eprintln!("{}", msg::not_something_we_can_merge(&name));
                self.suggest(&name);
                return Err(Die::Exit(1));
            };
            let mut head = message::name_head(&self.repo, &name, object, commit);
            // The reflog and the conflict labels keep the name as given.
            head.arg = given;
            heads.push(head);
        }
        Ok(heads)
    }

    /// `[<branch>]@{upstream}` (`@{u}`) at the start of `name` replaced by
    /// the short name of the upstream, as the reference `git` names the
    /// merged commit (`new@{u}~1` is merged as `origin/side~1`). `name`
    /// unchanged when it has no such part; a branch without a usable
    /// upstream is fatal.
    fn expand_upstream(&mut self, name: &str) -> Result<String, Die> {
        let unchanged = || Ok(name.to_owned());
        let Some(at) = name.find("@{") else {
            return unchanged();
        };
        let Some(close) = name[at..].find('}') else {
            return unchanged();
        };
        let mark = name[at + 2..at + close].to_ascii_lowercase();
        if mark != "u" && mark != "upstream" {
            return unchanged();
        }
        let branch = match &name[..at] {
            "" => match self
                .branch
                .as_deref()
                .and_then(|b| b.strip_prefix("refs/heads/"))
            {
                Some(b) => b.to_owned(),
                None => return unchanged(),
            },
            b => b.to_owned(),
        };
        if self.repo.resolve(&format!("refs/heads/{branch}")).is_none() {
            return Err(fatal(ferabido_revwalk::revision::messages::no_such_branch(
                &branch,
            )));
        }
        let config = &self.repo.config;
        let b = ferabido_remote::BranchConfig::from_config(config, &ferabido_bstr::to_bytes(&branch))
            .map_err(|e| Die::from_error(&e))?;
        let remotes = ferabido_remote::Remotes::from_config(config).map_err(|e| Die::from_error(&e))?;
        let full = ferabido_remote::upstream_ref(&remotes, Some(&self.repo.setup.git_dir), Some(&b))
            .map_err(|e| Die::from_error(&e))?;
        let full = ferabido_bstr::from_vec(full.into());
        let short = ["refs/heads/", "refs/tags/", "refs/remotes/"]
            .iter()
            .find_map(|p| full.strip_prefix(p))
            .unwrap_or(&full);
        Ok(format!("{short}{}", &name[at + close + 1..]))
    }

    /// Remote-tracking branches with the name the user may have meant.
    fn suggest(&self, name: &str) {
        let suffix = format!("/{name}");
        let found: Vec<String> = self
            .repo
            .refs
            .list("refs/remotes/")
            .into_iter()
            .map(|(r, _)| r)
            .filter(|r| r.ends_with(&suffix))
            .map(|full| {
                let short = full.trim_start_matches("refs/remotes/");
                if message::dwim(&self.repo, short).as_deref() == Some(full.as_str()) {
                    short.to_owned()
                } else {
                    full.trim_start_matches("refs/").to_owned()
                }
            })
            .collect();
        if found.is_empty() {
            return;
        }
        let mut text = String::from("\n");
        text.push_str(if found.len() == 1 {
            msg::DID_YOU_MEAN_ONE
        } else {
            msg::DID_YOU_MEAN_MANY
        });
        for f in &found {
            text.push_str("\n\t");
            text.push_str(f);
        }
        eprintln!("{text}");
    }

    /// The heads of `FETCH_HEAD` marked for merging.
    fn fetch_heads(&mut self) -> Result<Vec<Head>, Die> {
        let path = ferabido_fs::path::join(&self.git_dir, "FETCH_HEAD");
        let data = std::fs::read(&path).map_err(|e| {
            let shown = ferabido_fs::path::join(&self.repo.setup.git_dir, "FETCH_HEAD");
            fatal(msg::could_not_open_for_reading(
                &shown.to_string_lossy(),
                &crate::global::strerror(&e),
            ))
        })?;
        let mut heads = Vec::new();
        for line in data.split(|&b| b == b'\n') {
            let mut parts = line.splitn(3, |&b| b == b'\t');
            let (Some(id), Some(flag), Some(desc)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if !flag.is_empty() {
                continue;
            }
            let Ok(id) = ObjectId::from_hex(self.repo.hash, id) else {
                continue;
            };
            let Some(commit) = self.repo.peel_to(id, ObjectKind::Commit) else {
                eprintln!("{}", msg::not_something_we_can_merge(&id.to_hex()));
                return Err(Die::Exit(1));
            };
            heads.push(Head {
                arg: id.to_hex(),
                name: lossy(desc),
                kind: message::Kind::Fetch,
                commit,
                tag_message: match self.repo.read_object(&id) {
                    Some(ferabido_object::Object::Tag(t)) => Some(t.message().to_vec()),
                    _ => None,
                },
                signed_tag: message::signed_tag(&self.repo, id, commit),
                misplaced_tag: false,
            });
        }
        Ok(heads)
    }

    /// `merge` without arguments: the upstream of the current branch.
    fn upstream(&self) -> Result<String, Die> {
        let enabled = self
            .repo
            .config
            .bool("merge.defaulttoupstream")
            .ok()
            .flatten()
            .unwrap_or(true);
        if !enabled {
            return Err(fatal(msg::NO_COMMIT_SPECIFIED));
        }
        let Some(branch) = self
            .branch
            .as_deref()
            .and_then(|b| b.strip_prefix("refs/heads/"))
        else {
            return Err(fatal(msg::NO_CURRENT_BRANCH));
        };
        let config = &self.repo.config;
        let b = ferabido_remote::BranchConfig::from_config(config, &ferabido_bstr::to_bytes(branch))
            .map_err(|e| Die::from_error(&e))?;
        let Some(remote) = &b.remote else {
            return Err(fatal(msg::NO_REMOTE));
        };
        let Some(merge) = b.merge.first() else {
            return Err(fatal(msg::NO_DEFAULT_UPSTREAM));
        };
        let remotes = ferabido_remote::Remotes::from_config(config).map_err(|e| Die::from_error(&e))?;
        match ferabido_remote::upstream_ref(&remotes, Some(&self.repo.setup.git_dir), Some(&b)) {
            Ok(r) => Ok(ferabido_bstr::from_vec(r.into())),
            Err(_) => Err(fatal(msg::no_remote_tracking_branch(
                &ferabido_bstr::from_bytes(merge),
                &ferabido_bstr::from_bytes(remote),
            ))),
        }
    }

    fn merge(&mut self) -> CmdResult {
        let heads = self.heads()?;
        self.opts.action =
            crate::argv::env_string("GIT_REFLOG_ACTION").unwrap_or_else(|| session::action(&heads));
        self.opts.head = self
            .repo
            .resolve("HEAD")
            .filter(|_| self.repo.refs.resolve("HEAD").is_some())
            .and_then(|h| self.repo.peel_to(h, ObjectKind::Commit));
        let opts = self.opts.clone();
        match session::run(self, opts, heads)? {
            session::Outcome::Conflicts { .. } | session::Outcome::NotCommitted => Ok(1),
            session::Outcome::Refused => Err(Die::Exit(1)),
            session::Outcome::Failed { .. } => Err(Die::Exit(2)),
            _ => Ok(0),
        }
    }

    /// Moves the index and work tree from `old` to `new` (trees) and, for a
    /// merge result, records the conflicted paths' stages. Refusals are
    /// printed and end in `Die::Exit(1)`.
    fn move_to(&self, old: ObjectId, new: ObjectId, result: Option<&MergeResult>) -> Result<(), Die> {
        let repo = &self.repo;
        let work_tree = repo.work_tree()?;
        let index_path = repo.setup.cwd.join(repo.index_path());
        let lock = LockFile::acquire(&index_path, &repo.index_lock_options()).map_err(lock_failed)?;
        let (mut index, mtime) = repo.read_index_sparse()?;
        let checker = repo.checker(mtime)?;
        crate::switch_branch::refresh_stat_repo(repo, &mut index, &checker);
        let mut excludes = crate::commands::add::build_excludes(repo, &work_tree);
        let wt = Worktree {
            root: &work_tree,
            checker: &checker,
            sink: &crate::callbacks::stderr_sink(),
        };
        let sparse_patterns = crate::sparse::load(repo);
        // Conflicted paths are written even outside the sparse checkout.
        let mut visible: Vec<Vec<u8>> = result
            .map(|r| r.conflicts.iter().map(|c| c.path.clone()).collect())
            .unwrap_or_default();
        visible.sort();
        let sparse_dirs = crate::sparse_index::sparse_dirs();
        let mut opts = ferabido_unpack::Options {
            sparse: sparse_patterns.as_ref(),
            sparse_dirs: &sparse_dirs,
            visible: &visible,
            update: true,
            show_all_errors: true,
            keep_folded_directory_entries: true,
            paths: path_options(repo),
            excludes: self.args.overwrite_ignore.then_some(&mut excludes),
            ..ferabido_unpack::Options::default()
        };
        let merge = Merge::TwoWay { old, new };
        let plan = match ferabido_unpack::plan(repo.odb(), &index, &merge, Some(&wt), &mut opts) {
            Ok(p) => p,
            Err(ferabido_unpack::Error::Rejected(r)) => {
                for m in r.porcelain_messages(Porcelain::Merge) {
                    eprintln!("error: {m}");
                }
                if r.aborts() {
                    eprintln!("{}", ferabido_unpack::messages::ABORTING);
                }
                return Err(Die::Exit(1));
            }
            Err(e) => return Err(unpack_failed(e)),
        };
        crate::sparse_index::unpacked();
        let conv = crate::convert::Converter::checkout(repo, plan.index())?;
        let applied = plan.apply(repo.odb(), &wt, &conv);
        crate::switch_branch::drop_aside(index);
        crate::sparse::print_warnings(&applied.sparse_warnings, true);
        let mut index = applied.index;
        if let Some(result) = result {
            repo.converter()?.use_index(&index);
            add_conflicts(&mut index, result)?;
            if let Some(reference) = mtime {
                let _ = smudge_racy_entries(&mut index, reference, &checker);
            }
            crate::switch_branch::write_index(repo, &index, lock)?;
        } else {
            crate::switch_branch::smudge_and_write_index(repo, index, mtime, &checker, lock)?;
        }
        if !applied.errors.is_empty() {
            for e in &applied.errors {
                eprintln!("error: {e}");
            }
            return Err(Die::Exit(128));
        }
        Ok(())
    }

    /// Hook options with git's environment for merge hooks.
    fn hook_opts<'h>(
        &self,
        args: &[&str],
        editor: Option<bool>,
        index: bool,
        action: &str,
    ) -> RunOptions<'h> {
        let mut o = RunOptions::with_args(args.iter().copied());
        o.env.push(("GIT_REFLOG_ACTION".into(), action.to_owned().into()));
        if editor == Some(false) {
            o.env.push(("GIT_EDITOR".into(), ":".into()));
        }
        if index {
            o.env
                .push(("GIT_INDEX_FILE".into(), self.repo.index_path().into()));
        }
        o
    }
}

impl session::Host for Session<'_> {
    type Error = Die;

    fn repo(&self) -> &ferabido_porcelain::Repo {
        &self.repo
    }

    fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    fn fatal(&mut self, message: String) -> Die {
        Die::Fatal(message)
    }

    fn fatal_noted(&mut self, message: String, notes: Vec<std::path::PathBuf>) -> Die {
        let d = Die::Fatal(message);
        if notes.is_empty() {
            d
        } else {
            Die::Noted {
                notes,
                inner: Box::new(d),
            }
        }
    }

    fn unpack_error(&mut self, error: ferabido_unpack::Error) -> Die {
        unpack_failed(error)
    }

    fn out(&mut self, line: &str) {
        println!("{line}");
    }

    fn out_raw(&mut self, text: &[u8]) {
        let mut o = ferabido_fs::stdio::stdout().lock();
        let _ = o.write_all(text);
        let _ = o.flush();
    }

    fn err(&mut self, line: &str) {
        let _ = ferabido_fs::stdio::stdout().flush();
        eprintln!("{line}");
    }

    fn abbrev(&self, id: &ObjectId) -> String {
        self.repo.abbrev(id, self.repo.default_abbrev())
    }

    fn path_options(&self) -> ferabido_index::PathOptions {
        crate::index_config::path_options()
    }

    fn advise_diverging(&mut self) -> Result<(), Die> {
        let advisor = self.ctx.advisor(&self.repo.config)?;
        advisor
            .advise(Advice::Diverging, msg::DIVERGING_HINT)
            .map_err(Die::Fatal)
    }

    fn check_strategies(&mut self, names: &[String]) -> Result<(), Die> {
        check_strategies(self.ctx, names)
    }

    /// `--verify-signatures`: every merged commit must have a good
    /// signature of at least `marginal` trust (`gpg.minTrustLevel`).
    fn verify_signatures(&mut self, heads: &[Head]) -> Result<(), Die> {
        let settings = crate::signing::Settings::from_config(&self.repo.config)?;
        let mut seen = Vec::new();
        for h in heads {
            if seen.contains(&h.commit) {
                continue;
            }
            seen.push(h.commit);
            let raw = self
                .repo
                .odb()
                .read(&h.commit)
                .ok()
                .flatten()
                .map(|o| o.data)
                .unwrap_or_default();
            let abbrev = self.repo.abbrev(&h.commit, self.repo.default_abbrev());
            crate::signing::verify::verify_merge_signature(
                &settings,
                self.repo.hash,
                &raw,
                &abbrev,
                self.args.quiet,
            )?;
        }
        Ok(())
    }

    fn with_refs<R>(
        &mut self,
        f: impl FnOnce(&dyn ferabido_refs::RefStore, &mut dyn ferabido_refs::RefHooks) -> R,
    ) -> Result<R, Die> {
        let setup = &self.repo.setup;
        let config = refs_support::load_config(self.ctx, setup)?;
        let store = refs_support::ref_store(setup, &config);
        let objects = Objects::open(setup);
        let mut hooks = UpdateHooks::new(setup, &config, &objects)
            .with_transaction_hook(crate::hooks::for_repo(self.ctx, setup, &config)?);
        Ok(f(&store, &mut hooks))
    }

    fn index(&mut self) -> Result<Index, Die> {
        Ok(self.repo.read_index()?.0)
    }

    fn checkout(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        result: Option<&MergeResult>,
        commit: Option<&ObjectId>,
    ) -> Result<bool, Die> {
        if commit.is_some() {
            crate::convert::set_checkout_meta(None, commit);
        }
        let moved = self.move_to(old, new, result);
        if commit.is_some() {
            crate::convert::set_checkout_meta(None, None);
        }
        match moved {
            Ok(()) => Ok(true),
            Err(Die::Exit(1)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// `git merge <commit>` on an unborn branch: a two-way merge from the
    /// empty tree.
    fn checkout_unborn(&mut self, tree: ObjectId) -> Result<(), Die> {
        let repo = &self.repo;
        let work_tree = repo.work_tree()?;
        let index_path = repo.setup.cwd.join(repo.index_path());
        let lock = LockFile::acquire(&index_path, &repo.index_lock_options()).map_err(lock_failed)?;
        let (index, mtime) = repo.read_index_sparse()?;
        let checker = repo.checker(mtime)?;
        let mut excludes = crate::commands::add::build_excludes(repo, &work_tree);
        let wt = Worktree {
            root: &work_tree,
            checker: &checker,
            sink: &crate::callbacks::stderr_sink(),
        };
        let sparse_patterns = crate::sparse::load(repo);
        let sparse_dirs = crate::sparse_index::sparse_dirs();
        let mut opts = ferabido_unpack::Options {
            sparse: sparse_patterns.as_ref(),
            sparse_dirs: &sparse_dirs,
            update: true,
            paths: path_options(repo),
            excludes: Some(&mut excludes),
            ..ferabido_unpack::Options::default()
        };
        // A two-way merge from the empty tree: what is already in the
        // index and the work tree stays (git-merge on an unborn branch).
        let merge = Merge::TwoWay {
            old: ObjectId::empty_tree(repo.hash),
            new: tree,
        };
        let plan = match ferabido_unpack::plan(repo.odb(), &index, &merge, Some(&wt), &mut opts) {
            Ok(p) => p,
            Err(ferabido_unpack::Error::Rejected(r)) => {
                for m in r.plumbing_messages().into_iter().take(1) {
                    eprintln!("error: {m}");
                }
                return Err(fatal(msg::READ_TREE_FAILED));
            }
            Err(e) => return Err(unpack_failed(e)),
        };
        crate::sparse_index::unpacked();
        let conv = crate::convert::Converter::checkout(repo, plan.index())?;
        let applied = plan.apply(repo.odb(), &wt, &conv);
        crate::sparse::print_warnings(&applied.sparse_warnings, true);
        crate::switch_branch::smudge_and_write_index(repo, applied.index, mtime, &checker, lock)?;
        if !applied.errors.is_empty() {
            for e in &applied.errors {
                eprintln!("error: {e}");
            }
            return Err(Die::Exit(128));
        }
        Ok(())
    }

    /// Takes the index and work tree back to `HEAD` after an external
    /// strategy changed them (`read-tree --reset -u HEAD`).
    fn rewind(&mut self) -> Result<(), Die> {
        self.repo = Repo::open(self.ctx, Mode::Required)?;
        let head = self
            .repo
            .resolve("HEAD")
            .and_then(|h| self.repo.peel_to(h, ObjectKind::Commit))
            .ok_or_else(|| fatal(msg::READ_TREE_FAILED))?;
        let tree = crate::switch_branch::commit_tree(&self.repo, &head)
            .ok_or_else(|| fatal(ferabido_merge::messages::not_a_commit(&head.to_hex())))?;
        let repo = &self.repo;
        let work_tree = repo.work_tree()?;
        let index_path = repo.setup.cwd.join(repo.index_path());
        let lock = LockFile::acquire(&index_path, &repo.index_lock_options()).map_err(lock_failed)?;
        let (index, mtime) = repo.read_index_sparse()?;
        let checker = repo.checker(mtime)?;
        let wt = Worktree {
            root: &work_tree,
            checker: &checker,
            sink: &crate::callbacks::stderr_sink(),
        };
        let sparse_patterns = crate::sparse::load(repo);
        let sparse_dirs = crate::sparse_index::sparse_dirs();
        let mut opts = ferabido_unpack::Options {
            sparse: sparse_patterns.as_ref(),
            sparse_dirs: &sparse_dirs,
            update: true,
            reset: true,
            paths: path_options(repo),
            ..ferabido_unpack::Options::default()
        };
        let plan = ferabido_unpack::plan(repo.odb(), &index, &Merge::OneWay(tree), Some(&wt), &mut opts)
            .map_err(unpack_failed)?;
        crate::sparse_index::unpacked();
        let conv = crate::convert::Converter::checkout(repo, plan.index())?;
        let applied = plan.apply(repo.odb(), &wt, &conv);
        crate::sparse::print_warnings(&applied.sparse_warnings, true);
        let mut index = applied.index;
        if let Some(reference) = mtime {
            let _ = smudge_racy_entries(&mut index, reference, &checker);
        }
        crate::switch_branch::write_index(repo, &index, lock)?;
        Ok(())
    }

    fn first_changed(&mut self, paths: Option<&[Vec<u8>]>) -> Result<Option<Vec<u8>>, Die> {
        use ferabido_worktree::stat::Status;
        let (index, mtime) = self.repo.read_index()?;
        let checker = self.repo.checker(mtime)?;
        let changed = |e: &Entry| {
            e.stage() == Stage::MERGED
                && !e.mode.is_gitlink()
                && !matches!(checker.check(e), Ok(Status::Unchanged | Status::StatOnly))
        };
        let Some(paths) = paths else {
            return Ok(index
                .entries()
                .iter()
                .find(|e| changed(e))
                .map(|e| e.path().to_vec()));
        };
        for p in paths {
            let Some(e) = index
                .entries()
                .iter()
                .find(|e| e.path() == p.as_slice() && e.stage() == Stage::MERGED)
            else {
                continue;
            };
            if changed(e) {
                return Ok(Some(p.clone()));
            }
        }
        Ok(None)
    }

    /// After a merge refused because of local changes, git leaves what it
    /// saved of them behind (observed with the `git` binary): `AUTO_MERGE`
    /// names the tree of the tracked files as they are in the work tree,
    /// and the index entries of the changed files lose their stat data.
    /// Nothing happens without local changes.
    fn keep_local_state(&mut self, head_tree: ObjectId) -> Result<(), Die> {
        use ferabido_worktree::stat::Status;
        let repo = &self.repo;
        let root = repo.work_tree()?;
        let (mut index, mtime) = repo.read_index()?;
        let checker = repo.checker(mtime)?;
        crate::switch_branch::refresh_stat_repo(repo, &mut index, &checker);
        let mut snapshot = index.clone();
        let mut dirty = Vec::new();
        for (pos, e) in index.entries().iter().enumerate() {
            if e.stage() != Stage::MERGED || e.mode.is_gitlink() {
                continue;
            }
            match checker.check(e) {
                Ok(Status::Unchanged) | Err(_) => {}
                Ok(Status::Deleted) => {
                    dirty.push(pos);
                    snapshot.remove(e.path(), Stage::MERGED);
                }
                Ok(_) => {
                    dirty.push(pos);
                    if let Ok(Some(n)) = super::add::entry_for(repo, &checker, &root, e.path(), Some(e), false, true) {
                        let _ = snapshot.add(n, AddOptions {
                            paths: crate::index_config::path_options(),
                            ok_to_replace: true,
                            ..Default::default()
                        });
                    }
                    snapshot.invalidate_path(e.path());
                }
            }
        }
        snapshot.set_cache_tree(None);
        let tree = super::write_tree::write_tree(repo, &snapshot, true, None)?;
        if dirty.is_empty() && tree == head_tree {
            return Ok(());
        }
        ferabido_refs::write_root_ref_file(
            &self.git_dir,
            "AUTO_MERGE",
            format!("{}\n", tree.to_hex()).as_bytes(),
            repo.shared(),
        )
            .map_err(|e| Die::from_error(&e))?;
        if dirty.is_empty() {
            return Ok(());
        }
        for pos in dirty {
            if let Some(e) = index.entry_mut(pos) {
                e.stat = Default::default();
            }
        }
        let path = repo.setup.cwd.join(repo.index_path());
        let opts = crate::index_config::write_options(&repo.config, &index)?;
        crate::sparse_index::write_file(&index, &path, &repo.index_lock_options(), &opts)
            .map_err(|e| Die::from_error(&e))
    }

    fn conflict_style(&mut self) -> Result<ferabido_diff::merge::ConflictStyle, Die> {
        super::merge_file::config_style(&self.repo.config)
    }

    fn path_merge(
        &mut self,
        renormalize: bool,
        theirs: &ObjectId,
    ) -> Result<std::rc::Rc<dyn ferabido_merge::PathMerge>, Die> {
        let attr_tree = crate::attributes::tree_source(self.ctx, &mut self.repo, None)?;
        attrs::RepoPathMerge::open(self.ctx, &self.repo, renormalize, Some(theirs), attr_tree)
    }

    fn reject_resolve_option(&mut self, option: &str) -> Result<(), Die> {
        let _ = ferabido_fs::stdio::stdout().flush();
        let mut ctx = self.ctx.clone();
        if let Err(e) = super::read_tree::run(&mut ctx, &["read-tree".to_owned(), format!("--{option}")]) {
            e.emit();
        }
        Ok(())
    }

    /// Runs the custom strategy program for `name` with the options from
    /// `-X` (as `--<option>`), the merge bases, `--`, `HEAD` and the heads,
    /// with `GITHEAD_<id>` naming each head; returns its exit code.
    fn run_strategy(
        &mut self,
        name: &str,
        options: &[String],
        bases: &[ObjectId],
        heads: &[Head],
        action: &str,
    ) -> Result<i32, Die> {
        let mut cmd = ferabido_fs::spawn::command(format!("{}{name}", msg::STRATEGY_PROGRAM_PREFIX));
        for x in options {
            ferabido_fs::spawn::push_arg(&mut cmd, format!("--{x}"));
        }
        for b in bases {
            cmd.arg(b.to_hex());
        }
        cmd.arg("--").arg("HEAD");
        for h in heads {
            cmd.arg(h.commit.to_hex());
        }
        for (k, v) in self.ctx.child_env() {
            cmd.env(k, v);
        }
        cmd.env("GIT_REFLOG_ACTION", action);
        for h in heads {
            cmd.env(format!("GITHEAD_{}", h.commit.to_hex()), &h.arg);
        }
        let _ = ferabido_fs::stdio::stdout().flush();
        let code = match cmd.status() {
            Ok(status) => status.code().unwrap_or(2),
            Err(_) => 2,
        };
        self.repo = Repo::open(self.ctx, Mode::Required)?;
        Ok(code)
    }

    fn advise_result(&mut self, result: &MergeResult) -> Result<(), Die> {
        super::merge_tree::advise_submodules(self.ctx, &self.repo, result)
    }

    fn comment(&mut self) -> Result<String, Die> {
        super::commit::comment_string(&self.repo, b"")
    }

    fn tag_comment(&mut self) -> Vec<u8> {
        crate::comment::comment(&self.repo.config)
            .map(|c| c.or_hash())
            .unwrap_or_else(|_| b"#".to_vec())
    }

    /// `-m` (paragraphs) or `-F` (a file, `-` for standard input).
    fn given_message_added_newline(&mut self) -> bool {
        self.args.messages.last().is_some_and(|m| !m.ends_with('\n'))
    }

    fn given_message(&mut self) -> Result<Option<Vec<u8>>, Die> {
        let mut m = Vec::new();
        if !self.args.messages.is_empty() {
            for (n, p) in self.args.messages.iter().enumerate() {
                if n > 0 {
                    m.push(b'\n');
                }
                m.extend_from_slice(p.as_bytes());
                if !m.ends_with(b"\n") {
                    m.push(b'\n');
                }
            }
            return Ok(Some(m));
        }
        let Some(f) = &self.args.file else {
            return Ok(None);
        };
        if f == "-" {
            use std::io::Read as _;
            std::io::stdin()
                .read_to_end(&mut m)
                .map_err(|e| Die::from_error(&e))?;
        } else {
            let path = Path::new(f);
            let path = if ferabido_fs::path::is_absolute(path) {
                path.to_path_buf()
            } else {
                self.repo.setup.original_cwd.join(path)
            };
            m = std::fs::read(&path).map_err(|e| {
                fatal(crate::messages::commit::could_not_read_log(
                    f,
                    &crate::global::strerror(&e),
                ))
            })?;
        }
        Ok(Some(m))
    }

    fn current_idents(&mut self) -> [Option<ferabido_porcelain::merge::message::Ident>; 2] {
        message::current_idents(&self.repo)
    }

    fn check_tag_signature(&mut self, payload: &[u8], signature: &[u8]) -> Option<Vec<u8>> {
        let settings = crate::signing::Settings::from_config(&self.repo.config).ok()?;
        Some(crate::signing::verify::check(&settings, payload, signature).output)
    }

    fn squash_message(&mut self, theirs: &[ObjectId], head: ObjectId) -> Result<Vec<u8>, Die> {
        Ok(message::squash_message(&self.repo, theirs, Some(&head)))
    }

    fn ident(&mut self, role: Role) -> Result<Signature, Die> {
        let env = SystemEnv::default();
        let icfg = IdentConfig::from_config(&self.repo.config).map_err(|p| {
            eprint!("{}", p.stderr_text());
            Die::Exit(ferabido_options::EXIT_FATAL)
        })?;
        let resolver = IdentResolver::new(&icfg, &env);
        let ident = resolver.ident(role, Strictness::Strict).map_err(|e| {
            eprint!("{}", e.stderr_text());
            Die::Exit(ferabido_options::EXIT_FATAL)
        })?;
        let raw = ident.to_bstring();
        ferabido_object::SignatureRef::parse(&raw)
            .and_then(|s| s.to_owned())
            .ok_or_else(|| fatal(lossy(&raw)))
    }

    fn trailer_config(&mut self) -> Result<ferabido_trailer::Config, Die> {
        let (conf, warnings) =
            ferabido_trailer::Config::from_config(&self.repo.config).map_err(|entry| {
                let name = String::from_utf8_lossy(&entry.name).into_owned();
                crate::comment::bad_entry(&entry, &crate::messages::comment::missing_value(&name))
            })?;
        for w in warnings {
            eprintln!("warning: {w}");
        }
        Ok(conf)
    }

    fn sign(&mut self, payload: &[u8], committer: &Signature) -> Result<Option<Vec<u8>>, Die> {
        use crate::signing::SignError;
        let Some(sign) = &self.args.sign else {
            return Ok(None);
        };
        let signed = crate::signing::Settings::from_config(&self.repo.config)
            .map_err(SignError::Die)
            .and_then(|settings| {
                let ident = format!(
                    "{} <{}>",
                    String::from_utf8_lossy(&committer.name),
                    String::from_utf8_lossy(&committer.email)
                );
                let key = crate::signing::signing_key(&settings, sign, &ident)?;
                crate::signing::sign_buffer(&settings, payload, &key)
            });
        match signed {
            Ok(s) => Ok(Some(s)),
            Err(SignError::Die(d)) => Err(d),
            Err(SignError::Failed) => Err(fatal(crate::messages::signing::FAILED_TO_WRITE_COMMIT)),
        }
    }

    fn rerere(&mut self) -> Result<(), Die> {
        crate::rerere::auto(self.ctx, self.args.rerere)
    }

    fn hook(
        &mut self,
        name: &str,
        args: &[&str],
        editor: Option<bool>,
        index: bool,
        action: &str,
    ) -> Result<bool, Die> {
        let _ = ferabido_fs::stdio::stdout().flush();
        let hooks = crate::hooks::for_repo(self.ctx, &self.repo.setup, &self.repo.config)?;
        let outcome = crate::hooks::run(&hooks, name, &self.hook_opts(args, editor, index, action))?;
        Ok(outcome.ok())
    }

    fn edit(&mut self, path: &Path) -> Result<bool, Die> {
        let env = SystemEnv::default();
        let editor = ferabido_ident::editor::editor(&self.repo.config, &env).map_err(|p| {
            eprint!("{}", p.stderr_text());
            Die::Exit(ferabido_options::EXIT_FATAL)
        })?;
        let advisor = self.ctx.advisor(&self.repo.config)?;
        let opts = ferabido_ident::editor::LaunchOptions {
            hint: advisor
                .enabled(Advice::WaitingForEditor)
                .map_err(Die::Fatal)?,
            env: self.ctx.child_env(),
            cwd: None,
        };
        if let Err(e) = crate::callbacks::launch_editor(editor.as_deref(), path, &opts) {
            eprint!("{}", e.stderr_text());
            return Ok(false);
        }
        Ok(true)
    }

    /// `diff --stat --summary <old> <new>`.
    fn print_stat(&mut self, old: ObjectId, new: ObjectId, compact: bool) -> Result<(), Die> {
        let pathspec = ferabido_pathspec::Pathspec::default();
        let mut w = TreeDiff {
            repo: &self.repo,
            pathspec: &pathspec,
            recursive: true,
            show_trees: false,
            max_depth: None,
            pairs: Vec::new(),
        };
        w.walk(Some(&old), Some(&new), b"")?;
        let opts = DiffOpts {
            stat: true,
            summary: true,
            ..Default::default()
        };
        let formats = Formats {
            stat: true,
            summary: true,
            ..Default::default()
        };
        let mut out = Output::new(Some(&self.repo), self.repo.hash, &opts, formats, true)?;
        out.compact_summary = compact;
        let (bytes, _) = out.render(w.pairs)?;
        let mut o = ferabido_fs::stdio::stdout().lock();
        let _ = o.write_all(&bytes);
        let _ = o.flush();
        Ok(())
    }

    fn auto_maintenance(&mut self, quiet: bool) {
        crate::maintenance::run_auto_quiet(self.ctx, quiet);
    }

    fn stash(&mut self) -> Result<Option<String>, Die> {
        let stash = crate::rebase::autostash_local_changes(self.ctx)?;
        if stash.is_some() {
            self.repo = Repo::open(self.ctx, Mode::Required)?;
        }
        Ok(stash)
    }

    fn apply_stash(&mut self, stash: &str) -> Result<(), Die> {
        crate::rebase::apply_autostash(self.ctx, stash)
    }
}

pub(crate) use ferabido_porcelain::merge::renormalize_config;

/// Rejects strategy names that are neither built in nor a `git-merge-<name>`
/// program, listing the custom strategies (`git-merge-*` programs on
/// `$PATH`).
fn check_strategies(ctx: &Context, names: &[String]) -> Result<(), Die> {
    let mut programs = None;
    for s in names {
        if ferabido_porcelain::merge::strategy::is_builtin(s) {
            continue;
        }
        let (main, others) = programs.get_or_insert_with(|| {
            let main = crate::cmdlist::main_commands(ctx);
            let others = crate::cmdlist::other_commands(ctx, &main);
            (main, others)
        });
        let program = format!("merge-{s}");
        // Programs that are git commands (merge-index, merge-file, ...)
        // are not strategies.
        let is_command = crate::commands::find(&program).is_some()
            || program == "merge-one-file"
            || program == "merge-index";
        if !s.is_empty()
            && !s.contains(char::is_whitespace)
            && !is_command
            && (main.contains(&program) || others.contains(&program))
        {
            continue;
        }
        let custom: Vec<String> = others
            .iter()
            .filter_map(|o| o.strip_prefix("merge-"))
            .filter(|n| !ferabido_porcelain::merge::strategy::is_builtin(n))
            .map(str::to_owned)
            .collect();
        eprintln!("{}", msg::unknown_strategy(s, &custom));
        return Err(Die::Exit(1));
    }
    Ok(())
}

/// Replaces the result's conflicted paths in `index` by their stages.
pub(crate) fn add_conflicts(index: &mut Index, result: &MergeResult) -> Result<(), Die> {
    ferabido_porcelain::merge::add_conflicts(index, result, crate::index_config::path_options())
        .map_err(|e| Die::from_error(&e))
}
