// SPDX-License-Identifier: MIT
//! Facts about nested repositories (submodules) read from their files.

use std::path::Path;

use ferabido_hash::{HashKind, ObjectId};
use ferabido_refs::RefStore;

/// The commit checked out in the submodule (or nested repository) at the
/// directory `dir`: its `.git` directory or `gitdir:` file, then `HEAD`.
/// `None` when there is none or it cannot be read.
pub fn submodule_head(dir: &Path, hash: HashKind) -> Option<ObjectId> {
    let git_dir = nested_git_dir(dir)?;
    ferabido_refs::files::FilesStore::new(git_dir, hash)
        .resolve_oid("HEAD")
        .ok()
        .flatten()
}

/// Like [`submodule_head`] for comparing a gitlink with the work tree: a
/// nested repository that has a commit checked out but uses the other
/// object format gives the null id. Its commit is not an id of `hash`, so
/// it never equals the recorded one (git shows such a submodule as
/// modified, with the null id on the work tree side).
pub fn submodule_head_or_other(dir: &Path, hash: HashKind) -> Option<ObjectId> {
    submodule_head(dir, hash)
        .or_else(|| submodule_of_other_hash(dir, hash).then(|| ObjectId::null(hash)))
}

/// The commit checked out at `dir` in whatever object format that
/// repository uses (it can differ from `hash`): what `git submodule`
/// shows, since it asks the nested repository itself.
pub fn submodule_head_any(dir: &Path, hash: HashKind) -> Option<ObjectId> {
    let other = match hash {
        HashKind::Sha1 => HashKind::Sha256,
        HashKind::Sha256 => HashKind::Sha1,
    };
    submodule_head(dir, hash).or_else(|| submodule_head(dir, other))
}

fn nested_git_dir(dir: &Path) -> Option<std::path::PathBuf> {
    let dot_git = dir.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    let git_dir = if meta.is_dir() {
        dot_git
    } else {
        let data = std::fs::read(&dot_git).ok()?;
        let rest = data.strip_prefix(b"gitdir:")?;
        let target = std::str::from_utf8(rest).ok()?.trim();
        dir.join(target)
    };
    Some(git_dir)
}

/// Whether the nested repository at `dir` has a commit checked out but
/// uses another object format than `hash`: its commit cannot be recorded
/// in a gitlink.
pub fn submodule_of_other_hash(dir: &Path, hash: HashKind) -> bool {
    let other = match hash {
        HashKind::Sha1 => HashKind::Sha256,
        HashKind::Sha256 => HashKind::Sha1,
    };
    submodule_head(dir, other).is_some()
}

/// The state of a submodule's work tree against the commit recorded in
/// the superproject.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WtState {
    /// The commit checked out in the submodule, if it is populated.
    pub head: Option<ObjectId>,
    /// `HEAD` differs from the recorded commit.
    pub new_commits: bool,
    /// Tracked files are modified or staged (or a nested submodule is).
    pub modified: bool,
    /// There are untracked files.
    pub untracked: bool,
}

impl WtState {
    /// Modified or untracked content.
    pub fn dirty(&self) -> bool {
        self.modified || self.untracked
    }

    /// Anything to report.
    pub fn changed(&self) -> bool {
        self.new_commits || self.dirty()
    }
}

// The core of `git submodule` (status, init, sync, absorbgitdirs, the
// clone's git directory), shared by `ferabido submodule` and the facade's
// submodule API.

use std::path::{Component, PathBuf};

use bstr::ByteSlice;
use ferabido_config::{ConfigSet, Origin, Scope, SetRequest, ValuePattern};
use ferabido_fs::path::JoinGit as _;

use crate::{Error, Result};

/// A string value of `config`; the last one wins.
pub fn get_string(config: &ConfigSet, key: &str) -> Option<String> {
    config
        .get_all(key.as_bytes())
        .last()
        .and_then(|e| e.value.as_ref())
        .map(|v| v.to_str_lossy().into_owned())
}

/// One submodule of the index (a gitlink).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    /// Path relative to the top of the work tree.
    pub path: String,
    /// The recorded commit (all zeroes when unmerged).
    pub oid: ObjectId,
    /// The gitlink has conflict stages.
    pub unmerged: bool,
}

