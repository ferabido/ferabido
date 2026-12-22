// SPDX-License-Identifier: MIT
//! The repository handle: [`Repo`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use ferabido_config::{CommandLine, ConfigSet, Environment, LoadOptions, sources};
use ferabido_hash::{HashKind, ObjectId, Prefix};
use ferabido_object::{Object, ObjectKind};
use ferabido_odb::{LooseOptions, LooseStore, ObjectDatabase, ObjectDirs, ObjectStore};
use ferabido_repo::Setup;

use crate::error::{Diagnostic, Error, ErrorKind};
use crate::options::{HookContext, OpenOptions};
use crate::refs::Refs;
use crate::revision::History;
use crate::store::{Location, ObjectDir, PackStore, pack_set};

/// Shortest abbreviation git prints.
pub const MIN_ABBREV: usize = 4;

/// The namespace of replace refs when `GIT_REPLACE_REF_BASE` does not
/// name another.
pub const DEFAULT_REPLACE_REF_BASE: &str = "refs/replace/";

/// An opened repository: where it is ([`Setup`]), its configuration, its
/// objects (loose, packed, alternates; read through replace refs unless
/// switched off) and its references.
///
/// Opening does not change the current directory, does not print and
/// installs nothing process-wide; what git would print while opening is
/// kept for [`Repo::take_diagnostics`].
///
/// The fields are public while the commands of `ferabido-cli` move into this
/// crate (ADR 0005, step 2); they become accessors once they have.
pub struct Repo {
    /// Where the repository is. Relative paths in it are relative to
    /// [`Setup::cwd`] (see [`crate::setup::make_absolute`]).
    pub setup: Setup,
    /// The configuration (system, global, local, worktree, overrides),
    /// read once when the repository was opened.
    pub config: ConfigSet,
    /// The object format.
    pub hash: HashKind,
    /// ferabido's own modes (`ferabido.correctness`, `ferabido.performance`),
    /// resolved once from the options, the environment and the
    /// configuration when the repository was opened.
    pub modes: ferabido_config::Modes,
    /// Invalid values met while [`Repo::modes`] was resolved (see
    /// [`Repo::take_mode_warnings`]).
    mode_warnings: Vec<String>,
    /// The object database (shared: the facade hands it to readers
    /// that outlive a call).
    pub odb: Arc<ObjectDatabase>,
    dirs: Vec<ObjectDir>,
    /// `GIT_OBJECT_DIRECTORY` and `GIT_ALTERNATE_OBJECT_DIRECTORIES` of
    /// the environment the repository was opened with.
    object_dir_env: ObjectDirs,
    /// The references.
    pub refs: Refs,
    /// What hooks inherit from the caller (#76).
    pub hook_context: HookContext,
    /// The environment of the programs started for this repository
    /// (hooks, filters, merge drivers, textconv, signing and transport
    /// programs): [`Environment::child_env`] of the environment it was
    /// opened with. The process environment, unchanged, for the command
    /// line.
    pub child_env: ferabido_config::ChildEnv,
    /// `GIT_INDEX_FILE` of the environment the repository was opened with.
    index_file: Option<PathBuf>,
    /// The graft file (`GIT_GRAFT_FILE` of the environment or
    /// `<common dir>/info/grafts`).
    graft_file: PathBuf,
    /// `GIT_COMMIT_GRAPH_PARANOIA` of the environment.
    graph_paranoia: bool,
    /// Shallow commits, grafts and the commit-graph, on first use.
    history: OnceLock<History>,
    diagnostics: Vec<Diagnostic>,
    /// What [`Repo::replacements`] lends when replacing is off (an empty
    /// map does not allocate).
    no_replacements: HashMap<ObjectId, ObjectId>,
    /// `core.sharedRepository` of this repository, read from
    /// [`Repo::config`] on first use ([`Repo::shared`]).
    shared: OnceLock<ferabido_fs::SharedRepository>,
}

// One handle may serve several threads (ADR 0005, "Threads").
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Repo>();
};

