// SPDX-License-Identifier: MIT
//! Lock files, temp files and atomic file replacement for ferabido.
//!
//! * [`LockFile`]: git's `<path>.lock` protocol. Create the lock
//!   exclusively, write the new content, then [`commit`](LockFile::commit)
//!   (rename over the original) or [`rollback`](LockFile::rollback). Error
//!   messages match git's ([`LockError`]).
//! * [`TempFile`]: `<prefix>XXXXXX` files such as `tmp_obj_*` and
//!   `tmp_pack_*`, persisted by rename.
//! * Knobs for `core.sharedRepository` ([`SharedRepository`]), `core.fsync`
//!   and `core.fsyncMethod` ([`FsyncComponents`], [`FsyncMethod`]) and the
//!   ref/config lock timeouts ([`Timeout`]). Reading these from the
//!   configuration is the caller's job.
//! * [`qsort`]: the order the platform's C `qsort` leaves equal elements
//!   in, for call sites that stand for a `qsort` in git.
//!
//! Every lock, PID and temp file still open is removed when the value is
//! dropped. A program that owns its process (the `ferabido` command line) can
//! also have them removed when the process calls `exit` (also via
//! `std::process::exit`; on Windows via [`exit`] instead) and, on Unix, when
//! it receives SIGINT, SIGTERM,
//! SIGHUP, SIGQUIT or SIGPIPE, by calling [`enable_cleanup_on_exit`] at
//! start. After cleaning up, the signal is re-raised with its previous
//! disposition so the exit status reports it. Signals the process ignores
//! stay ignored. A library host that does not opt in gets no signal
//! handlers and no `atexit` hook.
//!
//! ```no_run
//! use std::io::Write;
//! use ferabido_fs::{LockFile, LockOptions, Timeout};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let opts = LockOptions::outside_repository().timeout(Timeout::CONFIG_DEFAULT);
//! let mut lock = LockFile::acquire(".git/config", &opts)?;
//! lock.write_all(b"[core]\n\tbare = false\n")?;
//! lock.commit()?;
//! # Ok(())
//! # }
//! ```

mod ask;
pub mod cwd;
mod fsync;
mod hidden;
mod link;
mod lock;
pub mod longpath;
pub mod messages;
#[cfg(windows)]
pub mod owner;
#[cfg(target_os = "macos")]
pub mod passwd;
pub mod path;
mod perm;
pub mod qsort;
#[cfg(windows)]
mod redirect;
mod registry;
#[cfg(unix)]
pub mod regular;
mod remove;
mod rename;
pub mod spawn;
pub mod stdio;
mod tempfile;
mod touch;

pub use ask::{remove_dir_asking, remove_file_asking};
pub use fsync::{
    FsyncBatch, FsyncComponents, FsyncMethod, finish_batch, flush_counts, harden, share_batches,
    skip_flushes,
};
pub use hidden::{HideDotFiles, hide_if_dot_file, hides_dot_git, set_hidden, set_hide_dot_files};
pub use link::{finish_symlinks, probe_symlinks, read_link_bytes, symlink};
pub use lock::{
    LOCK_SUFFIX, LockError, LockFile, LockHolder, LockOptions, PID_LOCK_SUFFIX, Timeout,
    permission_failures, process_alive,
};
pub use perm::{
    SharedRepository, SharedRepositoryError, create_dir_all_in_work_tree, create_dir_all_shared,
    make_read_only,
};
#[cfg(windows)]
pub use redirect::redirect_std_handles;
pub use registry::{
    DirGuard, enable_cleanup_on_exit, exit, remove_dir_on_signal, remove_registered_files,
};
pub use remove::remove_file;
pub use rename::rename;
pub use tempfile::{OBJECT_PREFIX, PACK_PREFIX, TempFile, create_private_dir};
pub use touch::{set_modified, touch_now};
