// SPDX-License-Identifier: MIT
//! `git clone` (Documentation/git-clone.adoc, config/clone.adoc,
//! urls.adoc): create a repository from a remote one.
//!
//! The steps: work out the source and the target directory, create and
//! `init` the target, record the remote in the configuration, then talk
//! to the remote through `ferabido-fetch` (any transport: a local path,
//! `file://`, ssh, `git://`, `http(s)://`): `ls-refs`, one `fetch` without
//! negotiation, the connectivity check. The references are written as one
//! initial `packed-refs` file, `HEAD` points at the remote's default
//! branch (or `--branch`), and the initial checkout is a one-way merge into
//! the empty index through `ferabido-unpack`. Everything created is removed
//! again when a step before the checkout fails; a failed checkout leaves
//! the repository (git's "Clone succeeded, but checkout failed.").
//!
//! A local path (without `--no-local`) gets a copy of the source's object
//! store, hard-linked where possible ([`LocalCopy`]); the references still
//! come through the transport. `--revision` clones one revision without
//! refs or refspec; a detached remote `HEAD` is attached to the branch at
//! the same commit when there is one.

use crate::argv::CommandArgs as _;
use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use bstr::ByteSlice;
use ferabido_config::{ConfigSet, SystemEnv};
use ferabido_fetch::{ConnectSettings, PackOptions, ReceivedPack, Session, graph};
use ferabido_hash::ObjectId;
use ferabido_object::ObjectKind;
use ferabido_protocol::v2::{LsRefsArgs, RemoteRef};
use ferabido_refs::packed::PackedRef;
use ferabido_refs::{RefUpdate, Transaction};
use ferabido_remote::refspec::{CloneOptions, Direction, RefspecSet, clone_refspec};
use ferabido_repo::init::{self as repo_init, InitOptions, Notice};
use ferabido_repo::{Setup, SetupOptions, StandardProtectedConfig};
use ferabido_transport::IpVersion;

use crate::messages::clone as msg;
use crate::prelude::*;
use crate::refs_support::{self, Objects, UpdateHooks};
use crate::repo::command_line;
use ferabido_porcelain::clone::{
    self as steps, NewHead as Our, common_dir_of, is_git_directory, promisor_refs,
    reference_objects, repository_git_dir,
};

/// Parsed command line.
#[derive(Default)]
struct Options {
    /// `--sparse`: a cone-mode sparse checkout of the top level files.
    sparse: bool,
    /// `--bundle-uri`.
    bundle_uri: Option<String>,
    quiet: bool,
    progress: Option<bool>,
    no_checkout: bool,
    bare: bool,
    mirror: bool,
    /// `-l`/`--local` (`Some(true)`), `--no-local` (`Some(false)`).
    local: Option<bool>,
    origin: Option<String>,
    branch: Option<String>,
    upload_pack: Option<String>,
    depth: Option<String>,
    /// `--shallow-since`.
    shallow_since: Option<String>,
    /// `--shallow-exclude`.
    shallow_exclude: Vec<String>,
    /// `--[no-]reject-shallow`.
    reject_shallow: Option<bool>,
    /// `--no-hardlinks`.
    no_hardlinks: bool,
    /// `--ref-format`.
    ref_format: Option<ferabido_repo::format::RefStorage>,
    /// `--revision`.
    revision: Option<String>,
    /// `--separate-git-dir`.
    separate_git_dir: Option<String>,
    /// `-s` / `--shared`.
    shared: bool,
    /// `--reference`.
    reference: Vec<String>,
    /// `--reference-if-able`.
    reference_if_able: Vec<String>,
    /// `--dissociate`.
    dissociate: bool,
    /// `--single-branch` / `--no-single-branch`.
    single_branch: Option<bool>,
    tags: bool,
    template: Option<String>,
    config: Vec<String>,
    server_options: Vec<String>,
    ip: IpVersion,
    /// `-v` (connection steps of `git://`).
    verbose: bool,
    /// `--recurse-submodules` pathspecs (`.` for all).
    recurse: Vec<String>,
    shallow_submodules: bool,
    remote_submodules: bool,
    jobs: i32,
    /// `--filter`: the spec sent to the server and the one stored in
    /// `remote.<name>.partialCloneFilter`.
    filter: Option<(String, String)>,
    /// `--also-filter-submodules`.
    filter_submodules: Option<bool>,
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let verbose = Cell::new(0);
    let quiet = Cell::new(0);
    let progress = Cell::new(-1);
    let reject_shallow = Cell::new(-1);
    let no_checkout = Cell::new(false);
    let bare = Cell::new(false);
    let mirror = Cell::new(false);
    let local = Cell::new(-1);
    let no_hardlinks = Cell::new(false);
    let shared = Cell::new(false);
    let recurse = RefCell::new(Vec::new());
    let jobs = Cell::new(-1);
    let template = RefCell::new(None);
    let reference = RefCell::new(Vec::new());
    let reference_if_able = RefCell::new(Vec::new());
    let dissociate = Cell::new(false);
    let origin = RefCell::new(None);
    let branch = RefCell::new(None);
    let revision = RefCell::new(None);
    let upload_pack = RefCell::new(None);
    let depth = RefCell::new(None);
    let shallow_since = RefCell::new(None);
    let shallow_exclude = RefCell::new(Vec::new());
    let single_branch = Cell::new(-1);
    let tags = Cell::new(1);
    let shallow_submodules = Cell::new(false);
    let separate_git_dir = RefCell::new(None);
    let ref_format = RefCell::new(None);
    let config = RefCell::new(Vec::new());
    let server_options = RefCell::new(Vec::new());
    let ip = Cell::new(0);
    let filter: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let also_filter_submodules = Cell::new(-1);
    let remote_submodules = Cell::new(false);
    let sparse = Cell::new(false);
    let bundle_uri = RefCell::new(None);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::verbose(&verbose, msg::HELP_VERBOSE),
            Opt::quiet(&quiet, msg::HELP_QUIET),
            Opt::bool(None, "progress", &progress, msg::HELP_PROGRESS),
            Opt::bool(None, "reject-shallow", &reject_shallow, msg::HELP_REJECT_SHALLOW),
            Opt::flag('n', "no-checkout", &no_checkout, msg::HELP_NO_CHECKOUT),
            Opt::flag(None, "bare", &bare, msg::HELP_BARE),
            Opt::flag(None, "mirror", &mirror, msg::HELP_MIRROR),
            Opt::bool('l', "local", &local, msg::HELP_LOCAL),
            Opt::flag(None, "no-hardlinks", &no_hardlinks, msg::HELP_NO_HARDLINKS),
            Opt::flag('s', "shared", &shared, msg::HELP_SHARED),
            Opt::callback(
                None,
                "recurse-submodules",
                Some("pathspec"),
                msg::HELP_RECURSE_SUBMODULES,
                |v, unset| {
                    if unset {
                        recurse.borrow_mut().clear();
                    } else {
                        recurse.borrow_mut().push(v.unwrap_or(".").to_owned());
                    }
                    Ok(())
                },
            )
            .optional(None),
            Opt::alias(None, "recursive", "recurse-submodules"),
            Opt::integer('j', "jobs", &jobs, msg::HELP_JOBS),
            Opt::string(None, "template", &template, "template-directory", msg::HELP_TEMPLATE),
            Opt::string_list(None, "reference", &reference, "repo", msg::HELP_REFERENCE),
            Opt::string_list(
                None,
                "reference-if-able",
                &reference_if_able,
                "repo",
                msg::HELP_REFERENCE,
            ),
            Opt::flag(None, "dissociate", &dissociate, msg::HELP_DISSOCIATE),
            Opt::string('o', "origin", &origin, "name", msg::HELP_ORIGIN),
            Opt::string('b', "branch", &branch, "branch", msg::HELP_BRANCH),
            Opt::string(None, "revision", &revision, "rev", msg::HELP_REVISION),
            Opt::string('u', "upload-pack", &upload_pack, "path", msg::HELP_UPLOAD_PACK),
            Opt::string(None, "depth", &depth, "depth", msg::HELP_DEPTH),
            Opt::string(None, "shallow-since", &shallow_since, "time", msg::HELP_SHALLOW_SINCE),
            Opt::string_list(
                None,
                "shallow-exclude",
                &shallow_exclude,
                "ref",
                msg::HELP_SHALLOW_EXCLUDE,
            ),
            Opt::bool(None, "single-branch", &single_branch, msg::HELP_SINGLE_BRANCH),
            Opt::bool(None, "tags", &tags, msg::HELP_TAGS),
            Opt::flag(
                None,
                "shallow-submodules",
                &shallow_submodules,
                msg::HELP_SHALLOW_SUBMODULES,
            ),
            Opt::string(
                None,
                "separate-git-dir",
                &separate_git_dir,
                "gitdir",
                msg::HELP_SEPARATE_GIT_DIR,
            ),
            Opt::string(None, "ref-format", &ref_format, "format", msg::HELP_REF_FORMAT),
            Opt::string_list('c', "config", &config, "key=value", msg::HELP_CONFIG),
            Opt::string_list(
                None,
                "server-option",
                &server_options,
                "server-specific",
                msg::HELP_SERVER_OPTION,
            ),
            Opt::set_int('4', "ipv4", &ip, msg::HELP_IPV4, 4).noneg(),
            Opt::set_int('6', "ipv6", &ip, msg::HELP_IPV6, 6).noneg(),
            Opt::callback(None, "filter", Some("args"), msg::HELP_FILTER, |v, unset| {
                match v {
                    Some(spec) if !unset => filter.borrow_mut().push(spec.to_owned()),
                    _ => filter.borrow_mut().clear(),
                }
                Ok(())
            }),
            Opt::bool(
                None,
                "also-filter-submodules",
                &also_filter_submodules,
                msg::HELP_ALSO_FILTER_SUBMODULES,
            ),
            Opt::flag(
                None,
                "remote-submodules",
                &remote_submodules,
                msg::HELP_REMOTE_SUBMODULES,
            ),
            Opt::flag(None, "sparse", &sparse, msg::HELP_SPARSE),
            Opt::string(None, "bundle-uri", &bundle_uri, "uri", msg::HELP_BUNDLE_URI),
        ],
    );
    let args = parser.parse(argv)?.args;
    if args.is_empty() {
        return Err(parser.usage_msg(msg::NO_REPOSITORY).into());
    }
    if args.len() > 2 {
        return Err(parser.usage_msg(msg::TOO_MANY_ARGUMENTS).into());
    }
    drop(parser);

    if also_filter_submodules.get() > 0 {
        if filter.borrow().is_empty() {
            return Err(Die::Fatal(msg::option_requires(
                "--also-filter-submodules",
                "--filter",
            )));
        }
        if recurse.borrow().is_empty() {
            return Err(Die::Fatal(msg::option_requires(
                "--also-filter-submodules",
                "--recurse-submodules",
            )));
        }
    }
    let filter = if crate::promisor::is_auto(&filter.borrow()) {
        Some((crate::promisor::AUTO.to_owned(), crate::promisor::AUTO.to_owned()))
    } else {
        crate::promisor::parse_filters(&filter.borrow())?.map(|(f, text)| (f.to_spec(), text))
    };
    let ref_format = match ref_format.into_inner() {
        Some(f) => Some(repo_init::parse_ref_format(&f).map_err(|e| init_failed(&e))?),
        None => None,
    };
    if bundle_uri.borrow().is_some()
        && (depth.borrow().is_some()
            || shallow_since.borrow().is_some()
            || !shallow_exclude.borrow().is_empty())
    {
        return Err(Die::Fatal(msg::incompatible(
            "--bundle-uri",
            "--depth/--shallow-since/--shallow-exclude",
        )));
    }
    let separate_git_dir = separate_git_dir.into_inner();
    if separate_git_dir.is_some() && (bare.get() || mirror.get()) {
        let first = if bare.get() { "--bare" } else { "--mirror" };
        return Err(Die::Fatal(msg::incompatible(first, "--separate-git-dir")));
    }

    let mut opts = Options {
        sparse: sparse.get(),
        revision: revision.into_inner(),
        ref_format,
        separate_git_dir,
        quiet: quiet.get() > 0,
        progress: (progress.get() >= 0).then(|| progress.get() > 0),
        no_checkout: no_checkout.get(),
        bare: bare.get() || mirror.get(),
        mirror: mirror.get(),
        local: (local.get() >= 0).then(|| local.get() > 0),
        origin: origin.into_inner(),
        branch: branch.into_inner(),
        upload_pack: upload_pack.into_inner(),
        depth: depth.into_inner(),
        shallow_since: shallow_since.into_inner(),
        shallow_exclude: shallow_exclude.into_inner(),
        reject_shallow: (reject_shallow.get() >= 0).then(|| reject_shallow.get() > 0),
        no_hardlinks: no_hardlinks.get(),
        shared: shared.get(),
        reference: reference.into_inner(),
        reference_if_able: reference_if_able.into_inner(),
        dissociate: dissociate.get(),
        single_branch: (single_branch.get() >= 0).then(|| single_branch.get() > 0),
        tags: tags.get() != 0,
        template: template.into_inner(),
        config: config.into_inner(),
        server_options: server_options.into_inner(),
        ip: match ip.get() {
            4 => IpVersion::V4,
            6 => IpVersion::V6,
            _ => IpVersion::Any,
        },
        verbose: verbose.get() > 0 && quiet.get() == 0,
        recurse: recurse.into_inner(),
        shallow_submodules: shallow_submodules.get(),
        remote_submodules: remote_submodules.get(),
        jobs: jobs.get(),
        filter,
        filter_submodules: (also_filter_submodules.get() >= 0).then(|| also_filter_submodules.get() > 0),
        bundle_uri: bundle_uri.into_inner(),
    };
    if opts.bare {
        opts.no_checkout = true;
    }
    clone(ctx, &opts, &args[0], args.get(1).map(String::as_str))
}

