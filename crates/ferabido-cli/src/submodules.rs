// SPDX-License-Identifier: MIT
//! Submodules as the core commands see them: which `ignore` setting applies
//! to a gitlink, and the state of a submodule's work tree (new commits,
//! modified content, untracked content). The parsing and settings live in
//! the `ferabido-submodule` crate.
//!
//! The work tree state is found as git does it: by running `status
//! --porcelain=2` inside the submodule (this binary, with the repository
//! environment of the superproject removed).

use crate::argv::CommandArgs as _;
use ferabido_fs::path::JoinGit as _;
use std::path::Path;
use std::process::{Command, Stdio};

use ferabido_hash::ObjectId;
use ferabido_index::Index;
use ferabido_submodule::{Diagnostic, Gitmodules, Ignore, parse_ignore};

use crate::Die;
use crate::messages::submodule as msg;
use crate::repository::Repo;

/// Parse an `--ignore-submodules` / `ignore` value; an invalid one is fatal.
pub fn parse_ignore_arg(value: &str) -> Result<Ignore, Die> {
    parse_ignore(value.as_bytes()).ok_or_else(|| Die::Fatal(msg::bad_ignore_argument(value)))
}

/// Load the superproject's `.gitmodules`: from the work tree, else the
/// index, else `HEAD`. Warnings are printed; a broken file is fatal. While
/// `.gitmodules` has a merge conflict it is not read at all.
pub fn load_gitmodules(repo: &Repo, index: Option<&Index>) -> Result<Gitmodules, Die> {
    let read;
    let index = match index {
        Some(i) => Some(i),
        None => {
            read = repo.read_index().ok().map(|(i, _)| i);
            read.as_ref()
        }
    };
    load_gitmodules_with(repo, index)
}

/// [`load_gitmodules`] with the index as given: `None` reads no index
/// (for an index known to hold no `.gitmodules` entry).
pub fn load_gitmodules_with(repo: &Repo, index: Option<&Index>) -> Result<Gitmodules, Die> {
    match ferabido_porcelain::submodule::read_gitmodules(repo, index) {
        Ok((gm, diags)) => {
            print_diagnostics(&diags);
            Ok(gm)
        }
        Err(e) => {
            print_diagnostics(&e.diagnostics);
            Err(Die::Fatal(e.message))
        }
    }
}

pub(crate) fn print_diagnostics(diags: &[Diagnostic]) {
    for d in diags {
        match d {
            Diagnostic::Warning(m) => eprintln!("warning: {m}"),
            Diagnostic::Error(m) => crate::messages::print_error(m),
        }
    }
}

/// Which `ignore` setting applies to each submodule
/// ([`ferabido_porcelain::submodule::IgnoreRules`]).
pub struct IgnoreRules(ferabido_porcelain::submodule::IgnoreRules);

impl IgnoreRules {
    /// The command line wins, then `submodule.<name>.ignore` from the
    /// configuration and from `.gitmodules`, then `diff.ignoreSubmodules`
    /// when `use_diff_config` (status and the diff porcelain), then
    /// `fallback`.
    pub fn load(
        repo: &Repo,
        index: Option<&Index>,
        command_line: Option<Ignore>,
        use_diff_config: bool,
        fallback: Ignore,
    ) -> Result<IgnoreRules, Die> {
        // A bad `diff.ignoreSubmodules` is reported before `.gitmodules`
        // is read.
        if use_diff_config {
            if let Some(e) = repo.config.get(b"diff.ignoresubmodules") {
                let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
                parse_ignore_arg(&v)?;
            }
        }
        let gitmodules = load_gitmodules(repo, index)?;
        ferabido_porcelain::submodule::IgnoreRules::new(
            &repo.config,
            &gitmodules,
            command_line,
            use_diff_config,
            fallback,
        )
        .map(IgnoreRules)
        .map_err(Die::Fatal)
    }

    /// The rules for the diff commands when the index has gitlinks: the
    /// fallback is `untracked`; `porcelain` (`git diff`) also reads
    /// `diff.ignoreSubmodules`.
    pub fn for_index(
        repo: &Repo,
        index: &Index,
        command_line: Option<Ignore>,
        porcelain: bool,
    ) -> Result<Option<IgnoreRules>, Die> {
        if !index.entries().iter().any(|e| e.mode.is_gitlink()) {
            return Ok(None);
        }
        IgnoreRules::load(
            repo,
            Some(index),
            command_line,
            porcelain,
            Ignore::Untracked,
        )
        .map(Some)
    }

