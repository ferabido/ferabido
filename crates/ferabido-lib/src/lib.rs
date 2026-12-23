// SPDX-License-Identifier: MIT
//! ferabido as a library: open git repositories and ask them questions from
//! your own Rust program, without starting `git`.
//!
//! ferabido is a clean-room reimplementation of git in Rust. This crate is its
//! documented, versioned entry point for other programs: forges and CI
//! servers that serve many repositories from one process, editors that
//! show the status of a work tree on a background thread, build and
//! release tools that need "which commit is this" without parsing the
//! output of a command. It is a small facade over the internal `ferabido-*`
//! crates, which stay free to change.
//!
//! Package `ferabido-lib`, imported as `ferabido`; project website: <https://ferabido.org>.
//!
//! # Quick start
//!
//! ```no_run
//! use ferabido::{LogOptions, Repository, StatusOptions};
//!
//! fn main() -> ferabido::Result<()> {
//!     // The top of a work tree, its `.git` directory or a bare repository.
//!     let repo = Repository::open("/path/to/checkout")?;
//!
//!     // Where are we?
//!     let head = repo.head()?;
//!     match (head.shorthand(), head.id()) {
//!         (Some(branch), _) => println!("on branch {branch}"),
//!         (None, Some(id)) => println!("HEAD detached at {id:.7}"),
//!         (None, None) => {}
//!     }
//!
//!     // What has changed? (`git status --short`)
//!     for entry in repo.status(StatusOptions::new())?.entries {
//!         let [x, y] = entry.code();
//!         println!("{}{} {}", x as char, y as char, entry.path);
//!     }
//!
//!     // What happened lately? (`git log --oneline -5`)
//!     for commit in repo.log(LogOptions::new().max_count(5))? {
//!         let commit = commit?;
//!         println!("{:.7} {}", commit.id, commit.summary());
//!     }
//!
//!     // Any revision expression of gitrevisions(7).
//!     let tree = repo.rev_parse("HEAD~1^{tree}")?;
//!     println!("tree of HEAD~1: {tree}");
//!     Ok(())
//! }
//! ```
//!
//! More complete programs are in the `examples/` directory of this crate
//! (`cargo run -p ferabido-lib --example status -- <dir>`).
//!
//! # The API at a glance
//!
//! | Area | API |
//! |---|---|
//! | Open a repository | [`Repository::open`], [`Repository::discover`], [`OpenOptions`] ([`OpenOptions::new`], [`OpenOptions::isolated`], [`OpenOptions::environment`], [`OpenOptions::env_var`], [`OpenOptions::env_remove`], [`OpenOptions::config_override`], [`OpenOptions::ceiling_dir`], [`OpenOptions::index_file`], [`OpenOptions::object_dir`], [`OpenOptions::alternate`], [`OpenOptions::namespace`], [`OpenOptions::work_tree`], [`OpenOptions::reftable_auto_compaction`], [`OpenOptions::open`], [`OpenOptions::discover`]); [`Environment`] ([`SystemEnv`], [`MapEnv`]) |
//! | Facts | [`Repository::git_dir`], [`Repository::common_dir`], [`Repository::work_dir`], [`Repository::is_bare`], [`Repository::object_format`] ([`HashKind`]), [`Repository::namespace`], [`Repository::namespace_prefix`], [`Repository::index_path`] |
//! | Create a repository | [`Repository::init`] with [`InitOptions`] ([`RefFormat`]); [`Repository::clone`] with [`CloneOptions`] |
//! | Configuration | [`Repository::config`] ([`Config`], [`ConfigEntry`]), [`Repository::config_mut`] ([`ConfigEditor`], [`ConfigScope`]) |
//! | Objects | [`Repository::find_object`], [`Repository::find_commit`], [`Repository::find_tree`], [`Repository::find_blob`], [`Repository::find_tag`], [`Repository::blob_reader`], [`Repository::exists`], [`Repository::write_blob`], [`Repository::write_blob_from`] ([`ObjectId`], [`Object`], [`ObjectKind`], [`Tree`], [`TreeEntries`], [`TreeEntry`], [`EntryMode`], [`Blob`], [`BlobReader`], [`Tag`]) |
//! | `HEAD` and references | [`Repository::head`] ([`Head`]), [`Repository::find_reference`], [`Repository::references`] ([`References`] of [`Reference`], [`Target`]); names are bytes ([`BStr`], [`BString`]) |
//! | References as text | [`Repository::for_each_ref`] with [`RefFilterOptions`] ([`RefQuoting`]) giving [`FormattedRefs`] of [`FormattedRef`], [`Repository::format_reference`] |
//! | Revisions | [`Repository::rev_parse`] |
//! | History | [`Repository::log`] with [`LogOptions`] ([`Order`], [`PatternSyntax`]; paths, `--grep`/`--author`, mailmap; changed-path Bloom filters); an iterator ([`Log`]) of [`Commit`] ([`Signature`], [`Time`]) |
//! | Counting commits | [`Repository::count_commits`] ([`CommitRange`]; like `git rev-list --count`, with paths, bitmaps and generation numbers), [`Repository::ahead_behind`], [`Repository::ahead_behind_many`] ([`Divergence`]; like `rev-list --left-right --count`, one shared walk for many tips) |
//! | Last commit per entry | [`Repository::last_commits`] with [`LastCommitOptions`]: a [`LastCommits`] of [`LastCommitEntry`] (one walk for a whole directory; Bloom filters, time budget) |
//! | Commits as text | [`Repository::commit_format`] ([`CommitFormat`]), [`Repository::format_commit`] |
//! | Merge bases, describe, blame | [`Repository::merge_base`], [`Repository::merge_bases`], [`Repository::is_ancestor`], [`Repository::describe`] ([`DescribeOptions`], [`Description`]), [`Repository::blame`] ([`BlameOptions`], [`Blame`], [`BlameHunk`], [`BlameLine`]) |
//! | Naming and summarising history | [`Repository::name_rev`], [`Repository::name_revs`] ([`NameRevOptions`]), [`Repository::shortlog`] ([`ShortlogOptions`], [`ShortlogGroup`], [`ShortlogEntry`]) |
//! | Notes | [`Repository::notes_ref`], [`Repository::notes`], [`Repository::note`], [`Repository::note_in`], [`Repository::add_note`], [`Repository::copy_note`], [`Repository::remove_note`] ([`Note`], [`NoteOptions`]) |
//! | Reflogs | [`Repository::reflog`] ([`Reflog`], [`ReflogEntry`]), [`Repository::expire_reflogs`] ([`ReflogExpireOptions`], [`ReflogExpireReport`]), [`Repository::delete_reflog_entry`] |
//! | Signatures | [`Repository::verify_commit`], [`Repository::verify_tag`] ([`SignatureCheck`], [`SignatureStatus`], [`TrustLevel`]); [`Repository::commit_signature`], [`Repository::tag_signature`] ([`SignedPayload`], [`SignatureFormat`]): the signature and the signed bytes, no program run |
//! | Status | [`Repository::status`] with [`StatusOptions`] ([`UntrackedFiles`], [`IgnoreSubmodules`], [`Renames`]); a [`Status`] of [`StatusEntry`] ([`State`], [`Change`], [`Conflict`], [`RenameSource`]), branch and upstream ([`BranchStatus`], [`UpstreamStatus`], [`AheadBehind`]), operation in progress ([`InProgress`], [`RebaseInProgress`]), submodules ([`SubmoduleStatus`]); [`Repository::refresh_index`] |
//! | Work tree content | [`Repository::attributes`], [`Repository::attribute_checker`] ([`AttributeChecker`], [`AttributeSource`], [`AttrState`], [`AttrValue`]), [`Repository::convert_to_git`], [`Repository::convert_to_worktree`], [`Repository::content_converter`] ([`ContentConverter`]) |
//! | Diff | [`Repository::diff`] with [`DiffOptions`] ([`DiffAlgorithm`], [`WordDiff`], [`ColorMoved`], [`ColorMovedWs`], [`StatOptions`], [`DirstatOptions`]): a [`Diff`] of [`DiffEntry`] ([`DiffStatus`]); patches ([`Patch`], [`Hunks`], [`Hunk`], [`HunkLines`], [`DiffLine`], [`LineOrigin`]), stat and numstat ([`DiffStats`], [`FileStats`]), raw, name-status, dirstat, colours and moved lines, combined diffs of conflicts, diff drivers, textconv and external diff programs |
//! | Search | [`Repository::grep`] with [`GrepOptions`] ([`GrepSource`], [`PatternSyntax`]), [`Repository::grep_open_files`]; an iterator ([`GrepMatches`]) of [`GrepFile`] ([`GrepLines`], [`GrepLine`]) |
//! | Archives | [`Repository::archive`] ([`ArchiveOptions`], [`ArchiveFormat`], [`ArchiveSummary`]): tar, tar.gz and zip of a commit, tag or tree to any `Write`; prefix, pathspecs, `export-ignore`, `export-subst`, `tar.umask`, in-process content filter ([`ArchiveFilter`]), cancel; the bytes of `ferabido archive` |
//! | Trees and commits without an index | [`Repository::tree_editor`] ([`TreeEditor`], [`TreeEdit`], [`TreePathProblem`], [`TreeConflict`]), [`Repository::commit_tree`] ([`NewCommit`]); bare repositories, SHA-1 and SHA-256 |
//! | Cherry-pick and rebase without a work tree | [`Repository::cherry_pick_tree`] ([`PickTreeOptions`], [`PickTree`]), [`Repository::replay`] ([`ReplayOptions`], [`ReplaySigner`], [`ReplayOutcome`], [`Replayed`], [`ReplayConflict`]); in-memory three-way picks with git's merge labels, no index, no work tree, no reference |
//! | Index and commit | [`Repository::index`] ([`Index`], [`IndexEntries`], [`IndexEntry`]), [`Repository::index_editor`] ([`IndexEditor`]), [`Repository::add`] ([`AddOptions`], [`AddOutcome`]), [`Repository::remove`] ([`RemoveOptions`]), [`Repository::rename`] ([`MoveOptions`]), [`Repository::reset`], [`Repository::reset_with`] ([`ResetMode`], [`ResetOptions`]), [`Repository::restore`] ([`RestoreOptions`]), [`Repository::commit`] with [`CommitOptions`] ([`MessageCleanup`], [`CommitSigner`]; amend, signing, hooks, rerere, automatic maintenance, notes rewrite) |
//! | Sparse checkout | [`Repository::sparse_checkout_set`], [`Repository::sparse_checkout_add`], [`Repository::sparse_checkout_reapply`], [`Repository::sparse_checkout_disable`], [`Repository::sparse_checkout_disable_with`], [`Repository::sparse_checkout_list`] ([`SparseCheckoutOptions`], [`SparsePatterns`]) |
//! | Stash | [`Repository::stash_push`] ([`StashOptions`], [`StashHunk`], [`StashOutcome`]), [`Repository::stash_create`], [`Repository::stash_store`], [`Repository::stash_store_with`], [`Repository::stashes`] ([`Stash`]), [`Repository::stash_apply`], [`Repository::stash_pop`] ([`StashApplyOptions`]), [`Repository::stash_drop`], [`Repository::stash_drop_with`], [`Repository::stash_show`] ([`StashShow`]), [`Repository::stash_show_settings`] ([`StashShowSettings`]), [`Repository::write_stash_show`], [`Repository::stash_branch`], [`Repository::stash_branch_with`], [`Repository::stash_clear`], [`Repository::stash_clear_with`] |
//! | Branches and tags | [`Repository::branches`] ([`BranchFilter`], [`Branches`], [`Branch`], [`BranchKind`]), [`Repository::create_branch`], [`Repository::create_branch_with`] ([`BranchOptions`], [`Tracking`], [`BranchCreated`]), [`Repository::delete_branch`], [`Repository::delete_branch_with`] ([`DeleteBranchOptions`]), [`Repository::rename_branch`], [`Repository::rename_branch_with`] ([`RenameBranchOptions`]), [`Repository::set_upstream`], [`Repository::set_upstream_bytes`], [`Repository::tags`] ([`Tags`], [`TagReference`]), [`Repository::create_tag`] ([`TagOptions`], [`TagSigner`]), [`Repository::delete_tag`], [`Repository::delete_tag_with`] ([`DeleteTagOptions`]) |
//! | Switch, worktrees, transactions | [`Repository::switch`] ([`SwitchOptions`], [`SwitchOutcome`]), [`Repository::worktrees`] ([`Worktree`]), [`Repository::add_worktree`] ([`WorktreeAddOptions`]), [`Repository::remove_worktree`], [`Repository::transaction`] ([`ReferenceTransaction`], [`Expected`]) |
//! | Merge | [`Repository::merge`] and [`Repository::merge_heads`] with [`MergeOptions`] ([`MergeStrategy`], [`FastForward`]; custom strategies through [`StrategyRequest`] and [`StrategyResult`]) giving a [`MergeOutcome`] ([`MergeConflict`], [`ConflictSide`]); [`Repository::merge_trees`] ([`TreeMerge`]) |
//! | Cherry-pick, revert, rebase | [`Repository::cherry_pick`], [`Repository::revert`] ([`PickOptions`], [`PickEmpty`], [`PickCallbacks`]), [`Repository::rebase`] ([`RebaseOptions`], [`RebaseEmpty`], [`RebaseTodo`], [`RebaseCommand`], [`RebaseCallbacks`], [`MessageRequest`], [`MessageKind`], [`FixupMessage`]; [`RebaseOutcome`]), [`Repository::rebase_todo`], [`Repository::operation`] ([`Operation`]), [`Repository::continue_operation`], [`Repository::continue_operation_with`] ([`OperationCallbacks`]), [`Repository::skip_operation`], [`Repository::skip_operation_with`], [`Repository::abort_operation`] ([`SequenceOutcome`]) |
//! | Patches | [`Repository::apply`] with [`ApplyOptions`] ([`ApplyTarget`], [`ApplyFavor`], [`WhitespaceAction`]) giving an [`ApplyOutcome`] ([`AppliedFile`], [`FileResult`], [`RejectedHunk`]); [`Repository::apply_to_tree`] (`git apply --cached` on a tree in memory, giving a [`TreeApplyOutcome`]: [`FileRejects`], [`ApplyConflict`], [`ConflictStage`]); [`Repository::am`] ([`AmOptions`], [`AmFormat`], [`AmEmpty`], [`AmOutcome`]), [`Repository::am_continue`], [`Repository::am_skip`], [`Repository::am_abort`] |
//! | Bisect | [`Repository::bisect_start`] ([`BisectOptions`], [`ResetWhenFound`]), [`Repository::bisect_mark`] ([`BisectMark`]), [`Repository::bisect_next`] ([`BisectStep`]), [`Repository::bisect_run`] ([`BisectVerdict`]), [`Repository::bisect_replay`], [`Repository::bisect_visualize`], [`Repository::bisect_reset`], [`Repository::bisect_terms`] |
//! | Remotes and transfer | [`Repository::remotes`], [`Repository::remote`] ([`Remote`]), [`Repository::add_remote`], [`Repository::remove_remote`], [`Repository::rename_remote`], [`Repository::fetch`] ([`FetchOptions`], [`TagFetch`], [`FetchOutcome`], [`FetchUpdate`], [`FetchStatus`]), [`Repository::push`] ([`PushOptions`], [`PushSigner`], [`SubmodulePush`], [`PushOutcome`], [`PushUpdate`], [`PushStatus`]), [`Repository::pull`] ([`PullOptions`], [`PullRebase`], [`TodoEditor`], [`PullOutcome`]), [`Repository::ls_remote`] ([`LsRemoteOptions`], [`RemoteReference`]) |
//! | Connecting without `ssh` | `connector` on the options of fetch, push, pull, clone and ls-remote ([`Connector`], [`ConnectRequest`], [`Streams`], [`RemoteService`]) for `ssh://` and scp-like URLs, `resolver` ([`Resolver`], pins the addresses of HTTP(S) connections), `in_process_local` (local paths without `git-upload-pack`), `http_proxy` and `tls_roots` on the same options |
//! | Alternates and pools | [`Repository::alternates`], [`Repository::add_alternate`], [`Repository::remove_alternate`], [`Repository::dissociate`], [`Repository::move_objects_to_pool`] ([`PoolMove`]) |
//! | Submodules | [`Repository::submodules`] ([`Submodule`], [`SubmoduleState`]), [`Repository::submodule_init`], [`Repository::submodule_update`] ([`SubmoduleUpdateOptions`], [`SubmoduleUpdateMode`], [`UpdateCommand`]), [`Repository::submodule_foreach`] ([`SubmoduleVisit`]), [`Repository::submodule_sync`], [`Repository::submodule_deinit`] |
//! | Credentials | [`Credentials`] (callback; [`Credential`], [`CredentialError`]), [`HelperCredentials`], [`SharedCredentials`] ([`shared_credentials`]), [`Repository::credential_helpers`], [`Repository::fill_credential`], [`Repository::approve_credential`], [`Repository::reject_credential`] |
//! | Maintenance | [`Repository::gc`] ([`GcOptions`], [`GcReport`]), [`Repository::repack`] ([`RepackOptions`], [`RepackReport`]), [`Repository::prune`], [`Repository::prune_each`] ([`PruneOptions`], [`PruneReport`], [`Pruned`]), [`Repository::pack_refs`] ([`PackRefsOptions`]), [`Repository::commit_graph_write`] ([`CommitGraphOptions`], [`CommitGraphReport`]), [`Repository::multi_pack_index_write`] ([`MultiPackIndexOptions`]), [`Repository::maintenance_run`], [`Repository::maintenance_run_with`] ([`MaintenanceTask`], [`MaintenanceRunOptions`]), [`Repository::maintenance_run_auto`] ([`MaintenanceAutoOptions`], [`MaintenanceAutoReport`]), [`Repository::fsck`], [`Repository::fsck_each`] ([`FsckOptions`], [`FsckReport`], [`FsckFinding`]), [`Repository::count_objects`] ([`ObjectCounts`]) |
//! | Progress and cancelling | [`Cancel`] in the options of long and writing operations; [`Progress`], [`Messages`] ([`MessageLevel`]), [`Meters`] and [`Sink`] for transfer and maintenance |
//! | Errors and warnings | [`Error`], [`Result`], [`Source`], [`Diagnostic`] ([`Level`]), [`Repository::take_diagnostics`] |
//!
//! Sparse checkouts and the sparse index are honoured by every operation
//! that reads or writes the index. Each area has a guide in
//! `docs/library`; the [API roadmap] lists what is done and what is left.
//!
//! # What a library call does not do
//!
//! - **It does not print.** Messages the `git` command would write to
//!   standard error come back as [`Diagnostic`]s
//!   ([`Repository::take_diagnostics`], [`Error::diagnostics`]).
//! - **It does not exit or panic on bad input.** Every failure is an
//!   [`Error`]; a damaged repository is ordinary input.
//! - **It does not depend on the process.** The repository is the
//!   directory given to [`Repository::open`]; the current directory is
//!   read once to resolve a relative path and never changed, and
//!   `GIT_DIR` and its relatives play no part. Environment variables are
//!   read through the [`Environment`] of [`OpenOptions`], which
//!   [`OpenOptions::isolated`] leaves empty. Programs the library runs
//!   (hooks, filter and merge drivers, textconv, signing programs,
//!   credential helpers, transports) get the handle's environment too
//!   ([`OpenOptions::env_var`], [`OpenOptions::env_remove`]), and without
//!   a `TZ` in it the local time zone is the system's, not the process's.
//! - **It does not write unless asked to.** Reading operations
//!   ([`Repository::status`], [`Repository::diff`], [`Repository::log`],
//!   ...) never write; [`Repository::status`] and [`Repository::diff`]
//!   refresh the index file only when asked to
//!   ([`StatusOptions::refresh_index`], [`DiffOptions::refresh_index`]).
//!   Writing is what the writing operations of the table above do,
//!   under git's lock files ([`Error::Locked`] when another writer holds
//!   one). Hooks run only when the options ask for them (for example
//!   [`CommitOptions::run_hooks`]).
//!
//! The exact state of each guarantee, and what is planned, is in the
//! [library overview].
//!
//! # Names are byte strings
//!
//! git does not require reference names and file names to be UTF-8, so
//! this API hands them out as [`BString`] and takes `impl AsRef<[u8]>`
//! (a `&str` works). Paths in the file system are [`std::path::Path`].
//!
//! # Threads
//!
//! [`Repository`] is `Send + Sync`: open once, use from many threads;
//! every operation takes `&self`. Long operations take a [`Cancel`] token
//! in their options and stop with [`Error::Cancelled`] when another thread
//! cancels it. There is no async API; move a handle into your runtime's
//! blocking pool.
//!
//! # Stability
//!
//! The crate covers the areas of ADR 0005 (status of 6 December 2026 in
//! the [API roadmap]) and is published on crates.io as `ferabido-lib`
//! (#735). Until version 1.0, minor versions (`0.x`)
//! may change the API; enums and structs that will grow are
//! `#[non_exhaustive]` already, options are builders. Only this crate and
//! its re-exports ([`ObjectId`], [`HashKind`], [`Environment`],
//! [`MapEnv`], [`SystemEnv`], [`BStr`], [`BString`]) are API; the other
//! `ferabido-*` crates make no promise.
//!
//! # Documentation
//!
//! - [Library overview][library overview]: purpose, tiers, stability,
//!   guarantees.
//! - [Getting started]: the dependency, opening, environments, the
//!   reading operations with examples, cancellation, errors; links to
//!   the guide of every area.
//! - [Architecture]: the crates and how a call flows through them.
//! - [Performance]: the rules for the library layer.
//! - [API roadmap]: what is done and what is left.
//! - [ADR 0005]: the decision and the plan.
//!
//! [library overview]: https://github.com/ferabido/ferabido/blob/main/docs/library/README.md
//! [Getting started]: https://github.com/ferabido/ferabido/blob/main/docs/library/getting-started.md
//! [Architecture]: https://github.com/ferabido/ferabido/blob/main/docs/library/architecture.md
//! [Performance]: https://github.com/ferabido/ferabido/blob/main/docs/library/performance.md
//! [API roadmap]: https://github.com/ferabido/ferabido/blob/main/docs/library/api-roadmap.md
//! [ADR 0005]: https://github.com/ferabido/ferabido/blob/main/docs/adr/0005-library-api.md

