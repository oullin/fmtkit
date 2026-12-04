//! Fast, bounded-concurrency file reading relative to the repository root.
//!
//! On macOS (APFS/XNU), concurrent `open`/`read`/`close` syscalls contend on
//! kernel VFS locks past ~4 threads (e.g. 16 threads can be 3x slower than 4).
//! [`IoGate`] caps simultaneous kernel file reads to 4 on macOS while keeping
//! all Rayon compute cores busy on parsing, linting, and formatting.
//!
//! On Unix, [`RootDir`] keeps an open directory descriptor for the repository
//! root and uses `openat` with repository-relative paths, avoiding repeated
//! path resolution of the root prefix on every file.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;

#[cfg(target_os = "macos")]
use crossbeam_channel::{Receiver, Sender};

#[cfg(unix)]
use std::os::fd::OwnedFd;

/// Caps concurrent file-read syscalls on platforms with VFS lock contention.
pub(crate) struct IoGate {
    #[cfg(target_os = "macos")]
    permits: Option<(Sender<()>, Receiver<()>)>,
    #[cfg(not(target_os = "macos"))]
    _unused: (),
}

/// RAII token returned to [`IoGate`] on drop.
pub(crate) struct IoPermit<'a> {
    #[cfg(target_os = "macos")]
    tx: Option<&'a Sender<()>>,
    #[cfg(not(target_os = "macos"))]
    _marker: std::marker::PhantomData<&'a ()>,
}

#[cfg(target_os = "macos")]
impl Drop for IoPermit<'_> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx {
            let _ = tx.send(());
        }
    }
}

/// Maximum simultaneous `open`+`read`+`close` operations on macOS APFS.
#[cfg(target_os = "macos")]
const MACOS_IO_PERMITS: usize = 4;

impl IoGate {
    /// Create a gate sized for `jobs` worker threads.
    pub(crate) fn new(jobs: usize) -> Self {
        #[cfg(target_os = "macos")]
        {
            let cap = jobs.clamp(1, MACOS_IO_PERMITS);

            if jobs <= cap {
                return Self { permits: None };
            }

            let (tx, rx) = crossbeam_channel::bounded(cap);

            for _ in 0..cap {
                let _ = tx.send(());
            }

            Self { permits: Some((tx, rx)) }
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = jobs;

            Self { _unused: () }
        }
    }

    #[inline]
    #[cfg_attr(not(target_os = "macos"), allow(clippy::unused_self))]
    pub(crate) fn acquire(&self) -> IoPermit<'_> {
        #[cfg(target_os = "macos")]
        {
            if let Some((tx, rx)) = &self.permits {
                let _ = rx.recv();

                return IoPermit { tx: Some(tx) };
            }

            IoPermit { tx: None }
        }

        #[cfg(not(target_os = "macos"))]
        {
            IoPermit { _marker: std::marker::PhantomData }
        }
    }
}

/// Outcome of reading a file when verifying it is an existing regular file.
pub(crate) enum ReadFile {
    /// Regular file bytes were read into the caller's buffer.
    Ok,
    /// Path does not exist, is a symlink, or is not a regular file (e.g. a
    /// tracked file deleted or replaced in the worktree).
    Skip,
    /// Real I/O failure on an existing regular file.
    Err(io::Error),
}

/// An open handle to the repository root for `openat`-based reads.
pub(crate) struct RootDir {
    #[cfg(unix)]
    fd: Option<OwnedFd>,
}

impl RootDir {
    pub(crate) fn open(root: &Path) -> Self {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags, open};

            let fd = open(root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).ok();

            Self { fd }
        }

        #[cfg(not(unix))]
        {
            let _ = root;

            Self {}
        }
    }

    /// Read `rel`/`abs` into `buf` (cleared first), gating the syscalls through
    /// `gate`. When `verify_regular` is true, missing paths, symlinks, and
    /// non-regular files return [`ReadFile::Skip`] instead of an error.
    pub(crate) fn read_into(&self, gate: &IoGate, rel: &str, abs: &Path, size_hint: u64, verify_regular: bool, buf: &mut Vec<u8>) -> ReadFile {
        buf.clear();

        let _permit = gate.acquire();
        let mut file = match self.open_file(rel, abs, verify_regular) {
            OpenResult::File(file) => file,
            OpenResult::Skip => return ReadFile::Skip,
            OpenResult::Err(err) => return ReadFile::Err(err),
        };

        let mut hint = usize::try_from(size_hint).unwrap_or(0);

        if verify_regular {
            match file.metadata() {
                Ok(meta) if meta.is_file() => {
                    hint = usize::try_from(meta.len()).unwrap_or(hint);
                }
                Ok(_) => return ReadFile::Skip,
                Err(err) => return ReadFile::Err(err),
            }
        }

        match read_all(&mut file, hint, buf) {
            Ok(()) => ReadFile::Ok,
            Err(err) => ReadFile::Err(err),
        }
    }

    fn open_file(&self, rel: &str, abs: &Path, verify_regular: bool) -> OpenResult {
        #[cfg(unix)]
        if let Some(dir_fd) = &self.fd
            && !rel.is_empty()
        {
            use rustix::fs::{Mode, OFlags, openat};

            let mut flags = OFlags::RDONLY | OFlags::CLOEXEC;

            if verify_regular {
                flags |= OFlags::NOFOLLOW | OFlags::NONBLOCK;
            }

            return match openat(dir_fd, rel, flags, Mode::empty()) {
                Ok(fd) => OpenResult::File(File::from(fd)),
                Err(err) => classify_open_err(io::Error::from(err), abs, verify_regular),
            };
        }

        if verify_regular {
            match std::fs::symlink_metadata(abs) {
                Ok(meta) if meta.file_type().is_file() => {}
                Ok(_) => return OpenResult::Skip,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return OpenResult::Skip,
                Err(err) => return OpenResult::Err(err),
            }
        }

        match File::open(abs) {
            Ok(file) => OpenResult::File(file),
            Err(err) => classify_open_err(err, abs, verify_regular),
        }
    }
}