/// Load the configuration (system, global, local and worktree of the
/// repository of `setup` if given, then `overrides`), reading the
/// environment `env` only.
///
/// # Errors
/// A file that cannot be read or parsed, a bad include or override.
pub fn load_config(
    env: &dyn Environment,
    overrides: &CommandLine,
    setup: Option<&Setup>,
) -> Result<ConfigSet, ferabido_config::Error> {
    let opts = LoadOptions {
        env,
        repo: None,
        includes: true,
    };
    let repo_cfg = setup.map(|s| sources::RepoConfig {
        common_dir: s.common_dir.clone(),
        git_dir: s.git_dir.clone(),
        worktree_config: None,
    });
    let mut set = ConfigSet::new();
    sources::load_standard(
        opts,
        repo_cfg.as_ref(),
        overrides,
        sources::ScopeFilter::default(),
        &mut set,
    )?;
    Ok(set)
}

/// The value of the variable `name` in `env` when it is set and not
/// empty.
fn non_empty(env: &dyn Environment, name: &str) -> Option<std::ffi::OsString> {
    env.var(name).filter(|v| !v.is_empty())
}

/// The replace refs of the repository of `setup` below `base` as
/// `original -> replacement` (refs whose name is not an object id are
/// ignored).
pub fn load_replace_refs(setup: &Setup, base: &str) -> HashMap<ObjectId, ObjectId> {
    let hash = setup.format.object_format;
    let mut map = HashMap::new();
    for (name, target) in Refs::new(setup).list(base) {
        let hex = &name[base.len().min(name.len())..];
        if let Ok(from) = ObjectId::from_hex(hash, hex.as_bytes()) {
            map.insert(from, target);
        }
    }
    map
}

impl Repo {
    /// The `core.sharedRepository` setting of this repository: how the
    /// files and directories created inside its git directory get their
    /// permissions. Read from the configuration once, on first use; a bad
    /// value counts as `umask` here (the configuration reader reports it).
    /// Pass it to everything that creates a lock file, a temporary file or
    /// a directory in the git directory.
    pub fn shared(&self) -> ferabido_fs::SharedRepository {
        *self
            .shared
            .get_or_init(|| crate::ref_update::shared_repository(&self.config))
    }