    /// Drop the pairs of submodules whose setting is `all` (also changes
    /// between recorded commits). The rules are only loaded when there is a
    /// gitlink among the pairs.
    pub fn drop_ignored(
        repo: &Repo,
        pairs: &mut Vec<crate::diff::collect::Pair>,
        command_line: Option<Ignore>,
        porcelain: bool,
    ) -> Result<(), Die> {
        use crate::diff::collect::{GITLINK_MODE, type_bits};
        let link = |p: &crate::diff::collect::Pair| {
            p.old
                .iter()
                .chain(p.new.iter())
                .any(|s| type_bits(s.mode) == GITLINK_MODE)
        };
        if !pairs.iter().any(link) {
            return Ok(());
        }
        let rules = IgnoreRules::load(repo, None, command_line, porcelain, Ignore::Untracked)?;
        pairs.retain(|p| !(link(p) && rules.for_path(&p.path) == Ignore::All));
        Ok(())
    }

    /// The setting for the gitlink at `path`.
    pub fn for_path(&self, path: &[u8]) -> Ignore {
        self.0.for_path(path)
    }
}

pub use ferabido_porcelain::submodule::WtState;

/// The state of the submodule work tree at `dir` whose recorded commit is
/// `recorded`, as far as `ignore` lets it count. `untracked_files` is false
/// for `status -uno`.
pub fn worktree_state(
    dir: &Path,
    recorded: &ObjectId,
    hash: ferabido_hash::HashKind,
    ignore: Ignore,
    untracked_files: bool,
) -> WtState {
    let mut st = WtState::default();
    if ignore == Ignore::All {
        return st;
    }
    // A `.git` file that leads nowhere is fatal (as git).
    if std::fs::metadata(dir.join_git(".git")).is_ok_and(|m| m.is_file())
        && ferabido_submodule::gitdir::git_dir_of(dir).is_some_and(|g| !g.join_git("HEAD").exists())
    {
        let dot_git = dir.join_git(".git");
        let cwd = ferabido_fs::path::current_dir().unwrap_or_default();
        let shown = dot_git.strip_prefix(&cwd).unwrap_or(&dot_git);
        crate::convert::die_now(&msg::gitfile_not_repo(
            &ferabido_fs::path::to_slash(shown.to_path_buf())
                .display()
                .to_string(),
        ));
    }
    // An embedded `.git` directory that is broken is fatal too.
    if std::fs::symlink_metadata(dir.join_git(".git")).is_ok_and(|m| m.is_dir())
        && !is_git_dir(&dir.join_git(".git"))
    {
        let dot_git = dir.join_git(".git");
        let cwd = ferabido_fs::path::current_dir().unwrap_or_default();
        let shown = dot_git.strip_prefix(&cwd).unwrap_or(&dot_git);
        crate::convert::die_now(&msg::not_a_git_repository(&shown.display().to_string()));
    }
    let Some(head) = crate::repository::submodule_head_or_other(dir, hash) else {
        return st;
    };
    st.head = Some(head);
    st.new_commits = head != *recorded;
    if ignore == Ignore::Dirty {
        return st;
    }
    let untracked = untracked_files && ignore != Ignore::Untracked;
    let (modified, has_untracked) = run_status(dir, untracked);
    st.modified = modified;
    st.untracked = has_untracked && untracked;
    st
}

/// Whether `dir` looks like a git directory (`HEAD`, `objects/`, `refs/`).
pub fn is_git_dir(dir: &Path) -> bool {
    dir.join_git("HEAD").is_file()
        && dir.join_git("objects").is_dir()
        && dir.join_git("refs").is_dir()
}

