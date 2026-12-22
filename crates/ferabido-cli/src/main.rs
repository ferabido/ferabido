// SPDX-License-Identifier: MIT
//! The `ferabido` binary: global options, command dispatch, exit codes.
//!
//! Behaves as `git` when installed under that name; when invoked as
//! `git-<cmd>` (e.g. `git-upload-pack`) it runs `<cmd>` directly; as
//! `scalar` it is Scalar (see [`scalar`]).

/// mimalloc instead of the system allocator (#596); feature `mimalloc`,
/// on by default.
#[cfg(all(feature = "mimalloc", not(feature = "alloc-stats")))]
#[global_allocator]
static GLOBAL: heap::Switch = heap::Switch;

/// The same, counting the heap bytes (a measuring build, see `memstat`).
#[cfg(all(feature = "mimalloc", feature = "alloc-stats"))]
#[global_allocator]
static GLOBAL: memstat::Counting<heap::Switch> = memstat::Counting(heap::Switch);

/// Replaces std's `eprintln!` in this crate (textual scope shadows the
/// prelude). std writes the formatted pieces and the newline to the
/// unbuffered stderr one `write` at a time, so a child that shares our
/// stderr (`upload-pack` over `file://`, hooks, filters) can land in the
/// middle of a line. Like git, each message goes out in a single write.
/// A failed write is ignored, as git does, instead of panicking.
macro_rules! eprintln {
    () => {
        $crate::write_stderr("\n")
    };
    ($($arg:tt)*) => {{
        let mut line = ::std::format!($($arg)*);
        line.push('\n');
        $crate::write_stderr(&$crate::argv::message_line(&line))
    }};
}

/// `eprint!` in a single write, like `eprintln!` above.
macro_rules! eprint {
    ($($arg:tt)*) => {
        $crate::write_stderr(&::std::format!($($arg)*))
    };
}

/// Replaces std's `println!` in this crate: the text may hold names and
/// arguments that are not UTF-8 (escaped by [`ferabido_bstr`]); they are
/// printed as their raw bytes, as git prints them.
macro_rules! println {
    () => {
        $crate::write_stdout("\n")
    };
    ($($arg:tt)*) => {{
        let mut line = ::std::format!($($arg)*);
        line.push('\n');
        $crate::write_stdout(&line)
    }};
}

/// `print!` for text that may hold escaped names, like `println!` above.
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::write_stdout(&::std::format!($($arg)*))
    };
}

/// Writes `s` to stdout with its escaped names as raw bytes.
fn write_stdout(s: &str) {
    // Like std's `println!`: a failed write ends the command (the panic
    // hook turns a closed pipe into the quiet SIGPIPE death).
    if let Err(e) = ferabido_fs::stdio::stdout()
        .lock()
        .write_all(&ferabido_bstr::to_bytes(s))
    {
        panic!("failed printing to stdout: {e}");
    }
}

/// Writes `s` to stderr with one `write_all` (see `eprintln!` above).
/// Names that are not UTF-8 (reference names, arguments: escaped by
/// [`ferabido_bstr`]) are printed as their raw bytes, as git prints them.
fn write_stderr(s: &str) {
    let _ = std::io::stderr()
        .lock()
        .write_all(&ferabido_bstr::to_bytes(s));
}

mod abbrev;
mod alias;
mod argv;
mod attributes;
mod autocorrect;
mod bitmaps;
mod branch_submodules;
mod callbacks;
mod cmdlist;
mod color;
mod column;
mod commands;
mod comment;
mod commit_graph;
mod compare_branches;
mod config_check;
mod connectivity;
mod context;
mod convert;
mod diff;
mod external;
mod fetch_submodules;
mod format;
mod fsmonitor;
mod global;
mod grafts;
mod grep;
mod handoff;
#[cfg(feature = "mimalloc")]
mod heap;
mod history;
mod hooks;
mod housekeeping;
mod index_config;
mod interactive;
mod large;
mod library;
mod maintenance;
mod memstat;
mod messages;
mod modes;
mod notes;
use ferabido_porcelain::objects;
mod odb_env;
mod pager;
mod patch_id;
mod promisor;
mod push;
mod quote;
mod range_diff;
mod rebase;
mod recurse_submodules;
mod ref_filter;
mod reflog_expire;
use ferabido_porcelain::refs;
mod credential_manager;
mod refs_support;
mod replace_objects;
mod repo;
mod repo_objects;
mod repository;
mod rerere;
mod revision;
mod revisions;
mod scalar;
mod sequencer;
mod setup;
mod shared_config;
mod shell_libs;
mod signing;
mod sparse;
mod sparse_index;
mod submodules;
mod switch_branch;
mod telemetry;
mod tracking;
mod tree_changes;
mod untracked;
mod untracked_cache;
mod worktrees;
mod wt_status;

use std::io::Write;

use ferabido_messages::{Level, prefixed};

pub use context::Context;

// The option parser keeps its own copies of the exit codes.
const _: () = assert!(ferabido_options::EXIT_FATAL == ferabido_messages::EXIT_FATAL);
const _: () = assert!(ferabido_options::EXIT_USAGE == ferabido_messages::EXIT_USAGE);

/// Re-exports for command files: `use crate::prelude::*;`.
#[allow(unused_imports)]
pub mod prelude {
    pub use crate::context::Context;
    pub use crate::{CmdResult, Die};
    pub use ferabido_messages::Advice;
    pub use ferabido_options::{CallbackError, Opt, ParseFlags, Parser};
    pub use std::cell::{Cell, RefCell};
}

/// How a command ends abnormally.
#[derive(Debug)]
pub enum Die {
    /// `fatal: <msg>`, exit 128.
    Fatal(String),
    /// `error: <msg>`, with the given exit code.
    Error(String, i32),
    /// Pre-rendered output and exit code (help, usage errors from the
    /// option parser).
    Output(ferabido_options::Exit),
    /// Exit silently with this code (the message was already printed).
    Exit(i32),
    /// An error preceded by `error: cannot fix permission bits on <path>`
    /// for each lock whose permission bits could not be fixed.
    Noted {
        /// The lock files.
        notes: Vec<std::path::PathBuf>,
        /// What is reported after the notes.
        inner: Box<Die>,
    },
}

impl From<ferabido_options::Exit> for Die {
    fn from(e: ferabido_options::Exit) -> Self {
        Die::Output(e)
    }
}

impl Die {
    /// Print the message and return the exit code.
    pub fn emit(self) -> i32 {
        match self {
            Die::Fatal(m) => {
                ferabido_trace::trace2::error(&m);
                argv::errln(&prefixed(Level::Fatal, &argv::without_controls(&m)));
                ferabido_messages::EXIT_FATAL
            }
            Die::Error(m, code) => {
                ferabido_trace::trace2::error(&m);
                argv::errln(&prefixed(Level::Error, &argv::without_controls(&m)));
                code
            }
            Die::Output(e) => e.emit(),
            Die::Exit(code) => code,
            Die::Noted { notes, inner } => match *inner {
                Die::Fatal(m) => Die::Fatal(argv::permission_notes(&notes, m)).emit(),
                Die::Error(m, code) => Die::Error(argv::permission_notes(&notes, m), code).emit(),
                other => {
                    argv::permission_notes(&notes, String::new());
                    other.emit()
                }
            },
        }
    }

