//! Where chvm keeps its data, and who may get at it.
//!
//! ```text
//! /var/lib/chvm/        root:chvm 0750 (0700 without the group)
//!   config.json         read by root only
//!   bin/                helpers put there by the administrator
//!   images/ base-images/ vms/ kernels/ disks/   root 0700
//!   public/             what the chvm group may read, see `crate::public`
//! ```

use std::ffi::OsString;
use std::fs::File;
use std::io::{Error, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use crate::permissions::{self, invoker_uid, is_root, private_group};
use crate::public::Publisher;

/// The same for every user.
pub const DEFAULT_DATA_DIR: &str = "/var/lib/chvm";

/// Standard directory layout for CHVM data.
#[derive(Debug, Clone)]
pub struct Paths {
    pub base: PathBuf,
    pub images: PathBuf,
    pub base_images: PathBuf,
    pub vms: PathBuf,
    pub kernels: PathBuf,
    /// Data disks, see [`crate::disk`].
    pub disks: PathBuf,
    pub config_file: PathBuf,
}

impl Paths {
    pub fn new(base: PathBuf) -> Self {
        Self {
            images: base.join("images"),
            base_images: base.join("base-images"),
            vms: base.join("vms"),
            kernels: base.join("kernels"),
            disks: base.join("disks"),
            config_file: base.join("config.json"),
            base,
        }
    }

    /// The data directory: `CHVM_HOME`, or else [`DEFAULT_DATA_DIR`].
    pub fn resolve() -> Self {
        Self::from_env(std::env::var_os("CHVM_HOME"))
    }

    fn from_env(home: Option<OsString>) -> Self {
        let base = match home.filter(|home| !home.is_empty()) {
            // VMs are recognised by paths in it, whatever the current directory.
            Some(home) => std::path::absolute(&home).unwrap_or_else(|_| home.into()),
            None => DEFAULT_DATA_DIR.into(),
        };
        Self::new(base)
    }

    /// Create the data directory and close it to others.
    ///
    /// The mode and owner of a directory that was there before are only changed
    /// if it is the default one, which is chvm's alone. For any other, see
    /// [`Self::share_with_group`].
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        self.check()?;
        let is_new = !self.base.try_exists()?;
        if is_new {
            if let Some(parent) = self.base.parent() {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o755).create(parent)?;
            }
            create_private_dir(&self.base)?;
            // Somebody else may have been faster.
            self.check()?;
        }
        if is_new || self.base == Path::new(DEFAULT_DATA_DIR) {
            set_dir_access(&self.base, true)?;
        }
        // They hold root filesystems of images and guests, whose setuid
        // programs any user of the host could run, and the environment and
        // output of VMs.
        // Data disks hold what VMs keep.
        for dir in [
            &self.images,
            &self.base_images,
            &self.vms,
            &self.kernels,
            &self.disks,
        ] {
            create_private_dir(dir)?;
            set_dir_access(dir, false)?;
        }
        Publisher::new(self).ensure_dirs()
    }

    /// Let the `chvm` group into the data directory, whichever it is. This does
    /// not include the private directories in it.
    pub fn share_with_group(&self) -> std::io::Result<()> {
        set_dir_access(&std::fs::canonicalize(&self.base)?, true)
    }

    /// Fail if somebody else could put another directory in the place of the
    /// data directory, or files into it: root runs programs and mounts
    /// directories named there.
    ///
    /// Only root and the user who called sudo or doas are trusted. That user
    /// may run chvm as root and so needs no such detour. Called without root,
    /// this tells what the caller would get with sudo.
    pub fn check(&self) -> std::io::Result<()> {
        let invoker = match is_root() {
            true => invoker_uid(),
            false => Some(nix::unistd::getuid().as_raw()),
        };
        check_controlled_by(&self.base, &Trusted::with(invoker))
    }

    pub fn vm_dir(&self, vm_id: &str) -> PathBuf {
        self.vms.join(vm_id)
    }

    pub fn image_dir(&self, digest: &str) -> PathBuf {
        self.images.join(digest)
    }
}

/// Create a directory for root only, unless it exists.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

