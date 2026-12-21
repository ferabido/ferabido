// SPDX-License-Identifier: MIT
//! Reading many regular files below one directory (a work tree) with few
//! system calls: on unix the directory is opened once and each file is
//! opened relative to it without following a symbolic link, checked with
//! `fstat` and read in one `read` of the size `fstat` reported. That is
//! four calls a file (open, fstat, read, close) instead of the six of a
//! `lstat` followed by [`std::fs::read`] (which stats again and reads
//! until it sees the end), and the directory's own components are not
//! resolved again for every file.

use std::path::Path;

/// The regular files below one directory (unix only).
#[derive(Debug)]
pub struct RegularFiles {
    /// `None` when the directory could not be opened: then nothing is read.
    dir: Option<std::fs::File>,
}

impl RegularFiles {
    /// The files below `root`.
    #[must_use]
    pub fn new(root: &Path) -> RegularFiles {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(root)
            .ok();
        RegularFiles { dir }
    }

    /// Whether the directory could be opened (else [`RegularFiles::read`]
    /// reads nothing).
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.dir.is_some()
    }

    /// The content of the regular file `rel` (relative to the directory,
    /// `/`-separated, not empty); `None` when it is missing, a symbolic
    /// link, not a regular file or cannot be read. A file that grows while
    /// it is read is read up to the size it had when it was opened.
    #[must_use]
    pub fn read(&self, rel: &[u8]) -> Option<Vec<u8>> {
        use std::os::fd::AsRawFd;
        let dir = self.dir.as_ref()?;
        with_c_path(rel, |name| read_at(dir.as_raw_fd(), name))
    }
}

/// The content of the regular file at `path`; `None` when it is missing,
/// a symbolic link, not a regular file or cannot be read (see
/// [`RegularFiles::read`]).
#[must_use]
pub fn read_regular(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    with_c_path(path.as_os_str().as_bytes(), |name| {
        read_at(libc::AT_FDCWD, name)
    })
}

/// Calls `f` with `bytes` as a NUL-terminated string (on the stack when
/// it is short); `None` when `bytes` holds a NUL.
fn with_c_path<T>(bytes: &[u8], f: impl FnOnce(&std::ffi::CStr) -> Option<T>) -> Option<T> {
    let mut buf = [0u8; 512];
    if bytes.len() < buf.len() {
        buf[..bytes.len()].copy_from_slice(bytes);
        let s = std::ffi::CStr::from_bytes_with_nul(&buf[..=bytes.len()]).ok()?;
        f(s)
    } else {
        let s = std::ffi::CString::new(bytes).ok()?;
        f(&s)
    }
}

/// Closes the descriptor when dropped.
struct Fd(libc::c_int);

impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: the descriptor is ours and closed only here.
        unsafe {
            libc::close(self.0);
        }
    }
}

fn read_at(dir: libc::c_int, name: &std::ffi::CStr) -> Option<Vec<u8>> {
    // Not following a symbolic link (ELOOP) and not waiting for the
    // writer of a FIFO: both are no regular file, `fstat` tells.
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `name` is NUL-terminated; `dir` is a directory descriptor
    // or AT_FDCWD.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), flags) };
    if fd < 0 {
        return None;
    }
    let fd = Fd(fd);
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `st` is writable memory for one `stat`.
    if unsafe { libc::fstat(fd.0, st.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: fstat succeeded, so `st` is initialised.
    let st = unsafe { st.assume_init() };
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return None;
    }
    let size = usize::try_from(st.st_size).ok()?;
    let mut data: Vec<u8> = Vec::with_capacity(size);
    while data.len() < size {
        let spare = data.spare_capacity_mut();
        // SAFETY: `spare` is writable memory of `spare.len()` bytes.
        let n = unsafe { libc::read(fd.0, spare.as_mut_ptr().cast(), spare.len()) };
        if n < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if n == 0 {
            // Shrunk since fstat: what is there.
            break;
        }
        // SAFETY: `read` initialised `n` more bytes.
        unsafe { data.set_len(data.len() + n as usize) };
    }
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_regular_files_only() {
        let dir = std::env::temp_dir().join(format!("ferabido-regular-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/a.txt"), b"hello\nworld\n").unwrap();
        std::fs::write(dir.join("empty"), b"").unwrap();
        let files = RegularFiles::new(&dir);
        assert_eq!(
            files.read(b"sub/a.txt").as_deref(),
            Some(&b"hello\nworld\n"[..])
        );
        assert_eq!(files.read(b"empty").as_deref(), Some(&b""[..]));
        assert_eq!(files.read(b"missing"), None);
        assert_eq!(files.read(b"sub"), None);
        assert_eq!(files.read(b"sub/a.txt/x"), None);
        assert_eq!(
            read_regular(&dir.join("sub/a.txt")).as_deref(),
            Some(&b"hello\nworld\n"[..])
        );
        std::os::unix::fs::symlink("sub/a.txt", dir.join("link")).unwrap();
        assert_eq!(files.read(b"link"), None);
        assert_eq!(read_regular(&dir.join("link")), None);
        // A link to a directory on the way is followed, as lstat does.
        std::os::unix::fs::symlink("sub", dir.join("dirlink")).unwrap();
        assert_eq!(
            files.read(b"dirlink/a.txt").as_deref(),
            Some(&b"hello\nworld\n"[..])
        );
        // A FIFO is no regular file (and opening it does not wait).
        let fifo =
            std::ffi::CString::new(dir.join("fifo").into_os_string().into_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(files.read(b"fifo"), None);
        let long = vec![b'x'; 600];
        assert_eq!(files.read(&long), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