    /// `fatal: <error>`, with the notes of the locks in the chain of `err`
    /// whose permission bits could not be fixed.
    pub fn from_error(err: &(dyn std::error::Error + 'static)) -> Die {
        Die::Fatal(err.to_string()).noted_by(err)
    }

    /// This, preceded by the notes `err` carries.
    pub fn noted_by(self, err: &(dyn std::error::Error + 'static)) -> Die {
        let notes = ferabido_fs::permission_failures(err);
        if notes.is_empty() {
            self
        } else {
            Die::Noted {
                notes,
                inner: Box::new(self),
            }
        }
    }
}

/// Result of a command: the exit code, or how it died.
pub type CmdResult = Result<i32, Die>;

/// Restore the default SIGPIPE action. Rust ignores SIGPIPE, which turns
/// `ferabido log | head` into "Broken pipe" errors; git dies quietly instead.
#[cfg(unix)]
fn reset_sigpipe() {
    // SAFETY: called first thing in main, before any other thread exists;
    // setting a signal disposition to SIG_DFL has no memory-safety impact.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn reset_sigpipe() {}

/// Makes a panic of `print!` on a broken pipe end the process by SIGPIPE,
/// silently, like the signal would have done.
///
/// A write to a pipe without reader raises SIGPIPE, which kills ferabido
/// before the write returns. Where the system sends that signal to the
/// process instead of the writing thread (macOS), another thread may take
/// it, and the writer sees EPIPE first: `print!` then panicked with
/// "failed printing to stdout: Broken pipe" before the process died
/// (#966). The hook raises SIGPIPE on the panicking thread instead.
#[cfg(unix)]
fn die_by_sigpipe_on_broken_stdout() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied());
        let broken = std::io::Error::from_raw_os_error(libc::EPIPE).to_string();
        if payload
            .is_some_and(|m| m.starts_with("failed printing to stdout") && m.contains(&broken))
        {
            // SAFETY: plain libc calls on a stack-allocated, initialised
            // sigset; SIG_DFL has no memory-safety impact.
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGPIPE);
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
                libc::raise(libc::SIGPIPE);
            }
        }
        previous(info);
    }));
}

/// Windows has no SIGPIPE: a write to a pipe whose reader is gone fails
/// (`print!` panics). Git for Windows ends quietly with status 141 (128 +
/// SIGPIPE, observed with `git log | head -1`); so do we. The writes of
/// `ferabido_fs::stdio::stdout` do the same without a panic.
#[cfg(windows)]
fn die_by_sigpipe_on_broken_stdout() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied());
        if payload.is_some_and(|m| {
            m.starts_with("failed printing to stdout") && {
                let m = m.to_ascii_lowercase();
                m.contains("pipe")
            }
        }) {
            ferabido_fs::stdio::die_by_sigpipe();
        }
        previous(info);
    }));
}

#[cfg(not(any(unix, windows)))]
fn die_by_sigpipe_on_broken_stdout() {}

/// Signals that end the process and that the lock/temp file cleanup
/// (`ferabido_fs`) handles, and SIGPIPE. Linux sends the SIGPIPE of a write to
/// the writing thread, macOS to the process, where the waiting main thread
/// could take it while the writer goes on with EPIPE (#966).
#[cfg(unix)]
const TERMINATING_SIGNALS: [libc::c_int; 5] = [
    libc::SIGINT,
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGPIPE,
];

/// The calling thread's signal mask before [`block_terminating_signals`].
#[cfg(unix)]
#[derive(Clone, Copy)]
struct SignalMask(libc::sigset_t);

#[cfg(not(unix))]
#[derive(Clone, Copy)]
struct SignalMask;

/// Blocks [`TERMINATING_SIGNALS`] in the calling thread and returns the
/// previous mask.
///
/// The main thread only waits for the command thread. A signal sent to
/// the process (`kill -TERM $pid`) must be handled on the command thread:
/// handled on the main thread, the command thread keeps running until the
/// handler has killed the process, and can create a lock file (or finish
/// a commit) after the handler removed the registered ones. A killed
/// `merge --edit` then left `.git/HEAD.lock` behind (#586).
#[cfg(unix)]
fn block_terminating_signals() -> SignalMask {
    // SAFETY: plain libc calls on stack-allocated, initialised sigsets.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in TERMINATING_SIGNALS {
            libc::sigaddset(&mut set, sig);
        }
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
        SignalMask(old)
    }
}

#[cfg(not(unix))]
fn block_terminating_signals() -> SignalMask {
    SignalMask
}

/// Sets the calling thread's signal mask back to `mask`.
#[cfg(unix)]
fn restore_signal_mask(mask: &SignalMask) {
    // SAFETY: `mask.0` is a mask pthread_sigmask returned.
    unsafe {
        libc::pthread_sigmask(libc::SIG_SETMASK, &mask.0, std::ptr::null_mut());
    }
}

#[cfg(not(unix))]
fn restore_signal_mask(_: &SignalMask) {}

fn program_name(argv0: &str) -> &str {
    let base = argv0.rsplit(['/', '\\']).next().unwrap_or(argv0);
    // On Windows the program is `git.exe`, `GIT-UPLOAD-PACK.EXE`...
    match base.len().checked_sub(4) {
        Some(i)
            if cfg!(windows)
                && base.is_char_boundary(i)
                && base[i..].eq_ignore_ascii_case(".exe") =>
        {
            &base[..i]
        }
        _ => base.strip_suffix(".exe").unwrap_or(base),
    }
}

fn print_main_help() {
    let mut text = String::new();
    commands::help::common_help(&mut text);
    let _ = ferabido_fs::stdio::stdout().write_all(text.as_bytes());
}

/// Run a command; `argv[0]` is its name: a built-in, else an external
/// `git-<name>` program, else an alias, else an unknown command.
/// `core.precomposeUnicode`: arguments in decomposed form (as macOS hands
/// out file names) are converted to the precomposed form the index uses.
/// Only looks at the configuration when an argument is not ASCII.
fn precompose_arguments(ctx: &Context, argv: &mut [String]) {
    if !crate::index_config::precompose_supported() || argv.iter().all(|a| a.is_ascii()) {
        return;
    }
    // Quiet: the command reads the configuration again and reports a
    // broken one itself, once.
    let Ok(early) = alias::EarlyConfig::load_quiet(ctx) else {
        return;
    };
    if early.config.bool("core.precomposeunicode").ok().flatten() == Some(true) {
        for arg in argv.iter_mut() {
            ferabido_worktree::precompose::argument(arg);
        }
    }
}

