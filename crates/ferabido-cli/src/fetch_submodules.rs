// SPDX-License-Identifier: MIT
//! `fetch --recurse-submodules`, `fetch.recurseSubmodules`,
//! `submodule.<name>.fetchRecurseSubmodules` and `submodule.fetchJobs`
//! (Documentation/fetch-options.adoc, config/fetch.adoc,
//! config/submodule.adoc, gitsubmodules(7)); the process layout (one
//! `fetch` per submodule, run in its git directory, with
//! `--recurse-submodules-default` and `--submodule-prefix`) was observed
//! with `GIT_TRACE`.
//!
//! After the superproject's own fetch:
//!
//! - the commits it fetched (reachable from the fetched tips, not from the
//!   refs as they were before) are searched for gitlinks that changed;
//! - each submodule of the index (with a work tree) and each changed one
//!   is fetched when its mode says so: `yes` always, `on-demand` when a
//!   commit recorded in the fetched history is missing in the submodule,
//!   `no` never. The command line wins over `fetchRecurseSubmodules` of
//!   the submodule, which wins over `fetch.recurseSubmodules`, then
//!   `submodule.recurse`, then the default (`on-demand`, or what the
//!   superproject's fetch passed down);
//! - recorded commits still missing afterwards (outside the refspecs) are
//!   fetched by id from the submodule's default remote.

use crate::argv::CommandArgs as _;
use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use ferabido_config::ConfigSet;
use ferabido_hash::ObjectId;
use ferabido_object::{Object, ObjectKind};
use ferabido_revwalk::walk::{Walk, WalkOptions};
use ferabido_submodule::{FetchRecurse, Gitmodules, Mode, Origin};

use crate::messages::fetch as msg;
use crate::refs_support::Objects;
use crate::repository::Repo;

/// How the superproject's fetch was asked to recurse.
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// `--[no-]recurse-submodules[=<mode>]`.
    pub cli: Option<FetchRecurse>,
    /// `--recurse-submodules-default=<mode>` (a fetch run for a submodule).
    pub default: Option<FetchRecurse>,
    /// `--submodule-prefix=<path>/`.
    pub prefix: String,
    /// `--jobs`.
    pub jobs: Option<i64>,
    /// Options passed on to the submodules' fetches.
    pub child_args: Vec<String>,
    /// `--quiet`: no "Fetching submodule" lines.
    pub quiet: bool,
}

/// Parse a `--recurse-submodules` value (`yes`, `on-demand`, `no`, or a
/// boolean); `None` when it is none of these.
pub fn parse_mode(value: &str) -> Option<FetchRecurse> {
    ferabido_submodule::parse_fetch_recurse(Some(value.as_bytes()))
}

/// `--recurse-submodules=<mode>` for a child fetch.
pub fn option_value(m: FetchRecurse) -> String {
    format!("--recurse-submodules={}", mode_name(m))
}

fn mode_name(m: FetchRecurse) -> &'static str {
    match m {
        FetchRecurse::Yes => "yes",
        FetchRecurse::No => "no",
        FetchRecurse::OnDemand => "on-demand",
    }
}

/// `fetch.recurseSubmodules`, else `submodule.recurse` (`false` is `no`,
/// as git has it).
pub(crate) fn configured(config: &ConfigSet) -> Option<FetchRecurse> {
    if let Some(e) = config.get("fetch.recursesubmodules") {
        if let Some(m) =
            ferabido_submodule::parse_fetch_recurse(e.value.as_deref().map(|v| v.as_ref()))
        {
            return Some(m);
        }
    }
    match config.bool("submodule.recurse") {
        Ok(Some(true)) => Some(FetchRecurse::Yes),
        Ok(Some(false)) => Some(FetchRecurse::No),
        _ => None,
    }
}

/// Where the superproject's `.gitmodules` was read from.
enum GitmodulesOrigin {
    /// The work tree's file (absolute path, as git prints it).
    File(PathBuf),
    /// The blob of the index or of `HEAD`.
    Blob(ObjectId),
}

