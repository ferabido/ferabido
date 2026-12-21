// SPDX-License-Identifier: MIT
//! `git fetch` (Documentation/git-fetch.adoc, fetch-options.adoc,
//! config/fetch.adoc) on top of `ferabido-fetch`.
//!
//! One remote or URL is fetched directly. `--all`, `--multiple`, a remote
//! group (`remotes.<group>`) and `fetch.all` fetch several remotes in
//! turn, each like `git fetch --append <name>` after a `Fetching <name>`
//! line, and run the automatic maintenance once at the end.
//!
//! Supported: `[<repository> [<refspec>...]]`, `--stdin`, `-v`, `-q`,
//! `-a`, `-f`, `-t` / `--no-tags` / `-n`, `-p` / `--prune`, `-P` /
//! `--prune-tags`, `--atomic`, `--refmap`, `--refetch`, `--set-upstream`,
//! `--dry-run`, `--[no-]write-fetch-head`, `-u`, `--upload-pack`, `-o`,
//! `-4` / `-6`, `--[no-]progress`, `--porcelain`, `fetch.output`,
//! `--[no-]auto-maintenance` / `--[no-]auto-gc`, `-j` / `fetch.parallel`
//! (the remotes are still fetched one after another),
//! `--[no-]show-forced-updates` / `fetch.showForcedUpdates`. Accepted and
//! ignored: `-k`.

use std::io::{BufRead, IsTerminal, Write};

use bstr::ByteSlice;
use ferabido_config::SystemEnv;
use ferabido_fetch::{ConnectSettings, FetchOptions, LocalRepo, display};
use ferabido_remote::{BranchConfig, Remotes, TagOpt};
use ferabido_submodule::FetchRecurse;
use ferabido_transport::IpVersion;

use crate::messages::fetch as msg;
use crate::prelude::*;
use crate::repo::{self, Mode};

/// Terminal width for the summary: `$COLUMNS`, else 80.
fn columns() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse::<usize>().ok())
        .filter(|&c| c > 0)
        .unwrap_or(80)
}

/// The parsed command line.
#[derive(Default, Clone)]
struct Args {
    /// `--[no-]write-commit-graph` (-1: `fetch.writeCommitGraph`).
    write_commit_graph: i32,
    verbose: i32,
    quiet: i32,
    all: Option<bool>,
    multiple: bool,
    force: bool,
    tags: i32,
    prune: i32,
    prune_tags: i32,
    dry_run: bool,
    porcelain: bool,
    write_fetch_head: bool,
    /// `--filter` specs (several combine); `--no-filter` empties them and
    /// sets `no_filter`.
    filters: Vec<String>,
    no_filter: bool,
    append: bool,
    atomic: bool,
    keep: bool,
    update_head_ok: bool,
    progress: i32,
    ipv4: bool,
    ipv6: bool,
    auto_maintenance: bool,
    set_upstream: bool,
    refetch: bool,
    /// `--negotiate-only`.
    negotiate_only: bool,
    /// `--prefetch`.
    prefetch: bool,
    stdin: bool,
    jobs: Option<i64>,
    upload_pack: Option<String>,
    server_options: Vec<String>,
    refmap: Option<Vec<String>>,
    negotiation_restrict: Vec<String>,
    negotiation_include: Vec<String>,
    depth: Option<String>,
    shallow_since: Option<String>,
    shallow_exclude: Vec<String>,
    deepen: Option<String>,
    unshallow: bool,
    update_shallow: bool,
    show_forced_updates: i32,
    /// `--[no-]recurse-submodules[=<mode>]`.
    recurse: Option<FetchRecurse>,
    /// `--recurse-submodules-default=<mode>` (internal).
    recurse_default: Option<FetchRecurse>,
    /// `--submodule-prefix=<path>/` (internal).
    submodule_prefix: Option<String>,
}

impl Args {
    /// The options a fetch of one of several remotes gets (git passes them
    /// to its child processes).
    fn child_options(&self) -> Vec<String> {
        let mut o: Vec<String> = ["--append", "--no-auto-gc", "--no-write-commit-graph"]
            .map(String::from)
            .into();
        for _ in 0..self.verbose {
            o.push("-v".into());
        }
        for _ in 0..self.quiet {
            o.push("-q".into());
        }
        let tri = |o: &mut Vec<String>, v: i32, yes: &str, no: &str| match v {
            1 => o.push(yes.into()),
            0 => o.push(no.into()),
            _ => {}
        };
        tri(&mut o, self.tags, "--tags", "--no-tags");
        tri(&mut o, self.prune, "--prune", "--no-prune");
        tri(&mut o, self.prune_tags, "--prune-tags", "--no-prune-tags");
        tri(&mut o, self.progress, "--progress", "--no-progress");
        tri(
            &mut o,
            self.show_forced_updates,
            "--show-forced-updates",
            "--no-show-forced-updates",
        );
        let flags = [
            (self.force, "--force"),
            (self.dry_run, "--dry-run"),
            (!self.write_fetch_head, "--no-write-fetch-head"),
            (self.atomic, "--atomic"),
            (self.keep, "--keep"),
            (self.update_head_ok, "--update-head-ok"),
            (self.ipv4, "--ipv4"),
            (self.ipv6, "--ipv6"),
            (self.refetch, "--refetch"),
            (self.porcelain, "--porcelain"),
        ];
        o.extend(flags.iter().filter(|(on, _)| *on).map(|(_, f)| (*f).to_owned()));
        if let Some(u) = &self.upload_pack {
            o.push(format!("--upload-pack={u}"));
        }
        for s in &self.server_options {
            o.push(format!("--server-option={s}"));
        }
        if self.no_filter {
            o.push("--no-filter".to_owned());
        }
        for f in &self.filters {
            o.push(format!("--filter={f}"));
        }
        for r in self.refmap.iter().flatten() {
            o.push(format!("--refmap={r}"));
        }
        for r in &self.negotiation_restrict {
            o.push(format!("--negotiation-restrict={r}"));
        }
        for r in &self.negotiation_include {
            o.push(format!("--negotiation-include={r}"));
        }
        if let Some(d) = &self.depth {
            o.push(format!("--depth={d}"));
        }
        if let Some(d) = &self.shallow_since {
            o.push(format!("--shallow-since={d}"));
        }
        for r in &self.shallow_exclude {
            o.push(format!("--shallow-exclude={r}"));
        }
        if let Some(d) = &self.deepen {
            o.push(format!("--deepen={d}"));
        }
        if self.unshallow {
            o.push("--unshallow".into());
        }
        if self.update_shallow {
            o.push("--update-shallow".into());
        }
        if let Some(m) = self.recurse {
            o.push(crate::fetch_submodules::option_value(m));
        }
        o
    }

