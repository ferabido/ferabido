# Changelog

All notable changes to Ferabido are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project follows [Semantic Versioning](https://semver.org/). All crates
of the workspace share one version.

## [Unreleased]

## [0.1.4] - 2026-12-23

### Added

- Every published crate has a README for crates.io: what Ferabido is, the
  project link and what the crate is for. 0.1.3 reached crates.io only for
  some crates and without READMEs.

## [0.1.3] - 2026-12-23

### Added

- The crates are published on crates.io: the program as `ferabido`
  (`cargo install --locked ferabido`), the library as `ferabido-lib`, and the
  internal `ferabido-*` crates they depend on. The workspace crates pin each
  other to the exact version.

### Fixed

- `pull` and `fetch` in large repositories: the check for new submodule
  commits is skipped when no submodule is configured (as git does), diffs
  merges as a combined diff (a gitlink counts only where it differs from
  every parent, as in git) and looks tree entries up by name instead of
  searching each directory. On nixpkgs, `pull --ff-only` 200 commits behind
  went from 23 s to 3 s (git: 3.6 s).
- `pull` no longer computes the merge base twice to tell that a
  fast-forward is not "already up to date", and `merge` reuses merge bases
  it computed for the same commits.
- `merge` (and so `pull`) in large work trees: the index refresh before
  the merge looks at the files on several threads (`core.preloadIndex`),
  and the new index is built without growing and re-sorting it entry by
  entry. On winget-pkgs (545,000 files), a fast-forward merge went from
  4.8 s to 1.0 s (git: 0.85 s).
- Index entries share their path between copies, and the in-process
  "up to date" marks share it too: a merge copies every entry it keeps
  and marks every file it refreshed, and both used to copy each path
  again. A fast-forward merge on winget-pkgs needs 650 MB instead of
  810 MB, which also saves time where memory is tight.
- `merge` (and so `pull`) in large work trees no longer uses transparent
  huge pages once the threaded refresh starts (as `status` already did):
  with little free memory they cost compaction and reclaim. Rebuilding
  the index after the merge checks file/directory conflicts in one pass
  instead of one search per directory, and reading an index hashes each
  entry's stat data word-wise. On a GitHub runner (4 CPUs), `pull
  --ff-only` on winget-pkgs went from 1.52x git's time to 0.93x.

### Performance

- `clone` writes the work tree on its writer thread again: a file that
  is already there (a case or Unicode collision) is noticed by the
  exclusive create instead of an `lstat` before every file. The checkout
  lists tree entries at half the size, uses a 16 MB delta base cache
  unless `core.deltaBaseCacheLimit` is set, and runs without transparent
  huge pages. A local clone of winget-pkgs went from 33.6 s to 27.4 s
  (git: 32.7 s); nixpkgs from 3.2 s to 2.5 s (git: 3.3 s).
- `pull` and `merge` in large work trees: the up-to-date marks are kept
  in the index entries instead of a map of paths. A fast-forward reads the
  index once, shares it with the converter instead of copying it, and
  frees it on another thread. `pull` looks for conflicts in the entry
  headers only, and `rev-list` keeps excluded objects in the compact id
  table. On winget-pkgs, `pull --ff-only` went from 2.4 s / 620 MB to
  2.0 s / 511 MB (git: 2.6 s / 489 MB).
- `commit` with a large index: cache tree subdirectories are found by
  binary search instead of one scan each, and reused trees are moved,
  not copied. The index is written without first listing its entries,
  and commit runs without transparent huge pages. On nixpkgs, 0.22 s
  went to 0.15 s (git: 0.26 s).
- `status`: a small index is no longer copied for a cache that only a
  sequence of picks uses. A directory is matched against the excludes
  only when an untracked path below it needs it, and directories are
  read with fewer allocations. On git.git, `status` went from 9.2 ms to
  8.0 ms (git: 11.4 ms); on winget-pkgs from 1.9 s to 1.6 s.
- `fetch` with nothing to fetch no longer reads the whole index when no
  submodule is configured (winget-pkgs: 196 ms to 25 ms, git: 160 ms).
- `grep` in large work trees: threads hand over runs of files, write the
  output on their own thread and need four system calls per file
  (winget-pkgs: 3.0 s to about 1.6 s, git: 5.7 s).
- `fsck --connectivity-only` keeps the reference lists in shared pieces
  and a small per-thread delta cache: on homebrew-core 1.2 GB instead
  of 10.6 GB and 46 s instead of 102 s (git: 143 s, 1.6 GB).
- `repack -ad` compares trees with their previous version and builds
  bitmaps on several threads, byte for byte as git (homebrew-core: about
  75 s instead of 320 s, git: about 200 s).
- `add -A` reads directories ahead and borrows the index instead of
  copying it (winget-pkgs: 4.2 s to 1.8 s, git: 3.5 s).

### Fixed (compatibility)

- `fetch` decides about submodules from `fetchRecurseSubmodules` and
  `submodule.recurse` the way git does, also for a gitlink without a
  `.gitmodules` entry.
- `add`, `commit -a` and `stash` ignore a `.gitattributes` that is only in
  the index, as git does.
- `add --renormalize` with a deleted tracked file fails as in git.

## [0.1.2] - 2026-12-20

### Added

- `ferabido setup --credential-manager`: installs Git Credential Manager
  3.0.2 (checked by SHA-256) and makes it the credential helper when none
  is set; `--status` and `--undo` as for `--as-git`. See docs/as-git.md.
- On Windows, a sign-in that fails because no credential helper is set up
  suggests `ferabido setup --credential-manager`.

### Fixed

- Windows without Git for Windows: a credential helper given as a plain
  command (a path and arguments) runs without `sh.exe`.

## [0.1.1] - 2026-12-20

### Added

- `ferabido setup --as-git`: makes Ferabido the `git` in `PATH` with links
  next to the binary (`git`, `git-upload-pack`, `git-receive-pack`,
  `git-upload-archive`), never replacing a git that is not Ferabido.
  `--ask` shows the git in use and asks first, `--status` reports,
  `--undo` goes back to the previous git. See docs/as-git.md.
- Prebuilt binaries for Windows on ARM64 (`aarch64-pc-windows-msvc`).
- One-line installers on ferabido.org: `install.sh` for Linux and macOS,
  `install.ps1` for Windows.

### Fixed

- Windows: the installation of Git for Windows (its configuration and its
  Git Credential Manager) is also found in its standard locations when it
  is not in `PATH`.

## [0.1.0] - 2026-12-20

The first release of Ferabido, a Git-compatible version control system
written in Rust.

### Added

- The `ferabido` program: a drop-in replacement for the `git` command line,
  client and server side, tested against the test suite of Git 2.56.1
  (34,429 of 34,429 valid cases pass on Linux with every git call running
  Ferabido). 149 of Git's 161 commands are native; the legacy bridges and
  GUIs are handed to the installed originals. The program also answers to
  the short name `fer`.
- Ferabido-only modes: `ferabido.correctness` and `ferabido.performance`.
- The library `ferabido` (package `ferabido-lib`), in an early stage.
- Prebuilt binaries for Linux (x86_64, aarch64), macOS (Apple silicon,
  Intel) and Windows (x86_64). Linux is fully verified; Windows and macOS
  are being verified (see docs/platforms.md).

[Unreleased]: https://github.com/ferabido/ferabido/compare/v0.1.4...HEAD
[0.1.4]: https://github.com/ferabido/ferabido/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/ferabido/ferabido/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/ferabido/ferabido/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/ferabido/ferabido/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/ferabido/ferabido/releases/tag/v0.1.0