/// What `fetch` reads of the superproject's `.gitmodules` before it
/// fetches; the rest is read after the fetch ([`fetch`]).
///
/// Observed with git 2.56 (`.gitmodules` from the work tree, else the
/// index, else `HEAD`):
///
/// - nothing is read when recursion is off before `.gitmodules` is
///   consulted (`--no-recurse-submodules`, `fetch.recurseSubmodules`
///   false, `submodule.recurse` false);
/// - `fetch.recurseSubmodules` and `submodule.fetchJobs` count from
///   `.gitmodules` when the configuration does not set them; a bad value
///   is fatal before anything is fetched (`fetch.recurseSubmodules` only
///   when neither the command line nor the configuration decides);
/// - a `.gitmodules` that is a directory is warned about (each time it is
///   read) and counts as empty; a symbolic link counts as empty;
/// - a syntax error is fatal in the work tree's file, an error (keeping
///   what came before it) in a blob;
/// - after the fetch the submodule entries are read, and a bad value of
///   any of them (`fetchRecurseSubmodules = bogus`) is fatal, also when
///   no submodule exists or the index has none.
pub struct Prepared {
    index: IndexRead,
    data: Option<(Vec<u8>, GitmodulesOrigin)>,
    /// `unable to access '<path>': Is a directory`.
    unreadable: Option<String>,
    /// `fetch.recurseSubmodules` from `.gitmodules`.
    recurse: Option<FetchRecurse>,
    /// `submodule.fetchJobs` from `.gitmodules`.
    jobs: Option<i64>,
}

impl GitmodulesOrigin {
    fn describe(&self) -> String {
        match self {
            GitmodulesOrigin::File(p) => format!("file {}", p.display()),
            GitmodulesOrigin::Blob(id) => format!("blob {}", id.to_hex()),
        }
    }
}

/// `data` up to a syntax error: the error's text and the part before
/// the line it is on.
fn before_syntax_error<'d>(
    data: &'d [u8],
    origin: &GitmodulesOrigin,
) -> (&'d [u8], Option<String>) {
    match ferabido_config::parse::File::parse(data.to_vec()) {
        Ok(_) => (data, None),
        Err(e) => {
            let mut start = 0;
            for _ in 1..e.line {
                match data[start..].iter().position(|&b| b == b'\n') {
                    Some(i) => start += i + 1,
                    None => break,
                }
            }
            let text = crate::messages::config::bad_config_line(e.line, &origin.describe());
            (&data[..start], Some(text))
        }
    }
}

/// Reads `.gitmodules` for a fetch recursing as `cli` says (see
/// [`Prepared`]); `None` when recursion is off and nothing is read.
///
/// # Errors
/// A bad `fetch.recurseSubmodules` or `submodule.fetchJobs` in
/// `.gitmodules`, a syntax error in the work tree's file.
pub fn prepare(repo: &Repo, cli: Option<FetchRecurse>) -> Result<Option<Prepared>, crate::Die> {
    use crate::Die;
    let config = &repo.config;
    let decided = cli.or_else(|| configured(config));
    if decided == Some(FetchRecurse::No) {
        return Ok(None);
    }
    let index = IndexRead::new(repo);
    let mut unreadable = None;
    let mut data = None;
    let in_work_tree = match repo.setup.work_tree.as_ref() {
        Some(wt) => {
            let file = repo.setup.cwd.join(wt).join(ferabido_submodule::GITMODULES);
            let file = std::path::absolute(&file).unwrap_or(file);
            match std::fs::symlink_metadata(&file) {
                Ok(m) if m.is_file() => {
                    if let Ok(d) = std::fs::read(&file) {
                        data = Some((d, GitmodulesOrigin::File(file)));
                    }
                    true
                }
                Ok(m) => {
                    if m.is_dir() {
                        let e = std::io::Error::from_raw_os_error(21); // EISDIR
                        unreadable = Some(msg::gitmodules_unreadable(
                            &file.display().to_string(),
                            &crate::global::strerror(&e),
                        ));
                    }
                    true
                }
                Err(_) => false,
            }
        }
        None => false,
    };
    if !in_work_tree {
        let staged = index.get().map(|i| i.entries_for_path(b".gitmodules"));
        if staged
            .as_ref()
            .is_some_and(|s| s.iter().any(|e| e.stage().is_conflict()))
        {
            // Not read while it has a merge conflict.
        } else if let Some(id) = staged.and_then(|s| s.first().map(|e| e.id)) {
            if let Some(ferabido_object::Object::Blob(b)) = repo.read_object(&id) {
                data = Some((b.data, GitmodulesOrigin::Blob(id)));
            }
        } else if let Some((d, id)) = ferabido_porcelain::submodule::head_gitmodules(repo) {
            data = Some((d, GitmodulesOrigin::Blob(id)));
        }
    }
    let mut prepared = Prepared {
        index,
        data,
        unreadable,
        recurse: None,
        jobs: None,
    };
    if let Some(w) = &prepared.unreadable {
        eprintln!("{w}");
    }
    let Some((all, origin)) = &prepared.data else {
        return Ok(Some(prepared));
    };
    let (part, error) = before_syntax_error(all, origin);
    if let Some(text) = error {
        match origin {
            GitmodulesOrigin::File(_) => return Err(Die::Fatal(text)),
            GitmodulesOrigin::Blob(_) => crate::messages::print_error(&text),
        }
    }
    let config_origin = match origin {
        GitmodulesOrigin::File(p) => ferabido_config::Origin::File(p.clone()),
        GitmodulesOrigin::Blob(id) => ferabido_config::Origin::Blob(id.to_hex().into()),
    };
    let Ok(gm) =
        ferabido_config::parse_bytes(part, config_origin, ferabido_config::Scope::Submodule)
    else {
        return Ok(Some(prepared));
    };
    if config.get("submodule.fetchjobs").is_none() {
        prepared.jobs = gm
            .int("submodule.fetchjobs")
            .map_err(|e| Die::Fatal(e.to_string()))?;
    }
    if decided.is_none() {
        if let Some(e) = gm.get("fetch.recursesubmodules") {
            let v = e.value.as_deref().map(|v| v.as_ref());
            prepared.recurse =
                Some(ferabido_submodule::parse_fetch_recurse(v).ok_or_else(|| {
                    Die::Fatal(msg::bad_recurse_setting(
                        "fetch.recursesubmodules",
                        &String::from_utf8_lossy(v.unwrap_or_default()),
                    ))
                })?);
        }
    }
    Ok(Some(prepared))
}

