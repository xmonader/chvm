//! File operations confined to an untrusted root filesystem.
//!
//! A rootfs comes from an image or a guest, so any path inside it may be a
//! symlink that points at the host. [`RootDir`] resolves every path the way a
//! process chrooted into the rootfs would, and then acts on the final
//! component through a directory handle without following it.

use std::collections::VecDeque;
use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::{FileStat, Mode};
use nix::unistd::UnlinkatFlags;

/// Same limit as the kernel's path walk.
const MAX_SYMLINKS: usize = 40;

/// Handle on the root of an untrusted directory tree.
pub(crate) struct RootDir {
    fd: OwnedFd,
}

/// The final component of a path together with its resolved parent directory.
pub(crate) struct Location {
    pub parent: OwnedFd,
    pub name: OsString,
}

impl RootDir {
    /// Open `path`, which the caller trusts, as the root of the tree.
    pub fn open(path: &Path) -> io::Result<Self> {
        let raw = nix::fcntl::open(
            path,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self { fd: owned(raw) })
    }

    /// Open an existing directory, resolving symlinks inside the root.
    pub fn open_dir(&self, rel: &Path) -> io::Result<OwnedFd> {
        match self.openat2_dir(rel) {
            // Not available (old kernel, seccomp filter) or raced: walk instead.
            Err(Errno::ENOSYS | Errno::EPERM | Errno::EAGAIN) => self.walk(rel, None),
            result => Ok(result?),
        }
    }

