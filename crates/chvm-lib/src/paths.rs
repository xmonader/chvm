use std::env;
use std::ffi::OsStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::Mode;

/// Directories that only their owner (and root) may enter. They hold root
/// filesystems of images and guests, whose setuid programs any other user of
/// the host could run, and the environment and output of VMs.
const PRIVATE_DIRS: &[&str] = &["images", "base-images", "vms"];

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
        for name in PRIVATE_DIRS {
            make_private(&self.base.join(name))?;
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

/// Best-effort chown of `dir` and the files directly in it, such as a VM's
/// directory, to the invoking user.
///
/// Subdirectories are left alone: they hold filesystems of guests and images,
/// in which ownership has another meaning, or mounts of host directories.
pub fn chown_tree_to_invoker(dir: &Path) {
    let Some((uid, gid)) = invoker_ids() else {
        return;
    };
    walk_host_files(dir, &mut |_, fd| chown_fd(fd, uid, gid));
}

/// Best-effort chown of everything chvm keeps for itself in the data dir
/// `base` to the invoking user.
pub fn chown_data_dir_to_invoker(base: &Path) {
    let Some((uid, gid)) = invoker_ids() else {
        return;
    };
    walk_data_dir(base, &mut |_, fd| chown_fd(fd, uid, gid));
}

/// Close `dir` to other users, also one from an older chvm. Without root this
/// is best effort: a reader of somebody else's data dir cannot change it.
fn make_private(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let (fd, kind) = match open_nofollow(None, dir.as_os_str()) {
        Err(nix::errno::Errno::ENOENT) => return Ok(()),
        result => result?,
    };
    if !kind.is_dir() {
        // Moved elsewhere by the user, whose choice of permissions it is.
        tracing::debug!(dir = %dir.display(), "Not a directory, leaving its permissions alone");
        return Ok(());
    }
    if kind.mode & 0o7777 == 0o700 {
        return Ok(());
    }
    // fchmod does not work on O_PATH descriptors.
    let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
    match std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)) {
        Err(e) if crate::permissions::is_root() => Err(e),
        _ => Ok(()),
    }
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

struct InodeKind {
    mode: libc::mode_t,
    links: libc::nlink_t,
    mount: MountId,
}

/// Tells mounts apart, including bind mounts of the same filesystem, which
/// share the device number.
type MountId = (libc::dev_t, Option<String>);

impl InodeKind {
    fn is_symlink(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFLNK
    }

    fn is_dir(&self) -> bool {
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
        links: stat.st_nlink,
        mount: (stat.st_dev, mount_id(&fd)),
    };
    Ok((fd, kind))
}

fn mount_id(fd: &OwnedFd) -> Option<String> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).ok()?;
    let id = info.lines().find_map(|line| line.strip_prefix("mnt_id:"))?;
    Some(id.trim().to_string())
}

type Visit<'a> = &'a mut dyn FnMut(&Path, &OwnedFd);

/// Directories of the data dir that chvm fills, with the levels of
/// directories in them that are also its own (one per image, for example).
/// Anything else in the data dir was put there by the user.
const DATA_DIRS: &[(&str, usize)] = &[
    ("images", 1),
    ("base-images", 1),
    ("vms", 1),
    ("cache", 0),
    ("logs", 0),
    ("kernels", 0),
];

fn walk_data_dir(base: &Path, visit: Visit) {
    let Ok((fd, kind)) = open_nofollow(None, base.as_os_str()) else {
        return;
    };
    if !kind.is_dir() {
        return;
    }
    visit(base, &fd);
    walk(&fd, base, &kind.mount, 0, visit);
    for (name, levels) in DATA_DIRS {
        if let Ok((dir, sub)) = open_nofollow(Some(&fd), name.as_ref()) {
            if sub.is_dir() && sub.mount == kind.mount {
                let path = base.join(name);
                visit(&path, &dir);
                walk(&dir, &path, &kind.mount, *levels, visit);
            }
        }
    }
}

/// Visit `dir` and the files directly in it.
fn walk_host_files(dir: &Path, visit: Visit) {
    if let Ok((fd, kind)) = open_nofollow(None, dir.as_os_str()) {
        if kind.is_dir() {
            visit(dir, &fd);
            walk(&fd, dir, &kind.mount, 0, visit);
        }
    }
}