impl Prepared {
    /// The submodules of `.gitmodules`, read strictly (see [`Prepared`]).
    fn gitmodules(&self) -> Result<Gitmodules, crate::Die> {
        if let Some(w) = &self.unreadable {
            eprintln!("{w}");
        }
        let Some((all, origin)) = &self.data else {
            return Ok(Gitmodules::default());
        };
        let (data, parse_origin) = match origin {
            GitmodulesOrigin::File(p) => (&all[..], Origin::File(p.to_string_lossy().into_owned())),
            GitmodulesOrigin::Blob(id) => {
                let (part, error) = before_syntax_error(all, origin);
                if let Some(text) = error {
                    crate::messages::print_error(&text);
                }
                (part, Origin::Blob(id.to_hex()))
            }
        };
        match Gitmodules::parse(data, &parse_origin, Mode::Current) {
            Ok((gm, diags)) => {
                crate::submodules::print_diagnostics(&diags);
                Ok(gm)
            }
            Err(e) => {
                crate::submodules::print_diagnostics(&e.diagnostics);
                Err(crate::Die::Fatal(e.fatal))
            }
        }
    }
}

/// `submodule.<name>.fetchRecurseSubmodules` from the configuration; a
/// value git cannot use is fatal.
fn configured_for(config: &ConfigSet, name: &[u8]) -> Result<Option<FetchRecurse>, crate::Die> {
    let mut key = b"submodule.".to_vec();
    key.extend_from_slice(name);
    key.extend_from_slice(b".fetchrecursesubmodules");
    let Some(e) = config.get(&key) else {
        return Ok(None);
    };
    // The key as the user wrote it, for messages.
    let mut shown = String::from("submodule.");
    shown.push_str(&String::from_utf8_lossy(name));
    shown.push_str(".fetchRecurseSubmodules");
    let Some(v) = e.value.as_deref() else {
        crate::messages::print_error(&crate::messages::fetch::missing_value(&shown));
        return Err(crate::Die::Fatal(crate::revisions::unable_to_parse(
            &shown, e,
        )));
    };
    ferabido_submodule::parse_fetch_recurse(Some(v.as_ref()))
        .map(Some)
        .ok_or_else(|| {
            crate::Die::Fatal(msg::bad_recurse_setting(
                &shown,
                &String::from_utf8_lossy(v.as_ref()),
            ))
        })
}

/// A submodule whose gitlink changed in fetched commits.
#[derive(Debug, Default)]
struct Changed {
    path: Vec<u8>,
    /// The superproject commit it was first seen in.
    commit: Option<ObjectId>,
    /// The recorded commits.
    ids: Vec<ObjectId>,
    /// `.gitmodules` of that commit says this about it.
    gitmodules: Option<ferabido_submodule::Submodule>,
}