// The code of the guides in docs/library is compiled with the doc tests,
// so the guides cannot drift from the API.
#[cfg(doctest)]
macro_rules! guides {
    ($($name:ident = $file:literal;)*) => {
        $(
            #[doc = include_str!(concat!("../../../docs/library/", $file))]
            struct $name;
        )*
    };
}
#[cfg(doctest)]
guides! {
    GettingStartedGuide = "getting-started.md";
    ApplyGuide = "apply.md";
    ApplyTreeGuide = "apply-tree.md";
    ArchiveGuide = "archive.md";
    BisectGuide = "bisect.md";
    BranchesGuide = "branches.md";
    CountGuide = "count.md";
    CredentialsGuide = "credentials.md";
    DiffGuide = "diff.md";
    GrepGuide = "grep.md";
    HistoryGuide = "history.md";
    IndexAndCommitGuide = "index-and-commit.md";
    MaintenanceGuide = "maintenance.md";
    MergeGuide = "merge.md";
    PrettyGuide = "pretty.md";
    RefFilterGuide = "ref_filter.md";
    RevisionsGuide = "revisions.md";
    SparseGuide = "sparse.md";
    StashGuide = "stash.md";
    StatusGuide = "status.md";
    TransferGuide = "transfer.md";
    TransportGuide = "transport.md";
    WorktreeContentGuide = "worktree_content.md";
}