/// Run `status --porcelain=2` in the submodule and classify its lines.
fn run_status(dir: &Path, untracked: bool) -> (bool, bool) {
    let Ok(exe) = ferabido_fs::spawn::self_exe() else {
        return (false, false);
    };
    let mut cmd = Command::new(exe);
    cmd.current_dir(dir)
        .raw_arg("status")
        .raw_arg("--porcelain=2")
        .raw_arg(if untracked { "-unormal" } else { "-uno" })
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    prepare_env(&mut cmd);
    let Ok(out) = cmd.output() else {
        return (false, false);
    };
    let (mut modified, mut has_untracked) = (false, false);
    for line in out.stdout.split(|&b| b == b'\n') {
        match line.first() {
            Some(b'?') => has_untracked = true,
            Some(b'1' | b'2' | b'u') => {
                // A nested submodule that only has untracked content
                // counts as untracked content here.
                let sub = line.split(|&b| b == b' ').nth(2).unwrap_or_default();
                if sub == b"S..U" {
                    has_untracked = true;
                } else {
                    modified = true;
                }
            }
            _ => {}
        }
        if modified && has_untracked {
            break;
        }
    }
    (modified, has_untracked)
}

/// The environment for a command run inside a submodule: none of the
/// superproject's repository variables (configuration given with `-c` is
/// kept), and `GIT_DIR=.git`.
pub fn prepare_env(cmd: &mut Command) {
    for v in ferabido_transport::command::LOCAL_ENV_VARS {
        if !matches!(*v, "GIT_CONFIG_PARAMETERS" | "GIT_CONFIG_COUNT") {
            cmd.env_remove(v);
        }
    }
    if let Some(Some(c)) = CHILD_CONFIG.get() {
        cmd.env("GIT_CONFIG_PARAMETERS", c);
    }
    cmd.env("GIT_DIR", ".git");
}

/// `GIT_CONFIG_PARAMETERS` for commands run in submodules (the `-c`
/// options of this command included).
static CHILD_CONFIG: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Remember the configuration children get (once, from `main`).
pub fn set_child_config(value: Option<String>) {
    let _ = CHILD_CONFIG.set(value);
}

/// The absorbed git directory of submodule `name`: with
/// `extensions.submodulePathConfig` the configured
/// `submodule.<name>.gitdir`, else (or when that is not set)
/// `$GIT_DIR/modules/<name>`.
pub fn module_dir(repo: &Repo, name: &[u8]) -> std::path::PathBuf {
    ferabido_porcelain::submodule_dirs::module_dir(repo, name)
}

/// The git directory of the submodule at `path` (relative to the top of
/// the superproject's work tree): its `.git` in the work tree, else the
/// absorbed `$GIT_COMMON_DIR/modules/<name>`.
pub fn sub_git_dir(repo: &Repo, path: &[u8]) -> Option<std::path::PathBuf> {
    if let Some(wt) = &repo.setup.work_tree {
        let dir = crate::diff::collect::os_path(wt, path);
        if let Some(g) = ferabido_submodule::gitdir::git_dir_of(&dir) {
            if g.join_git("HEAD").exists() {
                return Some(g);
            }
        }
    }
    let gm = load_gitmodules(repo, None).ok()?;
    let name = gm
        .by_path(path)
        .map_or_else(|| path.to_vec(), |s| s.name.to_vec());
    let dir = module_dir(repo, &name);
    dir.join_git("HEAD").exists().then_some(dir)
}

/// Run this binary on the repository `git_dir` and return its standard
/// output when it succeeds. Only commands that do not use a work tree are
/// run this way: the submodule's `core.worktree` may name a directory that
/// is gone, so the work tree is pinned to the git directory.
fn run_in(git_dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let exe = ferabido_fs::spawn::self_exe().ok()?;
    let mut cmd = Command::new(exe);
    prepare_env(&mut cmd);
    cmd.env("GIT_DIR", git_dir)
        .env("GIT_WORK_TREE", git_dir)
        .raw_args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let out = cmd.output().ok()?;
    out.status.success().then_some(out.stdout)
}

/// The `--submodule=log` lines for the submodule at `path` changing from
/// `old` to `new` (`None`: added or deleted), with `dirty`
/// ([`crate::diff::collect::DIRTY_MODIFIED`] / `DIRTY_UNTRACKED`).
pub fn summary_log(
    out: &mut Vec<u8>,
    repo: &Repo,
    path: &[u8],
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    dirty: u8,
) {
    summary(out, repo, path, old, new, dirty, None, (b"", b""));
}