    /// Open the repository of `setup` (from [`crate::setup::discover`]):
    /// read its configuration and open its object database and
    /// references.
    ///
    /// Warnings about the configuration and problems with packs and
    /// alternates that git reports while it goes on are kept for
    /// [`Repo::take_diagnostics`].
    ///
    /// # Errors
    /// The configuration cannot be read ([`crate::ErrorKind::Config`]), an
    /// invalid object setting (`core.looseCompression`, ...), a
    /// multi-pack index git refuses ([`crate::ErrorKind::Fatal`]); the
    /// diagnostics up to the failure are on the error.
    ///
    /// # Example
    /// ```no_run
    /// use ferabido_config::{CommandLine, MapEnv};
    /// use ferabido_porcelain::setup::{Discovery, discover, make_absolute};
    /// use ferabido_porcelain::{OpenOptions, Repo};
    /// use ferabido_repo::SetupOptions;
    ///
    /// let env = MapEnv::default();
    /// let found = discover(
    ///     &SetupOptions::from_env(&env, "/path/to/checkout".into()),
    ///     &env,
    ///     CommandLine::default(),
    ///     true,
    /// )?;
    /// let Discovery::Found(mut setup) = found else { unreachable!() };
    /// make_absolute(&mut setup);
    /// let mut repo = Repo::open(setup, &OpenOptions::new(&env))?;
    /// for d in repo.take_diagnostics() {
    ///     eprintln!("{d}");
    /// }
    /// let head = repo.refs.resolve("HEAD");
    /// # let _ = head;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn open(setup: Setup, options: &OpenOptions<'_>) -> Result<Repo, Error> {
        let config = load_config(options.env, &options.overrides, Some(&setup))?;
        Repo::open_with_config(setup, config, options)
    }

    /// [`Repo::open`] with the configuration `config` the caller loaded
    /// (for example with facts about the repository for
    /// `includeIf "gitdir:"`); the overrides of `options` are not applied
    /// again.
    ///
    /// # Errors
    /// As [`Repo::open`], except for reading the configuration.
    pub fn open_with_config(
        setup: Setup,
        config: ConfigSet,
        options: &OpenOptions<'_>,
    ) -> Result<Repo, Error> {
        let env = options.env;
        let hash = setup.format.object_format;
        let mut diagnostics = Vec::new();
        let mut warnings = Vec::new();
        let loose_opts = LooseOptions::from_config(&config, &mut warnings)
            .map_err(|e| Error::new(ErrorKind::ConfigValue(e.to_string())))?;
        diagnostics.extend(
            warnings
                .into_iter()
                .map(|w| Diagnostic::warning(w.to_string())),
        );
        // `GIT_OBJECT_DIRECTORY` and `GIT_ALTERNATE_OBJECT_DIRECTORIES`
        // of the environment the repository is opened with.
        let object_dirs = if let Some(dirs) = &options.object_dirs {
            dirs.clone()
        } else if options.repository_variables {
            ObjectDirs::from_env(env)
        } else {
            ObjectDirs::default()
        };
        let objects = object_dirs.objects_dir(&setup.common_dir);
        let mut mode_warnings = Vec::new();
        let modes =
            ferabido_config::Modes::resolve(&config, env, options.modes, &mut mode_warnings);
        let reused = options.shared.as_ref().and_then(|s| s.get(&objects, hash));
        let (odb, dirs) = if let Some((odb, dirs)) = reused {
            (odb, dirs)
        } else {
            let mut odb = ObjectDatabase::open(&objects, hash, loose_opts.clone());
            odb.set_large_object_options(
                ferabido_odb::LargeObjectOptions::from_config(&config).map_err(|e| {
                    Error::new(ErrorKind::ConfigValue(e.to_string()))
                        .with_diagnostics(diagnostics.clone())
                })?,
            );
            let mut dirs = Vec::new();
            let use_midx = config
                .bool("core.multiPackIndex")
                .ok()
                .flatten()
                .unwrap_or(true);
            let cache_limit = config
                .int("core.deltaBaseCacheLimit")
                .ok()
                .flatten()
                .map_or(ferabido_pack::DEFAULT_DELTA_BASE_CACHE_LIMIT, |l| {
                    usize::try_from(l).unwrap_or(0)
                });
            let open_set = |pack_dir: PathBuf,
                            diagnostics: &mut Vec<Diagnostic>|
             -> Result<Arc<ferabido_pack::PackSet>, Error> {
                if let Some(set) = options.reuse_packs.and_then(|r| r(&pack_dir)) {
                    return Ok(set);
                }
                pack_set(pack_dir, hash, use_midx, diagnostics).map(Arc::new)
            };
            let main = open_set(objects.join("pack"), &mut diagnostics);
            let main_packs = Arc::new(PackStore::with_cache_limit(
                main.map_err(|e| e.with_diagnostics(diagnostics.clone()))?,
                cache_limit,
            ));
            odb.push_store(main_packs.clone());
            dirs.push(ObjectDir {
                loose: Arc::new(LooseStore::new(&objects, hash, loose_opts.clone())),
                packs: main_packs,
            });
            let alternates =
                ferabido_odb::resolve_alternates_reporting(&objects, &object_dirs, &mut |e| {
                    diagnostics.push(Diagnostic::error(e.to_string()));
                });
            for dir in alternates {
                let loose = Arc::new(LooseStore::new(&dir, hash, loose_opts.clone()));
                let set = open_set(dir.join("pack"), &mut diagnostics);
                let packs = Arc::new(PackStore::with_cache_limit(
                    set.map_err(|e| e.with_diagnostics(diagnostics.clone()))?,
                    cache_limit,
                ));
                odb.push_store(loose.clone());
                odb.push_store(packs.clone());
                dirs.push(ObjectDir { loose, packs });
            }
            if options.replace_refs {
                let enabled = env.var("GIT_NO_REPLACE_OBJECTS").is_none()
                    && config.bool("core.useReplaceRefs").ok().flatten() != Some(false);
                if enabled {
                    let base = non_empty(env, "GIT_REPLACE_REF_BASE")
                        .and_then(|v| v.into_string().ok())
                        .unwrap_or_else(|| DEFAULT_REPLACE_REF_BASE.to_owned());
                    let setup = setup.clone();
                    // The refs are read when the first object is.
                    odb.set_replacements(move || load_replace_refs(&setup, &base));
                } else {
                    odb.clear_replacements();
                }
            }
            // Pack generation (upload-pack, bundles) reuses deltas and
            // bitmaps of these packs.
            odb.set_pack_sets(
                dirs[0].packs.set.clone(),
                dirs[1..].iter().map(|d| d.packs.set.clone()),
                cache_limit,
            );
            let odb = Arc::new(odb);
            if let Some(shared) = &options.shared {
                shared.put(&objects, hash, odb.clone(), dirs.clone());
            }
            (odb, dirs)
        };
        let refs = Refs::new(&setup);
        Ok(Repo {
            index_file: options.index_file.clone().or_else(|| {
                // An empty name is a name: the index does not exist.
                env.var("GIT_INDEX_FILE")
                    .filter(|_| options.repository_variables)
                    .map(PathBuf::from)
            }),
            graft_file: if options.repository_variables {
                crate::grafts::file(&setup.common_dir, env)
            } else {
                setup.common_dir.join("info").join("grafts")
            },
            graph_paranoia: crate::commit_graph::paranoid(env),
            history: OnceLock::new(),
            no_replacements: HashMap::new(),
            shared: OnceLock::new(),
            setup,
            config,
            hash,
            modes,
            mode_warnings,
            odb,
            dirs,
            object_dir_env: object_dirs,
            refs,
            hook_context: options.hook_context.clone(),
            child_env: env.child_env(),
            diagnostics,
        })
    }

    /// The messages git would have printed while the repository was
    /// opened (and since), oldest first; the list is empty afterwards.
    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.diagnostics)
    }

    /// The warnings about invalid `ferabido.correctness`/`ferabido.performance`
    /// values (and their environment variables) met when the repository
    /// was opened, without the `warning: ` prefix; the list is empty
    /// afterwards. Not part of [`Repo::take_diagnostics`]: the command
    /// line reports them once per process, the library with its
    /// diagnostics.
    pub fn take_mode_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.mode_warnings)
    }

    /// The packs of the repository's own object directory.
    pub fn local_packs(&self) -> &Arc<ferabido_pack::PackSet> {
        &self.dirs[0].packs.set
    }

    /// The replacement of `oid` (following chains), or `oid` itself.
    ///
    /// # Errors
    /// A chain of replace refs that is too long or loops.
    pub fn try_replaced(&self, oid: &ObjectId) -> Result<ObjectId, ferabido_odb::Error> {
        self.odb.replaced(oid)
    }

    /// Replace refs as `original -> replacement` (empty when replacing is
    /// disabled).
    pub fn replacements(&mut self) -> &HashMap<ObjectId, ObjectId> {
        match self.odb.replacements() {
            Some(m) => m,
            None => &self.no_replacements,
        }
    }

    /// Stop following replace refs (commands that check or transfer the
    /// stored objects). Call before the object database is shared
    /// ([`Repo::odb_mut`]).
    pub fn no_replace(&mut self) {
        if let Some(odb) = self.odb_mut() {
            odb.clear_replacements();
        }
    }

    /// The object database to change its settings; `None` once it has
    /// been shared (a clone of [`Repo::odb`] is alive).
    pub fn odb_mut(&mut self) -> Option<&mut ObjectDatabase> {
        Arc::get_mut(&mut self.odb)
    }

    /// The pack sets of the repository's object directories (the main
    /// one first), for a database over the same directories to share
    /// ([`ferabido_odb::ObjectDatabase::open_with_packs_reusing`]).
    pub fn pack_sets(&self) -> Vec<Arc<ferabido_pack::PackSet>> {
        self.dirs.iter().map(|d| d.packs.set.clone()).collect()
    }

    /// The objects directories, the repository's own first, then the
    /// alternates.
    pub fn object_dirs(&self) -> Vec<PathBuf> {
        self.dirs
            .iter()
            .map(|d| d.loose.objects_dir().to_path_buf())
            .collect()
    }

    /// `GIT_OBJECT_DIRECTORY` and `GIT_ALTERNATE_OBJECT_DIRECTORIES` of
    /// the environment the repository was opened with (to resolve the
    /// alternates of another object directory).
    pub fn object_dirs_env(&self) -> &ObjectDirs {
        &self.object_dir_env
    }

    /// [`Repo::history`] if it has been used.
    pub fn loaded_history(&self) -> Option<&History> {
        self.history.get()
    }

    /// The commit-graph file as the merge machinery reads it
    /// ([`ferabido_merge::ObjectCommits::graph`]), or `None` when the
    /// history does not use one (see [`Repo::history`]).
    pub fn merge_graph(&self) -> Option<ferabido_merge::GraphFn<'_>> {
        let history = self.history();
        history.commit_graph().is_some().then(|| {
            Box::new(move |id: &ObjectId| {
                let c = history.graph_commit(self.odb(), id).ok().flatten()?;
                Some(ferabido_merge::GraphEntry {
                    info: ferabido_merge::CommitInfo {
                        tree: c.tree,
                        parents: c.parents,
                        time: c.time,
                    },
                    generation: c.generation,
                })
            }) as ferabido_merge::GraphFn<'_>
        })
    }

    /// Shallow commits, the graft file and the commit-graph, as walks
    /// and the revision parser see the history (read on first use and
    /// kept for the life of the handle).
    ///
    /// The commit-graph is used when `core.commitGraph` allows it and
    /// nothing changes the history it describes: no replace refs in use,
    /// no graft file, not shallow. Problems with it are kept for
    /// [`History::take_diagnostics`].
    pub fn history(&self) -> &History {
        self.history.get_or_init(|| {
            let shallow_file = self.setup.common_dir.join("shallow");
            let shallow = crate::revision::read_shallow(&shallow_file, self.hash);
            let mut history = History::new(shallow);
            let packs = Arc::clone(self.local_packs());
            history.set_packed_count(Box::new(move || {
                packs
                    .packs()
                    .iter()
                    .map(|p| u64::from(p.index().len()))
                    .sum()
            }));
            history.set_grafts(crate::grafts::Lazy::new(self.graft_file.clone(), self.hash));
            if crate::commit_graph::enabled(&self.config)
                && !self.odb.has_replacements()
                && history.shallow().is_empty()
                && crate::commit_graph::history_unchanged(&self.graft_file, &shallow_file)
            {
                history.use_commit_graph(
                    self.object_dirs(),
                    crate::commit_graph::load_options(&self.config, self.hash),
                    self.graph_paranoia,
                );
            }
            history
        })
    }

    /// The alternate object directories in lookup order (without the
    /// repository's own).
    pub fn alternate_dirs(&self) -> Vec<PathBuf> {
        self.dirs[1..]
            .iter()
            .map(|d| d.loose.objects_dir().to_path_buf())
            .collect()
    }

    /// Whether a pack (local or of an alternate) holds `oid`.
    pub fn is_packed(&self, oid: &ObjectId) -> bool {
        self.dirs.iter().any(|d| d.packs.contains(oid))
    }

    /// Where the first copy of `oid` lives (loose before packed, local
    /// before alternates, as lookups go).
    pub fn locate(&self, oid: &ObjectId) -> Option<Location> {
        for d in &self.dirs {
            if d.loose.contains(oid) {
                return Some(Location::Loose(d.loose.path_of(oid)));
            }
            if let Some((p, off)) = d.packs.locate(oid) {
                return Some(Location::Packed(p, off));
            }
        }
        None
    }

    /// Whether a pack with a `.keep` file holds `oid`.
    pub fn in_kept_pack(&self, oid: &ObjectId) -> bool {
        self.dirs.iter().any(|d| {
            d.packs
                .set
                .packs()
                .iter()
                .any(|p| p.is_keep() && p.contains(oid))
        })
    }

    /// Bytes the copy of `oid` takes on disk.
    pub fn disk_size(&self, oid: &ObjectId) -> u64 {
        match self.locate(oid) {
            Some(Location::Loose(path)) => std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            Some(Location::Packed(p, off)) => p.entry_end(off).map(|e| e - off).unwrap_or(0),
            None => 0,
        }
    }

    /// The delta base of the stored copy of `oid` (null if not a delta).
    pub fn delta_base(&self, oid: &ObjectId) -> ObjectId {
        match self.locate(oid) {
            Some(Location::Packed(p, off)) => p.delta_base(off).ok().flatten(),
            _ => None,
        }
        .unwrap_or_else(|| self.hash.null())
    }

    /// Number of objects for the default abbreviation length: the packed
    /// ones, as git-config(1) says for `core.abbrev` (and git does: loose
    /// objects leave the length alone). Listing the loose object
    /// directories also cost every process that shows an id (#952).
    pub fn approximate_object_count(&self) -> usize {
        let mut n = 0usize;
        for d in &self.dirs {
            for p in d.packs.set.packs() {
                n += p.index().len() as usize;
            }
        }
        n
    }

    /// The object database (loose objects, packs, alternates).
    pub fn odb(&self) -> &ObjectDatabase {
        &self.odb
    }

    /// Delta base caches of `limit` bytes for the packs of every object
    /// directory from now on, as `core.deltaBaseCacheLimit` gives them
    /// when the repository is opened.
    pub fn set_delta_base_cache_limit(&self, limit: usize) {
        for d in &self.dirs {
            d.packs.set_cache_limit(limit);
        }
    }

    /// The type of an object, `None` if it is missing.
    pub fn object_kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        self.odb.header(id).ok().flatten().map(|h| h.kind)
    }

    /// Read and parse an object.
    pub fn read_object(&self, id: &ObjectId) -> Option<Object> {
        self.odb.read_object(id).ok().flatten()
    }

    /// The directory the caller started in relative to the top of the
    /// work tree, with a trailing `/`, or empty.
    pub fn prefix(&self) -> Vec<u8> {
        self.setup
            .prefix
            .as_ref()
            .map(|p| p.as_encoded_bytes().to_vec())
            .unwrap_or_default()
    }

    /// A path given relative to the directory the caller started in (or
    /// absolute) as a path relative to the top of the work tree: `.` and
    /// empty components dropped, `..` resolved, a trailing `/` kept.
    ///
    /// # Errors
    /// The path lies outside the work tree (or there is none and the path
    /// is absolute).
    // The unit error keeps the call sites of `ferabido-cli` as they are; it
    // becomes a typed error when the commands that use it move here.
    #[allow(clippy::result_unit_err)]
    pub fn prefix_path(&self, arg: &[u8]) -> Result<Vec<u8>, ()> {
        let mut full: Vec<u8> = Vec::new();
        // On Windows `\` separates directories as well and a drive letter
        // starts an absolute path (`C:/work/tree/file`).
        let typed: Vec<u8> = if cfg!(windows) {
            arg.iter()
                .map(|&b| if b == b'\\' { b'/' } else { b })
                .collect()
        } else {
            arg.to_vec()
        };
        let arg = typed.as_slice();
        if arg.first() == Some(&b'/') || ferabido_fs::path::drive_prefix_len(arg) == 2 {
            let top = self
                .setup
                .work_tree
                .as_ref()
                .map(|w| w.as_os_str().as_encoded_bytes().to_vec())
                .ok_or(())?;
            let top: Vec<u8> = if cfg!(windows) {
                top.iter()
                    .map(|&b| if b == b'\\' { b'/' } else { b })
                    .collect()
            } else {
                top
            };
            // A Windows path differs in case only at most: `c:/x` is `C:/x`.
            let same = arg.len() >= top.len()
                && if cfg!(windows) {
                    arg[..top.len()].eq_ignore_ascii_case(&top)
                } else {
                    arg[..top.len()] == top[..]
                };
            if !same {
                return Err(());
            }
            let rest = &arg[top.len()..];
            if !(rest.is_empty() || rest.starts_with(b"/")) {
                return Err(());
            }
            full.extend_from_slice(rest);
        } else {
            full.extend_from_slice(&self.prefix());
            full.extend_from_slice(arg);
        }
        let trailing = full.ends_with(b"/") && !full.is_empty();
        let mut parts: Vec<&[u8]> = Vec::new();
        for c in full.split(|&b| b == b'/') {
            match c {
                b"" | b"." => {}
                b".." => {
                    parts.pop().ok_or(())?;
                }
                c => parts.push(c),
            }
        }
        let mut out = parts.join(&b'/');
        if trailing && !out.is_empty() {
            out.push(b'/');
        }
        Ok(out)
    }

    /// The index file: `GIT_INDEX_FILE` of the environment the repository
    /// was opened with, else `<git-dir>/index`.
    pub fn index_path(&self) -> PathBuf {
        match &self.index_file {
            Some(p) => p.clone(),
            None => ferabido_fs::path::join(&self.setup.git_dir, "index"),
        }
    }

    /// `core.ignoreCase`: the work tree's file system folds case, so paths
    /// that differ only in case name the same file (git-config(1)).
    pub fn ignore_case(&self) -> bool {
        self.config
            .bool("core.ignorecase")
            .ok()
            .flatten()
            .unwrap_or(false)
    }

    /// `core.quotePath` (default true).
    pub fn quote_path(&self) -> bool {
        self.config
            .bool("core.quotepath")
            .ok()
            .flatten()
            .unwrap_or(true)
    }

    /// `id` abbreviated to at least `len` digits (full when `len` is 0 or
    /// at least the full length), unique among all objects.
    pub fn abbrev(&self, id: &ObjectId, len: usize) -> String {
        unique_abbrev(self.odb(), id, len)
    }
}