mod alternates;
mod apply;
mod archive;
mod bisect;
mod branch;
mod cancel;
mod commit_tree;
mod config;
mod convert;
mod count;
mod credentials;
mod diff;
mod diff_select;
mod error;
mod grep;
mod history;
mod index;
mod init;
mod last_commit;
mod layout;
mod log;
mod maintenance;
mod merge;
mod messages;
mod name_rev;
mod notes;
mod object;
mod object_walk;
mod pretty;
mod progress;
mod quarantine;
mod ref_filter;
mod reflog;
mod refs;
mod remote;
mod replay;
mod repository;
mod revision;
pub mod serve;
mod shortlog;
mod signature;
mod signing;
mod status;
mod text_diff;
mod tree_editor;
mod worktree_content;

pub use alternates::PoolMove;
pub use apply::{
    AppliedFile, ApplyConflict, ApplyFavor, ApplyOptions, ApplyOutcome, ApplyTarget, ConflictStage,
    FileRejects, FileResult, RejectedHunk, TreeApplyOutcome, WhitespaceAction,
};
pub use archive::{ArchiveFilter, ArchiveFormat, ArchiveOptions, ArchiveSummary};
pub use bisect::{BisectMark, BisectOptions, BisectStep, BisectVerdict, ResetWhenFound};
pub use branch::{
    Branch, BranchCreated, BranchFilter, BranchKind, BranchOptions, Branches, DeleteBranchOptions,
    DeleteTagOptions, Expected, ReferenceTransaction, RenameBranchOptions, SwitchOptions,
    SwitchOutcome, TagOptions, TagReference, TagSigner, Tags, Tracking, Worktree,
    WorktreeAddOptions,
};
pub use cancel::Cancel;
pub use commit_tree::NewCommit;
pub use config::{Config, ConfigEditor, ConfigEntry, ConfigScope};
pub use count::{CommitRange, Divergence};
pub use credentials::{Credential, CredentialError, Credentials, HelperCredentials};
pub use diff::{ColorMoved, ColorMovedWs};
pub use diff::{
    Diff, DiffAlgorithm, DiffEntry, DiffLine, DiffOptions, DiffStats, DiffStatus, DirstatOptions,
    FileStats, Hunk, HunkLines, Hunks, LineOrigin, Patch, StatOptions, WordDiff,
};
pub use error::{Diagnostic, Error, Level, Result, Source};
pub use ferabido_config::{Correctness, Modes, Performance, Profile};
pub use grep::{GrepFile, GrepLine, GrepLines, GrepMatches, GrepOptions, GrepSource, GrepStop};
pub use history::{
    Blame, BlameHunk, BlameLine, BlameOptions, DescribeOptions, Description, PatternSyntax,
};
pub use index::{
    AddOptions, AddOutcome, CommitOptions, CommitSigner, Index, IndexEditor, IndexEntries,
    IndexEntry, MessageCleanup, MoveOptions, RemoveOptions, ResetMode, ResetOptions,
    RestoreOptions, SparseCheckoutOptions, SparsePatterns, Stash, StashApplyOptions, StashHunk,
    StashOptions, StashOutcome, StashShow, StashShowSettings,
};
pub use init::{InitOptions, RefFormat};
pub use last_commit::{LastCommitEntry, LastCommitOptions, LastCommits};
pub use log::{Commit, Log, LogOptions, Order, Signature, Time};
pub use maintenance::{
    CommitGraphOptions, CommitGraphReport, FsckFinding, FsckOptions, FsckReport, GcOptions,
    GcReport, MaintenanceAutoOptions, MaintenanceAutoReport, MaintenanceRunOptions,
    MaintenanceTask, MultiPackIndexOptions, ObjectCounts, PackRefsOptions, PruneOptions,
    PruneReport, Pruned, RepackOptions, RepackReport,
};
pub use merge::{
    AmEmpty, AmFormat, AmOptions, AmOutcome, OperationCallbacks, PickCallbacks, RebaseEmpty,
};
pub use merge::{
    ConflictSide, FastForward, MergeConflict, MergeOptions, MergeOutcome, MergeStrategy, Operation,
    PickOptions, RebaseCommand, RebaseOptions, RebaseOutcome, RebaseTodo, SequenceOutcome,
    TreeMerge,
};
pub use merge::{FixupMessage, MessageKind, MessageRequest, PickEmpty, RebaseCallbacks};
pub use merge::{StrategyRequest, StrategyResult};
pub use name_rev::NameRevOptions;
pub use notes::{Note, NoteOptions};
pub use object::{
    Blob, BlobReader, EntryMode, Object, ObjectKind, Tag, Tree, TreeEntries, TreeEntry,
};
pub use object_walk::{LfsPointer, LfsPointers, ListedObject, RevListObjects};
pub use pretty::CommitFormat;
pub use progress::Sink;
pub use ref_filter::{FormattedRef, FormattedRefs, RefFilterOptions, RefQuoting};
pub use reflog::{Reflog, ReflogEntry, ReflogExpireOptions, ReflogExpireReport};
pub use refs::{Head, Reference, References, Target};
pub use remote::{
    CloneOptions, ConnectRequest, Connector, FetchOptions, FetchOutcome, FetchStatus, FetchUpdate,
    LsRemoteOptions, MessageLevel, Messages, Meters, Progress, PullOptions, PullOutcome,
    PushOptions, PushOutcome, PushStatus, PushUpdate, Remote, RemoteReference, RemoteService,
    Resolver, SharedCredentials, Streams, Submodule, SubmoduleState, SubmoduleUpdateOptions,
    TagFetch, shared_credentials,
};
pub use remote::{
    PullRebase, PushSigner, SubmodulePush, SubmoduleUpdateMode, SubmoduleVisit, TodoEditor,
    UpdateCommand,
};
pub use replay::{
    PickTree, PickTreeOptions, ReplayConflict, ReplayOptions, ReplayOutcome, ReplaySigner, Replayed,
};
pub use repository::{OpenOptions, Repository};
pub use shortlog::{ShortlogEntry, ShortlogGroup, ShortlogOptions};
pub use signature::{SignatureCheck, SignatureFormat, SignatureStatus, SignedPayload, TrustLevel};
pub use status::{
    AheadBehind, BranchStatus, Change, Conflict, IgnoreSubmodules, InProgress, RebaseInProgress,
    RenameSource, Renames, State, Status, StatusEntry, StatusOptions, SubmoduleStatus,
    UntrackedFiles, UpstreamStatus,
};
pub use text_diff::{TextDiff, TextDiffOptions, diff_text};
pub use tree_editor::{TreeConflict, TreeEdit, TreeEditor, TreePathProblem};
pub use worktree_content::{
    AttrState, AttrValue, AttributeChecker, AttributeSource, ContentConverter,
};

/// Byte strings: the type of reference names and repository paths.
pub use bstr::{BStr, BString};
/// The environment a repository is opened with, and two implementations:
/// the process ([`SystemEnv`]) and a fixed map ([`MapEnv`]).
pub use ferabido_config::{Environment, MapEnv, SystemEnv};
/// Object names.
pub use ferabido_hash::{HashKind, ObjectId};

// A repository handle is shared between threads (ADR 0005, "Threads").
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Repository>();
    shared::<OpenOptions>();
    shared::<Error>();
    shared::<Cancel>();
    shared::<InitOptions>();
    shared::<ConfigEditor>();
    shared::<Blob>();
    shared::<Tree>();
    shared::<ArchiveOptions>();
    shared::<ArchiveSummary>();
    shared::<ArchiveFormat>();
    shared::<TreeEdit>();
    const fn sendable<T: Send>() {}
    sendable::<BlobReader>();
};