/// The submodules (by name) whose gitlinks changed in the commits
/// reachable from `new` but not from `old` (both as the refs point to
/// them, unpeeled).
fn changed_submodules(
    repo: &Repo,
    objects: &Objects,
    new: &[ObjectId],
    old: &[ObjectId],
) -> Vec<(Vec<u8>, Changed)> {
    // A tip that was a ref before brings no commit the old refs did not
    // reach (a fetch with nothing new ends here, without reading objects).
    let before: HashSet<&ObjectId> = old.iter().collect();
    let fresh: Vec<&ObjectId> = new.iter().filter(|id| !before.contains(id)).collect();
    if fresh.is_empty() {
        return Vec::new();
    }
    let mut walk = Walk::new(
        crate::switch_branch::CommitReader(objects),
        WalkOptions::default(),
    );
    let mut any = false;
    for id in fresh {
        if let Some(c) = crate::switch_branch::peel_commit(objects, id) {
            any |= walk.push(&c, false).is_ok();
        }
    }
    if !any {
        return Vec::new();
    }
    for id in old {
        if let Some(c) = crate::switch_branch::peel_commit(objects, id) {
            let _ = walk.push(&c, true);
        }
    }
    let commits = walk.collect_all().unwrap_or_default();
    let mut out: Vec<(Vec<u8>, Changed)> = Vec::new();
    let mut by_name: HashMap<Vec<u8>, usize> = HashMap::new();
    for c in commits {
        let Some(Object::Commit(commit)) = repo.read_object(&c) else {
            continue;
        };
        let Ok(tree) = commit.tree() else { continue };
        let parents = commit.parents().unwrap_or_default();
        // As a combined diff (git's diff_tree_combined_merge): a merge
        // changes a gitlink only where it differs from every parent.
        let ptrees: Vec<Option<ObjectId>> = parents
            .iter()
            .map(|p| match repo.read_object(p) {
                Some(Object::Commit(pc)) => pc.tree().ok(),
                _ => None,
            })
            .collect();
        let mut found = Vec::new();
        combined_gitlink_changes(repo, &ptrees, &tree, b"", &mut found);
        if found.is_empty() {
            continue;
        }
        let gm = commit_gitmodules(repo, &tree);
        for (path, id) in found {
            let sub = gm.as_ref().and_then(|g| g.by_path(&path)).cloned();
            let name = sub
                .as_ref()
                .map_or_else(|| path.clone(), |s| s.name.to_vec());
            let slot = *by_name.entry(name.clone()).or_insert_with(|| {
                out.push((
                    name,
                    Changed {
                        path: path.clone(),
                        commit: Some(c),
                        ids: Vec::new(),
                        gitmodules: sub.clone(),
                    },
                ));
                out.len() - 1
            });
            if !out[slot].1.ids.contains(&id) {
                out[slot].1.ids.push(id);
            }
        }
    }
    out
}

/// Whether a commit reachable from `head` but not from `base` changes a
/// gitlink (`pull --rebase --recurse-submodules` refuses then).
pub fn touches_submodules(repo: &Repo, base: &ObjectId, head: &ObjectId) -> bool {
    let objects = Objects::open(&repo.setup);
    let mut walk = Walk::new(
        crate::switch_branch::CommitReader(&objects),
        WalkOptions::default(),
    );
    if walk.push(head, false).is_err() {
        return false;
    }
    let _ = walk.push(base, true);
    for c in walk.collect_all().unwrap_or_default() {
        let Some(Object::Commit(commit)) = repo.read_object(&c) else {
            continue;
        };
        let Ok(tree) = commit.tree() else { continue };
        let mut found = Vec::new();
        for p in commit.parents().unwrap_or_default() {
            let ptree = match repo.read_object(&p) {
                Some(Object::Commit(pc)) => pc.tree().ok(),
                _ => None,
            };
            gitlink_changes(repo, ptree.as_ref(), Some(&tree), b"", &mut found);
        }
        if !found.is_empty() {
            return true;
        }
    }
    false
}

fn tree_entries(repo: &Repo, id: Option<&ObjectId>) -> Vec<ferabido_object::TreeEntry> {
    match id.and_then(|i| repo.read_object(i)) {
        Some(Object::Tree(t)) => t.entries,
        _ => Vec::new(),
    }
}

/// Gitlinks of `new` that differ from `old` (added or changed), with their
/// full paths.
pub(crate) fn gitlink_changes(
    repo: &Repo,
    old: Option<&ObjectId>,
    new: Option<&ObjectId>,
    base: &[u8],
    out: &mut Vec<(Vec<u8>, ObjectId)>,
) {
    let Some(new) = new else { return };
    let olds: Vec<Option<ObjectId>> = vec![old.copied()];
    combined_gitlink_changes(repo, &olds, new, base, out);
}