/// Where the objects come from.
struct Source {
    /// The URL recorded in `remote.<name>.url` and the reflog.
    url: String,
    /// The repository is a local directory.
    local_dir: bool,
    /// Where the transport connects: the URL, or the git directory a
    /// gitfile at the source points to.
    connect_url: String,
    /// The source is a bundle file.
    bundle: bool,
    /// The source is a URL (or an `scp`-like path): `url.<base>.insteadOf`
    /// applies to it.
    rewritable: bool,
}

/// git's lookup of a local repository: `<repo>/.git`, `<repo>`,
/// `<repo>.git/.git`, `<repo>.git`; the first directory that is a git
/// repository wins. The recorded path is absolute, without a trailing
/// `/.git` that was added here.
fn local_repository(repo: &str, cwd: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    for (suffix, keep) in [("/.git", ""), ("", ""), (".git/.git", ".git"), (".git", ".git")] {
        let candidate = ferabido_fs::path::join(cwd, format!("{repo}{suffix}"));
        if is_git_directory(&candidate) || gitfile_repository(&candidate) {
            // A gitfile (`gitdir: <path>`), e.g. a submodule's work tree:
            // the transport connects to the git directory it names.
            let via_gitfile = candidate
                .is_file()
                .then(|| repository_git_dir(&candidate))
                .and_then(|g| ferabido_fs::path::canonicalize(g).ok());
            // As given, made absolute (`.`, `..` and symbolic links stay).
            return Some((ferabido_fs::path::join(cwd, format!("{repo}{keep}")), via_gitfile));
        }
    }
    None
}

/// A gitfile (`gitdir: <path>`) pointing to a git directory.
fn gitfile_repository(file: &Path) -> bool {
    file.is_file() && is_git_directory(&repository_git_dir(file))
}

/// git's `transport_anonymize_url`: the password (and user) of a URL are
/// not recorded in messages.
fn anonymize(url: &str) -> String {
    let Some(i) = url.find("://") else {
        return url.to_owned();
    };
    let rest = &url[i + 3..];
    let host_end = rest.find('/').unwrap_or(rest.len());
    match rest[..host_end].rfind('@') {
        Some(at) => format!("{}{}", &url[..i + 3], &rest[at + 1..]),
        None => url.to_owned(),
    }
}

fn resolve_source(repo: &str, cwd: &Path, local: Option<bool>) -> Result<Source, Die> {
    if let Some((path, git_dir)) = local_repository(repo, cwd) {
        let url = path.to_string_lossy().into_owned();
        // A local path that still reads as a URL once made absolute
        // (`http://host/x` naming a directory `http:/host/x` here) goes to
        // the transport as that URL, like with git, whose transport then
        // refuses the odd protocol: never a local clone of whatever the
        // path leads to (t5619).
        if url.contains("://") {
            return Ok(Source {
                connect_url: url.clone(),
                url,
                local_dir: false,
                bundle: false,
                rewritable: false,
            });
        }
        return Ok(Source {
            connect_url: git_dir.map_or_else(|| url.clone(), |g| g.to_string_lossy().into_owned()),
            url,
            local_dir: local != Some(false),
            bundle: false,
            rewritable: false,
        });
    }
    // A bundle file: `<repo>`, else `<repo>.bundle`.
    for suffix in ["", ".bundle"] {
        let candidate = ferabido_fs::path::join(cwd, format!("{repo}{suffix}"));
        if ferabido_fetch::bundle::is_bundle_file(&candidate) {
            let url = candidate.to_string_lossy().into_owned();
            return Ok(Source {
                connect_url: url.clone(),
                url,
                local_dir: false,
                bundle: true,
                rewritable: false,
            });
        }
    }
    let bytes = repo.as_bytes();
    // A path with a drive letter that names nothing is not reported as
    // missing: Git for Windows hands it to the transport, which fails with
    // "does not appear to be a git repository".
    if ferabido_remote::url::is_url(bytes)
        || !ferabido_remote::url::is_local_path(bytes)
        || ferabido_fs::path::drive_prefix_len(bytes) > 0
    {
        return Ok(Source {
            url: repo.to_owned(),
            connect_url: repo.to_owned(),
            local_dir: false,
            bundle: false,
            rewritable: true,
        });
    }
    Err(Die::Fatal(msg::repository_does_not_exist(repo)))
}

/// What is removed when the clone fails (`ferabido_porcelain::clone::Cleanup`),
/// also when a signal kills it.
struct Junk {
    dirs: steps::Cleanup,
    /// The same directories, removed when a signal kills the clone.
    on_signal: Vec<ferabido_fs::DirGuard>,
}

fn is_empty_dir(path: &Path) -> bool {
    steps::is_empty_dir(path)
}

/// `mkdir -p` for the target directory; git's messages on failure.
fn create_dir(dir: &Path, shown: &str) -> Result<(), Die> {
    steps::create_dir(dir, shown).map_err(Die::Fatal)
}