enum OpenResult {
    File(File),
    Skip,
    Err(io::Error),
}

fn classify_open_err(err: io::Error, abs: &Path, verify_regular: bool) -> OpenResult {
    if !verify_regular {
        return OpenResult::Err(err);
    }

    if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::IsADirectory) {
        return OpenResult::Skip;
    }

    #[cfg(unix)]
    if err.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
        return OpenResult::Skip;
    }

    // Special files such as Unix domain sockets or writerless FIFOs can fail
    // `openat` with `ENXIO`/`EOPNOTSUPP`; check `symlink_metadata` so non-regular
    // entries are skipped while real errors on regular files still surface.
    match std::fs::symlink_metadata(abs) {
        Ok(meta) if !meta.file_type().is_file() => OpenResult::Skip,
        Err(meta_err) if meta_err.kind() == io::ErrorKind::NotFound => OpenResult::Skip,
        _ => OpenResult::Err(err),
    }
}

/// Read all bytes from `file` into `buf`, using `hint` to avoid an extra
/// `fstat` and trailing EOF `read` when the file size matches the hint.
fn read_all(file: &mut File, hint: usize, buf: &mut Vec<u8>) -> io::Result<()> {
    const MAX_HINT: usize = 16 << 20;

    if hint > 0 && hint <= MAX_HINT {
        let cap = hint + 1;

        if buf.capacity() < cap {
            buf.reserve(cap - buf.capacity());
        }

        buf.resize(cap, 0);

        let mut total = 0;

        while total < cap {
            match file.read(&mut buf[total..]) {
                Ok(0) => {
                    buf.truncate(total);

                    return Ok(());
                }
                Ok(n) => total += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }

        file.read_to_end(buf)?;

        return Ok(());
    }

    file.read_to_end(buf)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::{IoGate, ReadFile, RootDir};

    #[test]
    fn reads_regular_files_and_skips_missing_dirs_and_symlinks_when_verifying() {
        let dir = tempdir().expect("tempdir");
        let root = RootDir::open(dir.path());
        let gate = IoGate::new(8);
        let content = b"export const x = 1;\n";

        std::fs::write(dir.path().join("a.ts"), content).expect("write");
        std::fs::create_dir(dir.path().join("sub")).expect("mkdir");

        let mut buf = Vec::new();

        assert!(matches!(root.read_into(&gate, "a.ts", &dir.path().join("a.ts"), content.len() as u64, true, &mut buf), ReadFile::Ok));
        assert_eq!(buf, content);

        assert!(matches!(root.read_into(&gate, "a.ts", &dir.path().join("a.ts"), 0, false, &mut buf), ReadFile::Ok));
        assert_eq!(buf, content);

        assert!(matches!(root.read_into(&gate, "a.ts", &dir.path().join("a.ts"), 4, false, &mut buf), ReadFile::Ok));
        assert_eq!(buf, content);

        assert!(matches!(root.read_into(&gate, "missing.ts", &dir.path().join("missing.ts"), 0, true, &mut buf), ReadFile::Skip));
        assert!(matches!(root.read_into(&gate, "missing.ts", &dir.path().join("missing.ts"), 0, false, &mut buf), ReadFile::Err(_)));
        assert!(matches!(root.read_into(&gate, "sub", &dir.path().join("sub"), 0, true, &mut buf), ReadFile::Skip));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("a.ts"), dir.path().join("link.ts")).expect("symlink");
            assert!(matches!(root.read_into(&gate, "link.ts", &dir.path().join("link.ts"), 0, true, &mut buf), ReadFile::Skip));

            let sock_path = dir.path().join("sock.ts");
            let _listener = std::os::unix::net::UnixListener::bind(&sock_path).expect("unix socket");

            assert!(matches!(root.read_into(&gate, "sock.ts", &sock_path, 0, true, &mut buf), ReadFile::Skip));
        }
    }
}