fn dispatch(ctx: &mut Context, mut argv: Vec<String>) -> CmdResult {
    precompose_arguments(ctx, &mut argv);
    // `git <cmd> --help` is `git help <cmd>`, for commands only.
    if argv.get(1).map(String::as_str) == Some("--help") {
        argv = vec!["help".into(), "--exclude-guides".into(), argv[0].clone()];
    }
    // An alias may shadow a deprecated built-in.
    if cmdlist::DEPRECATED.contains(&argv[0].as_str()) {
        let early = alias::EarlyConfig::load(ctx)?;
        if alias::lookup(&early.config, &argv[0])?.is_some() {
            return expand_alias(ctx, early, argv);
        }
    }
    if let Some(result) = run_command(ctx, &argv) {
        return result;
    }
    let early = alias::EarlyConfig::load(ctx)?;
    if alias::lookup(&early.config, &argv[0])?.is_some() {
        return expand_alias(ctx, early, argv);
    }
    if let Some(h) = handoff::lookup(&argv[0]) {
        return Err(Die::Fatal(messages::not_built_in(h.name, h.install)));
    }
    match autocorrect::unknown(ctx, &early, &argv[0]) {
        Ok(Some(corrected)) => {
            argv[0] = corrected;
            dispatch(ctx, argv)
        }
        Ok(None) => Ok(1),
        Err(result) => result,
    }
}

/// Start the pager for `cmd` when `--paginate` or `pager.<cmd>` asks for
/// it (only possible when stdout is a terminal).
fn start_pager(ctx: &Context, cmd: &str) -> Result<(), Die> {
    pager::setup(ctx, cmd, false)
}

/// Built-ins that git ships as separate programs (`git-http-fetch`, the
/// HTTP remote helpers): `git <cmd>` runs `git-<cmd>` as a child.
const DASHED_ONLY: &[&str] = &["http-fetch", "http-push", "remote-http", "remote-https"];

/// Run `argv` as a built-in or external command; `None` if it is neither.
fn run_command(ctx: &mut Context, argv: &[String]) -> Option<CmdResult> {
    let name = &argv[0];
    let builtin = commands::find(name);
    // Programs of their own in git (not built into `git`): `git <cmd>`
    // runs them as a dashed child, which trace2 shows.
    if builtin.is_some() && !ctx.dashed && DASHED_ONLY.contains(&name.as_str()) {
        telemetry::cmd_name(ctx, "_run_dashed_", false);
        return external::run_self(ctx, argv);
    }
    if builtin.is_none() && external::find(ctx, name).is_none() {
        // Still trace the attempt, as git does.
        telemetry::cmd_name(ctx, "_run_dashed_", false);
        return external::run(ctx, argv);
    }
    ctx.command.clone_from(name);
    match builtin {
        // The HTTP helpers are one program in git, `remote-curl`.
        Some(_) if name.starts_with("remote-http") => telemetry::cmd_name(ctx, "remote-curl", true),
        Some(_) => telemetry::cmd_name(ctx, name, true),
        None => telemetry::cmd_name(ctx, "_run_dashed_", false),
    }
    // Commands that decide about the pager themselves (some of their modes
    // page by default); `--paginate` pages them at once.
    let own_pager = matches!(
        name.as_str(),
        "log" | "diff" | "branch" | "config" | "reflog" | "tag"
    ) && ctx.paginate != Some(true);
    // `pager.version` is ignored. The restricted login shell is a program
    // of its own in git that reads no configuration: `pager.shell` must
    // not be a way to run a command for an account that may run none.
    let never_paged = name == "shell" || (name == "version" && ctx.paginate != Some(true));
    if !own_pager && !never_paged {
        if let Err(e) = start_pager(ctx, name) {
            return Some(Err(e));
        }
    }
    if let Some(cmd) = builtin {
        ferabido_trace::trace_builtin(argv);
        // Computing it reads the configuration (`pager.<cmd>`); only the
        // few commands that run a filter need it.
        let child = ctx.clone();
        let pager_started = pager::started();
        convert::filters()
            .session()
            .set_base_env_with(move || child.child_env_with(pager_started));
        if config_check::reads_command_line(name) && !config_check::applies(name) {
            if let Err(e) = repo::check_command_line(ctx) {
                return Some(Err(e));
            }
        }
        // `cmd -h` shows the usage before any configuration is read.
        let usage_only = argv.len() == 2 && argv[1] == "-h";
        if config_check::applies(name) && !usage_only {
            let checked = alias::EarlyConfig::load(ctx)
                .and_then(|early| config_check::check(&early.config, name));
            if let Err(e) = checked {
                return Some(Err(e));
            }
        }
        promisor::install(ctx, name);
        return Some((cmd.run)(ctx, argv).map(config_check::finish_late));
    }
    external::run(ctx, argv)
}

/// Expand the alias `argv[0]` (and the aliases it expands to) and run the
/// result.
fn expand_alias(
    ctx: &mut Context,
    mut early: alias::EarlyConfig,
    mut argv: Vec<String>,
) -> CmdResult {
    let first = argv[0].clone();
    let mut seen: Vec<String> = Vec::new();
    loop {
        let name = argv[0].clone();
        let Some(value) = alias::lookup(&early.config, &name)? else {
            eprintln!("{}", messages::help::alias_expansion_failed(&first, &name));
            return Ok(1);
        };
        if let Some(pos) = seen.iter().position(|s| *s == name) {
            return Err(Die::Fatal(alias_loop(&first, &seen, pos)));
        }
        seen.push(name.clone());
        if argv.len() == 2 && argv[1] == "-h" {
            eprintln!("{}", messages::help::is_aliased_to(&name, &value));
        }
        if ferabido_trace::trace2::enabled() {
            match value.strip_prefix('!') {
                Some(cmd) => {
                    let mut words = vec![cmd.to_string()];
                    words.extend(argv[1..].iter().cloned());
                    // The repository, if the alias was found in one, is
                    // reported before the alias itself.
                    if let Some(wt) = early
                        .setup
                        .as_ref()
                        .and_then(|s| s.work_tree.as_ref().map(|wt| s.cwd.join(wt)))
                    {
                        ferabido_trace::trace2::def_repo(&wt.to_string_lossy());
                    }
                    ferabido_trace::trace2::alias(&name, &words);
                    telemetry::cmd_name(ctx, "_run_shell_alias_", false);
                }
                None => {
                    if let Ok(words) = alias::split(&value) {
                        ferabido_trace::trace2::alias(&name, &words);
                    }
                }
            }
        }
        if let Some(cmd) = value.strip_prefix('!') {
            return alias::run_shell(ctx, &early, &name, cmd, &argv[1..]);
        }
        let words = alias::split(&value)
            .map_err(|reason| Die::Fatal(messages::help::bad_alias_string(&name, reason)))?;
        ferabido_trace::trace_alias_expansion(&name, &words);
        let before = ctx.config_parameters.len();
        let words = match alias::global_options(ctx, &name, words)? {
            Ok(w) => w,
            Err(code) => return Ok(code),
        };
        if words[0] == name {
            return Err(Die::Fatal(messages::help::recursive_alias(&name)));
        }
        argv.splice(0..1, words);
        if ctx.config_parameters.len() != before {
            early = alias::EarlyConfig::load(ctx)?;
        }
        // An alias shadows a deprecated built-in here as well: the
        // expansion goes on with it.
        if cmdlist::DEPRECATED.contains(&argv[0].as_str())
            && alias::lookup(&early.config, &argv[0])?.is_some()
        {
            continue;
        }
        if commands::find(&argv[0]).is_some() {
            // Like git, the expanded built-in runs as a child `git`.
            telemetry::cmd_name(ctx, "_run_git_alias_", false);
            return alias::run_git(ctx, &argv);
        }
        if let Some(result) = run_command(ctx, &argv) {
            return result;
        }
    }
}