/// The gitlinks among `entries` (index order), one per path; one with
/// conflict stages is unmerged with the null id.
pub fn gitlinks<'a>(
    entries: impl Iterator<Item = &'a ferabido_index::Entry>,
    hash: HashKind,
) -> Vec<Module> {
    let mut out: Vec<Module> = Vec::new();
    for e in entries {
        if !e.mode.is_gitlink() {
            continue;
        }
        let path = e.path().to_str_lossy().into_owned();
        let unmerged = e.stage() != ferabido_index::Stage::MERGED;
        if let Some(last) = out.last_mut()
            && last.path == path
        {
            last.unmerged = true;
            last.oid = ObjectId::null(hash);
            continue;
        }
        out.push(Module {
            path,
            oid: if unmerged { ObjectId::null(hash) } else { e.id },
            unmerged,
        });
    }
    out
}

/// The `submodule.<name>.*` entries of `.gitmodules`.
#[derive(Debug, Clone, Default)]
pub struct Gitmodules {
    /// The parsed file.
    pub config: ConfigSet,
}

impl Gitmodules {
    /// Parse the contents of a `.gitmodules` file (`None` or text that
    /// does not parse: empty).
    pub fn parse(data: Option<&[u8]>, file: PathBuf) -> Gitmodules {
        let config = data
            .and_then(|d| {
                ferabido_config::parse_bytes(d, Origin::File(file), Scope::Submodule).ok()
            })
            .unwrap_or_default();
        Gitmodules { config }
    }

    /// The value of `submodule.<name>.<key>`; a `path` or `url` that
    /// would be taken for an option is ignored.
    pub fn get(&self, name: &str, key: &str) -> Option<String> {
        get_string(&self.config, &format!("submodule.{name}.{key}")).filter(|v| {
            !(matches!(key, "path" | "url") && ferabido_submodule::looks_like_option(v.as_bytes()))
        })
    }

    /// git's warnings about `path` and `url` values that would be taken
    /// for options (`warning: `), one per value.
    pub fn option_like_warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        for name in self.config.subsections("submodule") {
            let name = name.to_str_lossy().into_owned();
            for key in ["path", "url"] {
                let Some(v) = get_string(&self.config, &format!("submodule.{name}.{key}")) else {
                    continue;
                };
                if ferabido_submodule::looks_like_option(v.as_bytes()) {
                    out.push(ferabido_submodule::messages::looks_like_option(
                        name.as_bytes().as_bstr(),
                        key,
                        v.as_bytes().as_bstr(),
                    ));
                }
            }
        }
        out
    }

    /// The name of the submodule at `path` (the last entry wins).
    pub fn name_for_path(&self, path: &str) -> Option<String> {
        let mut found = None;
        for name in self.config.subsections("submodule") {
            let name = name.to_str_lossy().into_owned();
            if self.get(&name, "path").as_deref() == Some(path)
                && ferabido_submodule::check_name(name.as_bytes())
            {
                found = Some(name);
            }
        }
        found
    }

    /// The path recorded for `name`.
    pub fn path_for_name(&self, name: &str) -> Option<String> {
        self.get(name, "path")
    }
}

/// What `git submodule status` says about a submodule (its first
/// column).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// `U`: the gitlink has conflicts.
    Unmerged,
    /// `-`: not active or not populated.
    Uninitialized,
    /// ` `: the recorded commit is checked out.
    Current,
    /// `+`: another commit is checked out.
    Modified,
}

impl State {
    /// The status column.
    pub fn marker(self) -> char {
        match self {
            State::Unmerged => 'U',
            State::Uninitialized => '-',
            State::Current => ' ',
            State::Modified => '+',
        }
    }
}

/// The state of submodule `name` (`m`, work tree `dir`) and the commit
/// checked out in it, for the configuration `config`.
pub fn state(
    config: &ConfigSet,
    name: &str,
    m: &Module,
    dir: &Path,
    hash: HashKind,
) -> (State, Option<ObjectId>) {
    if m.unmerged {
        return (State::Unmerged, None);
    }
    if !ferabido_submodule::is_active(config, name.as_bytes(), m.path.as_bytes())
        || !ferabido_submodule::gitdir::is_populated(dir)
    {
        return (State::Uninitialized, None);
    }
    let head = submodule_head_any(dir, hash);
    if head == Some(m.oid) {
        (State::Current, head)
    } else {
        (State::Modified, head)
    }
}

/// The remote of the current branch (`head_target`, a full ref name),
/// else the only remote, else `origin`.
pub fn default_remote(config: &ConfigSet, head_target: Option<&str>) -> String {
    if let Some(branch) = head_target.and_then(|t| t.strip_prefix("refs/heads/"))
        && let Some(r) = config
            .string(crate::branch::config_key(branch, "remote"))
            .ok()
            .flatten()
            .map(|v| ferabido_bstr::from_bytes(v).into_owned())
    {
        return r;
    }
    let remotes = config.subsections("remote");
    if remotes.len() == 1 {
        return remotes[0].to_str_lossy().into_owned();
    }
    "origin".to_owned()
}