/// Set who may enter `dir`: root, and the `chvm` group if `shared`.
pub(crate) fn set_dir_access(dir: &Path, shared: bool) -> std::io::Result<()> {
    let opened = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir);
    match opened {
        // Moved elsewhere by the administrator, whose choice of permissions it is.
        Err(e) if dir.is_symlink() => {
            tracing::debug!(dir = %dir.display(), error = %e, "Leaving the permissions of a symlinked directory alone");
            Ok(())
        }
        Err(e) => Err(e),
        Ok(file) => {
            let group = permissions::access_group().filter(|_| shared);
            permissions::set_access(&file, 0o700, group)
        }
    }
}

/// Users and groups that may control the data directory.
struct Trusted {
    uids: Vec<u32>,
    gids: Vec<u32>,
}

impl Trusted {
    /// Root and `invoker`.
    fn with(invoker: Option<u32>) -> Self {
        Self {
            uids: [Some(0), invoker, unmapped_uid()]
                .into_iter()
                .flatten()
                .collect(),
            gids: [Some(0), invoker.and_then(private_group)]
                .into_iter()
                .flatten()
                .collect(),
        }
    }
}

/// How the owners of other users' files look in a user namespace that does not
/// have them, such as a rootless container. `None` where all users exist.
fn unmapped_uid() -> Option<u32> {
    let map = std::fs::read_to_string("/proc/self/uid_map").ok()?;
    if map.split_whitespace().eq(["0", "0", "4294967295"]) {
        return None;
    }
    let uid = std::fs::read_to_string("/proc/sys/kernel/overflowuid").ok()?;
    uid.trim().parse().ok()
}