    /// The options a submodule's fetch gets.
    fn submodule_options(&self) -> Vec<String> {
        let mut o: Vec<String> = Vec::new();
        for _ in 0..self.verbose {
            o.push("-v".into());
        }
        for _ in 0..self.quiet {
            o.push("-q".into());
        }
        o.push(if self.prune == 1 { "--prune" } else { "--no-prune" }.into());
        o.push(if self.prune_tags == 1 { "--prune-tags" } else { "--no-prune-tags" }.into());
        match self.progress {
            1 => o.push("--progress".into()),
            0 => o.push("--no-progress".into()),
            _ => {}
        }
        if self.dry_run {
            o.push("--dry-run".into());
        }
        if !self.write_fetch_head {
            o.push("--no-write-fetch-head".into());
        }
        if self.force {
            o.push("--force".into());
        }
        if self.update_head_ok {
            o.push("--update-head-ok".into());
        }
        if let Some(j) = self.jobs {
            o.push(format!("--jobs={j}"));
        }
        o
    }
}

fn parse(argv: &[String]) -> Result<(Args, Vec<String>), Die> {
    let verbose = Cell::new(0);
    let quiet = Cell::new(0);
    let all = Cell::new(-1);
    let multiple = Cell::new(false);
    let force = Cell::new(0);
    let tags = Cell::new(-1);
    let prune = Cell::new(-1);
    let prune_tags = Cell::new(-1);
    let dry_run = Cell::new(0);
    let porcelain = Cell::new(false);
    let write_fetch_head = Cell::new(true);
    let append = Cell::new(false);
    let atomic = Cell::new(false);
    let keep = Cell::new(false);
    let update_head_ok = Cell::new(false);
    let progress = Cell::new(-1);
    let ipv4 = Cell::new(false);
    let ipv6 = Cell::new(false);
    let auto_maintenance = Cell::new(true);
    let set_upstream = Cell::new(false);
    let refetch = Cell::new(false);
    let stdin = Cell::new(false);
    let jobs = Cell::new(-1);
    let write_commit_graph = Cell::new(-1);
    let show_forced = Cell::new(-1);
    let upload_pack: RefCell<Option<String>> = RefCell::new(None);
    let recurse_submodules: Cell<Option<FetchRecurse>> = Cell::new(None);
    let recurse_default: RefCell<Option<String>> = RefCell::new(None);
    let submodule_prefix: RefCell<Option<String>> = RefCell::new(None);
    let server_options: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let refmap: RefCell<Option<Vec<String>>> = RefCell::new(None);
    let negotiation_restrict: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let negotiate_only = Cell::new(false);
    let prefetch = Cell::new(false);
    let negotiation_include: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let depth: RefCell<Option<String>> = RefCell::new(None);
    let shallow_since: RefCell<Option<String>> = RefCell::new(None);
    let shallow_exclude: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let deepen: RefCell<Option<String>> = RefCell::new(None);
    let unshallow = Cell::new(false);
    let update_shallow = Cell::new(false);
    let filters: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let no_filter = Cell::new(false);
    // The options in the order of git's `-h` output: what transfers,
    // then what is stored.
    let mut table = vec![
            Opt::verbose(&verbose, msg::HELP_VERBOSE),
            Opt::quiet(&quiet, msg::HELP_QUIET),
            Opt::bool(None, "all", &all, msg::HELP_ALL),
            Opt::flag(None, "set-upstream", &set_upstream, msg::HELP_SET_UPSTREAM),
            Opt::flag('a', "append", &append, msg::HELP_APPEND),
            Opt::flag(None, "atomic", &atomic, msg::HELP_ATOMIC),
            Opt::string(None, "upload-pack", &upload_pack, "path", msg::HELP_UPLOAD_PACK),
    ];
    table.extend([
            Opt::force(&force, msg::HELP_FORCE),
            Opt::flag('m', "multiple", &multiple, msg::HELP_MULTIPLE),
            Opt::bool('t', "tags", &tags, msg::HELP_TAGS),
            Opt::set_int('n', None, &tags, msg::HELP_NO_TAGS, 0).noneg(),
            Opt::integer('j', "jobs", &jobs, msg::HELP_JOBS),
            Opt::flag(None, "prefetch", &prefetch, msg::HELP_PREFETCH),
            Opt::bool('p', "prune", &prune, msg::HELP_PRUNE),
            Opt::bool('P', "prune-tags", &prune_tags, msg::HELP_PRUNE_TAGS),
            Opt::callback(
                None,
                "recurse-submodules",
                Some("on-demand"),
                msg::HELP_RECURSE_SUBMODULES,
                |v, unset| {
                    let m = if unset {
                        FetchRecurse::No
                    } else {
                        let v = v.unwrap_or("yes");
                        crate::fetch_submodules::parse_mode(v).ok_or_else(|| {
                            CallbackError::Fatal(msg::bad_recurse_submodules(v))
                        })?
                    };
                    recurse_submodules.set(Some(m));
                    Ok(())
                },
            )
            .optional(None),
            Opt::bool(None, "dry-run", &dry_run, msg::HELP_DRY_RUN),
            Opt::flag(None, "porcelain", &porcelain, msg::HELP_PORCELAIN),
            Opt::flag(None, "write-fetch-head", &write_fetch_head, msg::HELP_WRITE_FETCH_HEAD),
            Opt::flag('k', "keep", &keep, msg::HELP_KEEP),
            Opt::flag('u', "update-head-ok", &update_head_ok, msg::HELP_UPDATE_HEAD_OK),
            Opt::bool(None, "progress", &progress, msg::HELP_PROGRESS),
            Opt::string(None, "depth", &depth, "depth", msg::HELP_DEPTH),
            Opt::string(None, "shallow-since", &shallow_since, "time", msg::HELP_SHALLOW_SINCE),
            Opt::string_list(
                None,
                "shallow-exclude",
                &shallow_exclude,
                "ref",
                msg::HELP_SHALLOW_EXCLUDE,
            ),
            Opt::string(None, "deepen", &deepen, "n", msg::HELP_DEEPEN),
            Opt::flag(None, "unshallow", &unshallow, msg::HELP_UNSHALLOW).noneg(),
            Opt::flag(None, "refetch", &refetch, msg::HELP_REFETCH).noneg(),
            Opt::flag(None, "update-shallow", &update_shallow, msg::HELP_UPDATE_SHALLOW),
            Opt::callback(None, "refmap", Some("refmap"), msg::HELP_REFMAP, |v, _| {
                refmap
                    .borrow_mut()
                    .get_or_insert_with(Vec::new)
                    .push(v.unwrap_or_default().to_owned());
                Ok(())
            })
            .noneg(),
            Opt::string_list(
                'o',
                "server-option",
                &server_options,
                "server-specific",
                msg::HELP_SERVER_OPTION,
            ),
            Opt::flag('4', "ipv4", &ipv4, msg::HELP_IPV4).noneg(),
            Opt::flag('6', "ipv6", &ipv6, msg::HELP_IPV6).noneg(),
            Opt::string_list(
                None,
                "negotiation-restrict",
                &negotiation_restrict,
                "revision",
                msg::HELP_NEGOTIATION_RESTRICT,
            ),
            Opt::string_list(
                None,
                "negotiation-tip",
                &negotiation_restrict,
                "revision",
                msg::HELP_NEGOTIATION_TIP,
            ),
            Opt::string_list(
                None,
                "negotiation-include",
                &negotiation_include,
                "revision",
                msg::HELP_NEGOTIATION_INCLUDE,
            ),
            Opt::flag(None, "negotiate-only", &negotiate_only, msg::HELP_NEGOTIATE_ONLY),
            Opt::callback(None, "filter", Some("args"), msg::HELP_FILTER, |v, unset| {
                match v {
                    Some(spec) if !unset => filters.borrow_mut().push(spec.to_owned()),
                    _ => {
                        filters.borrow_mut().clear();
                        no_filter.set(true);
                    }
                }
                Ok(())
            }),
            Opt::flag(None, "auto-maintenance", &auto_maintenance, msg::HELP_AUTO_MAINTENANCE),
            Opt::flag(None, "auto-gc", &auto_maintenance, msg::HELP_AUTO_MAINTENANCE),
            Opt::bool(None, "show-forced-updates", &show_forced, msg::HELP_SHOW_FORCED),
            Opt::bool(None, "write-commit-graph", &write_commit_graph, msg::HELP_WRITE_COMMIT_GRAPH),
            Opt::flag(None, "stdin", &stdin, msg::HELP_STDIN),
            Opt::string(None, "recurse-submodules-default", &recurse_default, "on-demand", "")
                .hidden(),
            Opt::string(None, "submodule-prefix", &submodule_prefix, "dir", "").hidden(),
    ]);
    let mut parser = Parser::new(msg::USAGE, table);
    let rest = parser.parse(argv)?.args;
    drop(parser);
    let mut recurse = recurse_submodules.get();
    if recurse.is_some_and(|m| m != FetchRecurse::No) && negotiate_only.get() {
        return Err(Die::Fatal(msg::options_together(
            "--negotiate-only",
            "--recurse-submodules",
        )));
    }
    // The porcelain output has no place for submodule fetches: git refuses
    // an explicit `--recurse-submodules` and otherwise leaves the
    // submodules alone, whatever the configuration says.
    if porcelain.get() {
        if recurse.is_some_and(|m| m != FetchRecurse::No) {
            return Err(Die::Fatal(msg::options_together(
                "--porcelain",
                "--recurse-submodules",
            )));
        }
        recurse = Some(FetchRecurse::No);
    }
    let recurse_default = match recurse_default.borrow().as_deref() {
        None => None,
        Some(v) => Some(
            crate::fetch_submodules::parse_mode(v)
                .ok_or_else(|| Die::Fatal(msg::bad_recurse_submodules(v)))?,
        ),
    };
    let args = Args {
        write_commit_graph: write_commit_graph.get(),
        verbose: verbose.get(),
        quiet: quiet.get(),
        all: (all.get() >= 0).then(|| all.get() > 0),
        multiple: multiple.get(),
        force: force.get() > 0,
        tags: tags.get(),
        prune: prune.get(),
        prune_tags: prune_tags.get(),
        dry_run: dry_run.get() > 0,
        porcelain: porcelain.get(),
        write_fetch_head: write_fetch_head.get(),
        filters: filters.into_inner(),
        no_filter: no_filter.get(),
        append: append.get(),
        atomic: atomic.get(),
        keep: keep.get(),
        update_head_ok: update_head_ok.get(),
        progress: progress.get(),
        ipv4: ipv4.get(),
        ipv6: ipv6.get(),
        auto_maintenance: auto_maintenance.get(),
        set_upstream: set_upstream.get(),
        refetch: refetch.get(),
        negotiate_only: negotiate_only.get(),
        prefetch: prefetch.get(),
        stdin: stdin.get(),
        jobs: (jobs.get() >= 0).then(|| i64::from(jobs.get())),
        upload_pack: upload_pack.into_inner(),
        server_options: server_options.into_inner(),
        refmap: refmap.into_inner(),
        negotiation_restrict: negotiation_restrict.into_inner(),
        negotiation_include: negotiation_include.into_inner(),
        depth: depth.into_inner(),
        shallow_since: shallow_since.into_inner(),
        shallow_exclude: shallow_exclude.into_inner(),
        deepen: deepen.into_inner(),
        unshallow: unshallow.get(),
        update_shallow: update_shallow.get(),
        show_forced_updates: show_forced.get(),
        recurse,
        recurse_default,
        submodule_prefix: submodule_prefix.into_inner(),
    };
    Ok((args, rest))
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    run_with_reflog_action(ctx, argv, None)
}