    /// Open a directory, creating missing components with `mode`.
    pub fn ensure_dir(&self, rel: &Path, mode: u32) -> io::Result<OwnedFd> {
        match self.open_dir(rel) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.walk(rel, Some(mode)),
            result => result,
        }
    }

    /// Resolve the parent of `rel`, creating it when missing.
    pub fn locate(&self, rel: &Path) -> io::Result<Location> {
        let name = rel
            .file_name()
            .ok_or_else(|| invalid(format!("path has no file name: {}", rel.display())))?;
        Ok(Location {
            parent: self.ensure_dir(rel.parent().unwrap_or(Path::new("")), 0o755)?,
            name: name.to_os_string(),
        })
    }

    /// Resolve the parent of `rel`; `None` when it does not exist.
    pub fn locate_existing(&self, rel: &Path) -> io::Result<Option<Location>> {
        let Some(name) = rel.file_name() else {
            return Ok(None);
        };
        match self.open_dir(rel.parent().unwrap_or(Path::new(""))) {
            Ok(parent) => Ok(Some(Location {
                parent,
                name: name.to_os_string(),
            })),
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Replace whatever is at `rel` with a new regular file and return the
    /// number of bytes written.
    pub fn write_file(&self, rel: &Path, content: &mut dyn io::Read, mode: u32) -> io::Result<u64> {
        let at = self.locate(rel)?;
        at.remove()?;
        let raw = nix::fcntl::openat(
            Some(at.parent.as_raw_fd()),
            at.name.as_os_str(),
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )?;
        let mut file = std::fs::File::from(owned(raw));
        let copied = io::copy(content, &mut file)?;
        nix::sys::stat::fchmod(file.as_raw_fd(), Mode::from_bits_truncate(mode))?;
        Ok(copied)
    }

    /// Replace whatever is at `rel` with a symlink to `target`.
    pub fn write_symlink(&self, target: &Path, rel: &Path) -> io::Result<()> {
        let at = self.locate(rel)?;
        at.remove()?;
        nix::unistd::symlinkat(target, Some(at.parent.as_raw_fd()), at.name.as_os_str())?;
        Ok(())
    }

    fn openat2_dir(&self, rel: &Path) -> nix::Result<OwnedFd> {
        let rel = if rel.as_os_str().is_empty() {
            Path::new(".")
        } else {
            rel
        };
        let path = CString::new(rel.as_os_str().as_bytes()).map_err(|_| Errno::EINVAL)?;
        // SAFETY: open_how is a plain C struct for which all-zero is valid.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = (libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
        how.resolve = libc::RESOLVE_IN_ROOT | libc::RESOLVE_NO_MAGICLINKS;
        // SAFETY: the pointers stay valid for the call and the size matches.
        let raw = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                self.fd.as_raw_fd(),
                path.as_ptr(),
                &how as *const libc::open_how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        Ok(owned(Errno::result(raw)? as i32))
    }

    /// Resolve `rel` one component at a time. Handles of the directories
    /// passed through form a stack, so `..` can never climb above the root.
    fn walk(&self, rel: &Path, create: Option<u32>) -> io::Result<OwnedFd> {
        let mut stack: Vec<OwnedFd> = Vec::new();
        let mut pending: VecDeque<OsString> = VecDeque::new();
        let mut symlinks = 0;
        prepend(&mut pending, rel);

        while let Some(name) = pending.pop_front() {
            if name == "/" {
                stack.clear();
                continue;
            }
            if name == ".." {
                stack.pop();
                continue;
            }
            let dir = stack.last().unwrap_or(&self.fd);
            let fd = match open_component(dir, &name) {
                Err(Errno::ENOENT) if create.is_some() => {
                    make_dir(dir, &name, create.unwrap_or_default())?;
                    open_component(dir, &name)?
                }
                result => result?,
            };
            let stat = nix::sys::stat::fstat(fd.as_raw_fd())?;
            match stat.st_mode & libc::S_IFMT {
                libc::S_IFDIR => stack.push(fd),
                libc::S_IFLNK => {
                    symlinks += 1;
                    if symlinks > MAX_SYMLINKS {
                        return Err(Errno::ELOOP.into());
                    }
                    let target = nix::fcntl::readlinkat(Some(fd.as_raw_fd()), "")?;
                    prepend(&mut pending, Path::new(&target));
                }
                _ => return Err(Errno::ENOTDIR.into()),
            }
        }

        match stack.pop() {
            Some(fd) => Ok(fd),
            None => self.fd.try_clone(),
        }
    }
}

impl Location {
    /// A path that names this entry through the parent handle, for APIs that
    /// only take paths. The final component may still be a symlink.
    pub fn proc_path(&self) -> PathBuf {
        fd_path(&self.parent).join(&self.name)
    }

    /// Metadata of the entry itself, or `None` when it does not exist.
    pub fn stat(&self) -> io::Result<Option<FileStat>> {
        match nix::sys::stat::fstatat(
            Some(self.parent.as_raw_fd()),
            self.name.as_os_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::ENOENT) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Remove the entry, recursively for a directory. Missing is fine.
    pub fn remove(&self) -> io::Result<()> {
        match self.stat()? {
            None => Ok(()),
            // remove_dir_all does not follow symlinks at any level.
            Some(stat) if is_dir(&stat) => std::fs::remove_dir_all(self.proc_path()),
            Some(_) => Ok(nix::unistd::unlinkat(
                Some(self.parent.as_raw_fd()),
                self.name.as_os_str(),
                UnlinkatFlags::NoRemoveDir,
            )?),
        }
    }
}

pub(crate) fn is_dir(stat: &FileStat) -> bool {
    stat.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// Path that reaches the inode behind `fd`.
pub(crate) fn fd_path(fd: &OwnedFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

fn owned(raw: i32) -> OwnedFd {
    // SAFETY: callers pass a descriptor that a syscall just returned to them.
    unsafe { OwnedFd::from_raw_fd(raw) }
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn prepend(pending: &mut VecDeque<OsString>, path: &Path) {
    for component in path.components().rev() {
        match component {
            Component::CurDir | Component::Prefix(_) => {}
            other => pending.push_front(other.as_os_str().to_os_string()),
        }
    }
}

fn open_component(dir: &OwnedFd, name: &OsStr) -> nix::Result<OwnedFd> {
    nix::fcntl::openat(
        Some(dir.as_raw_fd()),
        name,
        OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map(owned)
}

fn make_dir(dir: &OwnedFd, name: &OsStr, mode: u32) -> nix::Result<()> {
    let mode = Mode::from_bits_truncate(mode);
    match nix::sys::stat::mkdirat(Some(dir.as_raw_fd()), name, mode) {
        Ok(()) => {}
        Err(Errno::EEXIST) => return Ok(()),
        Err(e) => return Err(e),
    }
    // mkdirat applies the umask; set the requested mode on the new directory.
    let raw = nix::fcntl::openat(
        Some(dir.as_raw_fd()),
        name,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    nix::sys::stat::fchmod(owned(raw).as_raw_fd(), mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt};

    struct Fixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        outside: PathBuf,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(root.join("usr/lib")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        Fixture {
            _tmp: tmp,
            root,
            outside,
        }
    }

    fn ino(fd: &OwnedFd) -> u64 {
        nix::sys::stat::fstat(fd.as_raw_fd()).unwrap().st_ino
    }

    #[test]
    fn both_resolvers_stay_inside_the_root() {
        let f = fixture();
        symlink("/usr/lib", f.root.join("abs")).unwrap();
        symlink("../../../../usr/lib", f.root.join("climb")).unwrap();
        symlink("/", f.root.join("slash")).unwrap();
        symlink(&f.outside, f.root.join("escape")).unwrap();
        symlink("loop", f.root.join("loop")).unwrap();
        std::fs::write(f.root.join("file"), b"").unwrap();
        let root = RootDir::open(&f.root).unwrap();
        let lib = std::fs::metadata(f.root.join("usr/lib")).unwrap().ino();
        let top = std::fs::metadata(&f.root).unwrap().ino();

        type Resolve<'a> = Box<dyn Fn(&str) -> io::Result<OwnedFd> + 'a>;
        let resolvers: [Resolve; 2] = [
            Box::new(|p| root.open_dir(Path::new(p))),
            Box::new(|p| root.walk(Path::new(p), None)),
        ];
        for resolve in &resolvers {
            assert_eq!(ino(&resolve("abs").unwrap()), lib);
            assert_eq!(ino(&resolve("climb").unwrap()), lib);
            assert_eq!(ino(&resolve("slash/../..").unwrap()), top);
            assert_eq!(ino(&resolve("").unwrap()), top);
            assert_eq!(
                resolve("escape").unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
            assert_eq!(
                resolve("loop").unwrap_err().raw_os_error(),
                Some(libc::ELOOP)
            );
            assert_eq!(
                resolve("file").unwrap_err().raw_os_error(),
                Some(libc::ENOTDIR)
            );
        }
    }

    #[test]
    fn write_file_replaces_a_symlink_instead_of_its_target() {
        let f = fixture();
        let victim = f.outside.join("sudo");
        std::fs::write(&victim, b"host").unwrap();
        symlink(&victim, f.root.join("init")).unwrap();

        let root = RootDir::open(&f.root).unwrap();
        let n = root
            .write_file(Path::new("init"), &mut &b"guest"[..], 0o755)
            .unwrap();

        assert_eq!(n, 5);
        assert_eq!(std::fs::read(&victim).unwrap(), b"host");
        let meta = std::fs::symlink_metadata(f.root.join("init")).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o7777, 0o755);
    }

    #[test]
    fn missing_directories_are_created_inside_the_root() {
        let f = fixture();
        symlink(&f.outside, f.root.join("bin")).unwrap();
        let root = RootDir::open(&f.root).unwrap();
        root.write_file(Path::new("bin/sub/tool"), &mut &b"x"[..], 0o755)
            .unwrap();

        assert_eq!(std::fs::read_dir(&f.outside).unwrap().count(), 0);
        let inside = f.root.join(f.outside.strip_prefix("/").unwrap());
        assert_eq!(std::fs::read(inside.join("sub/tool")).unwrap(), b"x");
    }

    #[test]
    fn remove_deletes_the_link_not_the_target() {
        let f = fixture();
        std::fs::write(f.outside.join("keep"), b"").unwrap();
        symlink(&f.outside, f.root.join("link")).unwrap();
        let root = RootDir::open(&f.root).unwrap();
        root.locate(Path::new("link")).unwrap().remove().unwrap();
        assert!(f.outside.join("keep").exists());
        assert!(std::fs::symlink_metadata(f.root.join("link")).is_err());
    }
}