/// The report of an alias loop: the chain, the repeated alias marked.
fn alias_loop(first: &str, seen: &[String], repeated: usize) -> String {
    let mut m = messages::help::alias_loop(first);
    for (i, s) in seen.iter().enumerate() {
        m.push_str("\n  ");
        m.push_str(s);
        if i == repeated {
            m.push_str(" <==");
        }
        if i + 1 == seen.len() {
            m.push_str(" ==>");
        }
    }
    m
}

fn run(args: Vec<String>) -> CmdResult {
    let argv0 = args.first().cloned().unwrap_or_else(|| "ferabido".into());
    let prog = program_name(&argv0).to_string();
    let mut ctx = Context {
        invoked_as_git: prog == "git" || prog.starts_with("git-"),
        exec_path: context::default_exec_path(&argv0),
        ..Default::default()
    };
    // `scalar` is a program of its own in git; a `scalar` link to ferabido
    // runs it.
    if prog == "scalar" {
        return scalar::main(&mut ctx, &args);
    }
    // `ferabido-<cmd>` (e.g. `ferabido-receive-pack`) only for built-ins, so that
    // a binary renamed to `ferabido-<something>` still works as ferabido. The
    // short name `fer-<cmd>` works the same way.
    let ferabido_dashed = ["ferabido-", "fer-"]
        .iter()
        .find_map(|p| prog.strip_prefix(p))
        .filter(|cmd| commands::find(cmd).is_some());
    if let Some(cmd) = prog.strip_prefix("git-").or(ferabido_dashed) {
        // A dashed name runs the built-in; there is nothing else to look
        // up (a `git-<cmd>` link to ferabido would find itself again).
        if commands::find(cmd).is_none() {
            return Err(Die::Fatal(messages::help::cannot_handle_as_builtin(cmd)));
        }
        let mut argv = vec![cmd.to_string()];
        argv.extend(args.into_iter().skip(1));
        ctx.dashed = true;
        return dispatch(&mut ctx, argv);
    }
    // `setup` is ferabido's own command: under the names `ferabido` and
    // `fer` only, and only as the first argument (no global options), so
    // that git's command line stays git's.
    if !ctx.invoked_as_git && args.get(1).map(String::as_str) == Some("setup") {
        return setup::main(&ctx, &args[2..]);
    }
    let parsed = global::parse(&mut ctx, &args[1.min(args.len())..]);
    if ferabido_trace::trace2::enabled() && matches!(parsed, Ok(global::Action::Exit(_)) | Err(_)) {
        let name = if matches!(parsed, Ok(global::Action::Exit(0))) {
            "_query_"
        } else {
            "_usage_"
        };
        telemetry::cmd_name(&ctx, name, false);
    }
    match parsed? {
        global::Action::Exit(code) => Ok(code),
        global::Action::NoCommand => {
            if ctx.paginate == Some(true) {
                start_pager(&ctx, "")?;
            }
            print_main_help();
            Ok(1)
        }
        global::Action::Run(argv) => {
            submodules::set_child_config(ctx.config_parameters_env());
            dispatch(&mut ctx, argv)
        }
    }
}

/// Windows cannot start a program with another `argv[0]`: the parent
/// (`external::run_self`) hands the dashed name `git-<cmd>` over in
/// `FERABIDO_DASHED_ARGV0`, which is consumed here so that it is not inherited.
#[cfg(windows)]
fn take_dashed_argv0(args: &mut [String]) {
    const VAR: &str = "FERABIDO_DASHED_ARGV0";
    if let Some(name) = std::env::var_os(VAR) {
        // SAFETY: called first thing in `main`, before any thread starts.
        unsafe { std::env::remove_var(VAR) };
        if let (Some(first), Some(name)) = (args.first_mut(), name.to_str()) {
            *first = name.to_string();
        }
    }
}

/// Git for Windows sets `HOME` when it is unset (an empty `HOME` stays
/// empty, so `~/x` is `/x`): to
/// `%HOMEDRIVE%%HOMEPATH%` when that directory exists, else to
/// `%USERPROFILE%` (observed with Git for Windows 2.56).
#[cfg(windows)]
fn set_home_if_unset() {
    if std::env::var_os("HOME").is_some() {
        return;
    }
    let drive_path = match (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH")) {
        (Some(mut d), Some(p)) if !d.is_empty() && !p.is_empty() => {
            d.push(&p);
            Some(d)
        }
        _ => None,
    };
    let home = drive_path
        .filter(|d| std::path::Path::new(d).is_dir())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|p| !p.is_empty()));
    if let Some(home) = home {
        // SAFETY: called first thing in `main`, before any thread starts.
        unsafe { std::env::set_var("HOME", home) };
    }
}

