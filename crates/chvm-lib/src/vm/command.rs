//! Whether the command of a new VM exists, without starting the VM.

use std::path::{Path, PathBuf};

use crate::oci::root_dir::RootDir;
use crate::vm::state::InitConfig;

/// PATH of a command that is given none. Keep in sync with
/// chvm-init/src/helpers.rs
const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Same limit as the kernel's path walk.
const MAX_SYMLINKS: usize = 40;
/// What the guest has here is not in its image: chvm-init mounts something, or
/// chvm puts files there.
const FILLED_LATER: &[&str] = &[
    "/dev",
    "/proc",
    "/sys",
    "/run",
    "/tmp",
    "/chvm-bin",
    "/chvm-init",
    "/usr/bin/mycelium",
];

/// Whether the guest will certainly not find the program to run in `rootfs`.
/// Looks where chvm-init does. If in doubt, the program is not missing.
pub(super) fn is_missing(rootfs: &Path, init: &InitConfig) -> bool {
    let Some(program) = init.cmd.first().filter(|program| !program.is_empty()) else {
        return false;
    };
    let Ok(root) = RootDir::open(rootfs) else {
        return false;
    };
    let dir = Path::new("/").join(init.working_dir.as_deref().unwrap_or_default());
    if program.contains('/') {
        return !may_exist(&root, dir.join(program));
    }
    let path = (init.env.iter().rev())
        .find_map(|var| var.strip_prefix("PATH="))
        .unwrap_or(DEFAULT_PATH);
    !path
        .split(':')
        .any(|entry| may_exist(&root, dir.join(entry).join(program)))
}

/// `path` is absolute. Symlinks are resolved within `root`.
fn may_exist(root: &RootDir, mut path: PathBuf) -> bool {
    for _ in 0..MAX_SYMLINKS {
        if FILLED_LATER.iter().any(|filled| path.starts_with(filled)) {
            return true;
        }
        let relative = path.strip_prefix("/").unwrap_or(&path);
        let location = match root.locate_existing(relative) {
            Ok(Some(location)) => location,
            Ok(None) => return path.file_name().is_none(),
            Err(_) => return true,
        };
        match location.stat() {
            Ok(None) => return false,
            Ok(Some(stat)) if stat.st_mode & libc::S_IFMT == libc::S_IFLNK => {}
            _ => return true,
        }
        let Ok(target) = std::fs::read_link(location.proc_path()) else {
            return true;
        };
        path = path.parent().unwrap_or(Path::new("/")).join(target);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_a_program_that_cannot_be_there_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in ["usr/bin", "opt/app"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in ["usr/bin/busybox", "opt/app/run"] {
            std::fs::write(root.join(file), "").unwrap();
        }
        symlink("usr/bin", root.join("bin")).unwrap();
        // Absolute, as seen by the guest.
        symlink("/bin/busybox", root.join("usr/bin/sh")).unwrap();
        symlink("/run/late", root.join("usr/bin/late")).unwrap();
        symlink("nowhere", root.join("usr/bin/dangling")).unwrap();
        symlink("loop", root.join("usr/bin/loop")).unwrap();
        // Exists only on the host.
        symlink("/etc/passwd", root.join("usr/bin/outside")).unwrap();

        let missing = |program: &str, env: &[&str], dir: &str| {
            let init = InitConfig {
                cmd: vec![program.into(), "arg".into()],
                env: env.iter().map(ToString::to_string).collect(),
                working_dir: Some(dir.into()),
                user: None,
                stdio: Default::default(),
            };
            is_missing(root, &init)
        };
        for program in ["sh", "/bin/sh", "/opt/app/run", "bin/sh", "late", "loop"] {
            assert!(!missing(program, &[], "/"), "{program}");
        }
        for program in ["mycelium", "/chvm-init", "/proc/self/exe", ""] {
            assert!(!missing(program, &[], "/"), "{program}");
        }
        for program in [
            "nosuch",
            "/bin/nosuch",
            "/no/such",
            "run",
            "dangling",
            "outside",
        ] {
            assert!(missing(program, &[], "/"), "{program}");
        }
        assert!(!missing("./run", &[], "/opt/app"));
        assert!(missing("./run", &[], "/opt"));
        let path = ["PATH=/bin", "PATH=/nowhere:app"];
        assert!(!missing("run", &path, "/opt"));
        assert!(missing("sh", &path, "/opt"));
        assert!(!is_missing(
            Path::new("/nonexistent"),
            &InitConfig {
                cmd: vec!["sh".into()],
                env: vec![],
                working_dir: None,
                user: None,
                stdio: Default::default(),
            }
        ));
    }
}