/// The `--submodule=diff` output: the `--submodule=log` header lines, then
/// the diff of the submodule's contents (against its work tree when
/// `worktree` is set), with paths below `path`.
#[allow(clippy::too_many_arguments)]
pub fn summary_diff(
    out: &mut Vec<u8>,
    repo: &Repo,
    path: &[u8],
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    dirty: u8,
    worktree: bool,
    prefixes: (&[u8], &[u8]),
) {
    summary(out, repo, path, old, new, dirty, Some(worktree), prefixes);
}

/// `diff`: `None` for the log format, else whether the new side is the
/// submodule's work tree.
#[allow(clippy::too_many_arguments)]
fn summary(
    out: &mut Vec<u8>,
    repo: &Repo,
    path: &[u8],
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    dirty: u8,
    diff: Option<bool>,
    pre: (&[u8], &[u8]),
) {
    use crate::diff::collect::{DIRTY_MODIFIED, DIRTY_UNTRACKED};
    let line = |out: &mut Vec<u8>, text: &str| {
        out.extend_from_slice(b"Submodule ");
        out.extend_from_slice(path);
        out.push(b' ');
        out.extend_from_slice(text.as_bytes());
        out.push(b'\n');
    };
    if dirty & DIRTY_UNTRACKED != 0 {
        line(out, msg::CONTAINS_UNTRACKED);
    }
    if dirty & DIRTY_MODIFIED != 0 {
        line(out, msg::CONTAINS_MODIFIED);
    }
    let git_dir = sub_git_dir(repo, path);
    if old == new {
        if let (Some(true), Some(g), Some(o)) = (diff, &git_dir, old) {
            run_diff(out, repo, g, path, pre, Some(o), None);
        }
        return;
    }
    let short = |id: &ObjectId| -> String {
        git_dir
            .as_ref()
            .and_then(|g| run_in(g, &["rev-parse", "--short", &id.to_hex()]))
            .and_then(|o| String::from_utf8(o).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.to_hex_with_len(7))
    };
    let zeros = "0".repeat(7);
    let (a, b) = match (old, new) {
        (None, Some(b)) => {
            line(out, &msg::new_submodule(&zeros, &short(&b)));
            if let (Some(wt), Some(g)) = (diff, &git_dir) {
                run_diff(out, repo, g, path, pre, None, (!wt).then_some(b));
            }
            return;
        }
        (Some(a), None) => {
            line(out, &msg::submodule_deleted(&short(&a), &zeros));
            if let (Some(_), Some(g)) = (diff, &git_dir) {
                run_diff_trees(out, g, path, pre, Some(a), None);
            }
            return;
        }
        (Some(a), Some(b)) => (a, b),
        (None, None) => return,
    };
    let (sa, sb) = (short(&a), short(&b));
    let present = |g: &Path, id: &ObjectId| {
        run_in(
            g,
            &["cat-file", "-e", &format!("{}^{{commit}}", id.to_hex())],
        )
        .is_some()
    };
    let Some(g) = git_dir.filter(|g| present(g, &a) && present(g, &b)) else {
        line(out, &msg::commits_not_present(&sa, &sb));
        return;
    };
    let ancestor = |x: &ObjectId, y: &ObjectId| {
        run_in(
            &g,
            &["merge-base", "--is-ancestor", &x.to_hex(), &y.to_hex()],
        )
        .is_some()
    };
    let header = if ancestor(&a, &b) {
        format!("{sa}..{sb}:")
    } else if ancestor(&b, &a) {
        format!("{sa}..{sb} (rewind):")
    } else {
        format!("{sa}...{sb}:")
    };
    line(out, &header);
    if let Some(wt) = diff {
        if wt {
            run_diff(out, repo, &g, path, pre, Some(a), None);
        } else {
            run_diff_trees(out, &g, path, pre, Some(a), Some(b));
        }
        return;
    }
    let range = format!("{}...{}", a.to_hex(), b.to_hex());
    if let Some(log) = run_in(
        &g,
        &[
            "log",
            "--left-right",
            "--first-parent",
            "--format=  %m %s",
            &range,
            "--",
        ],
    ) {
        out.extend_from_slice(&log);
    }
}