/// Git for Windows started outside an MSYS shell (`MSYSTEM` unset or empty)
/// from `<root>/<mingw64>/bin` or `<root>/<mingw64>/libexec/git-core` sets
/// `MSYSTEM` after the directory (`mingw64` gives `MINGW64`) and puts
/// `<root>/<mingw64>/bin`, `<root>/usr/bin` and `$HOME/bin` (in this order,
/// observed with Git for Windows 2.56.1 inside a hook) in front of `PATH`,
/// so that its helpers and the programs they need (`sleep`, `cat`...) are
/// found by the hooks, aliases and editors that run through `sh`.
///
/// Outside such a tree (a development build, a copy of `ferabido.exe`) the
/// installation of Git for Windows that provides `sh.exe` stands in for
/// it, except that `<root>/<mingw64>/bin` stays out of `PATH`: it holds a
/// `git.exe` that must not shadow ours.
#[cfg(windows)]
fn adjust_msys_environment() {
    use std::ffi::OsString;
    if std::env::var_os("MSYSTEM").is_some_and(|v| !v.is_empty()) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut dir = exe.parent();
    // `libexec/git-core` is two levels below the prefix, `bin` one.
    if dir
        .and_then(|d| d.file_name())
        .is_some_and(|n| n == "git-core")
    {
        dir = dir.and_then(|d| d.parent()).and_then(|d| d.parent());
    } else if dir.and_then(|d| d.file_name()).is_some_and(|n| n == "bin") {
        dir = dir.and_then(|d| d.parent());
    } else {
        dir = None;
    }
    const SYSTEMS: [&str; 6] = [
        "mingw32",
        "mingw64",
        "clang32",
        "clang64",
        "clangarm64",
        "ucrt64",
    ];
    let in_tree = dir
        .filter(|prefix| {
            prefix
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| SYSTEMS.contains(&n.to_ascii_lowercase().as_str()))
        })
        .and_then(|prefix| Some((prefix.to_owned(), prefix.parent()?.to_owned())));
    let (system, bin, root) = match in_tree {
        Some((prefix, root)) => {
            let name = prefix.file_name().and_then(|n| n.to_str()).unwrap_or("");
            (
                Some(name.to_ascii_lowercase()),
                Some(ferabido_fs::path::join(&prefix, "bin")),
                root,
            )
        }
        None => {
            let Some(root) = ferabido_fs::spawn::git_install_root() else {
                return;
            };
            // The newest system first, as Git for Windows ships it.
            let system = ["ucrt64", "mingw64", "clangarm64", "clang64"]
                .into_iter()
                .find(|s| root.join(s).is_dir())
                .map(str::to_owned);
            (system, None, root.to_owned())
        }
    };
    if let Some(system) = &system {
        // SAFETY: called first thing in `main`, before any thread starts.
        unsafe { std::env::set_var("MSYSTEM", system.to_ascii_uppercase()) };
    }
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    dirs.extend(bin);
    dirs.push(ferabido_fs::path::join(&root, "usr/bin"));
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        dirs.push(ferabido_fs::path::join(std::path::Path::new(&home), "bin"));
    }
    let old: OsString = std::env::var_os("PATH").unwrap_or_default();
    if let Ok(path) = std::env::join_paths(dirs.into_iter().chain(std::env::split_paths(&old))) {
        // SAFETY: as above.
        unsafe { std::env::set_var("PATH", path) };
    }
}

/// Commands that read packs through the whole object database, or many
/// objects of a large repository (`checkout`, `switch`, `reset`, `mv`,
/// `grep`, `diff`, `cherry-pick`, `revert`, `rebase`, `merge` and `am` in a
/// sparse checkout of linux.git, where git needs 11 to 400 MB). They run
/// without transparent huge pages and give the pages of their own code back
/// while they run (#654, owner decision 2026-12-10), so that their peak
/// resident size is not above git's: huge pages cost them 4 to 6 MiB of
/// heap, the 30 MB executable 4 MiB of touched code. Measured on linux.git
/// (`cat-file --batch-all-objects --batch-check`: 11.5 s -> 12.5 s, git 21 s)
/// and on a 400 MiB pack they stay well under git's time. `rev-list` is not
/// in the list: its peak is under git's anyway (3.9 against 4.0 GiB on
/// linux.git) and huge pages and untrimmed code make it 13 % faster
/// (docs/library/performance.md).
#[cfg(target_os = "linux")]
const PACK_COMMANDS: &[&str] = &[
    "am",
    "cat-file",
    "checkout",
    "cherry-pick",
    "diff",
    "fsck",
    "grep",
    "index-pack",
    "merge",
    "mv",
    "pack-objects",
    "rebase",
    "repack",
    "reset",
    "revert",
    "switch",
    "verify-pack",
];

/// [`PACK_COMMANDS`] that do not give code pages back while they run: they
/// end within a fraction of a second, the code they touch is a few
/// megabytes, and re-reading it every millisecond costs more time than
/// the memory is worth.
#[cfg(target_os = "linux")]
const UNTRIMMED_COMMANDS: &[&str] = &["am", "cherry-pick", "merge", "rebase", "revert"];

/// How often [`trim_code_pages`] gives the code back, in milliseconds
/// (see [`trim_code_slowly`]).
#[cfg(target_os = "linux")]
static TRIM_INTERVAL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// While several threads run the same hot code (`grep`'s searching
/// threads), [`trim_code_pages`] gives the code back every 20 ms instead
/// of every millisecond: each drop interrupts every CPU the threads run
/// on, and every thread faults the code in again (on 845,000 files
/// `grep` took 90,000 minor faults instead of 9,000). What is resident
/// at the peak hardly changes: the code used in the last milliseconds,
/// all of it hot. `false` goes back to every millisecond.
#[cfg(target_os = "linux")]
pub(crate) fn trim_code_slowly(slowly: bool) {
    TRIM_INTERVAL_MS.store(
        if slowly { 20 } else { 1 },
        std::sync::atomic::Ordering::Relaxed,
    );
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn trim_code_slowly(_slowly: bool) {}

/// Commands that touch little memory and end quickly: transparent huge
/// pages only cost them time (each 2 MiB page is zeroed on first touch)
/// and memory, while the commands that walk history gain from them
/// (#952). `fetch` indexes a received pack as `index-pack` does, which
/// runs without them too: a fetch with nothing new peaked at 24 MB with
/// huge pages (git 7 MB), 17 MB without, in the same time, and a fetch of
/// 6,000 commits of git.git took the same 4.1 s either way. `clone`
/// (whose fetch indexes the pack the same way) took the same time for a
/// local clone of git.git, homebrew-core, nixpkgs and winget-pkgs without
/// them and peaked lower: 96 instead of 126 MB on git.git, 469 instead of
/// 492 MB on nixpkgs.
#[cfg(target_os = "linux")]
const SMALL_COMMANDS: &[&str] = &[
    "add",
    "branch",
    "check-attr",
    "check-ignore",
    "clone",
    "commit",
    "commit-tree",
    "config",
    "diff",
    "diff-files",
    "diff-index",
    "fast-import",
    "fetch",
    "for-each-ref",
    "grep",
    "hash-object",
    "log",
    "ls-files",
    "ls-tree",
    "maintenance",
    "mktree",
    "rev-parse",
    "show",
    "show-ref",
    "status",
    "symbolic-ref",
    "unpack-objects",
    "update-index",
    "update-ref",
    "var",
    "version",
    "write-tree",
];

/// Commands that read a stream and keep little of it: they take their
/// memory from the system allocator (see `heap`).
#[cfg(target_os = "linux")]
const STREAMING_COMMANDS: &[&str] = &["fast-import", "unpack-objects"];

/// The command `argv` runs: its first word after the global options (the
/// value of `-C`, `-c` and the like skipped), or the command of a dashed
/// `git-<cmd>` name. Only a guess, for process tuning.
#[cfg(target_os = "linux")]
fn command_name<'a>(argv: impl IntoIterator<Item = &'a std::ffi::OsStr>) -> Option<&'a str> {
    let mut it = argv.into_iter();
    let base = it.next()?.to_str()?;
    let base = base.rsplit(['/', '\\']).next().unwrap_or(base);
    if let Some(cmd) = base.strip_prefix("git-") {
        return Some(cmd.strip_suffix(".exe").unwrap_or(cmd));
    }
    while let Some(a) = it.next() {
        let a = a.to_str()?;
        match a {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix"
            | "--config-env" | "--list-cmds" | "--attr-source" => {
                it.next();
            }
            "--version" | "-v" => return Some("version"),
            _ if a.starts_with('-') => {}
            _ => return Some(a),
        }
    }
    None
}