fn clone(ctx: &mut Context, opts: &Options, repo: &str, dir_arg: Option<&str>) -> CmdResult {
    let env = SystemEnv::default();
    let cl = command_line(ctx);
    let cwd = ferabido_fs::path::current_dir()
        .map_err(|e| Die::Fatal(crate::messages::cannot_get_cwd(&crate::global::strerror(&e))))?;
    let early = repo_init::load_config(&env, &cl, None).map_err(|e| Die::from_error(&e))?;

    let origin = match &opts.origin {
        Some(o) => o.clone(),
        None => early
            .string("clone.defaultremotename")
            .ok()
            .flatten()
            .map_or_else(|| "origin".to_owned(), |v| v.to_string()),
    };

    let mut source = resolve_source(repo, &cwd, opts.local)?;
    // `url.<base>.insteadOf` sees the URL as given (a `user:password` part
    // included). The rewritten URL is where the objects come from, a local
    // repository or bundle included; `remote.<name>.url` and the reflog
    // keep the URL as given.
    let recorded_url = source.url.clone();
    if source.rewritable {
        let rewritten = ferabido_remote::UrlRewrites::from_config(&early)
            .map_err(|e| super::ls_remote::remote_config_die(e.into()))?
            .rewrite(repo.as_bytes());
        if rewritten != repo.as_bytes() {
            source = resolve_source(&rewritten.to_str_lossy(), &cwd, opts.local)?;
        }
    }
    let dir = match dir_arg {
        Some(d) => d.to_owned(),
        None => ferabido_remote::url::humanish_dir(repo.as_bytes(), opts.bare, source.bundle)
            .map_err(|e| Die::from_error(&e))?
            .to_string(),
    };
    if let Some(d) = &opts.depth {
        match d.parse::<i64>() {
            Ok(n) if n > 0 => {}
            _ => return Err(Die::Fatal(msg::depth_not_positive(d))),
        }
    }

    let target = cwd.join(&dir);
    let existed = std::fs::symlink_metadata(&target).is_ok();
    if existed && !(target.is_dir() && is_empty_dir(&target)) {
        return Err(Die::Fatal(msg::destination_exists(&dir)));
    }
    let local_source = source.local_dir;
    // A shallow repository is cloned like a remote one (its shallow
    // boundary comes with the fetch).
    let source_shallow =
        local_source && repository_git_dir(Path::new(&source.url)).join("shallow").is_file();
    let local_mode = local_source && !source_shallow;
    // Shallow options; a local path ignores them (it copies everything).
    let mut ignored_local: Vec<&str> = Vec::new();
    let mut deepen = PackOptions::default();
    if let Some(d) = &opts.depth {
        ignored_local.push("--depth");
        deepen.deepen = d.parse::<u32>().ok();
    }
    if let Some(t) = &opts.shallow_since {
        ignored_local.push("--shallow-since");
        let dctx = ferabido_date::DateContext::from_env();
        deepen.deepen_since = Some(ferabido_date::approxidate(t, &dctx) as i64);
    }
    if !opts.shallow_exclude.is_empty() {
        ignored_local.push("--shallow-exclude");
        deepen.deepen_not = opts.shallow_exclude.clone();
    }
    // Implies --single-branch, also when ignored.
    let shallow_clone = !ignored_local.is_empty();
    if opts.filter.is_some() {
        ignored_local.push("--filter");
    }
    if local_source {
        deepen = PackOptions::default();
    }

    // `--separate-git-dir`: the repository lives there, the work tree
    // gets a `.git` file.
    let separate = opts
        .separate_git_dir
        .as_ref()
        .map(|s| (s, ferabido_repo::path::real_path_lossy(Path::new(s), &cwd)));
    if let Some((shown, path)) = &separate {
        if std::fs::symlink_metadata(path).is_ok() && !(path.is_dir() && is_empty_dir(path)) {
            return Err(Die::Fatal(msg::repository_path_exists(shown)));
        }
    }
    // `GIT_WORK_TREE`: `<dir>` becomes the git directory of a non-bare
    // repository whose work tree is elsewhere (`core.worktree`).
    let env_work_tree = std::env::var_os("GIT_WORK_TREE")
        .filter(|w| !w.is_empty() && !opts.bare && separate.is_none())
        .map(|w| cwd.join(w));

    let mut junk = Junk {
        dirs: steps::Cleanup::new(existed),
        on_signal: Vec::new(),
    };
    let mut init_git_dir = None;
    let mut init_work_tree = None;
    let (git_dir, work_tree) = if opts.bare {
        junk.dirs.git_dir = Some(target.clone());
        if !existed {
            create_dir(&target, &dir)?;
        }
        (target.clone(), None)
    } else if let Some(wt) = &env_work_tree {
        junk.dirs.git_dir = Some(target.clone());
        if !existed {
            create_dir(&target, &dir)?;
        }
        let wt_shown = wt.to_string_lossy().into_owned();
        junk.dirs.work_tree_existed = wt.exists();
        junk.dirs.work_tree = Some(wt.clone());
        create_dir(wt, &wt_shown)?;
        let wt = ferabido_fs::path::canonicalize(wt).unwrap_or_else(|_| wt.clone());
        init_work_tree = Some(wt.clone());
        (target.clone(), Some(wt))
    } else {
        junk.dirs.work_tree = Some(target.clone());
        if !existed {
            create_dir(&target, &dir)?;
        }
        match &separate {
            Some((_, path)) => {
                junk.dirs.git_dir_existed = path.exists();
                junk.dirs.git_dir = Some(path.clone());
                init_git_dir = Some(target.join(".git"));
                (path.clone(), Some(target.clone()))
            }
            None => {
                junk.dirs.git_dir_existed = false;
                (target.join(".git"), Some(target.clone()))
            }
        }
    };

    // A clone interrupted by a signal leaves nothing behind either.
    for (dir, existed) in [
        (junk.dirs.work_tree.clone(), junk.dirs.work_tree_existed),
        (junk.dirs.git_dir.clone(), junk.dirs.git_dir_existed),
    ] {
        if let Some(dir) = dir {
            let abs = std::path::absolute(&dir).unwrap_or(dir);
            junk.on_signal.push(ferabido_fs::remove_dir_on_signal(&abs, existed));
        }
    }

    // Create the repository.
    let init_opts = InitOptions {
        git_dir: init_git_dir.unwrap_or_else(|| git_dir.clone()),
        separate_git_dir: separate.as_ref().map(|(_, p)| p.clone()),
        bare: opts.bare,
        work_tree: init_work_tree,
        object_dir: None,
        template: opts.template.as_ref().map(|t| {
            if t.is_empty() {
                repo_init::Template::Empty
            } else {
                repo_init::Template::Dir(cwd.join(t))
            }
        }),
        shared: None,
        // A clone starts out as SHA-1 whatever `GIT_DEFAULT_HASH` says and
        // takes over the remote's object format once that is known.
        object_format: Some(ferabido_hash::HashKind::Sha1),
        ref_format: opts.ref_format,
        initial_branch: None,
    };
    repo_init::init(&init_opts, &env, &cl, early, &mut |n| {
        if let Notice::Warning(w) = n {
            eprintln!("warning: {w}");
        }
    })
    .map_err(|e| init_failed(&e))?;
    // The separate git directory with symbolic links resolved.
    let git_dir = if separate.is_some() {
        ferabido_fs::path::canonicalize(&git_dir).unwrap_or(git_dir)
    } else {
        git_dir
    };
    // A reftable stack starts without HEAD: git's first table holds the
    // fetched references, HEAD follows once the remote's branch is known.
    let initial_head = defer_reftable_head(ctx, &git_dir, work_tree.as_deref())?;

    if !opts.quiet {
        if opts.bare {
            eprintln!("{}", msg::cloning_into_bare(&dir));
        } else {
            eprintln!("{}", msg::cloning_into(&dir));
        }
    }
    if local_source {
        for o in &ignored_local {
            eprintln!("warning: {}", msg::ignored_in_local_clones(o));
        }
    }
    // The source is looked up again now that the new repository exists
    // (a path through it may lead somewhere now); like git, the transport
    // follows that second lookup (t5619).
    if !source.local_dir && !source.bundle {
        if let Ok(again) = resolve_source(&source.connect_url, &cwd, opts.local) {
            if !again.local_dir && !again.bundle && again.connect_url != source.connect_url {
                source.connect_url = again.connect_url;
            }
        }
        // `<path>/http://...`: git's native transport takes everything
        // before `://` for the protocol, and knows none such.
        let url = source.connect_url.as_bytes();
        if url.find(b"://").is_some() && !ferabido_remote::url::is_url(url) {
            if let Err(e) = ferabido_remote::url::parse_connect_url(url) {
                return Err(Die::from_error(&e));
            }
        }
    }
    if let Some(rev) = &opts.revision {
        if opts.branch.is_some() {
            return Err(Die::Fatal(msg::incompatible("--revision", "--branch")));
        }
        if opts.mirror {
            return Err(Die::Fatal(msg::incompatible("--revision", "--mirror")));
        }
        if RefspecSet::parse([rev.as_str()], Direction::Fetch).is_err() {
            return Err(Die::Fatal(msg::invalid_refspec(rev)));
        }
    }

    let refname = format!("refs/remotes/{origin}/test");
    if origin.is_empty()
        || !ferabido_refs::name::is_valid_refname(
            refname.as_bytes(),
            ferabido_refs::name::RefNameFlags::STRICT,
        )
    {
        return Err(Die::Fatal(msg::invalid_remote_name(&origin)));
    }

    let config_path = ferabido_fs::path::join(&git_dir, "config");
    // `-c <key>[=<value>]`: added (without a value: `true`) with section
    // and variable name in lower case, like git writes them. An extension
    // that needs format version 1 raises the version.
    for kv in &opts.config {
        let (k, v) = kv.split_once('=').unwrap_or((kv, "true"));
        let k = canonical_key(k);
        let v1 = k
            .strip_prefix("extensions.")
            .is_some_and(ferabido_repo::RepositoryFormat::needs_v1);
        let mut written = config_add(&config_path, &k, v);
        if v1 && written.is_ok() {
            written = config_write(&config_path, "core.repositoryformatversion", "1", false);
        }
        if let Err(e) = written {
            if let Die::Fatal(m) = e {
                eprintln!("error: {m}");
            }
            return Err(Die::Fatal(msg::CONFIG_WRITE_FAILED.into()));
        }
    }

    // `--bundle-uri`: the bundles come first (before a local clone copies
    // the objects). Their refs (`refs/bundles/*`) become `have`s below.
    let mut bundles_used = false;
    if let Some(uri) = &opts.bundle_uri {
        let setup = open_new_repository(ctx, &git_dir, work_tree.as_deref())?;
        let config = refs_support::load_config(ctx, &setup)?;
        let repo = crate::odb_env::local_repo(&setup, config, crate::callbacks::stderr_sink()).map_err(|e| Die::from_error(&e))?;
        let bundle_settings = ConnectSettings {
            resolver: None,
            connector: None,
            local_connector: None,
            env: &env,
            config: &repo.config,
            base_env: ctx.child_env(),
            upload_pack: None,
            ip: opts.ip,
            verbose: opts.verbose,
            sink: crate::callbacks::stderr_sink(),
            cancel: None,
            credentials: ferabido_transport::credential::CredentialSource::Interactive,
        };
        // The bundles are unbundled in their own object format (the
        // remote's, normally). Like git, the configuration records it once
        // the remote's format is known (below); a reftable stack names its
        // hash function and has to start again now.
        let adopt = |hash: ferabido_hash::HashKind| {
            let mut setup = setup.clone();
            if setup.format.ref_storage == ferabido_repo::RefStorage::Reftable {
                switch_object_format(&setup, &repo.config, &config_path, hash).ok()?;
                setup = open_new_repository(ctx, &git_dir, work_tree.as_deref()).ok()?;
            } else {
                setup.format.object_format = hash;
            }
            let config = refs_support::load_config(ctx, &setup).ok()?;
            crate::odb_env::local_repo(&setup, config, crate::callbacks::stderr_sink()).ok()
        };
        let o = ferabido_fetch::bundle_uri::fetch_bundle_uri_adopting(
            &repo,
            &bundle_settings,
            uri,
            &adopt,
        );
        bundles_used = o.unbundled;
        if let (true, Some(token)) = (o.heuristic, o.token) {
            config_set(&config_path, "fetch.bundleURI", uri)?;
            config_set(&config_path, "fetch.bundleCreationToken", &token.to_string())?;
        }
    }

    // Borrow objects: --reference repositories, then the source itself
    // for a local --shared clone.
    let mut alternates: Vec<PathBuf> = Vec::new();
    let references = opts
        .reference
        .iter()
        .map(|r| (r, true))
        .chain(opts.reference_if_able.iter().map(|r| (r, false)));
    for (r, required) in references {
        match reference_objects(r, &cwd) {
            Ok(dir) => {
                if !alternates.contains(&dir) {
                    alternates.push(dir);
                }
            }
            Err(reason) if required => return Err(Die::Fatal(reason)),
            Err(reason) => eprintln!("info: {}", msg::could_not_add_alternate(r, &reason)),
        }
    }
    if opts.shared && local_mode {
        let dir = steps::shared_objects(Path::new(&source.url));
        if !alternates.contains(&dir) {
            alternates.push(dir);
        }
    } else if local_mode {
        // A local clone copies the source's object store (hard links
        // where possible) and borrows what the source borrows.
        let source_path = Path::new(&source.url);
        let src_git_dir = repository_git_dir(source_path);
        let named_by_file = src_git_dir != source_path && src_git_dir != source_path.join(".git");
        check_source_ownership(ctx, &src_git_dir, named_by_file, &cwd)?;
        let src = common_dir_of(&src_git_dir).join("objects");
        let mut copy = steps::LocalCopy {
            hardlink: !opts.no_hardlinks,
            alternates: &mut alternates,
        };
        copy.objects(&src, &git_dir.join("objects"))
            .map_err(Die::Fatal)?;
    }
    let alternates_file = steps::write_alternates(&git_dir, &alternates)?;

    // Open the new repository like any command would.
    let setup = open_new_repository(ctx, &git_dir, work_tree.as_deref())?;
    let config = refs_support::load_config(ctx, &setup)?;
    crate::color::set_remote_colors(crate::color::remote_colors(&config));
    crate::color::set_sideband_controls(&config, Some(&source.url));
    let fatal = |e: &dyn std::fmt::Display| Die::Fatal(e.to_string());
    let repo = crate::odb_env::local_repo(&setup, config, crate::callbacks::stderr_sink()).map_err(|e| fatal(&e))?;
    for w in &repo.warnings {
        eprintln!("warning: {w}");
    }
    // git lists the references of the --reference repositories once for
    // the clone itself (it knows them as present); lines that are no ids
    // of this repository's algorithm are warned about there.
    if !local_mode && (!opts.reference.is_empty() || !opts.reference_if_able.is_empty()) {
        let _ = repo.alternate_tips();
    }
    // --reject-shallow (clone.rejectShallow): a local source is checked
    // here, a remote one when its shallow-info arrives.
    let reject_shallow = opts.reject_shallow.unwrap_or_else(|| {
        repo.config
            .bool("clone.rejectshallow")
            .ok()
            .flatten()
            .unwrap_or(false)
    });
    if reject_shallow && source_shallow {
        return Err(Die::Fatal(msg::SOURCE_SHALLOW.into()));
    }
    if opts.local == Some(true) && !local_mode {
        if source_shallow {
            eprintln!("warning: {}", msg::SHALLOW_IGNORING_LOCAL);
        }
        eprintln!("warning: {}", msg::LOCAL_IGNORED);
    }

    // A partial clone: the server filters, the pack is a promisor pack.
    // Nothing is fetched lazily before the checkout.
    let partial = opts.filter.is_some() && !local_mode;
    let lazy_before = crate::promisor::lazy().set_enabled(false);

    // Talk to the remote.
    let connect = ConnectSettings {
        resolver: None,
        connector: None,
        local_connector: None,
        env: &env,
        config: &repo.config,
        base_env: ctx.child_env(),
        upload_pack: opts.upload_pack.clone(),
        ip: opts.ip,
        verbose: opts.verbose,
        sink: crate::callbacks::stderr_sink(),
        cancel: None,
        credentials: ferabido_transport::credential::CredentialSource::Interactive,
    };
    // `--server-option` replaces `remote.<name>.serverOption` (given with
    // `-c`); a bad `remote.*` entry is fatal here like in git.
    let configured = ferabido_remote::Remotes::from_config(&repo.config)
        .map_err(super::ls_remote::remote_config_die)?
        .get(origin.as_bytes(), None)
        .map_err(super::ls_remote::remote_config_die)?
        .server_options;
    let server_options: Vec<String> = if opts.server_options.is_empty() {
        configured
            .iter()
            .map(|o| o.to_str_lossy().into_owned())
            .collect()
    } else {
        opts.server_options.clone()
    };
    let helper_ctx = ferabido_transport::helper::HelperContext {
        remote: Some(origin.clone()),
        vcs: repo
            .config
            .string(format!("remote.{origin}.vcs"))
            .ok()
            .flatten()
            .map(|v| v.to_str_lossy().into_owned()),
        git_dir: Some(repo.git_dir.clone()),
        sink: crate::callbacks::stderr_sink(),
        ..Default::default()
    };
    let mut session = Session::connect_with(&source.connect_url, &connect, "clone", &helper_ctx)
        .map_err(|e| fatal(&e))?;
    if session.bundle_header().is_some_and(|h| h.filter.is_some()) {
        return Err(Die::Fatal(msg::CLONE_FILTERED_BUNDLE.into()));
    }
    session
        .check_server_options(&opts.server_options)
        .map_err(|e| fatal(&e))?;
    // Promisor remotes the server offers; `--filter=auto` takes their
    // filters.
    // (Their configuration follows that of the new remote.)
    let accepted = session.accept_promisor_remotes(&repo.config);
    if let Some(a) = &accepted {
        crate::promisor::remember(a.local_names());
    }
    let send_filter = match opts.filter.as_ref().map(|f| f.0.as_str()) {
        Some(crate::promisor::AUTO) => accepted.as_ref().and_then(|a| a.auto_filter()),
        f => f.map(str::to_owned),
    };

    // Fetch refspecs given with `-c remote.<name>.fetch=...` are used in
    // addition to the default one.
    let fetch_key = format!("remote.{origin}.fetch");
    let extra_fetch: Vec<String> = repo
        .config
        .entries()
        .iter()
        .filter(|e| e.name == fetch_key.as_bytes())
        .filter_map(|e| e.value.as_ref().map(|v| v.to_str_lossy().into_owned()))
        .collect();
    let mut ls = LsRefsArgs::standard();
    ls.server_options = server_options.clone();
    ls.ref_prefixes = steps::ref_prefixes(&steps::Listing {
        mirror: opts.mirror,
        revision: opts.revision.is_some(),
        tags: opts.tags,
        branch: opts.branch.as_deref(),
        single_branch: opts.single_branch.unwrap_or(shallow_clone),
        extra_fetch: &extra_fetch,
    });
    let mut refs: Vec<RemoteRef> = session.list_refs(&ls).map_err(|e| fatal(&e))?;
    // Invalid names from the server are dropped with a warning (t5702);
    // a v0/v1 server advertises every ref (HEAD included): keep what v2
    // would list.
    steps::clean_advertised(&mut refs, &ls.ref_prefixes, &crate::callbacks::stderr_sink());
    // A remote helper that imports writes objects and references into the
    // new repository right away: it takes over the remote's object format
    // first (otherwise that happens below).
    let (setup, repo) =
        if session.needs_import() && session.object_format() != setup.format.object_format {
            switch_object_format(&setup, &repo.config, &config_path, session.object_format())?;
            drop(repo);
            let setup = open_new_repository(ctx, &git_dir, work_tree.as_deref())?;
            let config = refs_support::load_config(ctx, &setup)?;
            let repo = crate::odb_env::local_repo(&setup, config, crate::callbacks::stderr_sink()).map_err(|e| fatal(&e))?;
            (setup, repo)
        } else {
            (setup, repo)
        };
    // A remote helper that imports lists no values: import everything
    // (`HEAD` first) and take the values from its private refs.
    if session.needs_import() {
        session.helper_option("cloning", "true").map_err(|e| fatal(&e))?;
        let mut names: Vec<Vec<u8>> = refs
            .iter()
            .filter(|r| r.name == b"HEAD")
            .map(|r| r.name.clone())
            .collect();
        names.extend(refs.iter().filter(|r| r.name != b"HEAD").map(|r| r.name.clone()));
        session
            .import_refs(&repo, &mut refs, &names)
            .map_err(|e| fatal(&e))?;
        let null = ObjectId::null(session.object_format());
        refs.retain(|r| r.oid != Some(null));
    }

    // The local default branch name.
    let default_branch = || {
        std::env::var("GIT_TEST_DEFAULT_INITIAL_BRANCH_NAME")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                repo.config
                    .string("init.defaultbranch")
                    .ok()
                    .flatten()
                    .map(|v| v.to_string())
            })
            .unwrap_or_else(|| "master".to_owned())
    };
    let head_target = steps::head_target(&refs, default_branch);
    let empty = refs.iter().all(|r| r.oid.is_none());
    // The new repository uses the remote's object format (an empty
    // repository passes it on too); it is switched below.
    let hash = session.object_format();

    // The branch to check out: --revision, --branch, else the remote's HEAD.
    let our = steps::choose_head(
        &refs,
        opts.revision.as_deref(),
        opts.branch.as_deref(),
        head_target.as_deref(),
        &origin,
        hash,
        default_branch,
    )?;

    // `--single-branch` without a branch to follow (the remote's HEAD is
    // unborn): nothing is fetched, as from an empty repository.
    let empty = empty
        || (our.is_none()
            && opts.revision.is_none()
            && !opts.mirror
            && opts.single_branch.unwrap_or(shallow_clone));

    // The refspec, now that the branch for --single-branch is known.
    // A shallow clone is a single-branch clone unless told otherwise.
    let single_ref = match (&our, opts.single_branch.unwrap_or(shallow_clone)) {
        (Some(Our::Branch(r, _) | Our::Tag(r, _)), true) => Some(r.clone()),
        _ => None,
    };
    // `--single-branch` without a branch to follow (a detached HEAD):
    // nothing but the commit HEAD is at.
    // `--revision`: the same, and no refspec at all.
    let detached_single = opts.revision.is_some()
        || (opts.single_branch == Some(true)
            && !opts.mirror
            && matches!(our, Some(Our::Detached(_))));
    let spec = clone_refspec(
        &origin,
        &CloneOptions {
            bare: opts.bare,
            mirror: opts.mirror,
            single: single_ref.as_deref(),
        },
    );
    let mut cfg = vec![(format!("remote.{origin}.url"), recorded_url.clone())];
    if opts.mirror || !opts.tags {
        cfg.push((format!("remote.{origin}.tagOpt"), "--no-tags".to_owned()));
    }
    // `--single-branch` with no branch at all to follow (the remote's HEAD
    // is unborn): no refspec either.
    let unborn_single = our.is_none()
        && opts.branch.is_none()
        && !opts.mirror
        && opts.single_branch.unwrap_or(shallow_clone);
    if let (Some(f), false) = (&spec.configured, detached_single || unborn_single) {
        cfg.push((format!("remote.{origin}.fetch"), f.clone()));
    }
    if opts.mirror {
        cfg.push((format!("remote.{origin}.mirror"), "true".to_owned()));
    }
    if let Some((_, text)) = &opts.filter {
        cfg.push(("core.repositoryformatversion".to_owned(), "1".to_owned()));
        cfg.push((format!("remote.{origin}.promisor"), "true".to_owned()));
        cfg.push((format!("remote.{origin}.partialclonefilter"), text.clone()));
    }
    for (k, v) in &cfg {
        if *k == fetch_key {
            config_add(&config_path, k, v)?;
        } else {
            config_set(&config_path, k, v)?;
        }
    }
    if let Some(a) = &accepted {
        a.write(&config_path, repo.shared());
    }
    // Take over the remote's object format: record it, and open the
    // repository again so that objects and references use it.
    let (setup, repo) = if hash == setup.format.object_format {
        (setup, repo)
    } else {
        switch_object_format(&setup, &repo.config, &config_path, hash)?;
        drop(repo);
        let setup = open_new_repository(ctx, &git_dir, work_tree.as_deref())?;
        let config = refs_support::load_config(ctx, &setup)?;
        let repo = crate::odb_env::local_repo(&setup, config, crate::callbacks::stderr_sink()).map_err(|e| fatal(&e))?;
        (setup, repo)
    };

    // A list the server advertises (`transfer.bundleURI`), unless
    // `--bundle-uri` was given. Bundle refs become `have`s below.
    if opts.bundle_uri.is_none()
        && repo
            .config
            .bool("transfer.bundleuri")
            .ok()
            .flatten()
            .unwrap_or(false)
    {
        if let Some(lines) = session.bundle_uri_lines().map_err(|e| fatal(&e))? {
            let mut list = ferabido_bundle::BundleList::new(&source.url);
            for line in &lines {
                let _ = list.parse_line(line, &mut |m| eprintln!("warning: {m}"));
            }
            let missing = list.missing_uris();
            if !missing.is_empty() {
                for id in missing {
                    eprintln!("error: {}", ferabido_bundle::messages::bundle_has_no_uri(id));
                }
            } else if !list.entries.is_empty() {
                let bundle_settings = ConnectSettings {
                    resolver: None,
                    connector: None,
                    local_connector: None,
                    env: &env,
                    config: &repo.config,
                    base_env: ctx.child_env(),
                    upload_pack: None,
                    ip: opts.ip,
                    verbose: opts.verbose,
                    sink: crate::callbacks::stderr_sink(),
                    cancel: None,
                    credentials: ferabido_transport::credential::CredentialSource::Interactive,
                };
                let o =
                    ferabido_fetch::bundle_uri::fetch_bundle_list(&repo, &bundle_settings, &list);
                bundles_used |= o.unbundled;
            }
        }
    }
    let reflog_msg = msg::reflog_clone(&anonymize(&recorded_url));
    let mut packs: Vec<ReceivedPack> = Vec::new();
    let mut remote_head_ref: Option<String> = None;
    // Every object the new refs and HEAD point to.
    let mut all_tips: Vec<ObjectId> = Vec::new();
    // Neither the remote nor `--branch` names the branch HEAD is to be.
    let keeps_initial_branch = our.is_none() && head_target.is_none() && opts.branch.is_none();
    if empty {
        session.close().map_err(|e| fatal(&e))?;
        eprintln!("warning: {}", msg::EMPTY_REPOSITORY);
        if keeps_initial_branch {
            default_branch_advice(ctx, &repo.config, &env)?;
        }
        if local_mode && !opts.quiet {
            eprintln!("{}", msg::DONE);
        }
    } else {
        if keeps_initial_branch {
            default_branch_advice(ctx, &repo.config, &env)?;
        }
        let default_spec = (!detached_single).then_some(spec.fetch.as_str());
        let all_specs = extra_fetch
            .iter()
            .map(String::as_str)
            .chain(default_spec)
            .map(crate::argv::bytes)
            .collect::<Vec<_>>();
        let specs = RefspecSet::parse_with_hash(all_specs, Direction::Fetch, hash)
            .map_err(|e| fatal(&e))?;
        let follow_tags = opts.tags && !opts.mirror && opts.revision.is_none();
        // Without --single-branch every tag is fetched; with it, the tags
        // pointing into the fetched history follow (below). The initial
        // refs are one transaction: a ref named twice fails it.
        let all_tags = follow_tags && single_ref.is_none() && !detached_single;
        let sink = crate::callbacks::stderr_sink();
        let mut initial = steps::map_initial_refs(&specs, &refs, hash, all_tags, &sink)?;
        // Objects borrowed from alternates are not asked for. A local
        // source's broken refs are advertised with the null id; they fail
        // when the refs are written (below), as in git, which reads them
        // directly.
        let wants = steps::wants(&repo, &initial, our.as_ref(), local_mode);
        // With alternates, their refs and the advertised objects found
        // there are announced as `have`s.
        let advertised: Vec<ObjectId> = refs.iter().filter_map(|r| r.oid).collect();
        let haves = (!alternates.is_empty() || bundles_used).then_some(advertised.as_slice());

        let show_progress = !opts.quiet
            && opts
                .progress
                .unwrap_or_else(|| std::io::stderr().is_terminal());
        crate::switch_branch::set_progress(i32::from(show_progress), false);
        let pack_opts = PackOptions {
            no_progress: !show_progress,
            meters: crate::callbacks::meters(show_progress),
            // git asks for tags with --single-branch also under --no-tags
            // (the tag objects arrive, no tag refs are written).
            include_tag: single_ref.is_some() && !opts.mirror,
            server_options: server_options.clone(),
            // A clone always keeps the pack.
            unpack_limit: None,
            fsck: ferabido_fetch::FsckCheck::from_config(
                &repo.config,
                repo.hash,
                ferabido_fetch::messages::INVALID_INDEX_PACK_OUTPUT,
            ),
            filter: partial.then(|| send_filter.clone()).flatten(),
            promisor: partial.then(|| promisor_refs(&refs)),
            ..deepen.clone()
        };
        packs.extend(
            session
                .fetch_pack(&repo, &wants, haves, &pack_opts, &mut crate::callbacks::remote_progress())
                .map_err(|e| fatal(&e))?,
        );

        let tag_opts = PackOptions {
            deepen: None,
            deepen_relative: false,
            deepen_since: None,
            deepen_not: Vec::new(),
            ..pack_opts.clone()
        };
        // --single-branch: the tags pointing into the fetched history; tag
        // objects the server did not include come in a second round.
        if follow_tags && !all_tags {
            let more = steps::follow_tags(&repo, &refs, &mut initial);
            packs.extend(
                session
                    .fetch_pack(&repo, &more, Some(&advertised), &tag_opts, &mut crate::callbacks::remote_progress())
                    .map_err(|e| fatal(&e))?,
            );
        }
        // The new shallow boundary: what the server cut (also when the
        // source itself is shallow).
        let info = session.take_shallow_info();
        session.close().map_err(|e| fatal(&e))?;
        let shallow: HashSet<ObjectId> = info
            .map(|i| ferabido_fetch::shallow::apply(&[], &i).into_iter().collect())
            .unwrap_or_default();
        if reject_shallow && !shallow_clone && !shallow.is_empty() {
            return Err(Die::Fatal(msg::SOURCE_SHALLOW.into()));
        }

        if local_mode && !opts.quiet {
            eprintln!("{}", msg::DONE);
        }
        if let Some(dup) = initial.duplicate.take() {
            return Err(Die::Fatal(ferabido_refs::messages::duplicate(&dup)));
        }
        if let Some((name, _)) = initial.refs.iter().find(|(_, o)| local_mode && o.is_null()) {
            return Err(Die::Fatal(ferabido_refs::messages::no_oid_nor_target(name)));
        }

        let received: HashSet<ObjectId> = packs
            .iter()
            .flat_map(|p| p.objects.iter().copied())
            .collect();
        let tips: Vec<ObjectId> = initial.refs.iter().map(|(_, o)| *o).collect();
        all_tips.extend(&tips);
        if let Some(Our::Tag(_, oid) | Our::Branch(_, oid) | Our::Detached(oid)) = &our {
            all_tips.push(*oid);
        }
        // git checks what a full clone received with a `rev-list` child
        // (with `--shallow-file` for a shallow clone: checked here then).
        let mut child = None;
        if !partial && !received.is_empty() {
            // The pack is checked while it is indexed: an object it refers
            // to and does not have ends the clone there.
            if let Some(missing) =
                graph::first_unreceived(&repo.odb, &received, &tips, &shallow)
            {
                eprintln!("{}", crate::messages::clone::did_not_receive_object(&missing.to_string()));
                return Err(Die::Fatal(crate::messages::clone::INVALID_INDEX_PACK_OUTPUT.into()));
            }
            let mut args: Vec<String> = [
                "rev-list",
                "--objects",
                "--stdin",
                "--not",
                "--all",
                "--quiet",
                "--alternate-refs",
            ]
            .map(String::from)
            .to_vec();
            if show_progress {
                args.push("--progress=Checking connectivity".into());
            }
            if shallow.is_empty() {
                let git_dir = std::path::absolute(&repo.git_dir).unwrap_or(repo.git_dir.clone());
                child =
                    crate::connectivity::run(&ctx.child_env(), &git_dir, &args, &tips, false);
            } else {
                ferabido_fetch::trace_child(&args);
            }
        }
        let connected = child.unwrap_or_else(|| {
            match graph::check_connected(&repo.odb, &tips, &received, &shallow, partial) {
                Ok(()) => true,
                Err(missing) => {
                    // git's connectivity check (a `rev-list` child) names
                    // the object it could not find before clone dies.
                    if partial {
                        eprintln!("fatal: bad object {missing}");
                    }
                    false
                }
            }
        });
        if !connected {
            return Err(Die::Fatal(msg::REMOTE_DID_NOT_SEND_ALL.into()));
        }
        if !shallow.is_empty() {
            let set: std::collections::BTreeSet<ObjectId> = shallow.iter().copied().collect();
            ferabido_fetch::shallow::write(&repo.shallow_file(), &set, repo.shared()).map_err(|e| fatal(&e))?;
        }

        // The initial reference transaction: one new `packed-refs` file,
        // without reflog entries (as git writes it).
        if partial {
            // Peeling an annotated tag reads its target, which a filtered
            // clone may not have: git fetches it (the one fetch of its own
            // that `packed-refs` needs).
            let before = crate::promisor::lazy().set_enabled(lazy_before);
            for (_, oid) in &initial.refs {
                if repo.kind(oid) == Some(ObjectKind::Tag) {
                    let _ = ferabido_fetch::graph::peel(&repo.odb, oid);
                }
            }
            crate::promisor::lazy().set_enabled(before);
        }
        let packed = steps::packed_refs(&repo, initial.refs);
        write_packed_refs(&setup, &repo.config, &packed)?;

        if !opts.bare {
            if let Some(t) = &head_target {
                if let Some(dst) = specs.map_src(&ferabido_bstr::to_bytes(t)) {
                    let dst = ferabido_bstr::from_bytes(&dst).into_owned();
                    if packed.iter().any(|p| p.name == dst) {
                        remote_head_ref = Some(dst);
                    }
                }
            }
        }
    }

    // --dissociate: copy what is borrowed, then stop borrowing.
    if opts.dissociate && !alternates.is_empty() {
        let borrowed = crate::odb_env::resolve_alternates(&repo.objects_dir());
        steps::dissociate(&repo, &all_tips, &borrowed, &alternates_file)?;
    }

    // HEAD, the local branch and its upstream.
    let config = &repo.config;
    let objects = Objects::open(&setup);
    let store = refs_support::ref_store(&setup, config);
    let mut hooks = UpdateHooks::new(&setup, config, &objects);
    let commit = |u: RefUpdate, hooks: &mut UpdateHooks<'_>| -> Result<(), Die> {
        let mut tx = Transaction::new(&store);
        tx.push(u)
            .and_then(|()| tx.commit(hooks))
            .map_err(|e| Die::from_error(&e))
    };
    // HEAD as a symbolic reference: a file, or in a reftable repository an
    // update of the stack (seen by the reference-transaction hook).
    let set_head = |target: &str, hooks: &mut UpdateHooks<'_>| -> Result<(), Die> {
        if initial_head.is_some() {
            commit(RefUpdate::symref_update("HEAD", target, None).no_deref(true), hooks)
        } else {
            set_head_symref(&git_dir, target)
        }
    };
    if let Some(r) = &remote_head_ref {
        let name = format!("refs/remotes/{origin}/HEAD");
        hooks.mark_symbolic(&name);
        commit(
            RefUpdate::symref_update(name.as_str(), r.as_str(), None).message(reflog_msg.as_str()),
            &mut hooks,
        )?;
    }
    let mut checkout_oid = None;
    let mut detached_name = None;
    let mut not_a_commit = None;
    match &our {
        _ if empty => {
            let branch = match (&opts.branch, &head_target) {
                (Some(b), _) => Some(format!("refs/heads/{b}")),
                (None, Some(t)) => Some(t.clone()),
                (None, None) => None,
            };
            if let Some(b) = &branch {
                set_head(b, &mut hooks)?;
            }
            // Without the remote's HEAD (protocol v0/v1), the branch the
            // new repository was created with.
            let branch = branch
                .or_else(|| initial_head.clone())
                .or_else(|| unborn_head(&git_dir));
            if let (Some(b), false) = (branch, opts.bare) {
                write_branch_config(&config_path, config, &origin, &b)?;
            }
        }
        Some(Our::Branch(name, oid)) => {
            set_head(name, &mut hooks)?;
            if !opts.bare {
                commit(
                    RefUpdate::update("HEAD", *oid, None).message(reflog_msg.as_str()),
                    &mut hooks,
                )?;
                write_branch_config(&config_path, config, &origin, name)?;
            }
            checkout_oid = Some(*oid);
            crate::convert::set_checkout_meta(Some(name.clone()), Some(oid));
        }
        Some(Our::Tag(_, oid) | Our::Detached(oid)) => {
            let commit_id = objects.peel(oid).unwrap_or(*oid);
            let kind = objects.kind(&commit_id);
            if opts.revision.is_some() && kind != Some(ObjectKind::Commit) {
                let hex = commit_id.to_hex();
                let kind = kind.map_or("object", ObjectKind::name);
                eprintln!("error: {}", msg::object_not_a_commit(&hex, kind));
                return Err(Die::Fatal(msg::could_not_parse(&hex)));
            }
            if let Some(Our::Tag(name, _)) = &our {
                if objects.kind(oid) != Some(ObjectKind::Commit) {
                    not_a_commit = Some(msg::not_a_commit(name, &oid.to_hex()));
                }
            }
            commit(
                RefUpdate::update("HEAD", commit_id, None)
                    .no_deref(true)
                    .message(reflog_msg.as_str()),
                &mut hooks,
            )?;
            checkout_oid = Some(commit_id);
            crate::convert::set_checkout_meta(None, Some(&commit_id));
            detached_name = Some(commit_id.to_hex());
        }
        None => {
            // The remote's HEAD names an unborn branch: so does ours.
            // Without one (v0/v1 do not advertise an unborn HEAD) the
            // initial branch stays.
            if let Some(t) = &head_target {
                set_head(t, &mut hooks)?;
            }
            if !opts.bare {
                eprintln!("warning: {}", msg::REMOTE_HEAD_NONEXISTENT);
                // The unborn branch tracks its namesake on the remote.
                if let Some(b) = head_target.clone().or_else(|| unborn_head(&git_dir)) {
                    write_branch_config(&config_path, config, &origin, &b)?;
                }
            }
        }
    }
    // Nothing named a branch: HEAD keeps the initial one.
    if let Some(h) = &initial_head {
        if matches!(ferabido_refs::RefStore::read_raw(&store, "HEAD"), Ok(None)) {
            set_head(h, &mut hooks)?;
        }
    }
    // The refs are written: the packs need no `.keep` any more.
    for p in &packs {
        p.release();
    }

    if let Some(w) = not_a_commit {
        eprintln!("warning: {w}");
    }

    // From here on the repository stays, even when the checkout fails.
    junk.dirs.armed = false;
    crate::promisor::lazy().set_enabled(lazy_before);
    // `--recurse-submodules`: the submodules to initialise are the active
    // ones.
    if work_tree.is_some() && !opts.no_checkout {
        for spec in &opts.recurse {
            config_add(&ferabido_fs::path::join(&git_dir, "config"), "submodule.active", spec)?;
        }
        // `submodule.stickyRecursiveClone`: later commands recurse too.
        if !opts.recurse.is_empty() && config_bool(config, "submodule.stickyrecursiveclone") {
            config_write(&ferabido_fs::path::join(&git_dir, "config"), "submodule.recurse", "true", false)?;
        }
        // Submodules borrow from the matching repositories below the
        // references' `modules/` (config/submodule.adoc).
        let any_reference = !opts.reference.is_empty() || !opts.reference_if_able.is_empty();
        if !opts.recurse.is_empty() && any_reference {
            let strategy = if opts.reference.is_empty() { "info" } else { "die" };
            config_add(&ferabido_fs::path::join(&git_dir, "config"), "submodule.alternateLocation", "superproject")?;
            config_add(&ferabido_fs::path::join(&git_dir, "config"), "submodule.alternateErrorStrategy", strategy)?;
        }
    }
    // `--[no-]also-filter-submodules`, else `clone.filterSubmodules`.
    let filter_submodules = opts
        .filter_submodules
        .unwrap_or_else(|| config_bool(config, "clone.filtersubmodules"));
    junk.on_signal.clear();
    if let (Some(oid), false, Some(_)) = (checkout_oid, opts.no_checkout, &work_tree) {
        // An invalid GIT_ADVICE fails the checkout step (observed).
        let advice = match ctx
            .advisor_with_env(config, &env)
            .and_then(|a| a.enabled(Advice::DetachedHead).map_err(Die::Fatal))
        {
            Ok(a) => a,
            Err(e) => {
                let _ = e.emit();
                eprint!("warning: {}", msg::CHECKOUT_FAILED);
                return Err(Die::Exit(128));
            }
        };
        drop(hooks);
        drop(repo);
        // A filter that fails during the checkout ends the process.
        crate::convert::set_die_epilogue(Some(format!("warning: {}", msg::CHECKOUT_FAILED)));
        let checked_out = initial_checkout(ctx, setup, oid, opts.sparse);
        crate::convert::set_die_epilogue(None);
        let checked_out = match checked_out {
            Ok(r) => r,
            Err(e) => {
                let _ = e.emit();
                eprintln!("fatal: {}", msg::UNABLE_TO_CHECKOUT);
                eprint!("warning: {}", msg::CHECKOUT_FAILED);
                return Err(Die::Exit(128));
            }
        };
        if let Some(name) = detached_name {
            // Shown with --quiet as well (observed from git 2.56).
            if advice {
                eprint!("{}", msg::detached_head_advice(&name));
            }
        }
        // `post-checkout` from the null id; clone exports the new git
        // directory, and its exit code becomes clone's.
        let hooks = crate::hooks::of(&checked_out)?;
        let null = ObjectId::null(checked_out.hash);
        let hook_opts =
            ferabido_hook::RunOptions::with_args([null.to_hex(), oid.to_hex(), "1".into()])
                .env("GIT_DIR", checked_out.setup.absolute_git_dir());
        let code = crate::hooks::run(&hooks, "post-checkout", &hook_opts)?.code;
        if code != 0 || opts.recurse.is_empty() {
            return Ok(code);
        }
        let root = checked_out.setup.cwd.join(checked_out.work_tree()?);
        return update_submodules(ctx, opts, &root, filter_submodules);
    }
    Ok(0)
}

