//! Releasing what a VM's storage occupies on the host: virtiofsd processes and
//! mounts. Everything is found through the VM's directory, never through a
//! recorded PID, which another process may have by now.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use nix::errno::Errno;
use nix::mount::{umount2, MntFlags};
use nix::sys::signal::{kill, killpg, Signal};
use nix::unistd::{getpgid, Pid};
use tracing::warn;

/// Socket of the virtiofsd serving the VM's volume number `index`.
pub(super) fn volume_socket(vm_dir: &Path, index: usize) -> PathBuf {
    vm_dir.join(format!("mount-{index}/storage/virtiofsd.sock"))
}

/// Stop every virtiofsd of a VM and unmount its filesystems. Does nothing if
/// there is nothing to release, so it is safe to call at any time, but only
/// while the VMM is not running.
pub(super) fn release_storage(vm_dir: &Path) {
    let mut storage_dirs = vec![vm_dir.join("storage")];
    for entry in std::fs::read_dir(vm_dir).into_iter().flatten().flatten() {
        if entry.file_name().as_bytes().starts_with(b"mount-") {
            storage_dirs.push(entry.path().join("storage"));
        }
    }
    for dir in storage_dirs {
        stop_virtiofsd(&dir.join("virtiofsd.sock"));
        // The overlay may have its upper layer on the quota filesystem.
        unmount(&dir.join("overlay/merged"));
        unmount(&dir.join("overlay/quota-backing"));
    }
}

fn unmount(path: &Path) {
    match umount2(path, MntFlags::MNT_DETACH) {
        // Not a mount point, or not there at all
        Ok(()) | Err(Errno::EINVAL | Errno::ENOENT) => {}
        Err(e) => warn!(path = %path.display(), error = %e, "Failed to unmount"),
    }
}

/// Kill the virtiofsd listening on `socket`, identified by the exact argument.
fn stop_virtiofsd(socket: &Path) {
    let mut argument = b"--socket-path=".to_vec();
    argument.extend_from_slice(socket.as_os_str().as_bytes());

    for pid in processes_where(|args| args.contains(&&argument[..])) {
        // It leads its own session, which includes its sandbox child. One
        // started by an older chvm shares the group of the shell it was
        // started from, which must not be killed.
        let result = if getpgid(Some(pid)) == Ok(pid) {
            killpg(pid, Signal::SIGKILL)
        } else {
            kill(pid, Signal::SIGKILL)
        };
        match result {
            Ok(()) | Err(Errno::ESRCH) => {}
            Err(e) => warn!(pid = %pid, error = %e, "Failed to kill virtiofsd"),
        }
    }
}

/// PIDs of all processes whose arguments satisfy `matches`. Zombies have none.
pub(crate) fn processes_where(matches: impl Fn(&[&[u8]]) -> bool) -> Vec<Pid> {
    let own = std::process::id() as i32;
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| *pid != own)
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|raw| matches(&raw.split(|b| *b == 0).collect::<Vec<_>>()))
        })
        .map(Pid::from_raw)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    /// A shell that carries `argument` and leads its own process group.
    fn process_with(argument: &str) -> Child {
        Command::new("sh")
            .args(["-c", "while :; do sleep 0.1; done", "daemon", argument])
            .process_group(0)
            .spawn()
            .unwrap()
    }

    #[test]
    fn only_the_virtiofsd_of_this_vm_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let vm_dir = dir.path().join("vm");
        let volume = volume_socket(&vm_dir, 0);
        std::fs::create_dir_all(volume.parent().unwrap()).unwrap();
        let arg = |path: &Path| format!("--socket-path={}", path.display());

        let mut own = [
            process_with(&arg(&vm_dir.join("storage/virtiofsd.sock"))),
            process_with(&arg(&volume)),
        ];
        let mut others = [
            // Another VM whose directory has this one's as a prefix
            process_with(&arg(&dir.path().join("vm2/storage/virtiofsd.sock"))),
            // Somebody looking at a file in the directory
            process_with(&volume.display().to_string()),
        ];
        // Until exec, a child still has our own arguments.
        for child in own.iter().chain(&others) {
            let path = format!("/proc/{}/cmdline", child.id());
            while !std::fs::read(&path).unwrap().starts_with(b"sh\0") {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        release_storage(&vm_dir);

        for child in &mut own {
            child.wait().unwrap();
        }
        let survivors = others.iter_mut().map(|c| c.try_wait().unwrap().is_none());
        let survivors: Vec<bool> = survivors.collect();
        for mut child in others {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert_eq!(survivors, [true, true]);
    }
}
