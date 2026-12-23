# ferabido as a library

ferabido is a clean-room reimplementation of git in Rust. Besides the `ferabido`
command, it is a set of Rust crates that a program can link against to read
and change git repositories in its own process, without starting `git` or
`ferabido` and without parsing their output.

The decision and the plan are in
[ADR 0005](../adr/0005-library-api.md) (epic #587, milestone M6). This
directory documents the library for the people who use it and for the
people who work on it. Project website: <https://ferabido.org>.

Start here:

| Page | For |
|---|---|
| [Getting started](getting-started.md) | Adding the dependency, opening a repository, environments and the programs the library starts, index file, object directories, namespace and work tree, references, revisions, log, status, cancellation, threads, errors; the example programs |
| [API roadmap](api-roadmap.md) | Every area of the API with its status and issue, and the list of remaining work |
| [Architecture](architecture.md) | The tiers and crates, the `ferabido-porcelain` modules, the data flow of `open`, `status` and `log`, process-wide state, how the command line uses the same code |

One guide per area:

| Guide | API |
|---|---|
| [Revisions and history sources](revisions.md) | `rev_parse` and `log` with replace refs, grafts, shallow clones, the commit-graph and reftable; which variables are read |
| [History](history.md) | `log` with paths, `grep`/`author`, mailmap; `merge_base`, `is_ancestor`, `describe` (`--contains`, `--dirty`, `--broken`, blobs), `blame` (work tree, `--reverse`, `--since`, textconv, ignored revisions) |
| [Counting commits](count.md) | `count_commits` (paths, bitmaps, generation numbers), `ahead_behind`, `ahead_behind_many` (one shared walk for many tips) |
| [Commits as text](pretty.md) | `commit_format`, `format_commit`, notes (`notes_ref`, `add_note`, ...), reflogs, `verify_commit`/`verify_tag`, `shortlog`, `name_rev` |
| [Signatures](signatures.md) | `commit_signature`, `tag_signature`: the signature and the signed bytes of a commit or tag, for verifying with an own key store |
| [References as text](ref_filter.md) | `for_each_ref`, `format_reference`: the `--format` language of `for-each-ref`, `branch` and `tag` |
| [Status](status.md) | `status`: entries, renames, upstream and ahead/behind, operations in progress, submodules and their ignore rules, `refresh_index`, cost |
| [Work tree content](worktree_content.md) | Attributes of paths (`builtin_objectmode` too), converting content between work tree and repository, filter drivers |
| [Diff](diff.md) | `diff`: entries, lazy hunks, patch, stat, dirstat, raw, word diff, colours and moved lines, pickaxe and filters, combined diff of conflicts, diff drivers, textconv and its cache, external diff programs |
| [Search](grep.md) | `grep` in the work tree (with untracked files), the index, a tree or a plain directory, into submodules; function context, `grep_open_files` |
| [Archives](archive.md) | `archive`: tar, tar.gz and zip of a commit, tag or tree to any `Write`, with prefix, pathspecs, `export-ignore`, `export-subst`, cancel; the bytes of `ferabido archive` |
| [Index and commit](index-and-commit.md) | `add`, `remove`, `rename`, `commit` (identity, amend, signing, hooks, rerere, automatic maintenance), `reset`, `restore`, `attr:` pathspecs, submodules; the index handle and its lock |
| [Replay](replay.md) | `cherry_pick_tree`, `replay`: cherry-pick and rebase in memory, for bare repositories and servers |
| [Stash](stash.md) | `stash_push` (also `--patch` through a hunk callback), `stashes`, `stash_apply`, `stash_pop`, `stash_drop`, `stash_show`, `stash_branch`, ...: how entries are stored and applied |
| [Sparse checkout](sparse.md) | What every operation does in a sparse checkout and with a sparse index; `sparse_checkout_set`, `add`, `reapply`, `disable`, `list` |
| [Branches, tags, switching, worktrees](branches.md) | `branches`, `create_branch`, `tags`, `create_tag` (signed too), `switch`, reference transactions, `add_worktree`, hooks; names as bytes |
| [Merge, cherry-pick, revert, rebase](merge.md) | `merge`, `merge_heads` (custom strategies, hooks, autostash), `merge_trees`, `cherry_pick`, `revert`, `rebase` (todo lists, callbacks, both back ends, every option), notes, `post-rewrite` and rerere, `continue_operation`, `skip_operation`, `abort_operation` |
| [Applying patches](apply.md) | `apply` to the work tree, the index or both; `am` with `am_continue`, `am_skip`, `am_abort` |
| [Applying to a tree](apply-tree.md) | `apply_to_tree`: `git apply --cached` plus `git write-tree` in memory; rejects and three-way conflicts as outcomes |
| [Bisecting](bisect.md) | `bisect_start` (with paths), `bisect_mark`, `bisect_next`, `bisect_run`, `bisect_replay`, `bisect_visualize`, `bisect_reset`, `bisect_terms` |
| [Remotes, fetch, push, clone](transfer.md) | `remotes` (legacy `remotes/` and `branches/` files too), `fetch`, `push` (signed, submodules), `pull` (rebase modes, autostash), `clone`, `ls_remote`, submodules (`submodule_update`, `submodule_foreach`, `submodule_sync`, `submodule_deinit`); callbacks and cancelling |
| [Connectors, proxy, TLS roots](transport.md) | `connector` for `ssh://` and scp-like URLs without an `ssh` process (in-memory pipes, own SSH clients), `http_proxy`, `tls_roots` |
| [Credentials](credentials.md) | The `Credentials` callback and the configured helpers |
| [Maintenance](maintenance.md) | `count_objects`, `gc` (cruft packs and every step of git's), `repack` (geometric, filtered, incremental), `prune`, `pack_refs`, `commit_graph_write`, `multi_pack_index_write`, `maintenance_run` (every task), `maintenance_run_auto`, `fsck` |

For the people who work on the library:

| Page | For |
|---|---|
| [Performance](performance.md) | The rules that keep the library layer as fast as the command line, and how they relate to M8 |
| [Purity](purity.md) | What "no printing, no exit, no process state" means in code, and the check that enforces it (#734) |

The code of every guide is compiled as a doc test of `crates/ferabido-lib`
(`cargo test -p ferabido-lib --doc`).

The API reference is the rustdoc of the facade crate: `cargo doc -p ferabido-lib
--open`. Runnable programs are in [`crates/ferabido-lib/examples`](../../crates/ferabido-lib/examples/).

## What it is for

The library is meant for programs that work with many repositories, for a
long time, from many threads, and that must not be disturbed by what a
command line tool does to its process:

- **Forges and CI servers**: list references, resolve revisions, walk
  history, compute the status of a checkout, for thousands of repositories
  in one long-running server process, with settings given by the server and
  not taken from the user who happens to run it.
- **Editors and IDEs**: the status of the open work tree and the history of
  the current branch on a background thread, cancelled when the user moves
  on.
- **Build, release and developer tools**: "which commit am I building",
  "what changed since the last tag", "is the work tree clean", without
  spawning a process and parsing text.

## Three tiers

```text
ferabido-cli          the ferabido command: arguments, help, pager, colour,
   |              rendering of results, exit codes
   |
   |   ferabido       the facade: Repository, options, results, one Error;
   |    |         documented, semantic versioning
   v    v
ferabido-porcelain    the operations (status, diff, log, commit, stash, switch,
   |              merge, rebase, fetch, push, gc, ...), shared by the
   |              command line and the facade; typed errors, no printing
   v
ferabido-repo, ferabido-odb, ferabido-refs, ferabido-index, ferabido-revwalk, ferabido-diff, ...
                  the plumbing: one crate per subsystem
```

- **Plumbing crates** (`ferabido-hash`, `ferabido-object`, `ferabido-odb`, `ferabido-pack`,
  `ferabido-refs`, `ferabido-config`, `ferabido-index`, `ferabido-revwalk`, ...): file
  formats and algorithms, one crate per subsystem
  ([ADR 0003](../adr/0003-architecture.md)). Their APIs follow what the
  layers above need and change whenever that is convenient. See the
  [crate map](architecture.md#crate-map).
- **`ferabido-porcelain`**: the operations a git user thinks in, moved out of
  `ferabido-cli` area by area (#723, #725 to #733). The `ferabido` command and the
  facade call the same functions, so a fix or a speed-up reaches both. It
  does not print, exit, read the process environment or use the current
  directory; messages go through `Diagnostic`s and the callbacks of
  `ferabido_progress::callback`. The [module list](architecture.md#ferabido-porcelain-modules)
  says which module does what.
- **`ferabido-lib` (the facade, imported as `ferabido`)**: the crate other programs depend on. One handle,
  `ferabido::Repository`, operations as methods, options as builders, results as
  plain data, one error enum. It holds API types, composition and
  documentation; the algorithms are in `ferabido-porcelain` and below.

Dependencies point downwards only. The command line uses `ferabido-porcelain`
directly (it needs git's output formats and its own option handling) and
the facade for one thing: turning an `ferabido::Error` into its message and
exit code.

## What is stable

| Crate | Promise |
|---|---|
| `ferabido-lib` | The public API. Semantic versioning: `0.x` while ADR 0005 is carried out (a minor version may break the API), `1.0` once the areas of the [roadmap](api-roadmap.md) are covered and their commands run through the library. Enums and result structs that will grow are `#[non_exhaustive]`, options are builders without public fields, so growth is not a breaking change. |
| Re-exports of `ferabido-lib` | `ObjectId`, `HashKind` (from `ferabido-hash`), `Environment`, `MapEnv`, `SystemEnv` (from `ferabido-config`), `BStr`, `BString` (from `bstr`). These are part of the API: a breaking change to one of them is a breaking change of `ferabido-lib`. |
| `ferabido-porcelain`, all other `ferabido-*` crates | Internal. No promise; any release may change any API. They are published because the facade needs them on crates.io; all crates share one version, and the facade pins them exactly. |

All crates are published to crates.io since 0.1.3 (owner decision 23.12.2026), except the
test and review tools `ferabido-difftest`, `ferabido-test-tool` and `ferabido-simcheck`.
The facade package is named `ferabido-lib` and imported as `ferabido` (owner
decision 06.12.2026, #735); the package `ferabido` is the program. See
[Getting started](getting-started.md#adding-the-dependency).

The minimum supported Rust version is the `rust-version` of the workspace
(1.88 today); raising it is a minor release.

## Guarantees

ADR 0005 promises that a library call leaves the host process alone. The
table says exactly what is true for the facade today and what is still
missing. "The facade" means the code in `crates/ferabido-lib` *and* the plumbing it
calls for the operations it offers.

| Guarantee | Today (6 December 2026) | Left |
|---|---|---|
| **No printing.** Messages git would write to standard error come back as `Diagnostic`s (on the error, or from `Repository::take_diagnostics`); progress and remote messages go to callbacks. | True for the facade and `ferabido-porcelain`; the purity check in CI (#734, [purity](purity.md)) fails on a new print. Print sites remain in plumbing that the command line alone uses (trace2 output, option help). | The allowlist of the check names each remaining site and its issue. |
| **No exit, no panic on bad input.** Every failure is an `ferabido::Error`; a damaged repository is ordinary input. | True for the facade and `ferabido-porcelain`: no `process::exit`, no `Die`. | |
| **No change of the current directory.** | True. `Repository::open`, `init` and `clone` resolve a relative path once against the current directory; every path the handle keeps is absolute. Paths in revisions (`HEAD:src/lib.rs`) count from the top of the work tree. | |
| **No implicit environment.** Variables are read through the `Environment` the repository was opened with; `OpenOptions::isolated()` reads nothing from the process. `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_NAMESPACE` and `GIT_CEILING_DIRECTORIES` are never read; they are options (`OpenOptions::work_tree`, `index_file`, `object_dir`, `alternate`, `namespace`, `ceiling_dir`) or not offered. Programs the library starts get the environment of the handle. | True for the facade's own code, configuration, attributes, ignore files, dates (`TZ` of the handle, else the system's zone), the transfer code (`GIT_SHALLOW_FILE`, `HOME` for `.netrc`, `GIT_EXEC_PATH`) and every program it starts (hooks, filter and merge drivers, textconv, signature programs, credential helpers, askpass programs of a host that asks for prompts, `core.alternateRefsCommand`, `ssh`, remote helpers): one spawn helper gives them the handle's environment. | |
| **No process-wide state.** No statics with settings, no signal handlers, no exit hooks, no threads that outlive a call. | The facade installs nothing. The cleanup registry of lock files (`ferabido-fs`, signal and exit handlers) is switched on only by the command line; lock and temporary files of the library are removed by `Drop`. The lazy fetch of a partial clone is a hook the command line hands to the object database; without it a missing object is `Error::ObjectNotFound`. | `transfer.advertiseSID` is a setting of each connection, remote message colours and control characters one of the command line's renderer, reftable compaction a handle option (`OpenOptions::reftable_auto_compaction`). Statics left in plumbing are switches the command line alone sets (fsync batch, `core.hideDotFiles`, `core.unsetEnvVars`, the reftable test switch, the quarantine switch) and facilities of the process (tracing, message catalogs); see [architecture](architecture.md#process-wide-state). |
| **Cancellable.** Long operations take a `Cancel` token and return `Error::Cancelled` at the next check. | `status`, `log`, `diff`, `grep`, `blame`, `fetch`, `push`, `clone`, `ls_remote`, `pull`, `gc`, `repack`, `prune`, `commit_graph_write`, `multi_pack_index_write`, `maintenance_run_with`, `maintenance_run_auto` (before each task), `fsck`, `for_each_ref`, `submodule_update`, and the writing operations `add`, `remove`, `rename`, `restore`, `commit`, `create_branch_with`, `create_tag`, `switch`, `add_worktree`, `merge`, `cherry_pick`, `revert`, `rebase`, `apply`, `am`, the stash operations, and through `_with` forms `reset`, `delete_branch`, `rename_branch`, `delete_tag`, `stash_drop`, `stash_clear`, `stash_store`, `stash_branch`, `sparse_checkout_disable`, and `sparse_checkout_set`, `add`, `reapply` through `SparseCheckoutOptions::cancel` (checked before they start and before they write). `head`, `references`, `find_reference` and `rev_parse` are short and take no token; `bisect_run` and `submodule_foreach` stop when their callback says so; `sparse_checkout_list` only reads one file. | Nothing. |
| **Thread-safe handles.** One `Repository` serves many threads; operations take `&self`. | True. `Repository`, `OpenOptions`, `Error` and `Cancel` are `Send + Sync`, checked at compile time in `crates/ferabido-lib/src/lib.rs`, and a test shares one handle between threads. Writers exclude each other through git's lock files; a lock held elsewhere is `Error::Locked`, not a wait. | |
| **Read only unless asked.** | Reading operations never write; `status` and `diff` refresh the index file only when asked to (`StatusOptions::refresh_index`, `DiffOptions::refresh_index`; the `git` command does it as a side effect), and `Repository::refresh_index` does it on its own. Writing is done by the writing operations only (index and commit, stash, branches, merge, transfer, maintenance, ...). Hooks run only when the options ask for them. | |
| **No terminal, no prompts.** | Nothing in the facade asks the user. Transfer takes a `Credentials` callback; without one only the configured `credential.helper` is asked, never the terminal or an askpass program. Editors are callbacks too (`RebaseCallbacks`). | |
| **Byte-string names.** Reference names and repository paths are `BString`; `&str` works as input. | True, also for reference names that are not UTF-8 (#214, #736): they are listed, found, resolved and written with their raw bytes. | |

## Not goals

- Byte-identical output. Output formats (`--porcelain`, `--format`, the
  long status, colours, columns, the pager) belong to the command line. The
  library returns data. Error messages use git's text where git has one, so
  the command line stays compatible.
- An async API. Calls are synchronous; inside an operation the library may
  use scoped threads. Async programs move a handle into their runtime's
  blocking pool (`spawn_blocking`).
- Compatibility with libgit2 or gitoxide, or bindings for other languages
  (a C API can be put on top of the facade later).