/// Gitlinks of `new` that differ from the same path in every one of
/// `parents` (all of them, as in a combined diff of a merge; none: every
/// gitlink of `new`), with their full paths. Only directories that differ
/// from every parent are read.
pub(crate) fn combined_gitlink_changes(
    repo: &Repo,
    parents: &[Option<ObjectId>],
    new: &ObjectId,
    base: &[u8],
    out: &mut Vec<(Vec<u8>, ObjectId)>,
) {
    if parents.iter().any(|p| p.as_ref() == Some(new)) {
        return;
    }
    // Only trees and gitlinks matter; looked up by name, as a large
    // directory (thousands of entries) made a linear search quadratic.
    let parent_entries: Vec<Vec<ferabido_object::TreeEntry>> = parents
        .iter()
        .map(|p| tree_entries(repo, p.as_ref()))
        .collect();
    let maps: Vec<HashMap<&[u8], &ferabido_object::TreeEntry>> = parent_entries
        .iter()
        .map(|entries| {
            entries
                .iter()
                .filter(|o| matches!(o.mode.object_kind(), ObjectKind::Commit | ObjectKind::Tree))
                .map(|o| (o.name.as_slice(), o))
                .collect()
        })
        .collect();
    for e in tree_entries(repo, Some(new)) {
        let kind = e.mode.object_kind();
        if !matches!(kind, ObjectKind::Commit | ObjectKind::Tree) {
            continue;
        }
        let before: Vec<Option<&ferabido_object::TreeEntry>> = maps
            .iter()
            .map(|m| m.get(e.name.as_slice()).copied())
            .collect();
        let mut path = base.to_vec();
        path.extend_from_slice(&e.name);
        if kind == ObjectKind::Commit {
            let same_in_one = before.iter().any(|b| {
                b.is_some_and(|b| b.mode.object_kind() == ObjectKind::Commit && b.oid == e.oid)
            });
            if !same_in_one {
                out.push((path, e.oid));
            }
        } else {
            let prevs: Vec<Option<ObjectId>> = before
                .iter()
                .map(|b| {
                    b.filter(|b| b.mode.object_kind() == ObjectKind::Tree)
                        .map(|b| b.oid)
                })
                .collect();
            path.push(b'/');
            combined_gitlink_changes(repo, &prevs, &e.oid, &path, out);
        }
    }
}

/// The `.gitmodules` of the tree `tree`.
pub(crate) fn commit_gitmodules(repo: &Repo, tree: &ObjectId) -> Option<Gitmodules> {
    let e = tree_entries(repo, Some(tree))
        .into_iter()
        .find(|e| e.name == ferabido_submodule::GITMODULES.as_bytes())?;
    let Some(Object::Blob(b)) = repo.read_object(&e.oid) else {
        return None;
    };
    let origin = Origin::Blob(format!("{}:.gitmodules", tree.to_hex()));
    Gitmodules::parse(&b.data, &origin, Mode::History)
        .ok()
        .map(|(g, _)| g)
}

/// One submodule to fetch.
struct Task {
    /// Path as shown (`--submodule-prefix` included).
    shown: String,
    /// Path in the superproject (for `submodule--helper`).
    path: String,
    git_dir: PathBuf,
    /// " at commit <abbrev>" when found in fetched history only.
    at_commit: Option<String>,
    mode: FetchRecurse,
    /// Recorded commits that must end up in the submodule.
    wanted: Vec<ObjectId>,
}

/// Whether a submodule is configured in `.gitmodules` (of the work tree,
/// the index or `HEAD`) or a submodule repository lives in
/// `$GIT_DIR/modules`: only then can new commits change one that matters.
fn may_have_submodules(repo: &Repo, gm: &Gitmodules) -> bool {
    !gm.is_empty()
        || std::fs::read_dir(repo.setup.git_dir.join("modules"))
            .is_ok_and(|mut d| d.next().is_some())
}

/// The index as far as the submodule fetch needs it.
enum IndexRead {
    /// Read in full.
    Read(Box<ferabido_index::Index>),
    /// Known to hold no gitlink and no `.gitmodules` entry, not read: on
    /// winget-pkgs (845,000 entries) reading it was most of a fetch that
    /// had nothing to do, and it was read twice.
    NoSubmodules,
    /// Not readable.
    Broken,
}

