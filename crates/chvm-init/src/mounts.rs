use nix::mount::{mount, MsFlags};

use crate::cmdline_parser::VolumeMount;

/// Mount the pseudo filesystems. Fails if one of /proc, /sys and /dev, without
/// which nothing else works, cannot be mounted; the others only get a warning.
pub fn mount_essential() -> Result<(), Box<dyn std::error::Error>> {
    let none = MsFlags::empty();
    let shm = MsFlags::MS_NOSUID | MsFlags::MS_NODEV;
    let mounts = [
        ("proc", "/proc", "proc", none, "", true),
        ("sysfs", "/sys", "sysfs", none, "", true),
        ("devtmpfs", "/dev", "devtmpfs", none, "", true),
        (
            "devpts",
            "/dev/pts",
            "devpts",
            none,
            "gid=5,mode=620",
            false,
        ),
        ("tmpfs", "/dev/shm", "tmpfs", shm, "mode=1777", false),
        ("tmpfs", "/tmp", "tmpfs", none, "", false),
        ("tmpfs", "/run", "tmpfs", none, "", false),
    ];

    for (source, target, fstype, flags, data, required) in mounts {
        if let Err(e) = std::fs::create_dir_all(target) {
            eprintln!("[init] Warning: Failed to create mount target {target}: {e}");
        }

        let data_opt: Option<&str> = if data.is_empty() { None } else { Some(data) };
        match mount(Some(source), target, Some(fstype), flags, data_opt) {
            Ok(()) => {}
            Err(nix::errno::Errno::EBUSY) => {} // Already mounted
            Err(e) if required => return Err(format!("mounting {target}: {e}").into()),
            Err(e) => eprintln!("[init] Warning: Failed to mount {target}: {e}"),
        }
    }

    // Create symlinks
    let _ = std::os::unix::fs::symlink("/proc/self/fd", "/dev/fd");
    let _ = std::os::unix::fs::symlink("/proc/self/fd/0", "/dev/stdin");
    let _ = std::os::unix::fs::symlink("/proc/self/fd/1", "/dev/stdout");
    let _ = std::os::unix::fs::symlink("/proc/self/fd/2", "/dev/stderr");

    Ok(())
}

/// Mount the virtiofs volumes, stopping at the first one that fails.
pub fn mount_volumes(volumes: &[VolumeMount]) -> Result<(), String> {
    volumes.iter().try_for_each(mount_volume)
}

pub fn mount_volume(VolumeMount { tag, target }: &VolumeMount) -> Result<(), String> {
    println!("[init] Mounting volume {tag} at {target}");
    std::fs::create_dir_all(target)
        .map_err(|e| format!("Failed to create mount target {target}: {e}"))?;
    mount(
        Some(tag.as_str()),
        target.as_str(),
        Some("virtiofs"),
        MsFlags::empty(),
        None::<&str>,
    )
    .map_err(|e| format!("Failed to mount volume {tag} at {target}: {e}"))
}