/// `--recurse-submodules`: `git submodule update --init --recursive` in
/// the new work tree.
fn update_submodules(
    ctx: &Context,
    opts: &Options,
    root: &Path,
    filter_submodules: bool,
) -> CmdResult {
    let exe = ferabido_fs::spawn::self_exe().map_err(|e| Die::from_error(&e))?;
    let mut args: Vec<String> = ["submodule", "update", "--require-init", "--recursive"]
        .map(String::from)
        .to_vec();
    if opts.quiet {
        args.push("--quiet".into());
    }
    match opts.progress {
        Some(true) => args.push("--progress".into()),
        Some(false) => args.push("--no-progress".into()),
        None => {}
    }
    if let (true, Some((_, text))) = (filter_submodules, &opts.filter) {
        args.push(format!("--filter={text}"));
    }
    if opts.single_branch == Some(true) {
        args.push("--single-branch".into());
    }
    if opts.shallow_submodules {
        args.push("--depth=1".into());
    }
    if opts.remote_submodules {
        args.push("--remote".into());
    }
    if opts.jobs >= 0 {
        args.push(format!("--jobs={}", opts.jobs));
    }
    // The submodules get the reference format asked for.
    match opts.ref_format {
        Some(ferabido_repo::RefStorage::Files) => args.push("--ref-format=files".into()),
        Some(ferabido_repo::RefStorage::Reftable) => args.push("--ref-format=reftable".into()),
        None => {}
    }
    let mut cmd = std::process::Command::new(exe);
    let env = ctx.child_env();
    cmd.envs(
        env.iter()
            .filter(|(k, _)| k != "GIT_DIR" && k != "GIT_WORK_TREE")
            .map(|(k, v)| (k, v)),
    );
    cmd.env_remove("GIT_DIR").env_remove("GIT_WORK_TREE");
    let _ = ferabido_fs::stdio::stdout().flush();
    let status = cmd
        .raw_args(&args)
        .current_dir(root)
        .status()
        .map_err(|e| Die::from_error(&e))?;
    Ok(status.code().unwrap_or(128))
}