/// Whether a `log` command line limits the walk by count (`-<n>`,
/// `-n <n>`, `--max-count`) or walks nothing (`--no-walk`). Nothing is
/// allocated here.
#[cfg(target_os = "linux")]
fn limits_walk<'a>(argv: impl IntoIterator<Item = &'a std::ffi::OsStr>) -> bool {
    for a in argv {
        let Some(a) = a.to_str() else { continue };
        if a == "--" {
            return false;
        }
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if a == "-n"
            || a.starts_with("--max-count")
            || a.starts_with("--no-walk")
            || a.strip_prefix("-n").is_some_and(digits)
            || a.strip_prefix('-').is_some_and(digits)
        {
            return true;
        }
    }
    false
}

/// Whether the command line sets `core.packedGitLimit` or
/// `core.packedGitWindowSize` with `-c`: the user wants the memory of the
/// packs bounded, which huge pages (2 MiB granules, a few of them touched
/// at once by the allocator) work against. Nothing is allocated here.
#[cfg(target_os = "linux")]
fn limits_pack_memory<'a>(argv: impl IntoIterator<Item = &'a std::ffi::OsStr>) -> bool {
    let mut it = argv.into_iter().skip(1);
    while let Some(a) = it.next() {
        if a == "-c" {
            if let Some(v) = it.next().and_then(|v| v.to_str()) {
                if v.len() >= 14 && v.as_bytes()[..14].eq_ignore_ascii_case(b"core.packedgit") {
                    return true;
                }
            }
        }
    }
    false
}

/// Turns transparent huge pages off for a [`SMALL_COMMANDS`] process
/// `argv` runs, on for the others. Children inherit the setting; an
/// `ferabido` child decides afresh.
#[cfg(target_os = "linux")]
fn tune_huge_pages<'a>(
    argv: impl IntoIterator<Item = &'a std::ffi::OsStr> + Clone,
    env_limits_pack_memory: bool,
) {
    let command = command_name(argv.clone());
    // `log` walks a whole history unless a count limits it: only then it
    // is a small command (a full path-limited walk of git.git ran 20 %
    // slower with huge pages off).
    let small = command
        .is_some_and(|c| (c != "log" && SMALL_COMMANDS.contains(&c)) || PACK_COMMANDS.contains(&c))
        || (command == Some("log") && limits_walk(argv.clone()))
        || env_limits_pack_memory
        || limits_pack_memory(argv);
    #[cfg(feature = "mimalloc")]
    if command.is_some_and(|c| STREAMING_COMMANDS.contains(&c)) {
        heap::use_system();
    }
    // SAFETY: prctl with integer arguments only.
    unsafe {
        let off = libc::prctl(libc::PR_GET_THP_DISABLE, 0, 0, 0, 0);
        if off >= 0 && (off == 1) != small {
            libc::prctl(
                libc::PR_SET_THP_DISABLE,
                libc::c_ulong::from(small),
                0,
                0,
                0,
            );
        }
    }
}

/// A `core.packedGit*` setting from a configuration file: from here on
/// no huge pages (see [`limits_pack_memory`]; what the process touched
/// before stays as it is).
#[cfg(target_os = "linux")]
pub(crate) fn pack_memory_limited() {
    keep_small_pages();
    // SAFETY: prctl with integer arguments only.
    unsafe {
        libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0);
    }
    trim_code_pages();
}

/// The resident size from which [`trim_code_pages`] stops: the code it
/// gives back is a few megabytes, under 1% of this.
#[cfg(target_os = "linux")]
const TRIM_UNTIL_RESIDENT: u64 = 1 << 30;

/// The resident size of this process (0 if unknown).
#[cfg(target_os = "linux")]
fn resident_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map_or(0, |pages| pages * 4096)
}