/// The members of the remote group `name` (`remotes.<name>`), if any.
fn group(config: &ferabido_config::ConfigSet, name: &str) -> Option<Vec<String>> {
    let key = format!("remotes.{name}");
    let mut found = false;
    let mut out = Vec::new();
    for e in config.get_all(key.as_bytes()) {
        found = true;
        if let Some(v) = &e.value {
            out.extend(v.to_str_lossy().split_ascii_whitespace().map(str::to_owned));
        }
    }
    found.then_some(out)
}

/// The configured remotes in configuration order.
fn remote_names(config: &ferabido_config::ConfigSet) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for e in config.entries() {
        let name = e.name.to_str_lossy();
        let Some(rest) = name.strip_prefix("remote.") else {
            continue;
        };
        let Some((remote, _)) = rest.rsplit_once('.') else {
            continue;
        };
        if !names.iter().any(|n| n == remote) {
            names.push(remote.to_owned());
        }
    }
    names
}

/// [`run`] for another command fetching in-process (`remote update`):
/// `action` replaces the reflog action derived from `argv` (an explicit
/// `$GIT_REFLOG_ACTION` still wins).
pub fn run_with_reflog_action(
    ctx: &mut Context,
    argv: &[String],
    action: Option<&str>,
) -> CmdResult {
    let code = fetch_main(ctx, argv, action)?;
    if code == 0 {
        write_commit_graph_after(ctx, argv);
    }
    Ok(code)
}

/// `--write-commit-graph` / `fetch.writeCommitGraph`: a new split layer of
/// the commit-graph after the fetch.
fn write_commit_graph_after(ctx: &Context, argv: &[String]) {
    let Ok((args, _)) = parse(argv) else {
        return;
    };
    if args.dry_run || args.negotiate_only {
        return;
    }
    let Ok(setup) = repo::setup(ctx, Mode::Required) else {
        return;
    };
    let config = repo::config(ctx, &setup);
    let want = match args.write_commit_graph {
        -1 => config
            .bool("fetch.writecommitgraph")
            .ok()
            .flatten()
            .unwrap_or(false),
        v => v > 0,
    };
    if want {
        crate::commit_graph::write_reachable(
            &setup,
            &config,
            Some(ferabido_commitgraph::write::Split::Merge),
            false,
        );
    }
}