/// The initial checkout: a one-way merge of `commit`'s tree into the
/// empty index with the work tree updated (ferabido-unpack), then the index
/// is written.
/// The delta base cache of the initial checkout without
/// `core.deltaBaseCacheLimit`.
const CHECKOUT_DELTA_BASE_CACHE_LIMIT: usize = 16 << 20;

fn initial_checkout(
    ctx: &Context,
    setup: Setup,
    commit: ObjectId,
    sparse: bool,
) -> Result<crate::repository::Repo, Die> {
    use crate::commands::read_tree::{path_options, unpack_failed};
    use ferabido_unpack::{Merge, Options as UnpackOptions, Worktree};

    let mut repo = crate::repository::Repo::from_setup(ctx, setup)?;
    let tree = repo
        .peel_to(commit, ObjectKind::Tree)
        .ok_or_else(|| Die::Fatal(msg::unable_to_read_tree(&commit.to_hex())))?;
    let index_path = repo.setup.cwd.join(repo.index_path());
    let mut lock = ferabido_fs::LockFile::acquire(&index_path, &repo.index_lock_options())
        .map_err(|e| Die::from_error(&e))?;
    let (old, old_mtime) = repo.read_index()?;
    let root = repo.setup.cwd.join(repo.work_tree()?);
    // Nothing compares the files with their entries after they are
    // written.
    let checker = repo.checker(old_mtime)?.without_marks();
    let wt = Worktree {
        root: &root,
        checker: &checker,
        sink: &crate::callbacks::stderr_sink(),
    };
    let sparse = if sparse {
        Some(crate::commands::sparse_checkout::init_for_clone(&repo)?)
    } else {
        crate::sparse::load(&repo)
    };
    let mut opts = UnpackOptions {
        sparse: sparse.as_ref(),
        reset: true,
        update: true,
        initial_checkout: true,
        paths: path_options(&repo),
        ..UnpackOptions::default()
    };
    let plan = ferabido_unpack::plan(repo.odb(), &old, &Merge::OneWay(tree), Some(&wt), &mut opts)
        .map_err(unpack_failed)?;
    if repo.config.get("core.deltaBaseCacheLimit").is_none() {
        // Each file of the checkout is read once: a delta base is
        // seldom met again, by a copy or another version of the file
        // nearby in index order, and a small cache finds those as well.
        // The blobs are read while the writer thread is busy with the
        // files, so a base read twice costs no time (winget-pkgs, 845,000
        // files, and nixpkgs: as fast as with git's 96 MB, 70 MB less).
        repo.set_delta_base_cache_limit(CHECKOUT_DELTA_BASE_CACHE_LIMIT);
    }
    let conv = crate::convert::Converter::checkout(&repo, plan.index())?;
    let applied = plan.detect_collisions().apply_with_progress(
        repo.odb(),
        &wt,
        &conv,
        &crate::callbacks::meters(crate::switch_branch::progress()),
    );
    for e in &applied.errors {
        eprintln!("error: {e}");
    }
    let ignore_case = repo
        .config
        .bool("core.ignorecase")
        .ok()
        .flatten()
        .unwrap_or(false);
    let collided = steps::collided_paths(&root, &applied.index, &applied.collided, ignore_case);
    if !collided.is_empty() {
        eprintln!("warning: {}", msg::PATHS_COLLIDED);
        for p in collided {
            eprintln!("  '{}'", String::from_utf8_lossy(p));
        }
    }
    let opts = crate::index_config::write_options(&repo.config, &applied.index)?;
    let unable = || Die::Fatal(crate::messages::read_tree::UNABLE_TO_WRITE_INDEX.into());
    crate::sparse_index::write_locked(&applied.index, &mut lock, &opts)
        .map_err(|_| unable())?;
    lock.commit().map_err(|_| unable())?;
    if applied.errors.is_empty() {
        Ok(repo)
    } else {
        Err(Die::Exit(128))
    }
}

