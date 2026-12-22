// SPDX-License-Identifier: MIT
//! Creating commits: the pieces `write-tree`, `commit-tree` and `commit`
//! share.
//!
//! - [`write_tree`]: tree objects from the stage-0 entries of an index
//!   (Documentation/git-write-tree.adoc).
//! - [`create_commit`]: a commit object from a tree, parents, identities and
//!   a message (Documentation/git-commit-tree.adoc).
//! - [`message`]: commit message cleanup (`--cleanup`, `git-stripspace(1)`),
//!   the subject line and the empty-message rule of `git commit`.
//!
//! Errors are returned as data; the command prints git's messages.

pub mod message;
pub mod messages;
mod tree;

pub use tree::{
    WriteTreeError, WriteTreeOptions, write_tree, write_tree_cached, write_tree_cached_from,
};

use ferabido_hash::ObjectId;
use ferabido_object::{Commit, ObjectKind, Signature};
use ferabido_odb::ObjectDatabase;

/// What goes into a new commit object.
#[derive(Debug, Clone)]
pub struct NewCommit<'a> {
    pub tree: ObjectId,
    /// Parents in order; duplicates are the caller's business.
    pub parents: &'a [ObjectId],
    pub author: &'a Signature,
    pub committer: &'a Signature,
    /// The `encoding` header; `None` for UTF-8.
    pub encoding: Option<&'a [u8]>,
    /// The message exactly as stored.
    pub message: &'a [u8],
}

impl NewCommit<'_> {
    /// The commit object in git's canonical layout. A message that should
    /// be UTF-8 (no `encoding`) but is not ([`NewCommit::conforms`]) is
    /// stored with each byte of an invalid sequence read as ISO-8859-1, as
    /// git does.
    pub fn to_commit(&self) -> Commit {
        if self.conforms() {
            return Commit::new(
                self.tree,
                self.parents,
                self.author,
                self.committer,
                self.encoding,
                Vec::new(),
                self.message.to_vec(),
            );
        }
        // Git checks and converts the whole object text: the names and
        // addresses of the identities as well as the message.
        let fix = |s: &Signature| Signature {
            name: message::fix_utf8(&s.name),
            email: message::fix_utf8(&s.email),
            ..s.clone()
        };
        Commit::new(
            self.tree,
            self.parents,
            &fix(self.author),
            &fix(self.committer),
            self.encoding,
            Vec::new(),
            message::fix_utf8(self.message),
        )
    }

    /// Whether the commit is valid in its encoding: with an `encoding`
    /// header always, else the message and the identities must be strict
    /// UTF-8 ([`message::is_utf8`]).
    /// Commands warn about messages that do not conform
    /// ([`messages::NOT_UTF8_WARNING`]).
    #[must_use]
    pub fn conforms(&self) -> bool {
        self.encoding.is_some()
            || (message::is_utf8(self.message)
                && [self.author, self.committer]
                    .iter()
                    .all(|s| message::is_utf8(&s.name) && message::is_utf8(&s.email)))
    }
}

/// Write the commit object described by `c` and return its id.
pub fn create_commit(
    odb: &ObjectDatabase,
    c: &NewCommit<'_>,
) -> Result<ObjectId, ferabido_odb::Error> {
    odb.write(ObjectKind::Commit, &c.to_commit().serialize())
}