impl IndexRead {
    fn new(repo: &Repo) -> IndexRead {
        if ferabido_index::Index::file_lacks_submodules(repo.index_path(), repo.hash) {
            return IndexRead::NoSubmodules;
        }
        match repo.read_index() {
            Ok((index, _)) => IndexRead::Read(Box::new(index)),
            Err(_) => IndexRead::Broken,
        }
    }

    fn get(&self) -> Option<&ferabido_index::Index> {
        match self {
            IndexRead::Read(index) => Some(index),
            IndexRead::NoSubmodules | IndexRead::Broken => None,
        }
    }
}

/// Fetch the submodules after the superproject fetched `new` (the refs
/// were `old` before). Returns the exit code contribution (1 when a
/// submodule fetch failed).
/// `prepared` is what [`prepare`] read before the fetch (`None`: nothing
/// to do).
///
/// # Errors
/// A `.gitmodules` or `submodule.<name>.fetchRecurseSubmodules` git
/// cannot use (see [`Prepared`]).
pub fn fetch(
    repo: &Repo,
    opts: &Options,
    prepared: Option<&Prepared>,
    old: &[ObjectId],
    new: &[ObjectId],
) -> Result<i32, crate::Die> {
    let Some(prepared) = prepared else {
        return Ok(0);
    };
    if opts.cli == Some(FetchRecurse::No) {
        return Ok(0);
    }
    let config = &repo.config;
    let fallback = configured(config)
        .or(prepared.recurse)
        .or(opts.default)
        .unwrap_or(FetchRecurse::OnDemand);
    // Without a command line, recursion turned off by the configuration
    // (or `.gitmodules`) is off for every submodule.
    if opts.cli.is_none() && fallback == FetchRecurse::No {
        return Ok(0);
    }
    let gm = prepared.gitmodules()?;
    let objects = Objects::open(&repo.setup);
    // As git: no history walk when no submodule is configured and none
    // was absorbed into $GIT_DIR/modules (a fetch of a large repository
    // without submodules spent seconds diffing the new commits).
    let index = &prepared.index;
    let changed = if may_have_submodules(repo, &gm) {
        changed_submodules(repo, &objects, new, old)
    } else {
        Vec::new()
    };
    let jobs = match opts.jobs {
        Some(n) => n,
        None => config
            .int("submodule.fetchjobs")
            .ok()
            .flatten()
            .or(prepared.jobs)
            .unwrap_or(1),
    };
    let jobs = if jobs <= 0 {
        std::thread::available_parallelism().map_or(1, |n| n.get() as i64)
    } else {
        jobs
    };

    // The mode is git's default, no setting asked for it.
    let default_mode =
        configured(config).is_none() && prepared.recurse.is_none() && opts.default.is_none();
    let mut tasks: Vec<Task> = Vec::new();
    let mut broken = false;
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    // The submodules of the index, when there is a work tree.
    if let Some(wt) = repo.setup.work_tree.as_ref() {
        let root = repo.setup.cwd.join(wt);
        if !matches!(index, IndexRead::Broken) {
            for e in index.get().map_or(&[][..], |i| i.entries()) {
                if !e.mode.is_gitlink() || e.stage().is_conflict() {
                    continue;
                }
                let path = e.path().to_vec();
                let sub = gm.by_path(&path);
                let name = sub.map_or_else(|| path.clone(), |s| s.name.to_vec());
                if !seen.insert(name.clone()) {
                    continue;
                }
                let dir = crate::diff::collect::os_path(&root, &path);
                let shown = format!("{}{}", opts.prefix, String::from_utf8_lossy(&path));
                if let Some(g) = ferabido_submodule::gitdir::git_dir_of(&dir) {
                    if g.join("HEAD").exists() && !crate::submodules::is_git_dir(&g) {
                        eprintln!("{}", crate::messages::submodule::could_not_access(&shown));
                        broken = true;
                        continue;
                    }
                }
                let git_dir = match ferabido_submodule::gitdir::git_dir_of(&dir)
                    .filter(|g| g.join("HEAD").exists())
                {
                    Some(g) => g,
                    None => {
                        let m = crate::submodules::module_dir(repo, &name);
                        if !m.join("HEAD").exists() {
                            continue;
                        }
                        m
                    }
                };
                let own = match opts.cli {
                    Some(m) => Some(m),
                    None => {
                        configured_for(config, &name)?.or_else(|| sub.and_then(|s| s.fetch_recurse))
                    }
                };
                let mode = own.unwrap_or(fallback);
                // Without an entry in `.gitmodules` and without any
                // setting (on demand only by default), a submodule is
                // only found in the fetched history (and shown "at
                // commit"); `fetch.recurseSubmodules=on-demand` fetches
                // it from here.
                if sub.is_none() && own.is_none() && default_mode {
                    seen.remove(&name);
                    continue;
                }
                let wanted = changed
                    .iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, c)| c.ids.clone())
                    .unwrap_or_default();
                tasks.push(Task {
                    shown: format!("{}{}", opts.prefix, String::from_utf8_lossy(&path)),
                    path: String::from_utf8_lossy(&path).into_owned(),
                    git_dir,
                    at_commit: None,
                    mode,
                    wanted,
                });
            }
        }
    }
    // Submodules only found in the fetched history.
    for (name, c) in &changed {
        if !seen.insert(name.clone()) {
            continue;
        }
        if !ferabido_submodule::is_active(config, name, &c.path) {
            continue;
        }
        // In `$GIT_DIR/modules`, else a repository in the work tree.
        let git_dir = Some(crate::submodules::module_dir(repo, name))
            .filter(|g| g.join("HEAD").exists())
            .or_else(|| {
                let wt = repo.setup.work_tree.as_ref()?;
                let dir = crate::diff::collect::os_path(&repo.setup.cwd.join(wt), &c.path);
                ferabido_submodule::gitdir::git_dir_of(&dir).filter(|g| g.join("HEAD").exists())
            });
        let Some(git_dir) = git_dir else {
            continue;
        };
        let mode = match opts.cli {
            Some(m) => m,
            None => configured_for(config, name)?
                .or_else(|| c.gitmodules.as_ref().and_then(|s| s.fetch_recurse))
                .unwrap_or(fallback),
        };
        tasks.push(Task {
            shown: format!("{}{}", opts.prefix, String::from_utf8_lossy(&c.path)),
            path: String::from_utf8_lossy(&c.path).into_owned(),
            git_dir,
            at_commit: c.commit.map(|id| repo.abbrev(&id, repo.default_abbrev())),
            mode,
            wanted: c.ids.clone(),
        });
    }

    trace_parallel(jobs);
    let mut runnable = Vec::new();
    for t in tasks {
        let run = match t.mode {
            FetchRecurse::No => false,
            FetchRecurse::Yes => true,
            FetchRecurse::OnDemand => !t.wanted.is_empty() && missing(&t.git_dir, &t.wanted),
        };
        if run {
            runnable.push(t);
        }
    }
    let mut failed: Vec<String> = Vec::new();
    let results = run_all(&runnable, opts, jobs as usize);
    for (t, ok) in runnable.iter().zip(results) {
        let mut ok = ok;
        // Recorded commits outside the refspecs: fetched by id.
        if ok && !t.wanted.is_empty() && missing(&t.git_dir, &t.wanted) {
            ok = fetch_by_id(t, opts);
        }
        if !ok {
            failed.push(t.shown.clone());
        }
    }
    trace_parallel_done();
    if failed.is_empty() {
        return Ok(i32::from(broken));
    }
    let mut err = crate::argv::stderr();
    let _ = writeln!(err, "{}", msg::SUBMODULE_ERRORS);
    for f in &failed {
        let _ = writeln!(err, "\t{f}");
    }
    Ok(1)
}