/// Visit what is in `dir`, entering `levels` levels of directories and not
/// even visiting deeper ones. Skips symlinks and mount points, and files with
/// several hard links, since the others may be anywhere. Unreadable entries
/// are skipped as well.
fn walk(dir: &OwnedFd, path: &Path, mount: &MountId, levels: usize, visit: Visit) {
    let Ok(entries) = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok((fd, kind)) = open_nofollow(Some(dir), &name) else {
            continue;
        };
        if kind.is_symlink() || kind.mount != *mount {
            continue;
        }
        let child = path.join(&name);
        if !kind.is_dir() {
            if kind.links == 1 {
                visit(&child, &fd);
            }
        } else if levels > 0 {
            visit(&child, &fd);
            walk(&fd, &child, mount, levels - 1, visit);
        }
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
    fn guest_filesystems_are_closed_to_other_users() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        // As older versions created them.
        for name in PRIVATE_DIRS {
            let dir = paths.base.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        paths.ensure_dirs().unwrap();
        for name in PRIVATE_DIRS {
            assert_eq!(mode(&paths.base.join(name)), 0o700, "{name}");
        }

        // The target of a symlink is not ours to change.
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir(&paths.images).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &paths.images).unwrap();
        paths.ensure_dirs().unwrap();
        assert_eq!(mode(&elsewhere), 0o755);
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

    /// Paths relative to `root` that `walk` visits.
    fn visited(walk: fn(&Path, Visit), root: &Path) -> Vec<PathBuf> {
        let mut seen = Vec::new();
        walk(root, &mut |path, fd| {
            // The handle must be the inode at the reported path.
            use std::os::unix::fs::MetadataExt;
            let stat = nix::sys::stat::fstat(fd.as_raw_fd()).unwrap();
            assert_eq!(stat.st_ino, std::fs::symlink_metadata(path).unwrap().ino());
            seen.push(path.strip_prefix(root).unwrap().to_path_buf());
        });
        seen.sort();
        seen
    }

    /// Create files below `root`, with their directories.
    fn files(root: &Path, paths: &[&str]) {
        for path in paths {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"").unwrap();
        }
    }

    #[test]
    fn chown_walk_never_touches_or_follows_links() {
        let outside = TempDir::new().unwrap();
        files(outside.path(), &["host-file", "vm/state.json"]);
        let host_file = outside.path().join("host-file");
        let tree = TempDir::new().unwrap();
        files(tree.path(), &["vms/a/state.json"]);
        let link = |to: &Path, at: &str| {
            std::os::unix::fs::symlink(to, tree.path().join(at)).unwrap();
        };
        link(outside.path(), "images");
        link(outside.path(), "vms/b");
        link(&host_file, "vms/a/log");
        link(&host_file, "config.json");
        std::fs::hard_link(&host_file, tree.path().join("vms/a/hard")).unwrap();

        assert_eq!(
            visited(walk_data_dir, tree.path()),
            ["", "vms", "vms/a", "vms/a/state.json"].map(PathBuf::from)
        );
        assert_eq!(
            visited(walk_host_files, &tree.path().join("vms/a")),
            ["", "state.json"].map(PathBuf::from)
        );
    }

    #[test]
    fn chown_walk_ignores_a_symlinked_start_path() {
        let outside = TempDir::new().unwrap();
        let tmp = TempDir::new().unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        assert!(visited(walk_data_dir, &link).is_empty());
        assert!(visited(walk_host_files, &link).is_empty());
    }

    #[test]
    fn chown_walk_skips_guest_filesystems_whatever_they_are_called() {
        let tree = TempDir::new().unwrap();
        files(
            tree.path(),
            &[
                "config.json",
                "images/index.json",
                "images/abc/layer-0.tar.gz",
                "images/abc/rootfs/bin/sh",
                "images/abc/prepared-rootfs-base-v2/bin/sh",
                "images/abc/.rootfs.tmp-1/bin/sh",
                "images/abc/rootfs.old/bin/sh",
                "vms/vm1/state.json",
                "vms/vm1/storage/overlay/merged/bin/sh",
                "vms/vm1/mount-0/data",
                "vms/vm1/backup/etc/shadow",
                "my-rootfs/bin/sh",
            ],
        );

        assert_eq!(
            visited(walk_data_dir, tree.path()),
            [
                "",
                "config.json",
                "images",
                "images/abc",
                "images/abc/layer-0.tar.gz",
                "images/index.json",
                "vms",
                "vms/vm1",
                "vms/vm1/state.json"
            ]
            .map(PathBuf::from)
        );
        assert_eq!(
            visited(walk_host_files, &tree.path().join("vms/vm1")),
            ["", "state.json"].map(PathBuf::from)
        );
    }

    /// Runs itself in new user and mount namespaces to be able to mount.
    #[test]
    #[ignore = "needs unprivileged user namespaces"]
    fn chown_walk_stops_at_bind_mounts_of_the_same_filesystem() {
        const CHILD_MARKER: &str = "CHVM_MOUNT_TEST_CHILD";
        if env::var_os(CHILD_MARKER).is_none() {
            let status = std::process::Command::new("unshare")
                .arg("-Urm")
                .arg(env::current_exe().unwrap())
                .args(["chown_walk_stops_at_bind_mounts", "--ignored"])
                .env(CHILD_MARKER, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let tree = TempDir::new().unwrap();
        files(
            tree.path(),
            &["host/a/file", "data/vms/x/f", "data/vms/y/f"],
        );
        std::fs::create_dir(tree.path().join("data/images")).unwrap();
        let data = tree.path().join("data");
        for (from, to) in [
            ("host", "images"),
            ("host/a", "vms/y"),
            ("host/a/file", "vms/x/f"),
        ] {
            nix::mount::mount(
                Some(&tree.path().join(from)),
                &data.join(to),
                None::<&str>,
                nix::mount::MsFlags::MS_BIND,
                None::<&str>,
            )
            .unwrap();
        }
        let seen = visited(walk_data_dir, &data);
        for to in ["images", "vms/y", "vms/x/f"] {
            nix::mount::umount(&data.join(to)).unwrap();
        }
        assert_eq!(seen, ["", "vms", "vms/x"].map(PathBuf::from));
    }
}