/// Reports a failed `init` step (git's messages) and the exit code.
fn init_failed(e: &repo_init::InitError) -> Die {
    let mut err = crate::argv::stderr();
    for (level, line) in e.report() {
        let _ = match level {
            Some(l) => writeln!(err, "{} {line}", l.prefix()),
            None => writeln!(err, "{line}"),
        };
    }
    Die::Exit(e.exit_code())
}

/// Turn the freshly initialised (SHA-1, still empty) repository into one
/// with the object format `hash` of the remote.
fn switch_object_format(
    setup: &Setup,
    config: &ferabido_config::ConfigSet,
    config_path: &Path,
    hash: ferabido_hash::HashKind,
) -> Result<(), Die> {
    config_set(config_path, "core.repositoryformatversion", "1")?;
    config_set(config_path, "extensions.objectformat", hash.name())?;
    if setup.format.ref_storage == ferabido_repo::RefStorage::Reftable {
        // The tables name their hash function: start the stack again.
        let store = refs_support::ref_store(setup, config);
        // HEAD is not in the stack yet (see `defer_reftable_head`).
        let head = match ferabido_refs::RefStore::read_raw(&store, "HEAD") {
            Ok(Some(ferabido_refs::Target::Symbolic(t))) => Some(t.to_string()),
            _ => None,
        };
        drop(store);
        repo_init::restart_reftable(
            &setup.common_dir,
            hash,
            refs_support::shared_repository(config),
            head.as_deref(),
        )
        .map_err(|e| Die::from_error(&e))?;
    }
    Ok(())
}

