# Getting started

This page walks through the basics of the facade crate `ferabido-lib` (imported as `ferabido`)
([ADR 0005](../adr/0005-library-api.md)): the dependency, opening a
repository, environments, references, revisions, history, status,
cancellation, threads and errors. Every other area (diff, commit, branches,
merge, fetch and push, maintenance, ...) has a guide of its own; the table
at the [end of this page](#further-areas) lists them. The code blocks of
this page and of the guides are compiled as doc tests of `crates/ferabido-lib`.

The complete reference is the rustdoc (`cargo doc -p ferabido-lib --open`); small
programs are in [`crates/ferabido-lib/examples`](../../crates/ferabido-lib/examples/):

| Example | Shows |
|---|---|
| `status` | open a repository found from a directory, print the branch and `git status --short --branch` |
| `log_range` | the history of a range (`v1.0..main`), one line per commit |
| `references` | `HEAD` and the references under a prefix |
| `ref_filter` | `for-each-ref` with a format and patterns, tags sorted by version |
| `cancel_log` | stop a long history walk from another thread |
| `staging_index` | stage into a second index file (`GIT_INDEX_FILE`) with an extra variable for the programs the handle starts and a `Cancel` token |
| `history` | the commits that touched a file, `describe` and `blame` |
| `pretty` | `shortlog`, commits in a user format with notes, the reflog of `HEAD` |
| `diff` | the patch of `git diff` (colours, moved lines, external diff programs, `-R`, pickaxe), or `--stat`/`--dirstat` |
| `grep` | search the tracked (and untracked) files and submodules, with function context, `path:line:text` |
| `worktree_content` | attributes of paths and what the repository would store for them |
| `commit` | `git add -A && git commit -m <message>` |
| `stash_patch` | `git stash -p` with the hunk question asked by the caller |
| `sparse_checkout` | `git sparse-checkout set <dirs>` and `list` |
| `branches` | `git branch -a -vv`, `git tag -l`, `git worktree list` |
| `merge` | merge a branch into the current one and report the outcome |
| `rebase` | `git rebase <upstream>` with hooks, `--signoff`, `--autostash`, notes and rerere, or `--continue` |
| `am` | `git am -3` of a mailbox, and `--continue`, `--skip`, `--abort` |
| `bisect_run` | `git bisect start <bad> <good> && git bisect run <cmd>` |
| `transfer` | clone, then fetch with the server's messages as `remote:` lines |
| `maintenance` | `count-objects`, `fsck` and `gc --auto` |

Run one with `cargo run -p ferabido-lib --example status -- /path/to/checkout`.

## How the crates fit together

```text
ferabido-cli (the ferabido command)      ferabido (this crate, the facade)
            \                        /
             v                      v
     ferabido-porcelain: the operations, shared by both
                         |
                         v
     plumbing crates: ferabido-odb, ferabido-refs, ferabido-index, ferabido-diff, ...
```

The operations (status, diff, commit, merge, fetch, ...) live in
`ferabido-porcelain`, and the `ferabido` command and this crate call the same
functions: the command renders the result in git's format, the facade
hands it to you as data. Only `ferabido` is API; `ferabido-porcelain` and the
plumbing crates make no stability promise. The
[architecture](architecture.md) page has the crate map and the list of
porcelain modules.

## Adding the dependency

The package is named `ferabido-lib` (owner decision 06.12.2026, #735); the
crate is imported as `ferabido` (`use ferabido::Repository`). It is on
crates.io; the API is `0.x` and changes, so pin the version:

```toml
[dependencies]
ferabido-lib = "=0.1.3"
```

To follow unreleased changes, depend on the repository, pinned to a commit:

```toml
[dependencies]
ferabido-lib = { git = "https://github.com/ferabido/ferabido", rev = "<commit>" }
```

or, with a local checkout next to your project:

```toml
[dependencies]
ferabido-lib = { path = "../ferabido/crates/ferabido-lib" }
```

Inside the ferabido workspace, crates write `ferabido-lib.workspace = true`; the root
`Cargo.toml` lists every crate of the workspace with its path and exact version.

The package name is `ferabido-lib` in every case and the library name is
`ferabido`, so code says `use ferabido::...`.
The minimum Rust version is the workspace's `rust-version` (1.88).

## Opening a repository

There are two ways to find a repository, both on `Repository` (with the
default options) and on `OpenOptions`:

- `open(path)`: `path` is the top of a work tree, its `.git` directory or a
  bare repository. Directories above it are not searched.
- `discover(path)`: `path` or the nearest directory above it that is a
  repository, the way the `git` command finds its repository from the
  current directory.

```rust,no_run
fn main() -> ferabido::Result<()> {
    // The top of a work tree, a `.git` directory or a bare repository.
    let repo = ferabido::Repository::open("/srv/checkout")?;

    // Anywhere inside a work tree.
    let repo2 = ferabido::Repository::discover("/srv/checkout/src/deep/dir")?;

    // Facts about the repository; all paths are absolute.
    println!("git dir:    {}", repo.git_dir().display());
    println!("common dir: {}", repo.common_dir().display());
    match repo.work_dir() {
        Some(top) => println!("work tree:  {}", top.display()),
        None => println!("bare repository"),
    }
    assert_eq!(repo.is_bare(), repo.work_dir().is_none());
    println!("hash:       {:?}", repo2.object_format());
    Ok(())
}
```

A relative path is resolved against the current directory once, inside
`open`/`discover`. The handle never changes the current directory and never
reads it again, and `GIT_DIR`, `GIT_WORK_TREE` and the other variables that
select a repository for the `git` command play no part: the repository is
the one you name.

Opening reads the configuration and locates the object database and the
references. The index and the work tree are read by each operation that
needs them, every time it runs, so a handle that is kept for hours sees what
other processes do to the repository. Configuration is a snapshot taken at
open time; open again to see changed configuration.

`discover` stops at ceiling directories (git's `GIT_CEILING_DIRECTORIES`),
which are an option here:

```rust,no_run
fn main() -> ferabido::Result<()> {
    let repo = ferabido::OpenOptions::new()
        .ceiling_dir("/home")
        .discover("/home/me/project/src")?;
    println!("{}", repo.git_dir().display());
    Ok(())
}
```

## Environment: like git, isolated, or exactly what you list

The environment decides where the system and user configuration are
(`HOME`, `XDG_CONFIG_HOME`, `GIT_CONFIG_*`), the global attributes and
ignore files, and the owner check of `safe.directory`. The library reads
it only through the `Environment` of the `OpenOptions`:

| Options | Environment | Use it for |
|---|---|---|
| `OpenOptions::new()` (and `Repository::open`/`discover`) | the process (`SystemEnv`) | tools that run on behalf of the user and should see the user's configuration, as `git` does |
| `OpenOptions::isolated()` | empty, plus `GIT_CONFIG_NOSYSTEM=1` and `GIT_ATTR_NOSYSTEM=1`: no system configuration and attributes, no user configuration | servers and tests: only the repository and what you set explicitly |
| `OpenOptions::new().environment(env)` | exactly the variables in `env` (a `MapEnv`, or your own `Environment`) | a host that wants a defined `HOME`, a chosen system configuration, a fixed set of `GIT_CONFIG_*` |

`config_override(key, value)` sets a value that wins over every file, like
`git -c key=value`. `None` is the value-less form (true for a boolean).

```rust,no_run
use ferabido::{MapEnv, OpenOptions};

fn main() -> ferabido::Result<()> {
    // A server: nothing from the process, settings given here.
    let repo = OpenOptions::isolated()
        .config_override("core.abbrev", Some("12"))
        // Without user configuration there is no safe.directory, so a
        // repository owned by another user is refused unless allowed here.
        .config_override("safe.directory", Some("*"))
        .open("/srv/git/project.git")?;
    println!("bare: {}", repo.is_bare());

    // A host that provides its own environment: this HOME's ~/.gitconfig
    // applies, nothing else of the process does.
    let env = MapEnv::new([
        ("HOME", "/var/lib/myservice"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ]);
    let repo = OpenOptions::new().environment(env).open("/srv/checkout")?;
    println!("{:?}", repo.work_dir());
    Ok(())
}
```

`OpenOptions` is `Clone + Send + Sync`: build it once and open many
repositories with it.

### Programs the library starts

Hooks, filter drivers, merge drivers, textconv programs, signature
programs, credential helpers, `ssh`, remote helpers and the service
programs of local transfers get the environment of the handle, not the
one of the process: `OpenOptions::new()` hands them the process
environment as `git` would, a `MapEnv` is all they get (an empty
environment with exactly its variables; include `PATH` when the programs
need it), and `env_var`/`env_remove` change single variables over
whatever environment the options have. The process environment itself is
never changed.

```rust,no_run
use ferabido::{CommitOptions, MapEnv, OpenOptions};

fn main() -> ferabido::Result<()> {
    // The user's environment, with one variable more and one less for
    // everything the handle reads and starts.
    let repo = OpenOptions::new()
        .env_var("BUILD_ID", "42")
        .env_remove("GIT_ASKPASS")
        .open("/srv/checkout")?;
    repo.commit(CommitOptions::new().message("ci\n").run_hooks(true))?;

    // A fixed set: hooks see these variables and nothing else.
    let env = MapEnv::new([
        ("HOME", "/var/lib/myservice"),
        ("PATH", "/usr/bin:/bin"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ]);
    let repo = OpenOptions::new().environment(env).open("/srv/checkout")?;
    repo.commit(CommitOptions::new().message("service\n").run_hooks(true))?;
    Ok(())
}
```

The other values the `git` command takes from its environment come from
the handle's as well: the local time zone of dates (`TZ`; without it the
zone of the system configuration, `/etc/localtime`, not the zone the
process was started with), `GIT_SHALLOW_FILE`, `HOME` for `~/.netrc`,
`GIT_EXEC_PATH` and `GIT_TRANSPORT_HELPER_DEBUG` of the transfer code.

```rust,no_run
use ferabido::{MapEnv, OpenOptions};

fn main() -> ferabido::Result<()> {
    // Dates in `--date=local` style are shown in Berlin time, whatever
    // the process's TZ is.
    let repo = OpenOptions::new()
        .environment(MapEnv::new([("TZ", "Europe/Berlin"), ("GIT_CONFIG_NOSYSTEM", "1")]))
        .open("/srv/checkout")?;
    let head = repo.head()?.id().expect("a commit");
    let date = repo.commit_format("%ad")?.date_format("local")?.format(&head)?;
    println!("{date}");
    Ok(())
}
```

### Other files: index, objects, work tree, namespace

What the `git` command takes from `GIT_INDEX_FILE`,
`GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`,
`GIT_NAMESPACE` and `GIT_WORK_TREE` is a setter of `OpenOptions` (the
variables themselves are not read). Relative paths count from the top of
the work tree (the git directory of a bare repository); a relative work
tree from the path given to `open`. Programs the handle starts get the
variables as `git` has them.

```rust,no_run
use ferabido::{AddOptions, OpenOptions};

fn main() -> ferabido::Result<()> {
    // Stage into a second index, leaving the real one alone.
    let repo = OpenOptions::new()
        .index_file(".git/staging-index")
        .open("/srv/checkout")?;
    repo.add(["README"], AddOptions::new())?;
    println!("{}", repo.index_path().display());

    // A bare repository with its files elsewhere (git --work-tree).
    let repo = OpenOptions::new()
        .work_tree("/srv/deploy/www")
        .open("/srv/git/site.git")?;
    repo.add(["index.html"], AddOptions::new())?;

    // Objects from a shared store; new objects into a quarantine.
    let repo = OpenOptions::new()
        .alternate("/srv/git/shared/objects")
        .object_dir("/srv/quarantine/objects")
        .namespace("customer-a")
        .open("/srv/git/project.git")?;
    println!("{:?}", repo.namespace_prefix());
    Ok(())
}
```

As with `git`, a namespace changes what a server started for the
repository serves (hooks and the service programs see `GIT_NAMESPACE`),
not the references the handle itself reads and writes;
`namespace_prefix()` gives the prefix for callers that serve references
themselves.

The example `staging_index` (`cargo run -p ferabido-lib --example staging_index
-- <dir> <index-file> <path>...`) puts these together: a second index, an
extra variable for the programs the handle starts, and a `Cancel` token.

Settings that the `git` command keeps for the whole process belong to
the handle or the call here: `transfer.advertiseSID` is read from the
repository's configuration for each fetch and push, the colours and
control characters of remote messages are a matter of the caller's
`Messages` receiver (the library hands over the text as the server sent
it), and whether reference tables are compacted after each write is
`OpenOptions::reftable_auto_compaction` (git's test suite switches it off
with `GIT_TEST_REFTABLE_AUTOCOMPACTION=false`, which the library does not
read).

```rust,no_run
fn main() -> ferabido::Result<()> {
    // Every write adds a table, as with GIT_TEST_REFTABLE_AUTOCOMPACTION=false.
    let repo = ferabido::OpenOptions::new()
        .reftable_auto_compaction(false)
        .open("/srv/checkout")?;
    repo.create_branch("topic", "HEAD", false)?;
    Ok(())
}
```

## HEAD and references

```rust,no_run
use ferabido::{Head, Repository, Target};

fn main() -> ferabido::Result<()> {
    let repo = Repository::open(".")?;

    match repo.head()? {
        Head::Branch { name, id: Some(id) } => println!("on {name} at {id:.7}"),
        Head::Branch { name, id: None } => println!("on {name}, no commits yet"),
        Head::Detached(id) => println!("detached at {id}"),
        // Head is #[non_exhaustive]: later versions may add cases.
        _ => {}
    }

    // The same facts through the helpers.
    let head = repo.head()?;
    println!("{:?} {:?} {}", head.shorthand(), head.id(), head.is_detached());

    // One reference by its full name; None if it does not exist.
    if let Some(main) = repo.find_reference("refs/heads/main")? {
        match &main.target {
            Target::Object(id) => println!("main is at {id}"),
            Target::Symbolic(to) => println!("main points to {to}"),
            _ => {}
        }
    }

    // All references under a prefix, sorted by name.
    for tag in repo.references("refs/tags/")? {
        println!("{} -> {:?}", tag.shorthand(), tag.id);
    }
    Ok(())
}
```

- Names are byte strings (`BString`): git does not require reference names
  or file names to be UTF-8. Pass `&str`, `&[u8]` or `BString`; print them
  with `Display` (lossy) or look at the bytes.
- `Reference::id` is the object after following symbolic references;
  `None` for a symbolic reference to a branch that does not exist yet.
- `find_reference` takes full names only (`refs/heads/main`, `HEAD`). To
  resolve a short name the way git does (`main`, `origin/main`, `v1.0`), use
  `rev_parse`.
- Reference names that are not UTF-8 (`refs/heads/caf\xe9`, made by git
  from a Latin-1 terminal) work everywhere: listed, found, resolved and
  written with their raw bytes. See "Reference names are byte strings" in
  [branches.md](branches.md).

Branches, tags, `switch`, worktrees and reference transactions are in the
[branches guide](branches.md); references as formatted text
(`for_each_ref`) in the [ref_filter guide](ref_filter.md).

## Revisions

`rev_parse` takes any expression of `gitrevisions(7)` and returns the
object it names:

```rust,no_run
fn main() -> ferabido::Result<()> {
    let repo = ferabido::Repository::open(".")?;

    let tip = repo.rev_parse("HEAD")?;
    let parent = repo.rev_parse("HEAD~1")?;
    let tree = repo.rev_parse("HEAD^{tree}")?;
    let file = repo.rev_parse("HEAD:Cargo.toml")?; // a path from the top of the work tree
    let tag = repo.rev_parse("v1.0")?; // the tag object of an annotated tag
    let commit = repo.rev_parse("v1.0^{commit}")?; // the commit it points to
    println!("{tip:.7} {parent:.7} {tree:.7} {file:.7} {tag:.7} {commit:.7}");

    // A name that does not exist is an error you can match.
    match repo.rev_parse("no-such-branch") {
        Ok(id) => println!("{id}"),
        Err(ferabido::Error::RevisionNotFound { spec }) => println!("unknown revision {spec}"),
        Err(e) => return Err(e),
    }
    Ok(())
}
```

Paths in expressions (`HEAD:src/lib.rs`, `:README`) count from the top of
the work tree: the library has no current directory. A caller that wants
"relative to here" adds the prefix itself.

Ambiguous short ids, reflogs that are too short, a branch without upstream
and similar cases are `Error::Revision` with git's message; what git prints
before the message (for example the candidates of an ambiguous id) is in
`Error::diagnostics()`.

Objects are read through replace references, parents through the graft
file and shallow boundaries, as in git; `log` takes parents and dates
from the commit-graph where it has them. See
[Revisions and history sources](revisions.md).

## History

`log` walks commits like `git log` (and `git rev-list`) and returns a lazy
iterator of `Result<Commit>`:

```rust,no_run
use ferabido::{LogOptions, Order, Repository};

fn main() -> ferabido::Result<()> {
    let repo = Repository::open(".")?;

    // git log --first-parent -n 20 v1.0..main
    let options = LogOptions::new()
        .rev("v1.0..main")
        .first_parent(true)
        .max_count(20);
    for commit in repo.log(options)? {
        let commit = commit?;
        let when = commit.author.time.map_or(0, |t| t.seconds);
        println!(
            "{:.7} {} <{}> {} {}",
            commit.id,
            commit.author.name,
            commit.author.email,
            when,
            commit.summary()
        );
    }

    // Several revisions and exclusions: git log --topo-order main topic ^v1.0
    let count = repo
        .log(LogOptions::new().rev("main").rev("topic").rev("^v1.0").order(Order::Topological))?
        .count();
    println!("{count} commits");
    Ok(())
}
```

- Without `rev`, the walk starts at `HEAD`. Revision arguments are the ones
  `git log` takes: `<rev>`, `^<rev>`, `A..B`, `A...B`.
- Options: `order` (`CommitDate`, `DateTopological`, `Topological`),
  `reverse`, `first_parent`, `max_count`, `skip`, `cancel`.
- The walk is lazy where the order allows: with the default order and no
  exclusions, taking ten commits reads about ten commits.
- `Commit` holds the id, tree, parents, author, committer, `encoding` and
  the raw message. Names and messages are bytes: old commits are not always
  UTF-8 (the `encoding` header says what they are).
- After an error (a missing or damaged commit, a cancelled walk) the
  iterator returns it once and then ends.
- Bad revision arguments fail at `log(...)`, before the first commit.

Path limiting, `grep`/`author`/`committer` filters, the mailmap, merge
bases, `describe` and blame are in the [history guide](history.md);
commits as text (`--pretty`/`--format`), notes and reflogs in the
[pretty guide](pretty.md).

## Status

`status` computes what `git status --short` shows, as data:

```rust,no_run
use ferabido::{Change, Repository, State, StatusOptions, UntrackedFiles};

fn main() -> ferabido::Result<()> {
    let repo = Repository::open(".")?;
    let status = repo.status(StatusOptions::new().untracked_files(UntrackedFiles::All))?;

    println!("HEAD: {:?}", status.head.shorthand());
    if status.is_clean() {
        println!("nothing to commit, working tree clean");
    }
    for entry in &status.entries {
        match entry.state {
            State::Tracked { index, worktree } => {
                if index != Change::Unmodified {
                    println!("staged:    {:?} {}", index, entry.path);
                }
                if worktree != Change::Unmodified {
                    println!("unstaged:  {:?} {}", worktree, entry.path);
                }
            }
            State::Conflicted(how) => println!("conflict:  {:?} {}", how, entry.path),
            State::Untracked => println!("untracked: {}", entry.path),
            _ => {}
        }
        // Or the two letters of `git status --short`:
        let [x, y] = entry.code();
        println!("{}{} {}", x as char, y as char, entry.path);
    }

    // Anything the git command would have warned about on the way.
    for diagnostic in repo.take_diagnostics() {
        eprintln!("{diagnostic}");
    }
    Ok(())
}
```

- Entries come in the order of `git status --short`: tracked and conflicted
  paths sorted by name, then untracked paths sorted by name. Paths are
  relative to the top of the work tree, with `/`.
- `UntrackedFiles::No` skips the search for untracked files (the fastest
  status), `Normal` (default) collapses untracked directories into one
  entry ending in `/`, `All` lists every file.
- `status` only reads. It does not refresh the cached file times in the
  index as `git status` does, so on a work tree whose index is stale every
  call has to read and hash the files the cached times do not prove
  unchanged.
- A bare repository gives `Error::BareRepository`.

Renames (`StatusOptions::renames`), the upstream with ahead/behind
(`Status::upstream`), the operation in progress (`Status::operation`) and
what changed inside submodules (`StatusEntry::submodule`) are described in
the [status guide](status.md). Files that have to be read are compared after
their conversions: filter drivers (`filter.<name>.clean`/`.process`), line
endings, `ident` and `working-tree-encoding` (see the
[work tree content](worktree_content.md) guide).

## Cancelling from another thread

`status`, `log` and the other long operations (`diff`, `grep`, `blame`,
transfer, `gc`, `repack`, `prune`, `commit_graph_write`,
`multi_pack_index_write`, `maintenance_run_with`, `maintenance_run_auto`,
`fsck`) take a `Cancel` token. Clone it, give one copy to the
operation and keep the other; `cancel()` makes the operation return
`Error::Cancelled` at its next check (between commits of a log, between
entries and directories of a status). `Cancel` is a shared atomic flag:
cloning and checking are cheap, and any thread can cancel.

```rust,no_run
use std::time::Duration;

use ferabido::{Cancel, Error, LogOptions, Repository};

fn main() -> ferabido::Result<()> {
    let repo = Repository::open(".")?;
    let cancel = Cancel::new();

    // Somebody else decides when to stop: here a timer thread, in an
    // editor the user moving on, in a server a closed connection.
    let stopper = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        stopper.cancel();
    });

    let mut seen = 0usize;
    // Starting the walk already reads the commits it starts from, so the
    // call itself can return `Error::Cancelled` as well.
    let walk = match repo.log(LogOptions::new().cancel(cancel)) {
        Ok(walk) => walk,
        Err(Error::Cancelled) => return Ok(()),
        Err(e) => return Err(e),
    };
    for commit in walk {
        match commit {
            Ok(_) => seen += 1,
            Err(Error::Cancelled) => {
                println!("stopped after {seen} commits");
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
    println!("walked all {seen} commits");
    Ok(())
}
```

A token stays cancelled; use a new one for the next operation. Nothing is
left half done: reading operations have nothing to undo, and writing
operations take their locks with guards that are released on the way
out.

The writing operations take a token too: `add`, `remove`, `rename`,
`restore`, `commit`, `create_branch_with`, `create_tag`, `switch`,
`add_worktree`, `merge`, `cherry_pick`, `revert`, `rebase`, `apply` and
`am`, and the listing of `for_each_ref`, and the stash operations through
`StashOptions::cancel` and `StashApplyOptions::cancel`. `reset_with`,
`delete_branch_with`, `rename_branch_with` and `delete_tag_with` take it
in their options (`ResetOptions::cancel`, `DeleteBranchOptions::cancel`,
`RenameBranchOptions::cancel`, `DeleteTagOptions::cancel`); the stash
operations without an options type have a `_with` form that takes the
token: `stash_drop_with`, `stash_clear_with`, `stash_store_with` and
`stash_branch_with`. The sparse checkout methods take it in
`SparseCheckoutOptions::cancel` (`sparse_checkout_disable_with` for
`disable`; `sparse_checkout_list` only reads one file and takes none).
They check it before they
start and again before they write, so a cancelled one leaves the
repository as it was. A sequence of picks and a rebase check it before each commit: they
stop with `Error::Cancelled` and stay in progress, to be continued with
`continue_operation` or undone with `abort_operation`. `maintenance_run_with`
and `maintenance_run_auto` check it before each task (and hand it to `gc`
and `commit-graph`); the tasks done before stay done.

```rust,no_run
use ferabido::{AddOptions, Cancel, Error, RebaseOptions, Repository};

fn main() -> ferabido::Result<()> {
    let repo = Repository::open(".")?;
    let cancel = Cancel::new();
    match repo.add(["."], AddOptions::new().cancel(cancel.clone())) {
        Err(Error::Cancelled) => println!("nothing was staged"),
        other => println!("{other:?}"),
    }
    let options = ferabido::ResetOptions::new().cancel(cancel.clone());
    match repo.reset_with("HEAD~1", ferabido::ResetMode::Hard, [] as [&str; 0], options) {
        Err(Error::Cancelled) => println!("HEAD, index and work tree unchanged"),
        other => println!("{other:?}"),
    }
    match repo.rebase(&RebaseOptions::new("main").cancel(cancel)) {
        Err(Error::Cancelled) if repo.operation().is_some() => {
            // Stopped between two commits: finish it later.
            repo.continue_operation()?;
        }
        other => println!("{other:?}"),
    }
    Ok(())
}
```

`head`, `find_reference`, `references` and `rev_parse` take no token; they
do a bounded amount of work.

Transfer and maintenance also take `Progress` and `Messages` callbacks
(called on the calling thread, at coarse granularity) and fetch and push
a `Credentials` callback; see the [transfer](transfer.md),
[credentials](credentials.md) and [maintenance](maintenance.md) guides.

Progress meters (`Meters`) draw their lines into a `Sink`, the shared
handle to a `Messages` receiver: the pieces arrive as
`MessageLevel::Partial` text with the `\r` that redraws a line and the
final line feed, so writing them one after another to a terminal shows
what `git` shows.

```rust
use std::sync::{Arc, Mutex};

use ferabido::{MessageLevel, Messages, Meters, Sink};

#[derive(Default)]
struct Screen(Mutex<String>);

impl Messages for Screen {
    fn message(&self, level: MessageLevel, text: &str) {
        if level == MessageLevel::Partial {
            self.0.lock().unwrap().push_str(text);
        }
    }
}

let screen = Arc::new(Screen::default());
// 80 columns; give `meters` to `FetchOptions::meters`, `CloneOptions`,
// the maintenance options, ...
let meters = Meters::new(Sink::new(screen.clone()), 80);
assert!(meters.is_shown());
```

## Sharing a handle between threads

`Repository` is `Send + Sync` and every operation takes `&self`. Open once,
use from as many threads as you like:

```rust,no_run
use ferabido::{LogOptions, Repository, StatusOptions};

fn main() -> ferabido::Result<()> {
    let repo = Repository::open(".")?;
    std::thread::scope(|s| {
        let status = s.spawn(|| repo.status(StatusOptions::new()));
        let log = s.spawn(|| repo.log(LogOptions::new().max_count(100)).map(Iterator::count));
        let status = status.join().expect("status thread")?;
        let commits = log.join().expect("log thread")?;
        println!("{} changed paths, {commits} commits", status.entries.len());
        Ok(())
    })
}
```

For an async runtime, move an `Arc<Repository>` into the runtime's blocking
pool (`spawn_blocking`); there is no async API.

## Errors

Every call returns `ferabido::Result<T>`, with one error enum, `ferabido::Error`
(`#[non_exhaustive]`: new variants can come in minor versions, so a `match`
needs a catch-all arm).

| Variant | When |
|---|---|
| `NotARepository { path, message }` | no repository at (or, for `discover`, above) the path |
| `Open { path, message, diagnostics }` | a repository was found but cannot be used: unknown format version or extension, owned by another user (`safe.directory`), a broken `.git` file |
| `Config { message }` | configuration that cannot be read or a value that is not valid for its key |
| `BareRepository` | the operation needs a work tree |
| `RevisionNotFound { spec }` | a revision expression names nothing |
| `Revision { spec, message, diagnostics }` | a revision cannot be resolved for a reason git reports (ambiguous, reflog too short, no upstream, wrong type) |
| `InvalidRefName { name }` | a reference name that is not valid or cannot be represented yet |
| `ObjectNotFound { id }` | an object something points to is missing |
| `Corrupt { message, source }` | an object, the index or a reference is damaged |
| `Io { path, source }` | a file system operation failed |
| `Unsupported { feature, detail }` | the repository needs something this version cannot do; returned instead of an answer that could be wrong |
| `Cancelled` | the `Cancel` token was cancelled |
| `Create { .. }` | `init` or `clone` cannot create the repository |
| `Conversion { .. }`, `InvalidAttribute { .. }` | content conversion failed (a `required` filter driver); an attribute name that is not valid |
| `InvalidArgument { .. }` | an argument of the call is not valid (a pathspec, a pattern, a format) |
| `NoName { .. }`, `PathNotFound { .. }` | `describe` found no name; `blame` of a path that is not in the commit |
| `Locked { .. }` | another writer holds a lock file (`index.lock`, a reference lock); nothing was changed |
| `Conflict { .. }`, `ReferenceNotFound { .. }`, `Refused { .. }` | a writing operation refuses: local changes in the way, a branch that exists or does not, an operation in progress |
| `HookFailed { .. }`, `NothingToCommit` | a hook refused (exit code 1); a commit would record no change (exit code 1) |
| `Credential { .. }`, `Authentication { .. }`, `Network { .. }`, `Transfer { .. }` | fetch, push and clone: no credential, login refused, connection failed, other failures |
| `Maintenance { .. }` | `gc`, `repack`, `prune`, ... stopped before they could lose data |
| `OutsideSparse { .. }` | `remove` left paths alone that lie outside the sparse checkout; the others were removed (exit code 1) |

- `Display` is git's message for the situation, the text git prints after
  `fatal: `. A command line client prints `error.diagnostics()`, then
  `fatal: {error}`, and exits with `error.exit_code()` (128; 130 for
  `Cancelled`; 1 for `HookFailed`, `NothingToCommit` and `OutsideSparse`). That is exactly what `ferabido-cli/src/library.rs` does.
- The error of the crate below, where there is one, is available through
  `std::error::Error::source()`. Its type is not part of the API.
- Warnings that did not stop the operation (git's `warning:` and `error:`
  lines) are collected on the handle: `Repository::take_diagnostics()`
  returns and clears them. Each `Diagnostic` has a `level` and a `text`;
  `Display` adds git's prefix (`warning: `, `error: `, `hint: `).

```rust,no_run
use ferabido::{Error, OpenOptions};

fn branch_tip(path: &str, branch: &str) -> Result<Option<ferabido::ObjectId>, String> {
    let repo = match OpenOptions::isolated().open(path) {
        Ok(repo) => repo,
        Err(Error::NotARepository { .. }) => return Ok(None),
        Err(e) => {
            let mut text = String::new();
            for d in e.diagnostics() {
                text.push_str(&format!("{d}\n"));
            }
            return Err(format!("{text}fatal: {e}"));
        }
    };
    match repo.rev_parse(format!("refs/heads/{branch}")) {
        Ok(id) => Ok(Some(id)),
        Err(Error::RevisionNotFound { .. }) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

fn main() {
    println!("{:?}", branch_tip("/srv/git/project.git", "main"));
}
```

## Further areas

| Area | Guide |
|---|---|
| Replace refs, grafts, shallow, commit-graph | [revisions](revisions.md) |
| Paths and filters in `log`, merge bases, `describe`, blame | [history](history.md) |
| Commits as text, notes, reflogs, signatures, shortlog, name-rev | [pretty](pretty.md) |
| References as text (`for_each_ref`) | [ref_filter](ref_filter.md) |
| Status in detail, refreshing the index | [status](status.md) |
| Attributes and content conversion | [worktree_content](worktree_content.md) |
| Diff | [diff](diff.md) |
| Search (`grep`), also untracked files, plain directories and submodules | [grep](grep.md) |
| Archives (tar, tar.gz, zip) of a tree-ish to a writer | [archive](archive.md) |
| Add, remove, rename, commit (signing, hooks, rerere, automatic maintenance), reset, restore, `attr:` pathspecs | [index-and-commit](index-and-commit.md) |
| Stash, also `--patch` | [stash](stash.md) |
| Sparse checkout: what each operation does, changing the patterns | [sparse](sparse.md) |
| Branches, tags, switch, worktrees, transactions | [branches](branches.md) |
| Merge (custom strategies, hooks, autostash), cherry-pick, revert, rebase (both back ends, every option), notes, `post-rewrite`, rerere | [merge](merge.md) |
| Applying patches, `am` | [apply](apply.md) |
| Bisect, also `run`, `replay` and `visualize` | [bisect](bisect.md) |
| Remotes (legacy files too), fetch, push, pull, clone, submodules (`update`, `foreach`, `sync`, `deinit`) | [transfer](transfer.md) |
| Credentials | [credentials](credentials.md) |
| gc, repack, prune, commit-graph, multi-pack index, the tasks of `git maintenance`, automatic maintenance, fsck | [maintenance](maintenance.md) |

What stays with the command line (features that need a terminal) and
the open performance work are listed in the
[API roadmap](api-roadmap.md#remaining-work).
