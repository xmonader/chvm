use std::env;
use std::ffi::OsStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::Mode;

/// Standard directory layout for CHVM data.
#[derive(Debug, Clone)]
pub struct Paths {
    pub base: PathBuf,
    pub images: PathBuf,
    pub vms: PathBuf,
    pub cache: PathBuf,
    pub logs: PathBuf,
    pub kernels: PathBuf,
    pub config_file: PathBuf,
}

impl Paths {
    pub fn new(base: PathBuf) -> Self {
        Self {
            images: base.join("images"),
            vms: base.join("vms"),
            cache: base.join("cache"),
            logs: base.join("logs"),
            kernels: base.join("kernels"),
            config_file: base.join("config.json"),
            base,
        }
    }

    /// Resolve the base directory, respecting CHVM_HOME, SUDO_USER, DOAS_USER.
    pub fn resolve() -> Self {
        let base = if let Ok(home) = env::var("CHVM_HOME") {
            PathBuf::from(home)
        } else if let Ok(sudo_user) = env::var("SUDO_USER") {
            get_user_home(&sudo_user).join(".chvm")
        } else if let Ok(doas_user) = env::var("DOAS_USER") {
            get_user_home(&doas_user).join(".chvm")
        } else {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("/root"))
                .join(".chvm")
        };
        Self::new(base)
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        for dir in [
            &self.base,
            &self.images,
            &self.vms,
            &self.cache,
            &self.logs,
            &self.kernels,
        ] {
            std::fs::create_dir_all(dir)?;
            // When running under sudo/doas, hand the data dirs back to the
            // invoking user so a later non-root `chvm list/logs` isn't locked
            // out of its own state by root-owned files.
            chown_to_invoker(dir);
        }
        Ok(())
    }

    pub fn vm_dir(&self, vm_id: &str) -> PathBuf {
        self.vms.join(vm_id)
    }

    pub fn image_dir(&self, digest: &str) -> PathBuf {
        self.images.join(digest)
    }
}

fn get_user_home(username: &str) -> PathBuf {
    // Try passwd lookup via nix
    #[cfg(unix)]
    {
        if let Ok(Some(user)) = nix::unistd::User::from_name(username) {
            return user.dir;
        }
    }
    Path::new("/home").join(username)
}

/// (uid, gid) of the user who invoked us under sudo/doas, but only when we are
/// actually running as root (otherwise there is nothing to hand back).
pub fn invoker_ids() -> Option<(u32, u32)> {
    #[cfg(unix)]
    {
        if nix::unistd::geteuid().as_raw() != 0 {
            return None;
        }
        let username = env::var("SUDO_USER")
            .ok()
            .or_else(|| env::var("DOAS_USER").ok())?;
        if let Ok(Some(user)) = nix::unistd::User::from_name(&username) {
            return Some((user.uid.as_raw(), user.gid.as_raw()));
        }
    }
    None
}

/// Best-effort chown of a single path to the invoking user (no-op if not root
/// or no sudo/doas context). Failures are ignored — this is a convenience to
/// avoid lock-outs, not a correctness requirement.
///
/// A symlink is left alone: neither it nor its target changes owner.
pub fn chown_to_invoker(path: &Path) {
    let Some((uid, gid)) = invoker_ids() else {
        return;
    };
    if let Ok((fd, kind)) = open_nofollow(None, path.as_os_str()) {
        if !kind.is_symlink() {
            chown_fd(&fd, uid, gid);
        }
    }
}

/// Best-effort recursive chown of a path tree to the invoking user.
///
/// The tree may contain guest- or image-controlled content, so the walk never
/// follows or chowns symlinks, never enters guest filesystem trees (see
/// [`is_guest_tree`]) and never crosses onto another filesystem.
pub fn chown_tree_to_invoker(path: &Path) {
    let Some((uid, gid)) = invoker_ids() else {
        return;
    };
    walk_host_tree(path, &mut |_, fd| chown_fd(fd, uid, gid));
}

/// Change the owner of the exact inode behind `fd`. Going through the
/// descriptor means a concurrent rename cannot redirect the chown.
fn chown_fd(fd: &OwnedFd, uid: u32, gid: u32) {
    let _ = nix::unistd::fchownat(
        Some(fd.as_raw_fd()),
        "",
        Some(nix::unistd::Uid::from_raw(uid)),
        Some(nix::unistd::Gid::from_raw(gid)),
        AtFlags::AT_EMPTY_PATH | AtFlags::AT_SYMLINK_NOFOLLOW,
    );
}

