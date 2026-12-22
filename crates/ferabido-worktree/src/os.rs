// SPDX-License-Identifier: MIT

//! Small platform helpers: byte paths and reading a file without following
//! a symbolic link in its last component.

use std::io;
use std::path::{Path, PathBuf};

/// `bytes` as a path (`/`-separated work tree paths are used as is).
#[cfg(unix)]
pub(crate) fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
pub(crate) fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    ferabido_fs::path::path_from_bytes(bytes)
}

/// `root` joined with the work tree relative `rel` (empty `rel` is `root`).
pub(crate) fn join(root: &Path, rel: &[u8]) -> PathBuf {
    if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(path_from_bytes(rel))
    }
}

/// [`join`] into `buf`, whose memory is reused.
pub(crate) fn join_into(buf: &mut PathBuf, root: &Path, rel: &[u8]) {
    buf.as_mut_os_string().clear();
    buf.push(root);
    if rel.is_empty() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        buf.push(std::ffi::OsStr::from_bytes(rel));
    }
    #[cfg(not(unix))]
    buf.push(path_from_bytes(rel));
}

/// Opens `path` for reading; with `nofollow` a symbolic link as the last
/// component is an error (`ELOOP`) instead of being followed.
pub(crate) fn open_read(path: &Path, nofollow: bool) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    if nofollow {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    if nofollow && std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(io::Error::other(ferabido_fs::messages::too_many_links()));
    }
    opts.open(path)
}

/// The text of an I/O error as `strerror` prints it, without Rust's
/// ` (os error N)` suffix.
pub(crate) fn strerror(e: &io::Error) -> String {
    ferabido_fs::messages::strerror(e)
}

/// The top of a work tree for `lstat` calls on many paths below it: on
/// unix the directory is opened once and paths are looked up relative to
/// it, which saves resolving its own components again and again.
pub(crate) struct Root<'a> {
    path: &'a Path,
    #[cfg(unix)]
    dir: Option<std::fs::File>,
}

impl Root<'_> {
    pub(crate) fn open(path: &Path) -> Root<'_> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let dir = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open(path)
                .ok();
            Root { path, dir }
        }
        #[cfg(not(unix))]
        Root { path }
    }

    /// `lstat` of `rel` (relative to the top, not empty); `None` when it
    /// does not exist or a leading component is not a directory.
    pub(crate) fn lstat(&self, rel: &[u8]) -> io::Result<Option<crate::stat::FileStat>> {
        #[cfg(unix)]
        if let Some(dir) = &self.dir {
            use std::os::fd::AsRawFd;
            if rel.contains(&0) {
                return Ok(None);
            }
            // The name with its NUL on the stack: a status calls this once
            // per index entry, on several threads.
            let mut short = [0u8; 256];
            let long;
            let name: &[u8] = if rel.len() < short.len() {
                short[..rel.len()].copy_from_slice(rel);
                &short[..=rel.len()]
            } else {
                long = [rel, b"\0"].concat();
                &long
            };
            let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
            // SAFETY: `name` ends in its only NUL and `st` points to
            // writable memory for one `stat`, which fstatat fills on success.
            let rc = unsafe {
                libc::fstatat(
                    dir.as_raw_fd(),
                    name.as_ptr().cast(),
                    st.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc != 0 {
                let e = io::Error::last_os_error();
                return match e.kind() {
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Ok(None),
                    _ => Err(e),
                };
            }
            // SAFETY: fstatat succeeded, so `st` is initialised.
            let st = unsafe { st.assume_init() };
            return Ok(Some(crate::stat::FileStat::from_stat(&st)));
        }
        let full = join(self.path, rel);
        if ferabido_fs::longpath::check(ferabido_fs::longpath::Call::Stat, &full).is_err() {
            return Ok(None);
        }
        match std::fs::symlink_metadata(full) {
            Ok(m) => {
                #[allow(unused_mut)]
                let mut fs = crate::stat::FileStat::from_metadata(&m);
                #[cfg(windows)]
                {
                    fs.stat = crate::stat::stat_at(self.path, rel, &m);
                }
                Ok(Some(fs))
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}