/// Walk to `path` as the kernel does and fail unless every directory and
/// symlink on the way belongs to a trusted user and can be replaced only by
/// one. What does not exist yet is fine.
fn check_controlled_by(path: &Path, trusted: &Trusted) -> std::io::Result<()> {
    const MAX_SYMLINKS: usize = 40;
    let refuse = |at: &Path, problem: String| {
        Err(Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "not using the data directory {}: {} {problem}",
                path.display(),
                at.display()
            ),
        ))
    };
    let names = |path: &Path| -> Vec<OsString> {
        path.components()
            .rev()
            .filter(|c| matches!(c, Component::Normal(_) | Component::ParentDir))
            .map(|c| c.as_os_str().to_owned())
            .collect()
    };

    let mut symlinks = 0;
    let mut current = PathBuf::from("/");
    let mut pending = names(path);
    while let Some(name) = pending.pop() {
        if name == ".." {
            current.pop();
            continue;
        }
        let next = current.join(&name);
        let meta = match std::fs::symlink_metadata(&next) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return refuse(&next, format!("cannot be checked: {e}")),
            Ok(meta) => meta,
        };
        if !trusted.uids.contains(&meta.uid()) {
            return refuse(
                &next,
                format!("belongs to another user (uid {})", meta.uid()),
            );
        }
        if meta.is_symlink() {
            symlinks += 1;
            if symlinks > MAX_SYMLINKS {
                return refuse(&next, "has too many levels of symlinks".into());
            }
            let target = std::fs::read_link(&next)?;
            if target.is_absolute() {
                current = "/".into();
            }
            pending.extend(names(&target));
            continue;
        }
        if !meta.is_dir() {
            return refuse(&next, "is not a directory".into());
        }
        let others_write = meta.mode() & 0o002 != 0
            || (meta.mode() & 0o020 != 0 && !trusted.gids.contains(&meta.gid()));
        // In a sticky directory like /tmp, only the owner of an entry can
        // replace it. Anyone can add some, though.
        let is_protected = meta.mode() & libc::S_ISVTX != 0 && !pending.is_empty();
        if others_write && !is_protected {
            return refuse(
                &next,
                format!(
                    "can be changed by other users (check it, then: chmod go-w {})",
                    next.display()
                ),
            );
        }
        current = next;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use tempfile::TempDir;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().mode() & 0o7777
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn the_data_dir_is_the_same_for_everyone_unless_chvm_home_is_set() {
        let base = |home: Option<&str>| Paths::from_env(home.map(Into::into)).base;
        assert_eq!(base(None), Path::new("/var/lib/chvm"));
        assert_eq!(base(Some("")), Path::new("/var/lib/chvm"));
        assert_eq!(base(Some("/srv/chvm")), Path::new("/srv/chvm"));
        let here = std::env::current_dir().unwrap();
        assert_eq!(base(Some("data")), here.join("data"));
    }

    #[test]
    fn layout() {
        let paths = Paths::new("/data".into());
        assert_eq!(paths.vm_dir("abc"), Path::new("/data/vms/abc"));
        assert_eq!(paths.image_dir("d1"), Path::new("/data/images/d1"));
        assert_eq!(paths.config_file, Path::new("/data/config.json"));
        assert_eq!(paths.base_images, Path::new("/data/base-images"));
        assert_eq!(paths.kernels, Path::new("/data/kernels"));
        assert_eq!(paths.disks, Path::new("/data/disks"));
    }

    #[test]
    fn only_a_new_data_dir_gets_its_permissions_but_its_contents_always_do() {
        let tmp = TempDir::new().unwrap();
        let paths = Paths::new(tmp.path().join("a/chvm"));
        paths.ensure_dirs().unwrap();
        // There is no group for a normal user.
        if !is_root() {
            assert_eq!(mode(&paths.base), 0o700);
        }
        let private = [
            &paths.images,
            &paths.base_images,
            &paths.vms,
            &paths.kernels,
            &paths.disks,
        ];
        for dir in private {
            assert_eq!(mode(dir), 0o700);
            chmod(dir, 0o755);
        }
        chmod(&paths.base, 0o755);
        paths.ensure_dirs().unwrap();
        assert_eq!(mode(&paths.base), 0o755);
        for dir in private {
            assert_eq!(mode(dir), 0o700);
        }
    }

    #[test]
    fn a_directory_moved_elsewhere_keeps_its_permissions() {
        let tmp = TempDir::new().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        chmod(&elsewhere, 0o755);
        std::fs::remove_dir(&paths.images).unwrap();
        symlink(&elsewhere, &paths.images).unwrap();
        paths.ensure_dirs().unwrap();
        assert_eq!(mode(&elsewhere), 0o755);
    }

    #[test]
    fn a_data_dir_others_could_replace_is_refused() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let me = nix::unistd::getuid().as_raw();
        let mut trusted = Trusted::with(Some(me));
        let base = root.join("parent/chvm");
        std::fs::create_dir_all(&base).unwrap();
        for dir in [&base, &root.join("parent")] {
            chmod(dir, 0o755);
        }
        symlink("parent/../parent", root.join("link")).unwrap();
        let through_link = root.join("link/chvm");
        let check = |path: &Path| check_controlled_by(path, &trusted).map_err(|e| e.to_string());

        check(&base).unwrap();
        check(&through_link).unwrap();
        check(&root.join("parent/new/chvm")).unwrap();

        // Whoever can write to the parent can rename the directory.
        chmod(&root.join("parent"), 0o757);
        for path in [&base, &through_link, &root.join("parent/new")] {
            assert!(check(path).unwrap_err().contains("chmod go-w"), "{path:?}");
        }
        // Except in a sticky one, but the data dir itself must not be open.
        chmod(&root.join("parent"), 0o1777);
        check(&base).unwrap();
        check(&through_link).unwrap();
        check(&root.join("parent")).unwrap_err();

        chmod(&root.join("parent"), 0o755);
        std::fs::write(root.join("file"), b"").unwrap();
        check(&root.join("file")).unwrap_err();
        symlink("loop", root.join("loop")).unwrap();
        assert!(check(&root.join("loop")).unwrap_err().contains("symlinks"));

        // A group counts as other users, unless it is the user's own.
        chmod(&base, 0o775);
        let gid = std::fs::metadata(&base).unwrap().gid();
        assert_eq!(check(&base).is_ok(), trusted.gids.contains(&gid));
        let no_groups = Trusted {
            uids: trusted.uids.clone(),
            gids: vec![],
        };
        check_controlled_by(&base, &no_groups).unwrap_err();

        // Nor may the directory belong to somebody else.
        if me != 0 {
            trusted.uids.retain(|uid| *uid != me);
            let err = check_controlled_by(&base, &trusted).unwrap_err();
            assert!(err.to_string().contains("belongs to another user"), "{err}");
        }
    }
}