/// `id` abbreviated to at least `len` digits (full when `len` is 0 or
/// at least the full length), unique among the objects of `odb`.
pub fn unique_abbrev(odb: &ObjectDatabase, id: &ObjectId, len: usize) -> String {
    let hex = id.to_hex();
    if len == 0 || len >= hex.len() {
        return hex;
    }
    let mut len = len.max(MIN_ABBREV);
    while len < hex.len() {
        let Ok(prefix) = Prefix::new(*id, len) else {
            break;
        };
        let mut other = false;
        for store in odb.stores() {
            let _ = store.for_each_prefix_match_quick(&prefix, &mut |o| other |= o != *id);
            if other {
                break;
            }
        }
        if !other {
            break;
        }
        len += 1;
    }
    hex[..len].to_string()
}

/// The default abbreviation length: `core.abbrev`, else derived from the
/// number of objects (`count`, asked only then; at least 7).
pub fn default_abbrev(
    config: &ferabido_config::ConfigSet,
    hash: HashKind,
    count: impl FnOnce() -> usize,
) -> usize {
    let hex_len = hash.hex_len();
    if let Ok(Some(v)) = config.string("core.abbrev") {
        let v = v.to_string();
        if v.eq_ignore_ascii_case("no") {
            return hex_len;
        }
        if let Ok(n) = v.parse::<usize>() {
            return n.clamp(MIN_ABBREV, hex_len);
        }
    }
    let count = count().max(1) as u64;
    let bits = 64 - count.leading_zeros() as usize;
    bits.div_ceil(2).max(7).min(hex_len)
}