/// Whether one of `ids` is not a commit reachable from a ref of the
/// repository `git_dir`.
fn missing(git_dir: &Path, ids: &[ObjectId]) -> bool {
    let mut args: Vec<String> = vec!["rev-list".into(), "-n".into(), "1".into()];
    args.extend(ids.iter().map(ObjectId::to_hex));
    args.extend(["--not".into(), "--all".into()]);
    let Some(mut cmd) = git_in(git_dir) else {
        return true;
    };
    cmd.raw_args(&args)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    match cmd.output() {
        Ok(out) => !out.status.success() || !out.stdout.is_empty(),
        Err(_) => true,
    }
}

/// This binary, to be run in the submodule's git directory.
fn git_in(git_dir: &Path) -> Option<Command> {
    let exe = ferabido_fs::spawn::self_exe().ok()?;
    let mut cmd = Command::new(exe);
    crate::submodules::prepare_env(&mut cmd);
    cmd.env_remove("GIT_PREFIX");
    cmd.current_dir(git_dir).env("GIT_DIR", ".");
    Some(cmd)
}

/// The command for a task's fetch. A submodule found only in history may
/// have lost its work tree (its `core.worktree` names a removed
/// directory), so its git directory stands in for one.
fn task_cmd(t: &Task) -> Option<Command> {
    let mut cmd = git_in(&t.git_dir)?;
    if t.at_commit.is_some() {
        cmd.env("GIT_WORK_TREE", ".");
    }
    Some(cmd)
}