/// The base of relative submodule URLs: the URL of the default remote
/// (`Ok`), else the work tree in git's `/` form (`Err`, git warns then
/// with [`messages::submodule::no_remote_url`](crate::messages::submodule::no_remote_url)
/// and the remote's name, the second value).
pub fn url_base(
    config: &ConfigSet,
    head_target: Option<&str>,
    work_tree: &Path,
) -> std::result::Result<String, (String, String)> {
    let remote = default_remote(config, head_target);
    match get_string(config, &format!("remote.{remote}.url")) {
        Some(u) => Ok(u),
        None => Err((
            ferabido_fs::path::to_slash(work_tree.to_path_buf())
                .to_string_lossy()
                .into_owned(),
            remote,
        )),
    }
}

/// Resolve the relative URL `rel` against `base`; a relative local `base`
/// keeps the result relative, with `up_path` in front.
///
/// # Errors
///
/// `base` has too few components (git's message).
pub fn resolve_relative_url(rel: &str, base: &str, up_path: Option<&str>) -> Result<String> {
    ferabido_submodule::resolve_relative_url(
        up_path.map(str::as_bytes),
        base.as_bytes(),
        rel.as_bytes(),
    )
    .map(|u| u.to_str_lossy().into_owned())
    .map_err(|e| Error::from_source(&e))
}

/// What `git submodule init` writes for one submodule ([`init_plan`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitPlan {
    /// Set `submodule.<name>.active` (nothing else marks it active).
    pub activate: bool,
    /// The URL for `submodule.<name>.url` (not configured yet), relative
    /// URLs not yet resolved.
    pub url: Option<String>,
    /// The mode for `submodule.<name>.update` (from `.gitmodules`, not
    /// configured yet).
    pub update: Option<String>,
    /// No URL is configured and `.gitmodules` has none: after marking it
    /// active (as git does), initialising fails with
    /// [`messages::submodule::no_url_found`](crate::messages::submodule::no_url_found).
    pub missing_url: bool,
}

/// What initialising submodule `name` at `path` writes into the
/// configuration `config`, from `.gitmodules` `gm`.
///
/// # Errors
///
/// A command as update mode in `.gitmodules` (git's message).
pub fn init_plan(config: &ConfigSet, gm: &Gitmodules, name: &str, path: &str) -> Result<InitPlan> {
    if gm.get(name, "update").is_some_and(|u| u.starts_with('!')) {
        return Err(Error::fatal(msg::invalid_update_value(name)));
    }
    let mut plan = InitPlan {
        activate: !ferabido_submodule::is_active(config, name.as_bytes(), path.as_bytes()),
        ..InitPlan::default()
    };
    if get_string(config, &format!("submodule.{name}.url")).is_none() {
        plan.url = gm.get(name, "url");
        plan.missing_url = plan.url.is_none();
    }
    if get_string(config, &format!("submodule.{name}.update")).is_none() {
        plan.update = gm.get(name, "update");
    }
    Ok(plan)
}

use crate::messages::submodule as msg;

/// Write `key` into the configuration file `path` (`None` unsets every
/// value; nothing to unset is fine).
///
/// # Errors
///
/// The file cannot be written.
pub fn set_in_file(
    path: &Path,
    shared: ferabido_fs::SharedRepository,
    key: &str,
    value: Option<&str>,
) -> Result<()> {
    // Names that are not UTF-8 go into the file as their raw bytes.
    let key = ferabido_bstr::to_bytes(key);
    let raw = value.map(ferabido_bstr::to_bytes);
    let req = SetRequest {
        key: &key,
        value: raw.as_deref(),
        pattern: &ValuePattern::Any,
        all: value.is_none(),
        comment: None,
    };
    match ferabido_config::write::set_in_file(path, &ferabido_fs::LockOptions::new(shared), &req) {
        Ok(()) => Ok(()),
        Err(_) if value.is_none() => Ok(()),
        Err(e) => Err(Error::from_source(&e)),
    }
}

/// Drop `.` and `..` components of `p` lexically (`p` should be
/// absolute; nothing here looks at the current directory).
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    ferabido_fs::path::to_slash(out)
}

/// The real path of `p` when it exists, else `p` normalized
/// ([`normalize`]).
pub fn real(p: &Path) -> PathBuf {
    ferabido_fs::path::canonicalize(p).unwrap_or_else(|_| normalize(p))
}