#[derive(Clone, Copy)]
struct InodeKind {
    mode: libc::mode_t,
    dev: libc::dev_t,
}

impl InodeKind {
    fn is_symlink(self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFLNK
    }

    fn is_dir(self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }
}

/// Open `name` (relative to `dir` when given) as an O_PATH handle on the inode
/// itself, without following a final symlink.
fn open_nofollow(dir: Option<&OwnedFd>, name: &OsStr) -> nix::Result<(OwnedFd, InodeKind)> {
    let raw = nix::fcntl::openat(
        dir.map(|d| d.as_raw_fd()),
        name,
        OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    // SAFETY: openat just returned this descriptor and nothing else owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let stat = nix::sys::stat::fstat(fd.as_raw_fd())?;
    let kind = InodeKind {
        mode: stat.st_mode,
        dev: stat.st_dev,
    };
    Ok((fd, kind))
}

/// Directories inside the data dir that hold a guest filesystem. Ownership in
/// there belongs to the image or the guest, never to the invoking user.
fn is_guest_tree(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    matches!(
        name.as_ref(),
        "rootfs" | "storage" | "merged" | "upper" | "work"
    ) || ["prepared-", "mount-", ".rootfs.", ".prepared-"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Visit `root` and everything below it that belongs to the host side of the
/// data dir. Unreadable entries are skipped.
fn walk_host_tree(root: &Path, visit: &mut dyn FnMut(&Path, &OwnedFd)) {
    fn walk(dir: &OwnedFd, path: &Path, dev: libc::dev_t, visit: &mut dyn FnMut(&Path, &OwnedFd)) {
        let Ok(entries) = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Ok((fd, kind)) = open_nofollow(Some(dir), &name) else {
                continue;
            };
            if kind.is_symlink() || kind.dev != dev || (kind.is_dir() && is_guest_tree(&name)) {
                continue;
            }
            let child = path.join(&name);
            visit(&child, &fd);
            if kind.is_dir() {
                walk(&fd, &child, dev, visit);
            }
        }
    }

    let Ok((fd, kind)) = open_nofollow(None, root.as_os_str()) else {
        return;
    };
    if kind.is_symlink() {
        return;
    }
    visit(root, &fd);
    if kind.is_dir() {
        walk(&fd, root, kind.dev, visit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Serializes the tests that read or change CHVM_HOME.
    static CHVM_HOME: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_paths_new() {
        let base = PathBuf::from("/test/chvm");
        let paths = Paths::new(base.clone());

        assert_eq!(paths.base, PathBuf::from("/test/chvm"));
        assert_eq!(paths.images, PathBuf::from("/test/chvm/images"));
        assert_eq!(paths.vms, PathBuf::from("/test/chvm/vms"));
        assert_eq!(paths.cache, PathBuf::from("/test/chvm/cache"));
        assert_eq!(paths.logs, PathBuf::from("/test/chvm/logs"));
        assert_eq!(paths.kernels, PathBuf::from("/test/chvm/kernels"));
        assert_eq!(paths.config_file, PathBuf::from("/test/chvm/config.json"));
    }

    #[test]
    fn test_vm_dir() {
        let paths = Paths::new(PathBuf::from("/test"));
        let vm_dir = paths.vm_dir("test-vm-123");
        assert_eq!(vm_dir, PathBuf::from("/test/vms/test-vm-123"));
    }

    #[test]
    fn test_image_dir() {
        let paths = Paths::new(PathBuf::from("/test"));
        let image_dir = paths.image_dir("sha256-abc123");
        assert_eq!(image_dir, PathBuf::from("/test/images/sha256-abc123"));
    }

    #[test]
    fn test_ensure_dirs() {
        let temp_dir = TempDir::new().unwrap();
        let base = temp_dir.path().join("chvm");
        let paths = Paths::new(base.clone());

        paths.ensure_dirs().unwrap();

        assert!(paths.base.exists());
        assert!(paths.images.exists());
        assert!(paths.vms.exists());
        assert!(paths.cache.exists());
        assert!(paths.logs.exists());
        assert!(paths.kernels.exists());
    }

    #[test]
    fn test_resolve_with_chvm_home() {
        let _env = CHVM_HOME.lock().unwrap();
        let temp_dir = TempDir::new().unwrap();
        let custom_home = temp_dir.path().join("custom_chvm");

        env::set_var("CHVM_HOME", custom_home.to_str().unwrap());
        let paths = Paths::resolve();
        env::remove_var("CHVM_HOME");

        assert_eq!(paths.base, custom_home);
    }

    #[test]
    fn test_paths_resolve_creates_valid_structure() {
        let _env = CHVM_HOME.lock().unwrap();
        let paths = Paths::resolve();

        assert!(paths.base.to_string_lossy().contains(".chvm"));
        assert!(paths.images.ends_with("images"));
        assert!(paths.vms.ends_with("vms"));
        assert!(paths.cache.ends_with("cache"));
        assert!(paths.logs.ends_with("logs"));
        assert!(paths.kernels.ends_with("kernels"));
        assert!(paths.config_file.ends_with("config.json"));
    }

    #[test]
    fn test_get_user_home_fallback() {
        let home = get_user_home("testuser");
        assert_eq!(home, PathBuf::from("/home/testuser"));
    }

    fn visited(root: &Path) -> Vec<PathBuf> {
        let mut seen = Vec::new();
        walk_host_tree(root, &mut |path, fd| {
            // The handle must be the inode at the reported path.
            use std::os::unix::fs::MetadataExt;
            let stat = nix::sys::stat::fstat(fd.as_raw_fd()).unwrap();
            assert_eq!(stat.st_ino, std::fs::symlink_metadata(path).unwrap().ino());
            seen.push(path.strip_prefix(root).unwrap().to_path_buf());
        });
        seen.sort();
        seen
    }

    #[test]
    fn chown_walk_never_touches_or_follows_symlinks() {
        let outside = TempDir::new().unwrap();
        std::fs::write(outside.path().join("host-file"), b"host").unwrap();
        let tree = TempDir::new().unwrap();
        std::fs::create_dir(tree.path().join("sub")).unwrap();
        std::fs::write(tree.path().join("sub/state.json"), b"{}").unwrap();
        std::os::unix::fs::symlink(outside.path(), tree.path().join("dirlink")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("host-file"),
            tree.path().join("sub/filelink"),
        )
        .unwrap();

        assert_eq!(
            visited(tree.path()),
            ["", "sub", "sub/state.json"].map(PathBuf::from)
        );
    }

    #[test]
    fn chown_walk_ignores_a_symlinked_start_path() {
        let outside = TempDir::new().unwrap();
        let tmp = TempDir::new().unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        assert!(visited(&link).is_empty());
    }

    #[test]
    fn chown_walk_skips_guest_filesystem_trees() {
        let tree = TempDir::new().unwrap();
        for dir in [
            "images/abc/rootfs/bin",
            "images/abc/prepared-rootfs-base-v2/bin",
            "images/abc/.rootfs.tmp-1/bin",
            "vms/vm1/storage/overlay/merged/bin",
            "vms/vm1/mount-0/data",
            "vms/vm1/upper/etc",
            "vms/vm1/work/work",
        ] {
            std::fs::create_dir_all(tree.path().join(dir)).unwrap();
        }
        std::fs::write(tree.path().join("vms/vm1/state.json"), b"{}").unwrap();

        assert_eq!(
            visited(tree.path()),
            [
                "",
                "images",
                "images/abc",
                "vms",
                "vms/vm1",
                "vms/vm1/state.json"
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn chown_walk_stops_at_mount_points() {
        // /dev is a different filesystem from its mounts (/dev/pts, /dev/shm).
        let dev = |p: &str| {
            std::fs::symlink_metadata(p).map(|m| {
                use std::os::unix::fs::MetadataExt;
                m.dev()
            })
        };
        let (Ok(root), Ok(pts)) = (dev("/dev"), dev("/dev/pts")) else {
            return;
        };
        if root == pts {
            return;
        }
        walk_host_tree(Path::new("/dev"), &mut |path, _| {
            assert!(!path.starts_with("/dev/pts"), "{}", path.display());
        });
    }
}