/// `status.submoduleSummary`: `None` when off, `Some(None)` without a
/// limit, else the number of commits to show.
pub fn summary_limit(config: &ferabido_config::ConfigSet) -> Option<Option<usize>> {
    let e = config.get("status.submodulesummary")?;
    let n: i64 = match ferabido_config::value::parse_bool_or_int(e.value.as_ref().map(|v| &v[..])) {
        Ok(ferabido_config::BoolOrInt::Bool(true)) => -1,
        Ok(ferabido_config::BoolOrInt::Bool(false)) | Err(_) => 0,
        Ok(ferabido_config::BoolOrInt::Int(n)) => n,
    };
    match n {
        0 => None,
        n if n < 0 => Some(None),
        n => Some(Some(n as usize)),
    }
}

/// One block of the submodule summary of `status` and `commit`
/// (`* <path> <old>...<new> (<count>):` and the commits, like `git
/// submodule summary`) for the submodule at `path` going from `old` to
/// `new` (`None`: added or deleted), at most `limit` commits.
pub fn status_summary(
    out: &mut Vec<u8>,
    repo: &Repo,
    path: &[u8],
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    limit: Option<usize>,
) {
    let git_dir = sub_git_dir(repo, path);
    let present = |id: &ObjectId| {
        git_dir.as_ref().is_some_and(|g| {
            run_in(
                g,
                &["cat-file", "-e", &format!("{}^{{commit}}", id.to_hex())],
            )
            .is_some()
        })
    };
    let short = |id: Option<&ObjectId>| -> String {
        let Some(id) = id else {
            return "0".repeat(7);
        };
        git_dir
            .as_ref()
            .filter(|_| present(id))
            .and_then(|g| run_in(g, &["rev-parse", "--short", &id.to_hex()]))
            .and_then(|o| String::from_utf8(o).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id.to_hex_with_len(7))
    };
    out.extend_from_slice(b"* ");
    out.extend_from_slice(path);
    out.extend_from_slice(format!(" {}...{}", short(old.as_ref()), short(new.as_ref())).as_bytes());
    let missing = [old, new].into_iter().flatten().find(|id| !present(id));
    if let Some(id) = missing {
        out.extend_from_slice(b":\n  ");
        out.extend_from_slice(
            msg::summary_missing_commit(&String::from_utf8_lossy(path), &id.to_hex()).as_bytes(),
        );
        out.extend_from_slice(b"\n\n");
        return;
    }
    let (Some(g), Some(new)) = (git_dir, new) else {
        out.extend_from_slice(b":\n\n");
        return;
    };
    let range = match old {
        Some(old) => format!("{}...{}", old.to_hex(), new.to_hex()),
        None => new.to_hex(),
    };
    let count = run_in(&g, &["rev-list", "--first-parent", &range, "--"]).map_or(0, |o| {
        o.split(|&b| b == b'\n').filter(|l| !l.is_empty()).count()
    });
    out.extend_from_slice(format!(" ({count}):\n").as_bytes());
    let mut args = vec!["log".to_owned()];
    if let Some(n) = limit {
        args.push(format!("-{n}"));
    }
    args.extend(
        [
            "--left-right",
            "--first-parent",
            "--format=  %m %s",
            &range,
            "--",
        ]
        .map(str::to_owned),
    );
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Some(log) = run_in(&g, &args) {
        out.extend_from_slice(&log);
        if !log.is_empty() && !log.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
    out.push(b'\n');
}

/// After `git mv` moved the submodule at `src` to `dst` (index already
/// updated): point its `.git` file and the `core.worktree` of its git
/// directory to the new place, and change and stage its `path` in
/// `.gitmodules`.
pub fn moved(repo: &Repo, index: &mut Index, src: &[u8], dst: &[u8]) -> Result<(), Die> {
    let Some(root) = repo.setup.work_tree.clone() else {
        return Ok(());
    };
    let changed = ferabido_porcelain::submodule_dirs::moved(&root, src, dst, &mut |w| {
        eprintln!("warning: {w}");
    })
    .map_err(crate::repo_objects::die)?;
    if changed {
        stage_gitmodules(repo, index)?;
    }
    Ok(())
}

/// Add the work tree's `.gitmodules` to the index.
pub fn stage_gitmodules(repo: &Repo, index: &mut Index) -> Result<(), Die> {
    let Some(root) = repo.setup.work_tree.as_ref() else {
        return Ok(());
    };
    let e = ferabido_porcelain::submodule_dirs::gitmodules_entry(repo.odb(), root)
        .map_err(|e| Die::from_error(&e))?;
    index.remove_path(b".gitmodules");
    index
        .add(e, crate::index_config::add_options())
        .map_err(|e| Die::from_error(&e))?;
    index.invalidate_path(b".gitmodules");
    Ok(())
}

/// Move an embedded `.git` directory of the submodule at `dir` to
/// `$GIT_COMMON_DIR/modules/<name>` and leave a `.git` file pointing there
/// (with `core.worktree` set), as `git submodule absorbgitdirs` does.
/// With `shown`, the move is reported under that path.
pub fn absorb_git_dir(
    repo: &Repo,
    dir: &Path,
    name: &[u8],
    shown: Option<&[u8]>,
) -> Result<(), Die> {
    ferabido_porcelain::submodule_dirs::absorb_git_dir(repo, dir, name, shown, &mut |line| {
        eprintln!("{line}");
    })
    .map_err(crate::repo_objects::die)
}

/// Remove `[submodule "<name>"]` from the work tree's `.gitmodules`;
/// whether there was one.
pub fn remove_section(repo: &Repo, name: &[u8]) -> Result<bool, Die> {
    Ok(repo
        .setup
        .work_tree
        .as_ref()
        .is_some_and(|root| ferabido_porcelain::submodule_dirs::remove_section(root, name)))
}

/// The prefix options for a diff inside the submodule at `path`: the
/// superproject's prefixes followed by the path.
fn prefixes(path: &[u8], (src, dst): (&[u8], &[u8])) -> (String, String) {
    let p = String::from_utf8_lossy(path);
    let (s, d) = (String::from_utf8_lossy(src), String::from_utf8_lossy(dst));
    (
        format!("--src-prefix={s}{p}/"),
        format!("--dst-prefix={d}{p}/"),
    )
}

/// Diff the submodule's work tree against `old` (`None`: the empty tree).
fn run_diff(
    out: &mut Vec<u8>,
    repo: &Repo,
    git_dir: &Path,
    path: &[u8],
    pre: (&[u8], &[u8]),
    old: Option<ObjectId>,
    new: Option<ObjectId>,
) {
    if new.is_some() {
        run_diff_trees(out, git_dir, path, pre, old, new);
        return;
    }
    let Some(wt) = repo.setup.work_tree.as_ref() else {
        return;
    };
    let dir = crate::diff::collect::os_path(wt, path);
    let Ok(exe) = ferabido_fs::spawn::self_exe() else {
        return;
    };
    let (src, dst) = prefixes(path, pre);
    let base = old.map_or_else(|| empty_tree(git_dir), |o| o.to_hex());
    let mut cmd = Command::new(exe);
    prepare_env(&mut cmd);
    cmd.current_dir(&dir)
        .raw_args(["diff", "--submodule=diff", &src, &dst, &base, "--"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(o) = cmd.output() {
        out.extend_from_slice(&o.stdout);
    }
}

/// Diff two commits of the submodule (`None`: the empty tree).
fn run_diff_trees(
    out: &mut Vec<u8>,
    git_dir: &Path,
    path: &[u8],
    pre: (&[u8], &[u8]),
    old: Option<ObjectId>,
    new: Option<ObjectId>,
) {
    let (src, dst) = prefixes(path, pre);
    let a = old.map_or_else(|| empty_tree(git_dir), |o| o.to_hex());
    let b = new.map_or_else(|| empty_tree(git_dir), |o| o.to_hex());
    if let Some(o) = run_in(
        git_dir,
        &["diff", "--submodule=diff", &src, &dst, &a, &b, "--"],
    ) {
        out.extend_from_slice(&o);
    }
}

/// The empty tree in the object format of the repository at `git_dir`
/// (the repository format, shared by its work trees through `commondir`).
fn empty_tree(git_dir: &Path) -> String {
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(c) => git_dir.join(c.trim_end_matches('\n')),
        Err(_) => git_dir.to_path_buf(),
    };
    let path = common.join("config");
    let kind = std::fs::read(&path)
        .ok()
        .and_then(|data| {
            ferabido_config::parse_bytes(
                &data,
                ferabido_config::Origin::File(path.clone()),
                ferabido_config::Scope::Local,
            )
            .ok()
        })
        .and_then(|set| ferabido_repo::RepositoryFormat::from_config(&set).ok())
        .map_or(ferabido_hash::HashKind::Sha1, |f| f.object_format);
    ObjectId::empty_tree(kind).to_hex()
}