/// A thread gives the pages of the program's own code back every
/// millisecond (see [`PACK_COMMANDS`], [`trim_code_slowly`]).
#[cfg(target_os = "linux")]
pub(crate) fn trim_code_pages() {
    static TRIM: std::sync::Once = std::sync::Once::new();
    TRIM.call_once(|| {
        // A thread gives the pages of the program's own code back every
        // few milliseconds: the executable is several times the size of
        // git's, and the pages it touched over the run would add up to
        // more than the packs' windows the user bounded. What runs
        // is read from the page cache again (a minor fault each).
        let _ = std::thread::Builder::new()
            .name("ferabido-trim".into())
            .spawn(|| {
                unsafe extern "C" {
                    static __executable_start: u8;
                    static etext: u8;
                }
                let page = 4096usize;
                let (start, end) = (
                    std::ptr::addr_of!(__executable_start) as usize,
                    std::ptr::addr_of!(etext) as usize,
                );
                let start = start & !(page - 1);
                let end = end & !(page - 1);
                for round in 0u64.. {
                    let ms = TRIM_INTERVAL_MS.load(std::sync::atomic::Ordering::Relaxed);
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                    // Once the process holds a lot of memory (the packs of
                    // a large repository), the few megabytes of code are
                    // no longer worth the faults of reading them again
                    // (cat-file --batch-check on winget-pkgs: 270,000
                    // faults, 0.6 s).
                    if round % 64 == 0 && resident_bytes() >= TRIM_UNTIL_RESIDENT {
                        break;
                    }
                    // SAFETY: the range is the executable's code: private,
                    // read-only and clean, so dropping its pages loses
                    // nothing, they are read from the file when next used.
                    unsafe {
                        libc::madvise(start as *mut libc::c_void, end - start, libc::MADV_DONTNEED);
                    }
                }
            });
    });
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn pack_memory_limited() {}

/// Index files from this size on make a [`SMALL_COMMANDS`] process a large
/// one: parsing them allocates several times their size, which costs
/// more in small pages than the zeroing of huge ones (a 10 MiB index made
/// `status` and `rev-parse :path` 10 ms slower with huge pages off).
#[cfg(target_os = "linux")]
const LARGE_INDEX: u64 = 2 << 20;

/// Turns transparent huge pages back on before an index file of `len`
/// bytes is read, if it is large ([`LARGE_INDEX`]) and [`tune_huge_pages`]
/// turned them off. Later page faults get huge pages again.
#[cfg(target_os = "linux")]
pub(crate) fn reading_index(len: u64) {
    if len < LARGE_INDEX || !INDEX_HUGE_PAGES.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    // SAFETY: prctl with integer arguments only.
    unsafe {
        if libc::prctl(libc::PR_GET_THP_DISABLE, 0, 0, 0, 0) == 1 {
            libc::prctl(libc::PR_SET_THP_DISABLE, 0, 0, 0, 0);
        }
    }
}

/// [`reading_index`] elsewhere: nothing to tune.
#[cfg(not(target_os = "linux"))]
pub(crate) fn reading_index(_len: u64) {}

/// Whether [`reading_index`] may switch huge pages back on.
static INDEX_HUGE_PAGES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Keeps huge pages off for this process even with a large index: for
/// `status`, whose many stat threads each touch their own heap pages (on
/// linux.git huge pages left its time unchanged and tripled its peak
/// memory, 46 -> 129 MB).
pub(crate) fn keep_small_pages() {
    INDEX_HUGE_PAGES.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// No more huge pages from here on: before the stat threads of a
/// refresh start, each of which touches its own heap pages, as in
/// `status` ([`keep_small_pages`]). On winget-pkgs (845,000 files) a
/// merge with 4 cores ran in 1.5 s instead of 1.9 s with less memory;
/// where memory is short, huge pages also cost direct compaction.
#[cfg(target_os = "linux")]
pub(crate) fn small_pages_from_now() {
    keep_small_pages();
    // SAFETY: prctl with integer arguments only.
    unsafe {
        if libc::prctl(libc::PR_GET_THP_DISABLE, 0, 0, 0, 0) == 0 {
            libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0);
        }
    }
}

/// [`small_pages_from_now`] elsewhere: nothing to tune.
#[cfg(not(target_os = "linux"))]
pub(crate) fn small_pages_from_now() {}

/// With glibc, [`tune_huge_pages`] runs before mimalloc sets up its first
/// arena (its constructor has priority 101): glibc passes `argc` and
/// `argv` to the functions of `.init_array`. Nothing is allocated here,
/// which would set mimalloc up first.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[used]
#[unsafe(link_section = ".init_array.00100")]
static TUNE_HUGE_PAGES: extern "C" fn(libc::c_int, *const *const libc::c_char) = {
    extern "C" fn tune(argc: libc::c_int, argv: *const *const libc::c_char) {
        use std::os::unix::ffi::OsStrExt;
        if argv.is_null() {
            return;
        }
        let n = usize::try_from(argc).unwrap_or(0).min(16);
        let args = (0..n)
            // SAFETY: glibc passes the process's `argc` and `argv`.
            .map(|i| unsafe { *argv.add(i) })
            .take_while(|p| !p.is_null())
            // SAFETY: each `argv` element is a NUL-terminated string.
            .map(|p| {
                std::ffi::OsStr::from_bytes(unsafe { std::ffi::CStr::from_ptr(p) }.to_bytes())
            });
        tune_huge_pages(args, env_sets_pack_limit());
    }
    tune
};

/// Whether the environment the process started with sets
/// `core.packedGitLimit` or `core.packedGitWindowSize` through
/// `GIT_CONFIG_PARAMETERS` or `GIT_CONFIG_KEY_<n>` (how `-c` reaches a
/// child, such as the `index-pack` of `verify-pack`). Nothing is
/// allocated here.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn env_sets_pack_limit() -> bool {
    unsafe extern "C" {
        static environ: *const *const libc::c_char;
    }
    #[cfg(all(feature = "mimalloc", not(test)))]
    let hidden = mimalloc_environment::hidden();
    #[cfg(not(all(feature = "mimalloc", not(test))))]
    let hidden: *const *const libc::c_char = std::ptr::null();
    // SAFETY: constructors run on the only thread; `environ` (or the
    // array it was hidden from) is a NULL-terminated array of C strings.
    unsafe {
        let mut p = if hidden.is_null() { environ } else { hidden };
        if p.is_null() {
            return false;
        }
        while !(*p).is_null() {
            let e = std::ffi::CStr::from_ptr(*p).to_bytes();
            if e.starts_with(b"GIT_CONFIG_")
                && e.windows(14)
                    .any(|w| w.eq_ignore_ascii_case(b"core.packedgit"))
            {
                return true;
            }
            p = p.add(1);
        }
    }
    false
}

/// mimalloc reads its options (`MIMALLOC_*`) from the environment when the
/// process starts, comparing every option name with every variable without
/// regard to case: with a few hundred variables a tenth of a millisecond
/// per process (#952). ferabido sets no mimalloc options, so the environment
/// looks empty while mimalloc's constructor (which has no priority, or a
/// later one, and runs after this one) reads it; [`restore`] puts it back
/// first thing in `main`.
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    feature = "mimalloc",
    not(test)
))]
mod mimalloc_environment {
    use std::sync::atomic::{AtomicPtr, Ordering};

    unsafe extern "C" {
        static mut environ: *mut *mut libc::c_char;
    }

    /// The environment the process started with, while hidden.
    static HIDDEN: AtomicPtr<*mut libc::c_char> = AtomicPtr::new(std::ptr::null_mut());

    #[used]
    #[unsafe(link_section = ".init_array.00100")]
    static HIDE: extern "C" fn() = {
        extern "C" fn hide() {
            static EMPTY: [usize; 1] = [0];
            // SAFETY: constructors run on the only thread, before anything
            // reads the environment; `EMPTY` is a NULL-terminated, empty
            // array that nothing writes through (`setenv` copies it first).
            unsafe {
                HIDDEN.store(environ, Ordering::Relaxed);
                environ = EMPTY.as_ptr() as *mut *mut libc::c_char;
            }
        }
        hide
    };

    /// The environment the process started with while it is hidden (null
    /// when it is not).
    pub fn hidden() -> *const *const libc::c_char {
        HIDDEN.load(Ordering::Relaxed) as *const *const libc::c_char
    }

    /// Gives the process its environment back.
    pub fn restore() {
        let env = HIDDEN.swap(std::ptr::null_mut(), Ordering::Relaxed);
        if !env.is_null() {
            // SAFETY: still the only thread; `env` is the `environ` the
            // process started with.
            unsafe { environ = env };
        }
    }
}

/// The stack of the thread a command runs on when the main thread's is
/// too small.
const COMMAND_STACK: usize = 64 << 20;

/// The smallest stack limit (`ulimit -s`) the command runs on the main
/// thread with: the usual default. Starting a thread with a stack of its
/// own costs a fifth of a millisecond (#952).
#[cfg(unix)]
const MAIN_STACK: libc::rlim_t = 8 << 20;

/// Whether the main thread's stack may grow large enough for a command.
#[cfg(unix)]
fn main_stack_suffices() -> bool {
    // SAFETY: getrlimit writes the limits into `limit`.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        libc::getrlimit(libc::RLIMIT_STACK, &mut limit) == 0
            && (limit.rlim_cur == libc::RLIM_INFINITY || limit.rlim_cur >= MAIN_STACK)
    }
}

/// Windows gives the main thread a fixed, small stack.
#[cfg(not(unix))]
fn main_stack_suffices() -> bool {
    false
}

/// Runs the command line `args` and returns the exit code; the filter
/// processes it started are handed to [`convert::finish_filters`].
fn run_command_line(args: Vec<String>) -> i32 {
    let code = match run(args) {
        Ok(code) => code,
        Err(die) => die.emit(),
    };
    convert::hand_over();
    if code == 0 && global::failure_at_end() {
        return 1;
    }
    code
}