fn open_new_repository(
    ctx: &Context,
    git_dir: &Path,
    work_tree: Option<&Path>,
) -> Result<Setup, Die> {
    let env = SystemEnv::default();
    let mut so = SetupOptions::from_process().map_err(crate::repo::die)?;
    so.git_dir = Some(git_dir.to_path_buf());
    so.work_tree = work_tree.map(Path::to_path_buf);
    so.common_dir = None;
    so.object_dir = None;
    so.implicit_work_tree = work_tree.is_some();
    let mut protected = StandardProtectedConfig::new(&env, command_line(ctx));
    ferabido_repo::setup(&so, &mut protected).map_err(crate::repo::die)
}

/// A boolean setting, `false` when unset or not a boolean.
fn config_bool(config: &ferabido_config::ConfigSet, key: &str) -> bool {
    config.bool(key).ok().flatten().unwrap_or(false)
}

/// `core.sharedRepository` as the configuration file `path` of a new
/// repository has it (the file the clone writes its settings into): what
/// the clone writes there from then on takes it.
fn shared_in_file(path: &Path) -> ferabido_fs::SharedRepository {
    std::fs::read(path)
        .ok()
        .and_then(|data| {
            ferabido_config::parse_bytes(
                &data,
                ferabido_config::Origin::File(path.to_path_buf()),
                ferabido_config::Scope::Local,
            )
            .ok()
        })
        .map_or_else(Default::default, |c| c.shared_repository())
}