fn fetch_main(ctx: &mut Context, argv: &[String], action: Option<&str>) -> CmdResult {
    let (args, mut rest) = parse(argv)?;

    // Shallow options (fetch-options.adoc).
    let mut deepen_n: Option<u32> = None;
    let mut deepen_relative = false;
    if let Some(d) = args.depth.as_deref() {
        match d.parse::<i64>() {
            Ok(n) if n > 0 => deepen_n = Some(n.min(i64::from(i32::MAX)) as u32),
            _ => return Err(Die::Fatal(msg::depth_not_positive(d))),
        }
    }
    if let Some(d) = args.deepen.as_deref() {
        if args.depth.is_some() {
            return Err(Die::Fatal(msg::options_together("--deepen", "--depth")));
        }
        let n: i64 = d
            .parse()
            .map_err(|_| Die::Fatal(msg::depth_not_positive(d)))?;
        if n < 0 {
            return Err(Die::Fatal(msg::NEGATIVE_DEEPEN.into()));
        }
        if n > 0 {
            deepen_n = Some(n.min(i64::from(i32::MAX)) as u32);
            deepen_relative = true;
        }
    }
    if args.unshallow && deepen_n.is_some() {
        return Err(Die::Fatal(msg::options_together("--depth", "--unshallow")));
    }
    let deepen_since = match args.shallow_since.as_deref() {
        Some(t) => {
            let dctx = ferabido_date::DateContext::from_env();
            Some(ferabido_date::approxidate(t, &dctx) as i64)
        }
        None => None,
    };

    let setup = repo::setup(ctx, Mode::Required)?;
    let config = repo::config(ctx, &setup);
    if args.stdin {
        // Refspecs one per line after those on the command line.
        let mut lines = Vec::new();
        for line in std::io::stdin().lock().lines() {
            let line = line.map_err(|e| Die::from_error(&e))?;
            if !line.is_empty() {
                lines.push(line);
            }
        }
        if rest.is_empty() && !lines.is_empty() {
            rest.push("origin".into());
        }
        rest.extend(lines);
    }
    // A value-less `fetch.negotiationAlgorithm` fails before anything else.
    if let Some(e) = config.get("fetch.negotiationalgorithm") {
        if e.value.is_none() {
            eprintln!("error: {}", msg::missing_value("fetch.negotiationalgorithm"));
            return Err(Die::Fatal(crate::revisions::unable_to_parse(
                "fetch.negotiationalgorithm",
                e,
            )));
        }
    }
    let output = match config.get("fetch.output") {
        None => None,
        Some(e) => match e.value.as_ref().map(|v| v.to_str_lossy().into_owned()) {
            None => {
                eprintln!("error: {}", msg::missing_value("fetch.output"));
                return Err(Die::Fatal(crate::revisions::unable_to_parse(
                    "fetch.output",
                    e,
                )));
            }
            Some(v) if v == "full" || v == "compact" => Some(v),
            Some(v) => return Err(Die::Fatal(msg::invalid_output(&v))),
        },
    };
    let compact = output.as_deref() == Some("compact");

    // Several remotes?
    let fetch_all = args.all.unwrap_or_else(|| {
        rest.is_empty()
            && !args.multiple
            && config.bool("fetch.all").ok().flatten().unwrap_or(false)
    });
    let remotes = Remotes::from_config(&config).map_err(super::ls_remote::remote_config_die)?;
    for w in remotes.warnings() {
        eprintln!("warning: {w}");
    }
    let configured = remote_names(&config);
    let mut names: Option<Vec<String>> = None;
    if fetch_all {
        if !rest.is_empty() {
            return Err(Die::Fatal(msg::ALL_NO_ARGUMENTS.into()));
        }
        let mut list = Vec::new();
        for name in &configured {
            let r = remotes
                .get(name.as_bytes(), None)
                .map_err(|e| Die::from_error(&e))?;
            if !r.skip_fetch_all {
                list.push(name.clone());
            }
        }
        names = Some(list);
    } else if args.multiple {
        let mut list = Vec::new();
        for arg in &rest {
            if let Some(members) = group(&config, arg) {
                list.extend(members);
            } else if configured.iter().any(|n| n == arg) {
                list.push(arg.clone());
            } else {
                return Err(Die::Fatal(msg::no_such_remote_or_group(arg)));
            }
        }
        names = Some(list);
    } else if let Some(first) = rest.first() {
        if !configured.iter().any(|n| n == first) {
            if let Some(members) = group(&config, first) {
                if rest.len() > 1 {
                    return Err(Die::Fatal(msg::GROUP_WITH_REFSPECS.into()));
                }
                names = Some(members);
            }
        }
    }
    let quiet_mode = args.quiet > 0;
    if let Some(mut list) = names {
        list.dedup();
        if list.len() == 1 {
            rest = list;
        } else {
            return fetch_multiple(ctx, &args, &setup, &list, quiet_mode);
        }
    }

    let mut repo = crate::odb_env::local_repo(&setup, config, crate::callbacks::stderr_sink()).map_err(|e| Die::from_error(&e))?;
    let hooks = crate::hooks::for_repo(ctx, &setup, &repo.config)?;
    repo.transaction_hook = Some(Box::new(move |state, updates| {
        let mut input = Vec::new();
        for (old, new, name) in updates {
            input.extend_from_slice(format!("{old} {new} {name}\n").as_bytes());
        }
        let opts = ferabido_hook::RunOptions::with_args([state.as_str()])
            .stdin(ferabido_hook::Input::Data(&input));
        let outcome = hooks.run("reference-transaction", &opts)?;
        let can_abort = matches!(
            state,
            ferabido_refs::HookState::Preparing | ferabido_refs::HookState::Prepared
        );
        if can_abort && !outcome.ok() {
            return Err(crate::messages::hook::transaction_aborted_by_hook(
                state.as_str(),
            ));
        }
        Ok(())
    }));
    if args.unshallow {
        if repo.shallow().is_empty() {
            return Err(Die::Fatal(msg::UNSHALLOW_COMPLETE.into()));
        }
        deepen_n = Some(i32::MAX as u32);
    }
    for w in &repo.warnings {
        eprintln!("warning: {w}");
    }

    let mut defaulted = false;
    let (name, refspecs): (Vec<u8>, Vec<String>) = match rest.split_first() {
        Some((r, more)) => (r.as_bytes().to_vec(), more.to_vec()),
        None => {
            let branch_remote = repo
                .current_branch()
                .and_then(|b| {
                    BranchConfig::from_config(&repo.config, &ferabido_bstr::to_bytes(&b["refs/heads/".len()..]))
                        .ok()
                })
                .and_then(|b| b.remote);
            defaulted = branch_remote.is_none();
            let name = remotes.default_remote_name(branch_remote.as_ref().map(|r| r.as_bstr()));
            (name.to_vec(), Vec::new())
        }
    };
    let remote = remotes
        .get(&name, Some(&repo.git_dir))
        .map_err(|e| Die::from_error(&e))?;
    if defaulted && !remote.is_configured() {
        // No remote to fall back to: like git, there is nothing to fetch
        // (`FETCH_HEAD` ends up empty, which `pull` relies on).
        if args.write_fetch_head && !args.append && !args.dry_run {
            let _ = std::fs::write(repo.git_dir.join("FETCH_HEAD"), b"");
        }
        return Ok(0);
    }
    for w in &remote.warnings {
        eprintln!("warning: {w}");
    }
    if args.negotiate_only {
        return negotiate_only(ctx, &setup, &repo, &remote, &args);
    }
    if args.refmap.is_some() && refspecs.is_empty() {
        return Err(Die::Fatal(msg::REFMAP_WITHOUT_REFSPECS.into()));
    }

    let reflog_action = match crate::argv::env_string("GIT_REFLOG_ACTION") {
        Some(a) if !a.is_empty() => a,
        _ if action.is_some() => action.unwrap_or_default().to_owned(),
        _ => {
            let mut a = String::from("fetch");
            for arg in &argv[1..] {
                a.push(' ');
                // No credentials from URLs in reflog messages.
                a.push_str(&ferabido_fetch::display::anonymize(arg));
            }
            a
        }
    };
    let show_progress = match args.progress {
        -1 => !quiet_mode && std::io::stderr().is_terminal(),
        p => p > 0,
    };
    // `fetch.showForcedUpdates` / `--[no-]show-forced-updates`.
    let show_forced_updates = match args.show_forced_updates {
        -1 => repo
            .config
            .bool("fetch.showforcedupdates")
            .ok()
            .flatten()
            .unwrap_or(true),
        v => v > 0,
    };
    let (filter, promisor) = crate::promisor::fetch_filter(
        &setup,
        &repo.config,
        &remote.name.to_str_lossy(),
        &args.filters,
        args.no_filter,
    )?;
    let negotiation = negotiation_tips(ctx, &setup, &repo, &remote.name.to_str_lossy(), &args)?;
    let opts = FetchOptions {
        filter,
        promisor,
        refspecs,
        tags: match args.tags {
            1 => Some(TagOpt::All),
            0 => Some(TagOpt::NoTags),
            _ => None,
        },
        prune: match args.prune {
            -1 => None,
            p => Some(p > 0),
        },
        prune_tags: match args.prune_tags {
            -1 => None,
            p => Some(p > 0),
        },
        force: args.force,
        dry_run: args.dry_run,
        update_head_ok: args.update_head_ok,
        write_fetch_head: args.write_fetch_head,
        append: args.append,
        reflog_action,
        no_progress: !show_progress,
        meters: crate::callbacks::meters(show_progress),
        server_options: args.server_options.clone(),
        keep: args.keep,
        refmap: args.refmap.clone(),
        checked_out: ferabido_porcelain::worktrees::checked_out_branches(&setup, &repo.config),
        refetch: args.refetch,
        atomic: args.atomic,
        negotiation_tips: negotiation.as_ref().map(|n| n.0.clone()),
        negotiation_include: negotiation.map(|n| n.1).unwrap_or_default(),
        deepen: deepen_n,
        deepen_relative,
        deepen_since,
        deepen_not: args.shallow_exclude.clone(),
        update_shallow: args.update_shallow,
        no_show_forced_updates: !show_forced_updates,
        prefetch: args.prefetch,
        rev_list: Some(crate::connectivity::runner(
            ctx,
            std::path::absolute(&repo.git_dir).unwrap_or_else(|_| repo.git_dir.clone()),
        )),
    };
    let env = SystemEnv::default();
    let connect = ConnectSettings {
        resolver: None,
        connector: None,
        local_connector: None,
        env: &env,
        config: &repo.config,
        base_env: ctx.child_env(),
        upload_pack: args
            .upload_pack
            .clone()
            .or_else(|| remote.upload_pack.as_ref().map(|u| u.to_str_lossy().into_owned())),
        ip: if args.ipv4 {
            IpVersion::V4
        } else if args.ipv6 {
            IpVersion::V6
        } else {
            IpVersion::Any
        },
        verbose: args.verbose > 0 && !quiet_mode,
        sink: crate::callbacks::stderr_sink(),
        cancel: None,
        credentials: ferabido_transport::credential::CredentialSource::Interactive,
    };
    crate::color::set_remote_colors(crate::color::remote_colors(&repo.config));
    crate::color::set_sideband_controls(&repo.config, None);
    if !show_forced_updates
        && ctx
            .advisor(&repo.config)?
            .enabled(Advice::FetchShowForcedUpdates)
            .map_err(Die::Fatal)?
    {
        eprintln!("warning: {}", msg::FORCED_UPDATES_CHECK_DISABLED);
    }
    let sub_opts = crate::fetch_submodules::Options {
        cli: args.recurse,
        default: args.recurse_default,
        prefix: args.submodule_prefix.clone().unwrap_or_default(),
        jobs: args.jobs,
        child_args: args.submodule_options(),
        quiet: quiet_mode,
    };
    let recursing = args.recurse != Some(FetchRecurse::No);
    // A store with the configured reftable settings (`reftable.blockSize`
    // and the like), held for the whole fetch: the stack keeps them only
    // while a store pins it, and the fetch writes its tables through it.
    // The fetch's own store names its directories absolutely (as git does
    // in lock messages) and stacks are shared by path: use the same paths.
    let settings_store = {
        let mut abs = setup.clone();
        let full = |p: &std::path::Path| {
            std::path::absolute(setup.cwd.join(p)).unwrap_or_else(|_| p.to_path_buf())
        };
        abs.common_dir = full(&setup.common_dir);
        abs.git_dir = full(&setup.git_dir);
        crate::refs_support::ref_store(&abs, &repo.config)
    };
    // The refs as they were (unpeeled: only peeled when a fetched tip is
    // new, see `fetch_submodules::fetch`).
    let old_tips: Vec<ferabido_hash::ObjectId> = if recursing {
        use ferabido_refs::RefStore as _;
        settings_store
            .iter(&ferabido_refs::IterOptions::prefix(""))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|item| match item {
                ferabido_refs::IterItem::Ref(r) => r.oid,
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    };
    // With submodule recursion on, git reads `.gitmodules` (from `HEAD`
    // when there is no such file in the work tree or index) before it
    // fetches: its `fetch.recurseSubmodules` and `submodule.fetchJobs`
    // count, and in a partial clone that brings the root tree of `HEAD`
    // (and what the lazy fetch sends with it).
    let prepared = if recursing && !args.negotiate_only {
        let lazy = crate::promisor::lazy().set_enabled(true);
        let prepared = match crate::repository::Repo::from_setup(ctx, setup.clone()) {
            Ok(early) => crate::fetch_submodules::prepare(&early, args.recurse),
            Err(_) => Ok(None),
        };
        crate::promisor::lazy().set_enabled(lazy);
        prepared?
    } else {
        None
    };
    if !args.dry_run {
        fetch_bundle_uri_once(&repo, &connect)?;
    }
    let mut result =
        ferabido_fetch::fetch(&repo, &remote, &opts, &connect, &mut crate::callbacks::remote_progress()).map_err(|e| Die::from_error(&e))?;
    crate::promisor::remember(result.promisors.iter().cloned());
    let new_tips: Vec<ferabido_hash::ObjectId> = result
        .lines
        .iter()
        .filter(|l| l.remote.is_some() && !l.status.is_error())
        .map(|l| l.new)
        .collect();
    // Without FETCH_HEAD, refs stored nowhere are not listed.
    if !args.write_fetch_head && !args.dry_run {
        result.lines.retain(|l| l.local.is_some());
    }

    if let (Some(w), false) = (&result.head_warning, quiet_mode) {
        let advisor = ctx.advisor(&repo.config)?;
        advisor
            .advise(Advice::FetchRemoteHeadWarn, &msg::remote_head_hint(&w.remote, &w.branch))
            .map_err(Die::Fatal)?;
    }
    let mut err = crate::argv::stderr();
    for w in &result.warnings {
        let _ = writeln!(err, "warning: {w}");
    }
    for e in &result.errors {
        let _ = writeln!(err, "error: {e}");
    }
    let verbosity = if quiet_mode { -1 } else { args.verbose };
    // The repository set up above; its configuration is read again (the
    // fetch may have changed it).
    let cli_repo = crate::repository::Repo::from_setup(ctx, setup.clone())?;
    // The default abbreviation counts the objects: only when a line shows
    // an object name (not for the usual quiet or no-op fetch).
    let abbrev_len = if !args.porcelain
        && result
            .lines
            .iter()
            .any(|l| ferabido_fetch::display::shown(l, verbosity))
    {
        cli_repo.default_abbrev()
    } else {
        7
    };
    let abbrev = |id: &ferabido_hash::ObjectId| cli_repo.abbrev(id, abbrev_len);
    if args.porcelain {
        let mut out = ferabido_fs::stdio::stdout().lock();
        let _ = out.write_all(&ferabido_bstr::to_bytes(&display::porcelain(&result.lines, repo.hash)));
    } else {
        let text = display::render(
            &result.url,
            &result.lines,
            &display::DisplayOptions {
                verbosity,
                columns: columns(),
                abbrev: &abbrev,
                abbrev_len,
                compact,
            },
        );
        // Reference names that are not UTF-8 are printed as their bytes.
        let _ = err.write_all(&ferabido_bstr::to_bytes(&text));
    }
    // A ref that could not be written (e.g. a directory/file conflict
    // with a stale remote-tracking branch).
    let failed = result
        .lines
        .iter()
        .any(|l| matches!(l.status, ferabido_fetch::update::Status::Failed(_)));
    if failed && remote.is_configured() {
        let _ = writeln!(err, "error: {}", msg::prune_advice(&remote.name.to_str_lossy()));
    }
    for late in &result.late_errors {
        let _ = writeln!(err, "error: {late}");
    }
    let mut code = result.exit_code();
    drop(err);
    if let (Some(w), false) = (&result.head_warning, quiet_mode) {
        println!("{}", w.text);
    }
    // Also when a ref could not be updated (t5510 "even with conflicts").
    if args.set_upstream {
        code = code.max(set_upstream(&repo, &remote, &result)?);
    }
    if recursing && !args.negotiate_only {
        // `cli_repo` was opened after the fetch: the objects just fetched
        // are visible to it.
        code = code.max(crate::fetch_submodules::fetch(
            &cli_repo,
            &sub_opts,
            prepared.as_ref(),
            &old_tips,
            &new_tips,
        )?);
    }
    if (code == 0 || !result.late_errors.is_empty()) && args.auto_maintenance {
        // The automatic maintenance after fetching (a `maintenance run
        // --auto` child process), with the configuration as read after
        // the fetch.
        crate::maintenance::run_auto_configured(ctx, &cli_repo.config, quiet_mode, args.refetch);
    }
    drop(settings_store);
    Ok(code)
}

/// `--all`, `--multiple`, a group: every remote in turn, `FETCH_HEAD`
/// collecting them all.
fn fetch_multiple(
    ctx: &mut Context,
    args: &Args,
    setup: &ferabido_repo::Setup,
    names: &[String],
    quiet: bool,
) -> CmdResult {
    let jobs = match args.jobs {
        Some(n) => n,
        None => {
            let config = repo::config(ctx, setup);
            config.int("fetch.parallel").ok().flatten().unwrap_or(1)
        }
    };
    // 0 (also from the configuration): as many as there are processors.
    let jobs = if jobs == 0 {
        std::thread::available_parallelism().map_or(1, |n| n.get() as i64)
    } else {
        jobs
    }
    .max(1);
    if args.write_fetch_head && !args.dry_run && !args.append {
        let _ = std::fs::write(setup.cwd.join(&setup.git_dir).join("FETCH_HEAD"), b"");
    }
    let parallel = jobs > 1;
    if parallel {
        trace_parallel(jobs.min(names.len() as i64));
    }
    let mut code = 0;
    if parallel {
        if !run_parallel(ctx, args, names, jobs as usize, quiet) {
            code = 1;
        }
    } else {
        for name in names {
            if !quiet && !args.porcelain {
                crate::argv::outln(&msg::fetching(name));
            }
            let mut argv = vec!["fetch".to_owned()];
            argv.extend(args.child_options());
            argv.push(name.clone());
            let child = match run_with_reflog_action(ctx, &argv, None) {
                Ok(c) => c,
                Err(die) => die.emit(),
            };
            if child != 0 {
                eprintln!("error: {}", msg::could_not_fetch(name));
                code = 1;
            }
        }
    }
    if parallel {
        trace_parallel_done();
    }
    if args.auto_maintenance {
        maintenance(ctx, quiet, args.refetch);
    }
    Ok(code)
}

/// One child of [`run_parallel`] still running.
struct Running {
    task: usize,
    child: std::process::Child,
    /// Output received while another child owned the terminal.
    buf: Vec<u8>,
}

/// Gives the terminal to the next occupied slot after the one that had it
/// (`last`, wrapping around) when nobody has it, showing what that child
/// printed so far.
fn pick_owner(
    slots: &mut [Option<Running>],
    owner: &mut Option<usize>,
    last: &mut usize,
    write: &dyn Fn(&[u8]),
) {
    if owner.is_some() {
        return;
    }
    let n = slots.len();
    if let Some(i) = (1..=n)
        .map(|k| (*last + k) % n)
        .find(|&i| slots[i].is_some())
    {
        *owner = Some(i);
        *last = i;
        if let Some(r) = slots[i].as_mut() {
            write(&std::mem::take(&mut r.buf));
        }
    }
}

/// What the reader threads tell the scheduler.
enum Event {
    Data(usize, Vec<u8>),
    Eof(usize),
}

/// Fetches the remotes with up to `jobs` child processes at a time.
/// Returns whether every child succeeded.
///
/// Output follows git: `Fetching <remote>` (standard output) appears when
/// a child starts; the children's standard output and standard error go to
/// standard error. The first child passes its output through live (then the next
/// occupied slot after its own, wrapping around); the others are collected and shown once a child ends: that
/// child's own output first, then the finished ones in the order they
/// ended, then the next owner takes over.
fn run_parallel(ctx: &Context, args: &Args, names: &[String], jobs: usize, quiet: bool) -> bool {
    use crate::argv::CommandArgs as _;
    use std::io::{Read as _, Write as _};
    use std::process::Stdio;
    let slots_n = jobs.min(names.len()).max(1);
    let mut ok = true;
    let Ok(exe) = ferabido_fs::spawn::self_exe() else {
        return false;
    };
    let (tx, rx) = std::sync::mpsc::channel::<Event>();
    let mut slots: Vec<Option<Running>> = (0..slots_n).map(|_| None).collect();
    let mut owner: Option<usize> = None;
    let mut last_owner = slots_n - 1;
    // Output of finished children that did not own the terminal, in
    // the order they ended.
    let mut finished: Vec<u8> = Vec::new();
    let mut next = 0;
    let mut readers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let write_err = |bytes: &[u8]| {
        let mut err = crate::argv::stderr();
        let _ = err.write_all(bytes);
        let _ = err.flush();
    };
    loop {
        // The next occupied slot owns the terminal when nobody does
        // (chosen before new children start; the scan goes on after the slot
        // that had it last).
        pick_owner(&mut slots, &mut owner, &mut last_owner, &write_err);
        // Start children in the free slots, lowest first.
        for slot in slots.iter_mut() {
            if slot.is_some() || next >= names.len() {
                continue;
            }
            let name = &names[next];
            if !quiet && !args.porcelain {
                crate::argv::outln(&msg::fetching(name));
                let _ = ferabido_fs::stdio::stdout().lock().flush();
            }
            let mut argv = vec!["fetch".to_owned()];
            argv.extend(args.child_options());
            argv.push("--end-of-options".into());
            argv.push(name.clone());
            let mut params: Vec<String> = ctx
                .config_parameters_env()
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect();
            params.push(format!(
                "{}={}",
                crate::context::sq_quote("fetch.bundleURI"),
                crate::context::sq_quote("")
            ));
            let spawned = std::io::pipe().ok().and_then(|(reader, writer)| {
                let w2 = writer.try_clone().ok()?;
                let mut cmd = std::process::Command::new(&exe);
                cmd.raw_args(&argv)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(writer))
                    .stderr(Stdio::from(w2));
                for (k, v) in ctx.child_env() {
                    cmd.env(k, v);
                }
                cmd.env("GIT_CONFIG_PARAMETERS", params.join(" "));
                let child = cmd.spawn().ok()?;
                Some((child, reader))
            });
            let task = next;
            next += 1;
            match spawned {
                Some((child, mut reader)) => {
                    let tx = tx.clone();
                    readers.push(std::thread::spawn(move || {
                        let mut chunk = vec![0u8; 16 * 1024];
                        loop {
                            match reader.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if tx.send(Event::Data(task, chunk[..n].to_vec())).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                        let _ = tx.send(Event::Eof(task));
                    }));
                    *slot = Some(Running {
                        task,
                        child,
                        buf: Vec::new(),
                    });
                }
                None => {
                    ok = false;
                    let m = format!("{}\n", msg::could_not_fetch_code(name, 255));
                    if owner.is_none() {
                        write_err(m.as_bytes());
                    } else {
                        finished.extend_from_slice(m.as_bytes());
                    }
                }
            }
        }
        pick_owner(&mut slots, &mut owner, &mut last_owner, &write_err);
        if slots.iter().all(Option::is_none) && next >= names.len() {
            if !finished.is_empty() {
                write_err(&std::mem::take(&mut finished));
            }
            break;
        }
        let Ok(event) = rx.recv() else {
            break;
        };
        let find = |slots: &[Option<Running>], task: usize| {
            slots
                .iter()
                .position(|s| s.as_ref().is_some_and(|r| r.task == task))
        };
        match event {
            Event::Data(task, bytes) => {
                if let Some(i) = find(&slots, task) {
                    if owner == Some(i) {
                        write_err(&bytes);
                    } else if let Some(r) = slots[i].as_mut() {
                        r.buf.extend_from_slice(&bytes);
                    }
                }
            }
            Event::Eof(task) => {
                let Some(i) = find(&slots, task) else {
                    continue;
                };
                let Some(mut r) = slots[i].take() else {
                    continue;
                };
                let code = r
                    .child
                    .wait()
                    .map_or(255, |s| s.code().unwrap_or(255));
                if code != 0 {
                    ok = false;
                    r.buf.extend_from_slice(
                        format!("{}\n", msg::could_not_fetch_code(&names[task], code)).as_bytes(),
                    );
                }
                if owner == Some(i) {
                    write_err(&r.buf);
                    write_err(&std::mem::take(&mut finished));
                    owner = None;
                } else {
                    finished.extend_from_slice(&r.buf);
                }
            }
        }
    }
    for h in readers {
        let _ = h.join();
    }
    ok
}

/// The automatic maintenance after fetching (a `maintenance run --auto`
/// child process).
fn maintenance(ctx: &Context, quiet: bool, refetch: bool) {
    if refetch {
        crate::maintenance::run_auto_after_refetch(ctx, quiet);
    } else {
        crate::maintenance::run_auto_quiet(ctx, quiet);
    }
}

#[track_caller]
fn trace_parallel(tasks: i64) {
    if ferabido_trace::TRACE.enabled() {
        ferabido_trace::TRACE.write_line(
            ferabido_trace::Location::caller(),
            msg::trace_parallel(tasks).as_bytes(),
        );
    }
}

#[track_caller]
fn trace_parallel_done() {
    if ferabido_trace::TRACE.enabled() {
        ferabido_trace::TRACE.write_line(ferabido_trace::Location::caller(), msg::TRACE_PARALLEL_DONE);
    }
}

/// The values of a multi-valued `remote.<name>.<key>`; an empty value
/// clears the list.
fn config_list(config: &ferabido_config::ConfigSet, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    for e in config.get_all(key.as_bytes()) {
        match e.value.as_ref().map(|v| v.to_str_lossy().into_owned()) {
            Some(v) if !v.is_empty() => out.push(v),
            _ => out.clear(),
        }
    }
    out
}

fn is_glob(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// `--negotiate-only`: print the commits the server has in common with
/// the negotiation tips (protocol v2 servers with `wait-for-done`).
fn negotiate_only(
    ctx: &Context,
    setup: &ferabido_repo::Setup,
    repo: &LocalRepo,
    remote: &ferabido_remote::Remote,
    args: &Args,
) -> CmdResult {
    let name = remote.name.to_str_lossy().into_owned();
    let Some((mut tips, include)) = negotiation_tips(ctx, setup, repo, &name, args)? else {
        return Err(Die::Fatal(msg::NEGOTIATE_ONLY_NEEDS_TIPS.into()));
    };
    for id in include {
        if !tips.contains(&id) {
            tips.push(id);
        }
    }
    let Some(url) = remote.fetch_url() else {
        return Err(Die::Fatal(ferabido_fetch::messages::NO_URL.into()));
    };
    let url = url.to_str_lossy().into_owned();
    let env = SystemEnv::default();
    let connect = ConnectSettings {
        resolver: None,
        connector: None,
        local_connector: None,
        env: &env,
        config: &repo.config,
        base_env: ctx.child_env(),
        upload_pack: args
            .upload_pack
            .clone()
            .or_else(|| remote.upload_pack.as_ref().map(|u| u.to_str_lossy().into_owned())),
        ip: IpVersion::Any,
        verbose: false,
        sink: crate::callbacks::stderr_sink(),
        cancel: None,
        credentials: ferabido_transport::credential::CredentialSource::Interactive,
    };
    let fatal = |e: ferabido_fetch::Error| Die::from_error(&e);
    let negotiation = ferabido_fetch::Negotiation::from_config(&repo.config).map_err(fatal)?;
    let mut session = ferabido_fetch::Session::connect(&url, &connect, "fetch").map_err(fatal)?;
    let server_options: Vec<String> = if args.server_options.is_empty() {
        remote
            .server_options
            .iter()
            .map(|o| o.to_str_lossy().into_owned())
            .collect()
    } else {
        args.server_options.clone()
    };
    let _region = ferabido_trace::trace2::region("fetch", "negotiate-only", true);
    let common = session
        .negotiate_only(repo, &tips, negotiation, &server_options)
        .map_err(fatal)?;
    let Some(common) = common else {
        // The server is left waiting for wants and reports the hang-up.
        eprintln!("warning: {}", msg::NEGOTIATE_ONLY_NEEDS_V2);
        session.hang_up();
        return Ok(255);
    };
    // Like git: no final flush, the connection is just closed.
    drop(session);
    let mut out = ferabido_fs::stdio::stdout().lock();
    for id in common {
        let _ = writeln!(out, "{id}");
    }
    Ok(0)
}

/// `--negotiation-restrict` tips and `--negotiation-include` commits.
type NegotiationTips = (Vec<ferabido_hash::ObjectId>, Vec<ferabido_hash::ObjectId>);

/// The tips of the negotiation (fetch-options.adoc): with
/// `--negotiation-restrict` (or `remote.<name>.negotiationRestrict`) only
/// those revisions, and separately the commits of the refs named by
/// `--negotiation-include` (or `remote.<name>.negotiationInclude`), which
/// go out as plain `have` lines. Unknown names are ignored, a missing
/// object is fatal.
fn negotiation_tips(
    ctx: &Context,
    setup: &ferabido_repo::Setup,
    repo: &LocalRepo,
    remote: &str,
    args: &Args,
) -> Result<Option<NegotiationTips>, Die> {
    use ferabido_pathspec::wildmatch::{WildmatchFlags, wildmatch};
    let pick = |cli: &[String], key: &str| {
        if cli.is_empty() {
            config_list(&repo.config, &format!("remote.{remote}.{key}"))
        } else {
            cli.to_vec()
        }
    };
    let restrict = pick(&args.negotiation_restrict, "negotiationrestrict");
    if restrict.is_empty() {
        return Ok(None);
    }
    let include = pick(&args.negotiation_include, "negotiationinclude");
    let refs = repo.list_refs("");
    let revs = crate::refs_support::Revs::new(ctx, setup)?;
    let mut tips = Vec::new();
    let mut add = |id: ferabido_hash::ObjectId| {
        if !tips.contains(&id) {
            tips.push(id);
        }
    };
    for r in &restrict {
        if is_glob(r) {
            for (name, id) in &refs {
                if wildmatch(r.as_bytes(), name.as_bytes(), WildmatchFlags::NONE) {
                    add(*id);
                }
            }
        } else if let Some(id) = (r.len() == repo.hash.hex_len())
            .then(|| ferabido_hash::ObjectId::from_hex(repo.hash, r.as_bytes()).ok())
            .flatten()
            .or_else(|| revs.resolve(r))
        {
            if !repo.has_object(&id) {
                return Err(Die::Fatal(msg::object_does_not_exist(&id.to_hex())));
            }
            add(id);
        }
    }
    let mut included = Vec::new();
    for pattern in &include {
        for (name, id) in &refs {
            let hit = if is_glob(pattern) {
                wildmatch(pattern.as_bytes(), name.as_bytes(), WildmatchFlags::NONE)
            } else {
                name == pattern
            };
            if hit && !included.contains(id) {
                included.push(*id);
            }
        }
    }
    Ok(Some((tips, included)))
}

/// `--set-upstream`: the current branch tracks the one ref fetched for
/// merging (a command-line refspec without destination, or the remote's
/// `HEAD`).
fn set_upstream(
    repo: &LocalRepo,
    remote: &ferabido_remote::Remote,
    result: &ferabido_fetch::FetchResult,
) -> Result<i32, Die> {
    let candidates: Vec<&ferabido_fetch::refmap::Entry> = result
        .entries
        .iter()
        .filter(|e| e.for_merge && e.local.is_none())
        .collect();
    let [entry] = candidates.as_slice() else {
        if candidates.len() > 1 {
            eprintln!("error: {}", msg::MULTIPLE_BRANCHES_UPSTREAM);
        } else {
            eprintln!("warning: {}", msg::NO_SOURCE_BRANCH_UPSTREAM);
        }
        return Ok(0);
    };
    let remote_name = if remote.is_configured() {
        remote.name.to_str_lossy().into_owned()
    } else {
        remote
            .fetch_url()
            .map(|u| u.to_str_lossy().into_owned())
            .unwrap_or_default()
    };
    let merge = entry.remote.to_str_lossy().into_owned();
    if merge.starts_with("refs/tags/") {
        eprintln!("warning: {}", msg::NO_UPSTREAM_FOR_TAG);
        return Ok(0);
    }
    let Some(branch) = repo.current_branch() else {
        let short = display::pretty_ref(entry.remote.as_bstr());
        eprintln!("warning: {}", msg::upstream_detached(&short, &remote_name));
        return Ok(0);
    };
    let short = &branch["refs/heads/".len()..];
    let path = ferabido_fs::path::join(&repo.common_dir, "config");
    for (key, value) in [("remote", remote_name.as_str()), ("merge", merge.as_str())] {
        let key = crate::tracking::branch_key(short, key);
        config_set(&path, repo.shared(), &key, &ferabido_bstr::to_bytes(value))?;
    }
    Ok(0)
}

/// Bundles of `fetch.bundleURI` were looked at already (`--all` fetches
/// several remotes in one process; the bundles are fetched once).
static BUNDLE_URI_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `fetch.bundleURI` (set by a clone from a bundle list with the
/// `creationToken` heuristic): fetch the bundles newer than
/// `fetch.bundleCreationToken` first, and remember the newest one.
fn fetch_bundle_uri_once(repo: &LocalRepo, connect: &ConnectSettings<'_>) -> Result<(), Die> {
    let Some(uri) = repo
        .config
        .string("fetch.bundleuri")
        .ok()
        .flatten()
        .map(|v| v.to_str_lossy().into_owned())
        .filter(|v| !v.is_empty())
    else {
        return Ok(());
    };
    if BUNDLE_URI_DONE.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    let stored = repo
        .config
        .int64("fetch.bundlecreationtoken")
        .ok()
        .flatten()
        .map_or(0, |v| v.max(0) as u64);
    let o = ferabido_fetch::bundle_uri::fetch_bundle_uri(repo, connect, &uri, Some(stored));
    if let Some(t) = o.token.filter(|t| *t > stored) {
        config_set(
            &ferabido_fs::path::join(&repo.common_dir, "config"),
            repo.shared(),
            b"fetch.bundleCreationToken",
            t.to_string().as_bytes(),
        )?;
    }
    Ok(())
}

fn config_set(
    path: &std::path::Path,
    shared: ferabido_fs::SharedRepository,
    key: &[u8],
    value: &[u8],
) -> Result<(), Die> {
    use ferabido_config::edit::{SetRequest, ValuePattern};
    let req = SetRequest {
        key,
        value: Some(value),
        pattern: &ValuePattern::Any,
        all: false,
        comment: None,
    };
    ferabido_config::write::set_in_file(path, &ferabido_fs::LockOptions::new(shared), &req)
        .map(|_| ())
        .map_err(|e| Die::from_error(&e))
}
