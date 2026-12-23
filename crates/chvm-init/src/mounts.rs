use nix::mount::{mount, MsFlags};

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

pub fn mount_volumes() -> Result<(), Box<dyn std::error::Error>> {
    let cmdline = match std::fs::read_to_string("/proc/cmdline") {
        Ok(c) => c,
        Err(_) => return Ok(()),
    };

    for part in cmdline.split_whitespace() {
        if let Some(mounts_str) = part.strip_prefix("chvm.mounts=") {
            for m in mounts_str.split(',') {
                if let Some((tag, target)) = m.split_once('=') {
                    println!("[init] Mounting volume {tag} at {target}");
                    if let Err(e) = std::fs::create_dir_all(target) {
                        eprintln!("[init] Warning: Failed to create mount target {target}: {e}");
                    }
                    match mount(
                        Some(tag),
                        target,
                        Some("virtiofs"),
                        MsFlags::empty(),
                        None::<&str>,
                    ) {
                        Ok(()) => {}
                        Err(e) => eprintln!(
                            "[init] Warning: Failed to mount volume {tag} at {target}: {e}"
                        ),
                    }
                }
            }
        }
    }

    Ok(())
}