/// The configuration of the submodule repository with git directory
/// `git_dir`.
pub fn sub_config(git_dir: &Path) -> ConfigSet {
    std::fs::read(git_dir.join_git("config"))
        .ok()
        .and_then(|d| {
            ferabido_config::parse_bytes(&d, Origin::File(git_dir.join_git("config")), Scope::Local)
                .ok()
        })
        .unwrap_or_default()
}

/// Connect a work tree and a git directory: a `.git` file in the work tree
/// pointing at the git directory and `core.worktree` pointing back, both
/// relative. Both paths should be absolute.
///
/// # Errors
///
/// A file cannot be written.
pub fn connect(work_tree: &Path, git_dir: &Path) -> Result<()> {
    let wt = real(work_tree);
    let gd = real(git_dir);
    let to_git = ferabido_fs::path::relative(&gd, &wt);
    let to_wt = ferabido_fs::path::relative(&wt, &gd);
    std::fs::write(
        work_tree.join_git(".git"),
        format!("gitdir: {}\n", to_git.to_string_lossy()),
    )
    .map_err(|e| Error::from_source(&e))?;
    set_in_file(
        &git_dir.join_git("config"),
        // The configuration of the submodule's own repository, whose
        // `core.sharedRepository` is not read here.
        ferabido_fs::SharedRepository::Umask,
        "core.worktree",
        Some(&to_wt.to_string_lossy()),
    )
}

/// Move the `.git` directory of the work tree `dir` to `target` and
/// connect them (`git submodule absorbgitdirs` for one submodule).
///
/// # Errors
///
/// The directory cannot be moved or the files written.
pub fn relocate_git_dir(dir: &Path, target: &Path) -> Result<()> {
    move_git_dir(&dir.join_git(".git"), target)?;
    connect(dir, target)
}

/// Move the git directory `from` to `target`. The git directories of
/// nested submodules below its `modules/` move along; their work trees are
/// connected again.
///
/// # Errors
///
/// The directory cannot be moved or the files written.
pub fn move_git_dir(from: &Path, target: &Path) -> Result<()> {
    let mut nested = Vec::new();
    nested_git_dirs(&from.join_git("modules"), &mut nested);
    let nested: Vec<(PathBuf, PathBuf)> = nested
        .into_iter()
        .filter_map(|g| {
            let wt = get_string(&sub_config(&g), "core.worktree")?;
            let wt = normalize(&g.join_git(wt));
            let rel = g.strip_prefix(from).ok()?.to_path_buf();
            Some((rel, wt))
        })
        .collect();
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::from_source(&e))?;
    }
    std::fs::rename(from, target).map_err(|e| Error::from_source(&e))?;
    for (rel, wt) in nested {
        if wt.join_git(".git").is_file() {
            connect(&wt, &target.join_git(rel))?;
        }
    }
    Ok(())
}

/// Every git directory below `dir` (submodules of submodules included).
fn nested_git_dirs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        if p.join_git("HEAD").is_file() && p.join_git("config").is_file() {
            out.push(p.clone());
            nested_git_dirs(&p.join_git("modules"), out);
        } else {
            // Names with slashes are nested directories.
            nested_git_dirs(&p, out);
        }
    }
}

/// Why the superproject's `.gitmodules` cannot be used: git's fatal
/// message and the diagnostics before it.
#[derive(Debug, Clone)]
pub struct GitmodulesError {
    /// git's message (`fatal: <message>`).
    pub message: String,
    /// What git prints before it.
    pub diagnostics: Vec<ferabido_submodule::Diagnostic>,
}

/// Read the superproject's `.gitmodules`: from the work tree, else from
/// `index`, else from `HEAD`. While `.gitmodules` has a merge conflict it
/// is not read at all. The diagnostics of the parse come back with it.
///
/// # Errors
/// A file that does not parse.
pub fn read_gitmodules(
    repo: &crate::Repo,
    index: Option<&ferabido_index::Index>,
) -> std::result::Result<
    (
        ferabido_submodule::Gitmodules,
        Vec<ferabido_submodule::Diagnostic>,
    ),
    GitmodulesError,