fn fetch_args(t: &Task, opts: &Options) -> Vec<String> {
    let mut args: Vec<String> = vec!["fetch".into()];
    args.extend(opts.child_args.iter().cloned());
    if let Some(m) = opts.cli {
        args.push(format!("--recurse-submodules={}", mode_name(m)));
    }
    args.push("--recurse-submodules-default".into());
    args.push(mode_name(t.mode).into());
    args.push(format!("--submodule-prefix={}/", t.shown));
    args
}

fn header(t: &Task) -> String {
    msg::fetching_submodule(&t.shown, t.at_commit.as_deref())
}

/// Runs the fetch of every task, at most `jobs` at a time; whether each
/// succeeded. Output appears in task order: directly when one at a time,
/// collected per task otherwise.
fn run_all(tasks: &[Task], opts: &Options, jobs: usize) -> Vec<bool> {
    if jobs <= 1 || tasks.len() <= 1 {
        return tasks
            .iter()
            .map(|t| {
                if !opts.quiet {
                    eprintln!("{}", header(t));
                }
                let Some(mut cmd) = task_cmd(t) else {
                    return false;
                };
                cmd.raw_args(fetch_args(t, opts)).stdin(Stdio::null());
                // The submodule's standard output goes to standard error.
                cmd.stdout(Stdio::from(std::io::stderr()));
                cmd.status().is_ok_and(|s| s.success())
            })
            .collect();
    }
    let mut results = vec![false; tasks.len()];
    let mut outputs: Vec<Option<Vec<u8>>> = vec![None; tasks.len()];
    let mut next_print = 0;
    let mut running: Vec<(usize, Child, std::thread::JoinHandle<Vec<u8>>)> = Vec::new();
    let mut next = 0;
    while next < tasks.len() || !running.is_empty() {
        while running.len() < jobs && next < tasks.len() {
            let t = &tasks[next];
            let spawned = task_cmd(t).and_then(|mut cmd| {
                let (reader, writer) = std::io::pipe().ok()?;
                let w2 = writer.try_clone().ok()?;
                cmd.raw_args(fetch_args(t, opts))
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(writer))
                    .stderr(Stdio::from(w2));
                let child = cmd.spawn().ok()?;
                drop(cmd);
                let reader_thread = std::thread::spawn(move || {
                    let mut r = reader;
                    let mut buf = Vec::new();
                    let _ = r.read_to_end(&mut buf);
                    buf
                });
                Some((child, reader_thread))
            });
            match spawned {
                Some((child, th)) => running.push((next, child, th)),
                None => outputs[next] = Some(Vec::new()),
            }
            next += 1;
        }
        // Wait for the oldest one (output is kept in order anyway).
        if let Some((i, mut child, th)) = (!running.is_empty()).then(|| running.remove(0)) {
            results[i] = child.wait().is_ok_and(|s| s.success());
            outputs[i] = Some(th.join().unwrap_or_default());
        }
        while next_print < tasks.len() {
            let Some(out) = outputs[next_print].take() else {
                break;
            };
            let mut err = crate::argv::stderr();
            if !opts.quiet {
                let _ = writeln!(err, "{}", header(&tasks[next_print]));
            }
            let _ = err.write_all(&out);
            next_print += 1;
        }
    }
    results
}

/// `fetch <remote> <id>...` for recorded commits the regular fetch did not
/// bring; the remote is the submodule's default remote
/// (`submodule--helper get-default-remote`).
fn fetch_by_id(t: &Task, opts: &Options) -> bool {
    let Ok(exe) = ferabido_fs::spawn::self_exe() else {
        return false;
    };
    let remote = Command::new(&exe)
        .raw_args(["submodule--helper", "get-default-remote", &t.path])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "origin".to_owned());
    let Some(mut cmd) = task_cmd(t) else {
        return false;
    };
    let mut args = fetch_args(t, opts);
    args.push(remote);
    args.extend(t.wanted.iter().map(ObjectId::to_hex));
    cmd.raw_args(args).stdin(Stdio::null());
    cmd.stdout(Stdio::from(std::io::stderr()));
    cmd.status().is_ok_and(|s| s.success())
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
        ferabido_trace::TRACE
            .write_line(ferabido_trace::Location::caller(), msg::TRACE_PARALLEL_DONE);
    }
}