fn config_write(path: &Path, key: &str, value: &str, add: bool) -> Result<(), Die> {
    use ferabido_config::edit::{SetRequest, ValuePattern};
    let pattern = if add {
        ValuePattern::Never
    } else {
        ValuePattern::Any
    };
    // trace2 lists a written setting that `trace2.configParams` names (as
    // git does for every setting it writes; the scope is not known).
    if ferabido_trace::trace2::enabled() {
        let canonical = canonical_key(key);
        let patterns = ferabido_trace::trace2::config_param_patterns();
        if ferabido_trace::trace2::is_config_param(&patterns, &canonical) {
            ferabido_trace::trace2::def_param("unknown", &canonical, value);
        }
    }
    // Names that are not UTF-8 go into the file as their raw bytes.
    let key = ferabido_bstr::to_bytes(key);
    let value = ferabido_bstr::to_bytes(value);
    let req = SetRequest {
        key: &key,
        value: Some(&value),
        pattern: &pattern,
        all: false,
        comment: None,
    };
    ferabido_config::write::set_in_file(path, &ferabido_fs::LockOptions::new(shared_in_file(path)), &req)
        .map(|_| ())
        .map_err(|e| Die::from_error(&e))
}

/// `key` with its section and variable name in lower case (the
/// subsection keeps its case).
fn canonical_key(key: &str) -> String {
    match (key.find('.'), key.rfind('.')) {
        (Some(first), Some(last)) if first < last => format!(
            "{}{}{}",
            key[..first].to_ascii_lowercase(),
            &key[first..last],
            key[last..].to_ascii_lowercase()
        ),
        _ => key.to_ascii_lowercase(),
    }
}

fn config_set(path: &Path, key: &str, value: &str) -> Result<(), Die> {
    config_write(path, key, value, false)
}

fn config_add(path: &Path, key: &str, value: &str) -> Result<(), Die> {
    config_write(path, key, value, true)
}

/// The upstream of the new branch; `branch.autoSetupRebase` `always` or
/// `remote` adds `branch.<name>.rebase` (config/branch.adoc).
fn write_branch_config(
    path: &Path,
    config: &ConfigSet,
    origin: &str,
    full: &str,
) -> Result<(), Die> {
    for (key, value) in ferabido_porcelain::clone::branch_config(config, origin, full) {
        config_set(path, &key, &value)?;
    }
    Ok(())
}

/// The new repository keeps the initial branch it was created with
/// because the remote did not name its unborn `HEAD` (protocol v0/v1):
/// like `git init`, the `defaultBranchName` advice when that name is the
/// built-in one, even with `--quiet`.
fn default_branch_advice(
    ctx: &Context,
    config: &ConfigSet,
    env: &dyn ferabido_config::Environment,
) -> Result<(), Die> {
    let from_env = std::env::var_os("GIT_TEST_DEFAULT_INITIAL_BRANCH_NAME")
        .is_some_and(|v| !v.is_empty());
    if from_env || config.string("init.defaultbranch").ok().flatten().is_some() {
        return Ok(());
    }
    ctx.advisor_with_env(config, env)?
        .without_color_ui()
        .advise(Advice::DefaultBranchName, crate::messages::init::DEFAULT_BRANCH_ADVICE)
        .map_err(Die::Fatal)
}

/// The branch `HEAD` of the new repository names.
fn unborn_head(git_dir: &Path) -> Option<String> {
    let head = ferabido_refs::read_head_file(git_dir).ok()?;
    let target = head.strip_prefix(b"ref: ")?.trim_ascii_end();
    Some(ferabido_bstr::from_bytes(target).into_owned())
}

/// Takes `HEAD` out of the reftable stack of the new repository in
/// `git_dir` (the stack starts empty, as git's) and returns the branch it
/// named; `None` for the files format.
fn defer_reftable_head(
    ctx: &Context,
    git_dir: &Path,
    work_tree: Option<&Path>,
) -> Result<Option<String>, Die> {
    if !ferabido_refs::reftable::backend::uses_reftable(&ferabido_refs::location::resolve(git_dir)) {
        return Ok(None);
    }
    let setup = open_new_repository(ctx, git_dir, work_tree)?;
    let config = refs_support::load_config(ctx, &setup)?;
    let store = refs_support::ref_store(&setup, &config);
    let head = match ferabido_refs::RefStore::read_raw(&store, "HEAD") {
        Ok(Some(ferabido_refs::Target::Symbolic(t))) => t.to_string(),
        _ => "refs/heads/master".to_owned(),
    };
    drop(store);
    repo_init::restart_reftable(
        &setup.common_dir,
        setup.format.object_format,
        refs_support::shared_repository(&config),
        None,
    )
    .map_err(|e| Die::from_error(&e))?;
    Ok(Some(head))
}

fn set_head_symref(git_dir: &Path, target: &str) -> Result<(), Die> {
    let mut lock = ferabido_fs::LockFile::acquire(
        git_dir.join("HEAD"),
        &ferabido_fs::LockOptions::new(shared_in_file(&git_dir.join("config"))),
    )
        .map_err(|e| Die::from_error(&e))?;
    lock.write_all(&ferabido_bstr::to_bytes(&format!("ref: {target}\n")))
        .and_then(|()| lock.commit())
        .map_err(|e| Die::from_error(&e))
}

/// The initial reference transaction: every fetched reference goes into a
/// new `packed-refs` file, without reflog entries. A reftable repository
/// takes them as one transaction, which logs the references that get a
/// reflog (remote-tracking branches) with an empty message, as git does.
fn write_packed_refs(setup: &Setup, config: &ConfigSet, refs: &[PackedRef]) -> Result<(), Die> {
    if refs.is_empty() {
        return Ok(());
    }
    let store = refs_support::ref_store(setup, config);
    if ferabido_refs::reftable::backend::uses_reftable(store.git_dir()) {
        let objects = refs_support::Objects::open(setup);
        let mut hooks = refs_support::UpdateHooks::new(setup, config, &objects);
        let mut tx = ferabido_refs::Transaction::new(&store);
        for r in refs {
            tx.push(ferabido_refs::RefUpdate::create(r.name.clone(), r.oid))
                .map_err(|e| Die::from_error(&e))?;
        }
        return tx
            .commit(&mut hooks)
            .map_err(|e| Die::from_error(&e));
    }
    Ok(steps::write_packed_refs(
        &store.packed_refs_path(),
        refs,
        config.shared_repository(),
    )?)
}


/// A local clone reads the source directly: like opening a repository, a
/// source owned by someone else must be listed in `safe.directory`. A
/// symbolic link somebody else made is no way to the user's repository,
/// unless a `.git` file names it (`named_by_file`), as in git.
fn check_source_ownership(
    ctx: &Context,
    git_dir: &Path,
    named_by_file: bool,
    cwd: &Path,
) -> Result<(), Die> {
    use ferabido_repo::ProtectedConfig;
    let env = SystemEnv::default();
    let owner = ferabido_repo::safe::Owner::current(&env);
    let owned = if named_by_file {
        owner.owns_target(git_dir)
    } else {
        owner.owns(git_dir)
    };
    if owned {
        return Ok(());
    }
    let real = ferabido_repo::path::real_path_lossy(git_dir, cwd);
    let mut protected = StandardProtectedConfig::new(&env, command_line(ctx));
    let set = protected.load().map_err(crate::repo::die)?;
    let (safe, warnings) = ferabido_repo::safe::is_safe_directory(&set, &env, &real, cwd);
    if safe {
        return Ok(());
    }
    Err(crate::repo::die(ferabido_repo::Error::DubiousOwnership {
        owners: ferabido_repo::safe::owners_report(&real, owner.assume_different),
        path: real,
        warnings,
    }))
}
