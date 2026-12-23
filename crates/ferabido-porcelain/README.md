# ferabido-porcelain

[Ferabido](https://ferabido.com) is a fast, Git-compatible version control system written in Rust:
the same repository format, wire protocol and command line as Git, written as a
clean-room implementation under the MIT license.

- Project: [ferabido.com](https://ferabido.com)
- Source: [github.com/ferabido/ferabido](https://github.com/ferabido/ferabido)

## This crate

The operations of the ferabido commands as library calls on a repository handle; the layer between the plumbing crates and the public API in `ferabido-lib`.

This crate is a building block of Ferabido. Its API makes no stability promise:
any release may change it. To use Ferabido from Rust, depend on
[`ferabido-lib`](https://crates.io/crates/ferabido-lib).

Ferabido is not Git: it is an independent implementation, not affiliated with or
endorsed by the Git project or Software Freedom Conservancy. "Git" is a trademark
of Software Freedom Conservancy, used here only to describe compatibility.

License: MIT
