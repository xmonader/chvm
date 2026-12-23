//! Crash-safe publication of files that must never be observed half-written
//! and must never replace an existing one (VM disks, quota images, bases).

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// `RENAME_NOREPLACE` from linux/fs.h (not exported by libc on musl).
const RENAME_NOREPLACE: libc::c_uint = 1;

/// Hidden sibling of `dest` to build it under. The name is deterministic, so
/// whoever holds the lock guarding `dest` can discard a crashed attempt.
pub(crate) fn staging_path(dest: &Path) -> PathBuf {
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    dest.with_file_name(format!(".{name}.building"))
}

/// Flush the finished `staged` file, move it to `dest` and persist the
/// directory entry. Fails with `AlreadyExists` if `dest` exists; `staged` is
/// removed on any failure.
pub(crate) fn publish_new(staged: &Path, dest: &Path) -> io::Result<()> {
    let result = File::open(staged)
        .and_then(|f| f.sync_all())
        .and_then(|()| rename_noreplace(staged, dest));
    if let Err(e) = result {
        let _ = std::fs::remove_file(staged);
        return Err(e);
    }
    sync_parent_dir(dest)
}

/// Persist the directory entry of `path`.
pub(crate) fn sync_parent_dir(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => File::open(parent)?.sync_all(),
        _ => File::open(".")?.sync_all(),
    }
}

fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let from_c = CString::new(from.as_os_str().as_bytes())?;
    let to_c = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both pointers are valid NUL-terminated strings for the call.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from_c.as_ptr(),
            libc::AT_FDCWD,
            to_c.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        // The filesystem has no RENAME_NOREPLACE; link(2) also refuses to
        // replace an existing name.
        Some(libc::EINVAL | libc::ENOSYS) => {
            std::fs::hard_link(from, to)?;
            std::fs::remove_file(from)
        }
        _ => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_new_moves_the_staged_file_into_place() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("disk.img");
        let staged = staging_path(&dest);
        std::fs::write(&staged, b"new").unwrap();

        publish_new(&staged, &dest).unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        assert!(!staged.exists());
    }

    #[test]
    fn publish_new_never_replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("disk.img");
        let staged = staging_path(&dest);
        std::fs::write(&dest, b"precious").unwrap();
        std::fs::write(&staged, b"new").unwrap();

        let err = publish_new(&staged, &dest).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&dest).unwrap(), b"precious");
        assert!(!staged.exists());
    }
}