> {
    use ferabido_object::Object;
    use ferabido_submodule::{Gitmodules as Parsed, Mode, Origin as From};
    if index.is_some_and(|i| {
        i.entries_for_path(b".gitmodules")
            .iter()
            .any(|e| e.stage().is_conflict())
    }) {
        return Ok(Default::default());
    }
    let file = repo
        .setup
        .work_tree
        .as_ref()
        .map(|w| w.join_git(ferabido_submodule::GITMODULES));
    let (data, origin) = if let Some(data) = file
        .as_ref()
        .filter(|f| f.symlink_metadata().is_ok_and(|m| m.is_file()))
        .and_then(|f| std::fs::read(f).ok())
    {
        let f = file.expect("file");
        (data, From::File(f.to_string_lossy().into_owned()))
    } else if let Some(e) = index.and_then(|i| i.get(b".gitmodules", ferabido_index::Stage::MERGED))
    {
        match repo.read_object(&e.id) {
            Some(Object::Blob(b)) => (
                b.data,
                From::Blob(format!(":{}", ferabido_submodule::GITMODULES)),
            ),
            _ => return Ok(Default::default()),
        }
    } else {
        match head_gitmodules(repo) {
            Some((data, id)) => (data, From::Blob(format!("{}:.gitmodules", id.to_hex()))),
            None => return Ok(Default::default()),
        }
    };
    Parsed::parse(&data, &origin, Mode::Current).map_err(|e| GitmodulesError {
        message: e.fatal,
        diagnostics: e.diagnostics,
    })
}

/// The `.gitmodules` blob of the tree of `HEAD`: contents and id.
pub fn head_gitmodules(repo: &crate::Repo) -> Option<(Vec<u8>, ObjectId)> {
    use ferabido_object::Object;
    let head = ferabido_refs::files::FilesStore::new(repo.setup.git_dir.clone(), repo.hash)
        .resolve_oid("HEAD")
        .ok()
        .flatten()?;
    let commit = match repo.read_object(&head)? {
        Object::Commit(c) => c,
        _ => return None,
    };
    let tree = match repo.read_object(&commit.tree().ok()?)? {
        Object::Tree(t) => t,
        _ => return None,
    };
    let e = tree.entries.iter().find(|e| e.name == b".gitmodules")?;
    match repo.read_object(&e.oid)? {
        Object::Blob(b) => Some((b.data, e.oid)),
        _ => None,
    }
}

/// Which `ignore` setting applies to each submodule
/// (`--ignore-submodules`, `submodule.<name>.ignore`,
/// `diff.ignoreSubmodules`).
#[derive(Debug, Clone)]
pub struct IgnoreRules {
    /// Path -> `submodule.<name>.ignore` from the configuration, else from
    /// `.gitmodules`.
    by_path: Vec<(Vec<u8>, ferabido_submodule::Ignore)>,
    /// `--ignore-submodules` on the command line: overrides everything.
    command_line: Option<ferabido_submodule::Ignore>,
    /// `diff.ignoreSubmodules` (when used), else the command's default.
    default: ferabido_submodule::Ignore,
}

impl IgnoreRules {
    /// The rules: `command_line` wins, then `submodule.<name>.ignore` from
    /// `config` and from `gitmodules`, then `diff.ignoreSubmodules` when
    /// `use_diff_config` (status and the diff porcelain), then `fallback`.
    ///
    /// # Errors
    /// git's message for a setting that is not `none`, `untracked`,
    /// `dirty` or `all`.
    pub fn new(
        config: &ConfigSet,
        gitmodules: &ferabido_submodule::Gitmodules,
        command_line: Option<ferabido_submodule::Ignore>,
        use_diff_config: bool,
        fallback: ferabido_submodule::Ignore,
    ) -> std::result::Result<IgnoreRules, String> {
        let config_value = |key: &[u8]| match config.get(key) {
            Some(e) => {
                let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
                ferabido_submodule::parse_ignore(v.as_bytes())
                    .map(Some)
                    .ok_or_else(|| msg::bad_ignore_argument(&v))
            }
            None => Ok(None),
        };
        let default = if use_diff_config {
            config_value(b"diff.ignoresubmodules")?.unwrap_or(fallback)
        } else {
            fallback
        };
        let mut by_path = Vec::new();
        for sub in gitmodules.iter() {
            let Some(path) = &sub.path else { continue };
            let mut key = b"submodule.".to_vec();
            key.extend_from_slice(&sub.name);
            key.extend_from_slice(b".ignore");
            if let Some(i) = config_value(&key)?.or(sub.ignore) {
                if gitmodules.by_path(path).is_some_and(|s| s.name == sub.name) {
                    by_path.push((path.to_vec(), i));
                }
            }
        }
        Ok(IgnoreRules {
            by_path,
            command_line,
            default,
        })
    }

    /// The setting for the gitlink at `path`.
    #[must_use]
    pub fn for_path(&self, path: &[u8]) -> ferabido_submodule::Ignore {
        if let Some(i) = self.command_line {
            return i;
        }
        self.by_path
            .iter()
            .find(|(p, _)| p == path)
            .map_or(self.default, |(_, i)| *i)
    }
}
