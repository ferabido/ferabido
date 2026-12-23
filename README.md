# Ferabido

**A Git-compatible version control system written in Rust.**

Ferabido (`ferabido`, short `fer`) is an unofficial, native reimplementation of
[Git](https://git-scm.com/) in Rust: same repository format, same wire protocol,
same command line. The goal is a drop-in replacement for the `git` command,
client and server side, that interoperates byte-for-byte with existing
repositories and hosts (GitHub, Gitea, Forgejo, GitLab). It is also usable as a
Rust library ([`ferabido-lib`](crates/ferabido-lib/)).

The name is a play on the Esperanto *ferarbido*, "iron offshoot": an offshoot of
Git, grown in Rust.

**What works today:** ferabido passes git's own test suite. Every case that the
reference git passes, ferabido passes too, with every `git` call in the test
running ferabido (strict mode): 34,429 of 34,429 cases in the latest CI run. 149 of git's 161
commands are native, the other 12 are programs git ships separately and ferabido runs
through. A small set of [exceptions](#exceptions-and-hand-offs)
(legacy bridges such as `git svn`, Windows shell tools, a few deliberate
differences) is handled in a defined way and documented below. The
[compatibility table](#compatibility-with-git) lists every command.

Status: Linux is fully verified. Windows and macOS are targeted and being
verified ([platforms](docs/platforms.md)). The library API
([`crates/ferabido-lib`](crates/ferabido-lib/)) is in an early stage, and performance against
git is being measured ([`bench/`](bench/)) but is not claimed. The roadmap lives in the
[epics](https://github.com/ferabido/ferabido/issues?q=label%3Aepic) and
[milestones](https://github.com/ferabido/ferabido/milestones).

ferabido is developed as a **clean-room implementation** under the MIT license. It is
written from git's public documentation and from the observable behaviour of the
`git` binary, never from git's GPL source code. See [CLEANROOM.md](CLEANROOM.md).

> [!IMPORTANT]
> **Ferabido is not Git.** Ferabido is an independent reimplementation of git written
> from scratch in Rust. It is **not** the official git, not a fork of it, and not
> affiliated with, endorsed by or supported by the Git project or Software Freedom
> Conservancy. "Git" is a trademark of Software Freedom Conservancy and is used
> here only to describe compatibility. Report ferabido bugs here, never to the git
> mailing list. The official git lives at <https://git-scm.com/>.

## Installing

```sh
cargo install --locked ferabido      # from a checkout: cargo install --path crates/ferabido-cli
```

This installs the program `ferabido`. Ferabido also answers to the short
name `fer`: create a link with that name, e.g. `ln -s ferabido ~/.local/bin/fer`.

Ferabido does not install itself as `git` on its own. To use it as a drop-in
replacement, let it create the links (and remove them again at any time):

```sh
ferabido setup --as-git          # git, git-upload-pack, ... next to ferabido
ferabido setup --as-git --undo   # back to the previous git
```

See [docs/as-git.md](docs/as-git.md) for what it creates, `PATH` and
Windows.

## Directory layout

| Path | Contents |
|---|---|
| `crates/ferabido-cli/` | The program (package `ferabido`, binary `ferabido`): command-line front end, one file per command in `src/commands/` |
| `crates/ferabido-lib/` | ferabido as a library: the documented API for Rust programs ([ADR 0005](docs/adr/0005-library-api.md)) |
| `crates/ferabido-options/` | Option parser with git's parse-options semantics |
| `crates/` | Library crates, one per subsystem (objects, packs, refs, index, protocol, ...) |
| `conformance.lock` | Pinned commit of the conformance suite ([ferabido/conformance](https://github.com/ferabido/conformance), GPL-2.0, separate repository) |
| `docs/` | Design notes and architecture decision records |
| `docs/library/` | Using ferabido as a Rust library: [overview](docs/library/README.md), getting started, architecture, roadmap |
| `scripts/fetch-upstream.sh` | Fetches the reference git version into `upstream/git` (not committed) |
| `bench/` | Benchmark suite ferabido vs. git (hyperfine) and results per version |
| `scripts/check-*.sh` | License guards run in CI: SPDX headers, banned dependencies, DCO sign-off |
| `scripts/compat-table.py` | Generates the compatibility table below from conformance results |
| `deny.toml` | cargo-deny policy: license allowlist, banned crates (ADR 0002), crates.io only |
| `upstream/git/` | Local copy of upstream git: documentation, reference binary, test suite |
| `CLEANROOM.md` | Rules for what sources may be used |
| `CONTRIBUTING.md` | How to contribute: clean-room rules, DCO sign-off, building and testing |
| `THIRD-PARTY-NOTICES.md` | Copyright notices for adapted code (gitoxide) |

## Compatibility with git

Every command of git's command list, with ferabido's status and how much of git's
own test suite for it passes when every git call runs ferabido (strict mode of
[ferabido-conformance](https://github.com/ferabido/conformance)). The table
is generated by [`scripts/compat-table.py`](scripts/compat-table.py) from a
Conformance run on `main` and refreshed with each integration batch; the raw
numbers are in
[`docs/compat/compat.json`](docs/compat/compat.json).

<!-- compat-table:start -->
Generated by `scripts/compat-table.py` from the [Conformance run 46994813693](https://github.com/ferabido/ferabido/actions/runs/46994813693) of 2026-12-02, ferabido [`8c765950f2be`](https://github.com/ferabido/ferabido/commit/8c765950f2bef0e8076c0cb6739369f35f17336d); reference git v2.56.1. Do not edit by hand.

**149 of 161** git commands are implemented natively, 12 are handed off to an installed git program ([how](#exceptions-and-hand-offs)). **146** commands pass all of their git test cases. Strict mode passes **34,429 of 34,429** valid test cases (100.0 %) from 1060 ported test scripts.

Since the previous table (ferabido `d71620664852`): strict pass +2,435, valid cases +2,424, native commands +1.

Legend: ✅ implemented and 100 % of the valid strict cases pass · 🟢 ≥ 95 % · 🟡 50–95 % · 🟠 < 50 % · ⚪ implemented, no ported tests · ↪ handed off to an installed git program, see [Exceptions and hand-offs](#exceptions-and-hand-offs) · ❌ not implemented (issue linked). *git tests (valid)*: cases of git's test suite that pass against the reference git and are attributed to the command (by the script name, otherwise by the most specific command the case calls); each case counts once. *strict pass*: cases that pass with every git call running ferabido.

| git command | ferabido | git tests (valid) | strict pass | % |
|---|:-:|--:|--:|--:|
| **All commands** | 149/161 native | **34,429** | **34,429** | **100.0 %** |
| ***Main porcelain commands*** | | | | |
| `git add` | ✅ | 612 | 612 | 100.0 % |
| `git am` | ✅ | 196 | 196 | 100.0 % |
| `git archive` | ✅ | 213 | 213 | 100.0 % |
| `git backfill` | ✅ | 29 | 29 | 100.0 % |
| `git bisect` | ✅ | 127 | 127 | 100.0 % |
| `git branch` | ✅ | 354 | 354 | 100.0 % |
| `git bundle` | ✅ | 54 | 54 | 100.0 % |
| `git checkout` | ✅ | 1,267 | 1,267 | 100.0 % |
| `git cherry-pick` | ✅ | 256 | 256 | 100.0 % |
| `git citool` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | no tests | – | – |
| `git clean` | ✅ | 321 | 321 | 100.0 % |
| `git clone` | ✅ | 599 | 599 | 100.0 % |
| `git commit` | ✅ | 385 | 385 | 100.0 % |
| `git describe` | ✅ | 141 | 141 | 100.0 % |
| `git diff` | ✅ | 1,880 | 1,880 | 100.0 % |
| `git fetch` | ✅ | 933 | 933 | 100.0 % |
| `git format-patch` | ✅ | 281 | 281 | 100.0 % |
| `git gc` | ✅ | 57 | 57 | 100.0 % |
| `gitk` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | no tests | – | – |
| `git grep` | ✅ | 383 | 383 | 100.0 % |
| `git gui` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | no tests | – | – |
| `git history` | ✅ | 101 | 101 | 100.0 % |
| `git init` | ✅ | 331 | 331 | 100.0 % |
| `git log` | ✅ | 897 | 897 | 100.0 % |
| `git maintenance` | ✅ | 83 | 83 | 100.0 % |
| `git merge` | ✅ | 630 | 630 | 100.0 % |
| `git mv` | ✅ | 108 | 108 | 100.0 % |
| `git notes` | ✅ | 344 | 344 | 100.0 % |
| `git pull` | ✅ | 221 | 221 | 100.0 % |
| `git push` | ✅ | 447 | 447 | 100.0 % |
| `git range-diff` | ✅ | 51 | 51 | 100.0 % |
| `git rebase` | ✅ | 1,048 | 1,048 | 100.0 % |
| `git reset` | ✅ | 258 | 258 | 100.0 % |
| `git restore` | ✅ | 50 | 50 | 100.0 % |
| `git revert` | ✅ | 44 | 44 | 100.0 % |
| `git rm` | ✅ | 135 | 135 | 100.0 % |
| `scalar` | ✅ | 36 | 36 | 100.0 % |
| `git shortlog` | ✅ | 67 | 67 | 100.0 % |
| `git show` | ✅ | 89 | 89 | 100.0 % |
| `git sparse-checkout` | ✅ | 206 | 206 | 100.0 % |
| `git stash` | ✅ | 224 | 224 | 100.0 % |
| `git status` | ✅ | 443 | 443 | 100.0 % |
| `git submodule` | ✅ | 535 | 535 | 100.0 % |
| `git switch` | ✅ | 26 | 26 | 100.0 % |
| `git tag` | ✅ | 309 | 309 | 100.0 % |
| `git worktree` | ✅ | 406 | 406 | 100.0 % |
| ***Ancillary commands: manipulators*** | | | | |
| `git config` | ✅ | 984 | 984 | 100.0 % |
| `git fast-export` | ✅ | 90 | 90 | 100.0 % |
| `git fast-import` | ✅ | 388 | 388 | 100.0 % |
| `git filter-branch` | ✅ | 56 | 56 | 100.0 % |
| `git mergetool` | ✅ | 34 | 34 | 100.0 % |
| `git pack-refs` | ✅ | 93 | 93 | 100.0 % |
| `git prune` | ✅ | 55 | 55 | 100.0 % |
| `git reflog` | ✅ | 135 | 135 | 100.0 % |
| `git refs` | ✅ | 634 | 634 | 100.0 % |
| `git remote` | ✅ | 233 | 233 | 100.0 % |
| `git repack` | ✅ | 242 | 242 | 100.0 % |
| `git replace` | ✅ | 41 | 41 | 100.0 % |
| ***Ancillary commands: interrogators*** | | | | |
| `git annotate` | ✅ | 120 | 120 | 100.0 % |
| `git blame` | ✅ | 377 | 377 | 100.0 % |
| `git bugreport` | ✅ | 16 | 16 | 100.0 % |
| `git count-objects` | ✅ | 16 | 16 | 100.0 % |
| `git diagnose` | ✅ | 8 | 8 | 100.0 % |
| `git difftool` | ✅ | 98 | 98 | 100.0 % |
| `git fsck` | ✅ | 218 | 218 | 100.0 % |
| `gitweb` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | 160 | 160 | 100.0 % |
| `git help` | ✅ | 200 | 200 | 100.0 % |
| `git instaweb` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | 4 | 4 | 100.0 % |
| `git merge-tree` | ✅ | 69 | 69 | 100.0 % |
| `git rerere` | ✅ | 43 | 43 | 100.0 % |
| `git show-branch` | ✅ | 30 | 30 | 100.0 % |
| `git verify-commit` | ✅ | 33 | 33 | 100.0 % |
| `git verify-tag` | ✅ | 33 | 33 | 100.0 % |
| `git version` | ⚪ | no tests | – | – |
| `git whatchanged` | ✅ | 1 | 1 | 100.0 % |
| ***Interacting with others*** | | | | |
| `git archimport` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | no tests | – | – |
| `git cvsexportcommit` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | 16 | 16 | 100.0 % |
| `git cvsimport` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | 30 | 30 | 100.0 % |
| `git cvsserver` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | 99 | 99 | 100.0 % |
| `git imap-send` | ✅ | 3 | 3 | 100.0 % |
| `git p4` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | 375 | 375 | 100.0 % |
| `git quiltimport` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | 4 | 4 | 100.0 % |
| `git request-pull` | ✅ | 19 | 19 | 100.0 % |
| `git send-email` | ✅ | 216 | 216 | 100.0 % |
| `git svn` | ↪ [#710](https://github.com/ferabido/ferabido/issues/710) | 452 | 452 | 100.0 % |
| ***Low-level commands: manipulators*** | | | | |
| `git apply` | ✅ | 484 | 484 | 100.0 % |
| `git checkout-index` | ✅ | 58 | 58 | 100.0 % |
| `git commit-graph` | ✅ | 154 | 154 | 100.0 % |
| `git commit-tree` | ✅ | 34 | 34 | 100.0 % |
| `git hash-object` | ✅ | 92 | 92 | 100.0 % |
| `git index-pack` | ✅ | 57 | 57 | 100.0 % |
| `git merge-file` | ✅ | 44 | 44 | 100.0 % |
| `git merge-index` | ✅ | 10 | 10 | 100.0 % |
| `git mktag` | ✅ | 153 | 153 | 100.0 % |
| `git mktree` | ✅ | 36 | 36 | 100.0 % |
| `git multi-pack-index` | ✅ | 168 | 168 | 100.0 % |
| `git pack-objects` | ✅ | 236 | 236 | 100.0 % |
| `git prune-packed` | ✅ | 37 | 37 | 100.0 % |
| `git read-tree` | ✅ | 325 | 325 | 100.0 % |
| `git replay` | ✅ | 58 | 58 | 100.0 % |
| `git symbolic-ref` | ✅ | 155 | 155 | 100.0 % |
| `git unpack-objects` | ✅ | 17 | 17 | 100.0 % |
| `git update-index` | ✅ | 125 | 125 | 100.0 % |
| `git update-ref` | ✅ | 436 | 436 | 100.0 % |
| `git write-tree` | ✅ | 39 | 39 | 100.0 % |
| ***Low-level commands: interrogators*** | | | | |
| `git cat-file` | ✅ | 412 | 412 | 100.0 % |
| `git cherry` | ✅ | 8 | 8 | 100.0 % |
| `git diff-files` | ✅ | 26 | 26 | 100.0 % |
| `git diff-index` | ✅ | 59 | 59 | 100.0 % |
| `git diff-pairs` | ✅ | 10 | 10 | 100.0 % |
| `git diff-tree` | ✅ | 17 | 17 | 100.0 % |
| `git for-each-ref` | ✅ | 621 | 621 | 100.0 % |
| `git for-each-repo` | ✅ | 8 | 8 | 100.0 % |
| `git format-rev` | ✅ | 1 | 1 | 100.0 % |
| `git get-tar-commit-id` | ✅ | 2 | 2 | 100.0 % |
| `git last-modified` | ✅ | 31 | 31 | 100.0 % |
| `git ls-files` | ✅ | 1,156 | 1,156 | 100.0 % |
| `git ls-remote` | ✅ | 153 | 153 | 100.0 % |
| `git ls-tree` | ✅ | 164 | 164 | 100.0 % |
| `git merge-base` | ✅ | 38 | 38 | 100.0 % |
| `git name-rev` | ✅ | 3 | 3 | 100.0 % |
| `git pack-redundant` | ✅ | 24 | 24 | 100.0 % |
| `git repo` | ✅ | 56 | 56 | 100.0 % |
| `git rev-list` | ✅ | 1,437 | 1,437 | 100.0 % |
| `git rev-parse` | ✅ | 705 | 705 | 100.0 % |
| `git show-index` | ✅ | 46 | 46 | 100.0 % |
| `git show-ref` | ✅ | 196 | 196 | 100.0 % |
| `git unpack-file` | ✅ | 3 | 3 | 100.0 % |
| `git var` | ✅ | 91 | 91 | 100.0 % |
| `git verify-pack` | ✅ | 33 | 33 | 100.0 % |
| ***Low-level commands: syncing repositories*** | | | | |
| `git daemon` | ✅ | 29 | 29 | 100.0 % |
| `git fetch-pack` | ✅ | 371 | 371 | 100.0 % |
| `git http-backend` | ✅ | 44 | 44 | 100.0 % |
| `git send-pack` | ✅ | 34 | 34 | 100.0 % |
| `git update-server-info` | ✅ | 23 | 23 | 100.0 % |
| ***Low-level commands: internal helpers (sync)*** | | | | |
| `git http-fetch` | ✅ | 64 | 64 | 100.0 % |
| `git http-push` | ✅ | 18 | 18 | 100.0 % |
| `git receive-pack` | ✅ | 13 | 13 | 100.0 % |
| `git shell` | ✅ | 5 | 5 | 100.0 % |
| `git upload-archive` | ✅ | 3 | 3 | 100.0 % |
| `git upload-pack` | ✅ | 80 | 80 | 100.0 % |
| ***Low-level commands: internal helpers*** | | | | |
| `git check-attr` | ✅ | 52 | 52 | 100.0 % |
| `git check-ignore` | ✅ | 397 | 397 | 100.0 % |
| `git check-mailmap` | ✅ | 13 | 13 | 100.0 % |
| `git check-ref-format` | ✅ | 111 | 111 | 100.0 % |
| `git column` | ✅ | 19 | 19 | 100.0 % |
| `git credential` | ✅ | 81 | 81 | 100.0 % |
| `git credential-cache` | ✅ | 55 | 55 | 100.0 % |
| `git credential-store` | ✅ | 68 | 68 | 100.0 % |
| `git fmt-merge-msg` | ✅ | 41 | 41 | 100.0 % |
| `git hook` | ✅ | 95 | 95 | 100.0 % |
| `git interpret-trailers` | ✅ | 103 | 103 | 100.0 % |
| `git mailinfo` | ✅ | 55 | 55 | 100.0 % |
| `git mailsplit` | ✅ | 3 | 3 | 100.0 % |
| `git merge-one-file` | ✅ | 2 | 2 | 100.0 % |
| `git patch-id` | ✅ | 29 | 29 | 100.0 % |
| `git sh-i18n` | ⚪ | no tests | – | – |
| `git sh-setup` | ⚪ | no tests | – | – |
| `git stripspace` | ✅ | 34 | 34 | 100.0 % |
| `git url-parse` | ✅ | 56 | 56 | 100.0 % |
| ***Aliases (listed for completion only)*** | | | | |
| `git stage` | ✅ | 1 | 1 | 100.0 % |
| ***Built-ins and helpers outside command-list.txt*** | | | | |
| `git checkout--worker` | ✅ | 3 | 3 | 100.0 % |
| `git credential-cache--daemon` | ✅ | 3 | 3 | 100.0 % |
| `git difftool--helper` | ⚪ | no tests | – | – |
| `git fsck-objects` | ✅ | 1 | 1 | 100.0 % |
| `git fsmonitor--daemon` | ✅ | 32 | 32 | 100.0 % |
| `git init-db` | ✅ | 4 | 4 | 100.0 % |
| `git merge-octopus` | ✅ | 7 | 7 | 100.0 % |
| `git merge-ours` | ✅ | 10 | 10 | 100.0 % |
| `git merge-recursive` | ✅ | 77 | 77 | 100.0 % |
| `git merge-recursive-ours` | ✅ | 3 | 3 | 100.0 % |
| `git merge-recursive-theirs` | ✅ | 3 | 3 | 100.0 % |
| `git merge-resolve` | ✅ | 6 | 6 | 100.0 % |
| `git merge-subtree` | ✅ | 15 | 15 | 100.0 % |
| `git pickaxe` | ✅ | 1 | 1 | 100.0 % |
| `git remote-ext` | ✅ | 3 | 3 | 100.0 % |
| `git remote-fd` | ✅ | 3 | 3 | 100.0 % |
| `git remote-http` | ✅ | 8 | 8 | 100.0 % |
| `git remote-https` | ⚪ | no tests | – | – |
| `git submodule--helper` | ✅ | 3 | 3 | 100.0 % |
| `git subtree` | ✅ | 73 | 73 | 100.0 % |
| `git upload-archive--writer` | ✅ | 1 | 1 | 100.0 % |
| ***Cases that call no git command (by git's test family)*** | | | | |
| t0xxx: the absolute basics and global stuff | ✅ | 2,446 | 2,446 | 100.0 % |
| t1xxx: the basic commands concerning database | ✅ | 32 | 32 | 100.0 % |
| t2xxx: the basic commands concerning the working tree | ✅ | 6 | 6 | 100.0 % |
| t3xxx: the other basic commands | ✅ | 783 | 783 | 100.0 % |
| t4xxx: the diff commands | ✅ | 3 | 3 | 100.0 % |
| t5xxx: the pull and exporting commands | ✅ | 76 | 76 | 100.0 % |
| t6xxx: the revision tree commands | ✅ | 26 | 26 | 100.0 % |
| t7xxx: the porcelainish commands concerning the working tree | ✅ | 8 | 8 | 100.0 % |
| t9xxx: the git tools | ✅ | 74 | 74 | 100.0 % |

<details><summary>Changed since the previous table (88 commands)</summary>

`add` 587/587 → 612/612 · `apply` 476/476 → 484/484 · `archive` 211/211 → 213/213 · `bisect` 120/120 → 127/127 · `blame` 376/376 → 377/377 · `branch` 336/336 → 354/354 · `bundle` 52/52 → 54/54 · `cat-file` 406/406 → 412/412 · `check-ignore` 395/395 → 397/397 · `check-ref-format` 5/5 → 111/111 · `checkout` 1,259/1,259 → 1,267/1,267 · `checkout-index` 57/57 → 58/58 · `cherry-pick` 253/253 → 256/256 · `clean` 313/313 → 321/321 · `clone` 583/583 → 599/599 · `commit` 378/378 → 385/385 · `commit-tree` 27/27 → 34/34 · `config` 941/941 → 984/984 · `cvsexportcommit` 0/0 → 16/16 · `cvsimport` 0/0 → 30/30 · `cvsserver` 0/0 → 99/99 · `describe` 134/134 → 141/141 · `diagnose` 7/7 → 8/8 · `diff` 1,851/1,851 → 1,880/1,880 · `diff-files` 25/25 → 26/26 · `diff-index` 54/54 → 59/59 · `diff-tree` 12/12 → 17/17 · `fast-import` 386/386 → 388/388 · `fetch` 924/924 → 933/933 · `for-each-ref` 539/539 → 621/621 · `format-patch` 279/279 → 281/281 · `gc` 51/51 → 57/57 · `grep` 375/375 → 383/383 · `hash-object` 91/91 → 92/92 · `help` 197/197 → 200/200 · `history` 99/99 → 101/101 · `hook` 92/92 → 95/95 · `index-pack` 56/56 → 57/57 · `init` 303/303 → 331/331 · `instaweb` 0/4 → 4/4 · `log` 834/835 → 897/897 · `ls-files` 1,130/1,130 → 1,156/1,156 · `ls-remote` 142/142 → 153/153 · `ls-tree` 158/158 → 164/164 · `merge` 618/618 → 630/630 · `mktree` 35/35 → 36/36 · `mv` 107/107 → 108/108 · `notes` 340/340 → 344/344 · `p4` 0/0 → 375/375 · `pack-objects` 233/233 → 236/236 · `pack-refs` 88/88 → 93/93 · `prune` 54/54 → 55/55 · `pull` 204/204 → 221/221 · `push` 439/439 → 447/447 · `quiltimport` 0/4 → 4/4 · `read-tree` 324/324 → 325/325 · `rebase` 1,009/1,009 → 1,048/1,048 · `reflog` 134/134 → 135/135 · `refs` 633/633 → 634/634 · `remote` 179/179 → 233/233 · `repack` 235/235 → 242/242 · `request-pull` 14/14 → 19/19 · `reset` 106/106 → 258/258 · `rev-list` 1,441/1,441 → 1,437/1,437 · `rev-parse` 634/634 → 705/705 · `revert` 40/40 → 44/44 · `rm` 126/126 → 135/135 · `send-email` 215/215 → 216/216 · `shortlog` 58/58 → 67/67 · `show` 79/79 → 89/89 · `show-ref` 181/181 → 196/196 · `sparse-checkout` 200/200 → 206/206 · `stash` 220/220 → 224/224 · `status` 432/432 → 443/443 · `submodule` 503/503 → 535/535 · `svn` 0/0 → 452/452 · `switch` 25/25 → 26/26 · `symbolic-ref` 152/152 → 155/155 · `tag` 279/279 → 309/309 · `unpack-objects` 16/16 → 17/17 · `update-index` 118/118 → 125/125 · `update-ref` 433/433 → 436/436 · `var` 90/90 → 91/91 · `worktree` 402/402 → 406/406 · `write-tree` 32/32 → 39/39 · `gitk` 0/0 → 0/0 · `gitweb` 0/0 → 160/160 · `scalar` 35/35 → 36/36

</details>
<!-- compat-table:end -->

## Exceptions and hand-offs

ferabido passes every case of git's test suite that the reference git passes, with
a few cases handled in a defined way. This section lists all of them.

| What | How ferabido handles it | Why |
|---|---|---|
| Foreign-system bridges: `git svn`, `git p4`, `git cvsimport`, `git cvsexportcommit`, `git cvsserver`, `git archimport` | Handed off to an installed `git-<name>` program (`git --exec-path` or `PATH`), run as a separate process that calls ferabido as `git` for all plumbing. If it is not installed, ferabido says which package to install and exits 128. | Legacy tools tied to Perl, Python and the foreign systems; owner decision 2026-12-01 ([#710](https://github.com/ferabido/ferabido/issues/710)). The conformance suite runs them in strict mode through ferabido. |
| Other script and GUI commands: `git quiltimport`, `git instaweb`, `git web--browse`, `git gui`, `git citool` | Same hand-off. | Scripts or Tcl/Tk programs, not worth a native rewrite ([#710](https://github.com/ferabido/ferabido/issues/710)). |
| Windows: filters, hooks, `!` aliases, editor commands, credential helpers | Run through the `sh.exe` and Unix tools of Git for Windows, exactly like Git for Windows does. | These are shell command lines by definition; owner decision 2026-12-03. |
| Windows and macOS | Linux is fully verified. Windows is being verified now ([#679](https://github.com/ferabido/ferabido/issues/679), [#681](https://github.com/ferabido/ferabido/issues/681), [#682](https://github.com/ferabido/ferabido/issues/682), [#683](https://github.com/ferabido/ferabido/issues/683)), macOS likewise ([#680](https://github.com/ferabido/ferabido/issues/680), [#685](https://github.com/ferabido/ferabido/issues/685)); the conformance suite on both is [#684](https://github.com/ferabido/ferabido/issues/684). | Unit and differential tests already run on both in CI; see [docs/platforms.md](docs/platforms.md). |
| `git push` with a corrupt object (t5504 cases 6-9) | ferabido refuses to send the corrupt object, checks it against its id and rejects the push. Before it refuses it looks for an intact copy (other packs, the loose object, alternates) and uses the first one that hashes to the id, saying so on standard error ([#958](https://github.com/ferabido/ferabido/issues/958)); git sends the corrupt copy and the receiver rejects the push. | Deliberate: a pack writer that verifies objects never ships corrupt data ([#528](https://github.com/ferabido/ferabido/issues/528)). These are the only cases of the full run that differ from git. |
| `git grep -P` | PCRE2 syntax is always available; there is no build option. The PCRE2 library is built into the binary (a C compiler is needed to build ferabido). | git supports it only when built with PCRE. |
| `git format-patch` signature and MIME boundary | Carry ferabido's version string instead of git's. | They name the program that wrote the patch. |
| Cases that need Windows or a case-insensitive file system | Not testable in the Linux run. Case-insensitive cases run on a `casefold` tmpfs ([docs/platforms.md](docs/platforms.md)); the rest follow with the Windows and macOS conformance runs. | Planned in [#684](https://github.com/ferabido/ferabido/issues/684). |

**Latest full verification (2026-12-02, local):** no exclusions, PCRE reference
git, `GIT_TEST_LONG`, the legacy tools installed and JGit available. The default,
reftable and SHA-256 configurations each ran about 34,500 valid cases; only
t5504 cases 6-9 differ, as described above.

## ferabido-only modes

By default ferabido behaves exactly like git. Two settings git does not have
switch on modes of ferabido's own (details in [docs/modes/](docs/modes/README.md)):

| Setting (environment) | Values | What it does |
|---|---|---|
| `ferabido.correctness` (`FERABIDO_CORRECTNESS`) | `git` (default), `strict` | `strict` behaves as git's test suite says git *should* where git has known breakages (`test_expect_failure`); the cases and their state are tracked in [docs/modes/correctness.md](docs/modes/correctness.md). |
| `ferabido.performance` (`FERABIDO_PERFORMANCE`) | `default`, `fast`, `max` | more threads and memory (`fast`), plus no flushes to disk (`max`, unsafe); never a different result. Knobs and measurements: [docs/modes/performance.md](docs/modes/performance.md). |

## Building

```sh
cargo build --release
./target/release/ferabido --version
```

Release builds use fat LTO with one codegen unit, so they take a few minutes.
`scripts/pgo-build.sh` makes a profile-guided build trained on the benchmark
scenarios (see `bench/README.md`) and on short commands and the stream
commands (`unpack-objects`, `fast-import`). Besides speed it clusters the
code a trivial command runs, which lowers the resident size of small commands
by 1-3 MB (`version` 7.3 to 6.0 MB, `add -A` 11.7 to 8.9 MB); use it for
binaries you distribute. It needs `rustup component add llvm-tools`.
The binary uses mimalloc as its allocator (needs a C compiler);
`cargo build --release -p ferabido --no-default-features` builds it with the
system allocator instead.

Shell scripts written for git source `git-sh-setup` and `git-sh-i18n` from
`git --exec-path`. ferabido carries its own versions (`crates/ferabido-cli/sh/`) and
writes them next to the binary with `ferabido --install-shell-libs` (or into a
given directory with `--install-shell-libs=<dir>`).

To get the reference implementation and its documentation:

```sh
scripts/fetch-upstream.sh   # clones git v2.56.1 into upstream/git
```

## Testing strategy

1. Unit tests per crate.
2. Differential tests: run the same operation with `git` and `ferabido`, compare
   repository state and output.
3. Conformance: git's own test suite (`t/`) is ported into the separate repository
   [ferabido-conformance](https://github.com/ferabido/conformance) (GPL-2.0). Every
   ported test passes against the reference `git` first and is then the
   acceptance check for ferabido.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Every commit needs a DCO sign-off
(`git commit -s`), and the clean-room rules in [CLEANROOM.md](CLEANROOM.md) apply
to everyone.

## License

MIT, see [LICENSE](LICENSE). This repository contains no GPL code; the ported
git tests live in [ferabido-conformance](https://github.com/ferabido/conformance) (GPL-2.0).