/// The instrumented build of `scripts/pgo-build.sh` names its raw profile
/// after `FERABIDO_PROFILE_FILE` (`%p`: the process id): set when the process
/// ends (the environment is hidden from `LLVM_PROFILE_FILE` at start).
#[cfg(ferabido_pgo)]
fn set_profile_file() {
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn __llvm_profile_set_filename(name: *const std::ffi::c_char);
    }
    if let Some(name) = std::env::var_os("FERABIDO_PROFILE_FILE") {
        // `+<command>.profraw` after the name: scripts/pgo-order.py groups the
        // functions by the commands that ran them.
        let mut name = name.as_bytes().to_vec();
        let mut args = std::env::args().skip(1);
        let mut command = String::new();
        while let Some(a) = args.next() {
            if matches!(
                a.as_str(),
                "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
            ) {
                args.next();
            } else if !a.starts_with('-') {
                command = a;
                break;
            }
        }
        name.push(b'+');
        name.extend(
            command
                .bytes()
                .filter(|b| b.is_ascii_alphanumeric() || *b == b'-'),
        );
        name.extend(b".profraw");
        if let Ok(name) = std::ffi::CString::new(name) {
            // SAFETY: the runtime copies the name.
            unsafe { __llvm_profile_set_filename(name.as_ptr()) }
        }
    }
}

fn main() {
    #[cfg(all(
        target_os = "linux",
        target_env = "gnu",
        feature = "mimalloc",
        not(test)
    ))]
    mimalloc_environment::restore();
    let start = std::time::Instant::now();
    #[cfg(all(target_os = "linux", not(target_env = "gnu")))]
    {
        let argv: Vec<_> = std::env::args_os().take(16).collect();
        tune_huge_pages(argv.iter().map(std::ffi::OsString::as_os_str), false);
    }
    #[cfg(target_os = "linux")]
    {
        let argv: Vec<_> = std::env::args_os().take(16).collect();
        if command_name(argv.iter().map(std::ffi::OsString::as_os_str))
            .is_some_and(|c| PACK_COMMANDS.contains(&c) && !UNTRIMMED_COMMANDS.contains(&c))
        {
            trim_code_pages();
        }
    }
    reset_sigpipe();
    die_by_sigpipe_on_broken_stdout();
    // Lock and temp files go away on exit and on a terminating signal
    // (the hooks are installed with the first lock, see `ferabido_fs`).
    ferabido_fs::enable_cleanup_on_exit();
    // One full flush at the end for every loose object of
    // `core.fsyncMethod=batch`; `GIT_TEST_FSYNC` set to a false value
    // skips the flushes (the test suite does this for speed).
    ferabido_fs::share_batches();
    if std::env::var("GIT_TEST_FSYNC").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "false" | "no" | "off" | "0" | ""
        )
    }) {
        ferabido_fs::skip_flushes();
    }
    // `GIT_TRACE*` and trace2 settings come from the environment.
    ferabido_trace::configure_from_env();
    #[cfg(windows)]
    {
        ferabido_fs::redirect_std_handles();
        // As Git for Windows does: its tools first in `PATH`.
        ferabido_fs::spawn::add_git_tools_to_path();
    }
    // Before `-C`: the directory changes made later must not remove.
    ferabido_fs::cwd::record();
    refs_support::init_reftable_defaults();
    #[allow(unused_mut)]
    let mut args: Vec<String> = std::env::args_os().map(argv::to_string).collect();
    #[cfg(windows)]
    take_dashed_argv0(&mut args);
    #[cfg(windows)]
    set_home_if_unset();
    #[cfg(windows)]
    adjust_msys_environment();
    // Process settings the library leaves to the host.
    ferabido_version::set_user_agent(std::env::var_os("GIT_USER_AGENT").as_deref());
    ferabido_refs::files::set_process_quarantine(std::env::var_os("GIT_QUARANTINE_PATH").is_some());
    ferabido_object::alloc::set_limit(ferabido_object::alloc::limit_from_env_value(
        std::env::var(ferabido_object::alloc::ALLOC_LIMIT_ENV)
            .ok()
            .as_deref(),
    ));
    telemetry::init(&args);
    let code = if main_stack_suffices() {
        // A panic ends the command with 101, as on a thread, and the
        // process still finishes below.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_command_line(args.clone())
        }))
        .unwrap_or(101)
    } else {
        // Scripts start git under a small stack limit (t5551/t5559 clone
        // under `ulimit -s 128`), which the main thread inherits: the
        // command runs on a thread with a stack of its own. The main
        // thread blocks the terminating signals meanwhile, so they are
        // handled on the command thread (which inherits the blocked mask
        // and restores the old one first thing).
        let mask = block_terminating_signals();
        let cmd_args = args.clone();
        let thread_mask = mask;
        let code = std::thread::Builder::new()
            .stack_size(COMMAND_STACK)
            .spawn(move || {
                restore_signal_mask(&thread_mask);
                run_command_line(cmd_args)
            })
            .map(|t| t.join().unwrap_or(101))
            .unwrap_or_else(|_| {
                restore_signal_mask(&mask);
                run_command_line(args.clone())
            });
        restore_signal_mask(&mask);
        code
    };
    // `core.fsyncMethod=batch`: the one full flush for the loose objects.
    let _ = ferabido_fs::finish_batch();
    ferabido_trace::trace2::exit(code);
    // Filter processes see the end of their input and finish.
    convert::finish_filters();
    let _ = ferabido_fs::stdio::stdout().flush();
    // GIT_TRACE_PERFORMANCE: the whole command line as invoked.
    ferabido_trace::trace_command_performance(start, &args);
    pager::finish();
    ferabido_trace::trace2::atexit();
    memstat::mark("exit");
    leave(code)
}

/// Ends the process with `code` after a command ran to its end. Not
/// through `exit`: there the allocator hands its memory back to the system
/// piece by piece (dozens of `madvise` calls of a few megabytes each),
/// which the system takes back in one go when the process is gone. What
/// `exit` would do besides is done here: the lock and temp files still
/// registered are removed and the output streams flushed.
#[cfg(all(unix, feature = "mimalloc", not(ferabido_pgo)))]
fn leave(code: i32) -> ! {
    ferabido_fs::remove_registered_files();
    let _ = ferabido_fs::stdio::stdout().flush();
    // SAFETY: flushes the C streams (libraries may have written to
    // them), then ends the process without running exit handlers.
    unsafe {
        libc::fflush(std::ptr::null_mut());
        libc::_exit(code)
    }
}

/// [`leave`] with the system's allocator, which has no work at exit; also
/// in the instrumented build of `scripts/pgo-build.sh` (`--cfg ferabido_pgo`),
/// whose profile is written by an exit handler that `_exit` would skip.
#[cfg(not(all(unix, feature = "mimalloc", not(ferabido_pgo))))]
fn leave(code: i32) -> ! {
    #[cfg(ferabido_pgo)]
    set_profile_file();
    ferabido_fs::finish_symlinks();
    ferabido_fs::exit(code)
}
