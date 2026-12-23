# ferabido-lib

[Ferabido](https://ferabido.com) is a fast, Git-compatible version control system written in Rust:
the same repository format, wire protocol and command line as Git, written as a
clean-room implementation under the MIT license.

- Project: [ferabido.com](https://ferabido.com)
- Source: [github.com/ferabido/ferabido](https://github.com/ferabido/ferabido)

## This crate

Ferabido as a library: a small, documented API over the ferabido crates (open a
repository, status, log, rev-parse and more). The package is `ferabido-lib`, the
library is imported as `ferabido`:

```toml
[dependencies]
ferabido-lib = "=0.1.4"
```

```rust
use ferabido::Repository;
```

The API is `0.x`: a minor version may change it, so pin the version. See the
[documentation](https://docs.rs/ferabido-lib) and the
[getting-started guide](https://github.com/ferabido/ferabido/blob/main/docs/library/getting-started.md).

Ferabido is not Git: it is an independent implementation, not affiliated with or
endorsed by the Git project or Software Freedom Conservancy. "Git" is a trademark
of Software Freedom Conservancy, used here only to describe compatibility.

License: MIT
