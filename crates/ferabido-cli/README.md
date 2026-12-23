# ferabido

[Ferabido](https://ferabido.com) is a fast, Git-compatible version control system written in Rust:
the same repository format, wire protocol and command line as Git, written as a
clean-room implementation under the MIT license.

- Project: [ferabido.com](https://ferabido.com)
- Source: [github.com/ferabido/ferabido](https://github.com/ferabido/ferabido)

## This crate

The `ferabido` program (it also answers to the short name `fer`): a drop-in
replacement for the `git` command, client and server side.

```sh
cargo install --locked ferabido
```

Create a link named `fer` to use the short name, e.g.
`ln -s ferabido ~/.local/bin/fer`. To use Ferabido from Rust code, depend on
[`ferabido-lib`](https://crates.io/crates/ferabido-lib) instead.

Ferabido is not Git: it is an independent implementation, not affiliated with or
endorsed by the Git project or Software Freedom Conservancy. "Git" is a trademark
of Software Freedom Conservancy, used here only to describe compatibility.

License: MIT
