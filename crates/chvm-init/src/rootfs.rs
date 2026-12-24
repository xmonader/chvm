use std::os::unix::fs::{FileTypeExt, MetadataExt};

use nix::mount::{mount, MntFlags, MsFlags};

#[derive(Debug, Clone, PartialEq, Eq)]
struct RootSpec {
    source: String,
    fstype: Option<String>,
    /// Path of this binary inside the root filesystem.
    init: String,
}

impl RootSpec {
    fn is_virtiofs(&self) -> bool {
        self.source == "rootfs" || self.fstype.as_deref() == Some("virtiofs")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MountInfo {
    source: String,
    fstype: String,
}

fn parse_root_spec(cmdline: &str) -> RootSpec {
    let mut source = "/dev/vda".to_string();
    let mut fstype = None;
    let mut init = "/chvm-init".to_string();

    for part in cmdline.split_whitespace() {
        if let Some(root) = part.strip_prefix("root=") {
            source = root.to_string();
        } else if let Some(kind) = part.strip_prefix("rootfstype=") {
            fstype = Some(kind.to_string());
        } else if let Some(path) = part.strip_prefix("init=") {
            init = path.to_string();
        }
    }

    RootSpec {
        source,
        fstype,
        init,
    }
}

/// The mount visible at `/`: the last one listed, if several are stacked.
fn find_root_mount(mounts: &str) -> Option<MountInfo> {
    mounts.lines().rev().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (source, target, fstype) = (fields.next()?, fields.next()?, fields.next()?);
        (target == "/").then(|| MountInfo {
            source: source.to_string(),
            fstype: fstype.to_string(),
        })
    })
}

/// Whether `/` is the filesystem on the given block device.
fn root_is_on_device(device: &str) -> bool {
    match (std::fs::metadata("/"), std::fs::metadata(device)) {
        (Ok(root), Ok(dev)) => dev.file_type().is_block_device() && root.dev() == dev.rdev(),
        _ => false,
    }
}

/// `on_device` tells whether the current root is on the desired block device.
fn needs_root_switch(current: &MountInfo, desired: &RootSpec, on_device: bool) -> bool {
    if desired.is_virtiofs() {
        return !(current.source == "rootfs" && current.fstype == "virtiofs");
    }

    // The kernel lists the root it mounted from `root=` as /dev/root, so the
    // name alone does not identify the device.
    !(on_device || current.source == "/dev/root" || current.source == desired.source)
}

pub fn should_mount_rootfs() -> bool {
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let desired = parse_root_spec(&cmdline);
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();

    match find_root_mount(&mounts) {
        Some(current) => needs_root_switch(&current, &desired, root_is_on_device(&desired.source)),
        None => true,
    }
}

pub fn mount_rootfs() -> Result<(), Box<dyn std::error::Error>> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let root = parse_root_spec(&cmdline);

    let new_root = "/mnt/rootfs";
    std::fs::create_dir_all(new_root)?;

    let fstype = if root.is_virtiofs() {
        "virtiofs"
    } else {
        root.fstype.as_deref().unwrap_or("ext4")
    };

    println!(
        "[init] Mounting rootfs source {} type {} at {}",
        root.source, fstype, new_root
    );

    mount(
        Some(root.source.as_str()),
        new_root,
        Some(fstype),
        MsFlags::empty(),
        None::<&str>,
    )?;

    // Verify mount by what chvm puts into every root. The image itself need
    // not contain anything in particular, not even a shell.
    let init_path = format!("{new_root}{}", root.init);
    if !std::path::Path::new(&init_path).exists() {
        return Err(format!("mounted rootfs but {init_path} not found").into());
    }

    println!("[init] Rootfs mounted successfully");
    switch_root(new_root)?;
    println!("[init] Switched root successfully");

    Ok(())
}

fn switch_root(new_root: &str) -> Result<(), Box<dyn std::error::Error>> {
    std::env::set_current_dir(new_root)?;

    // Move essential mounts
    for m in ["/dev", "/proc", "/sys", "/run", "/tmp"] {
        let new_path = format!("{new_root}{m}");
        if let Err(e) = std::fs::create_dir_all(&new_path) {
            eprintln!("[init] Warning: Failed to create {new_path}: {e}");
            continue;
        }
        if let Err(e) = mount(
            Some(m),
            new_path.as_str(),
            None::<&str>,
            MsFlags::MS_MOVE,
            None::<&str>,
        ) {
            eprintln!("[init] Warning: Failed to move mount {m} to {new_path}: {e}");
        }
    }

    // Pivot root; the old one ends up on /mnt
    let _ = std::fs::create_dir_all("mnt");
    match nix::unistd::pivot_root(".", "mnt") {
        Ok(()) => {
            if let Err(e) = nix::mount::umount2("/mnt", MntFlags::MNT_DETACH) {
                eprintln!("[init] Warning: Failed to unmount old root /mnt: {e}");
            }
        }
        Err(_) => {
            // Fallback to chroot
            nix::unistd::chroot(".")?;
        }
    }

    std::env::set_current_dir("/")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_root_spec_defaults_to_block_root() {
        let spec = parse_root_spec("console=hvc0 rw init=/chvm-init");
        assert_eq!(
            spec,
            RootSpec {
                source: "/dev/vda".into(),
                fstype: None,
                init: "/chvm-init".into(),
            }
        );
    }

    #[test]
    fn parse_root_spec_reads_virtiofs_root() {
        let spec = parse_root_spec("root=rootfs rootfstype=virtiofs init=/chvm-init");
        assert_eq!(
            spec,
            RootSpec {
                source: "rootfs".into(),
                fstype: Some("virtiofs".into()),
                init: "/chvm-init".into(),
            }
        );
    }

    fn mounted(source: &str, fstype: &str) -> MountInfo {
        MountInfo {
            source: source.into(),
            fstype: fstype.into(),
        }
    }

    #[test]
    fn block_root_does_not_switch_when_already_on_disk_root() {
        let desired = parse_root_spec("root=/dev/vda rw");
        // Identified by device number, whatever the kernel calls it
        assert!(!needs_root_switch(&mounted("x", "ext4"), &desired, true));
        for source in ["/dev/vda", "/dev/root"] {
            assert!(!needs_root_switch(
                &mounted(source, "ext4"),
                &desired,
                false
            ));
        }
    }

    #[test]
    fn block_root_switches_from_initramfs() {
        let desired = parse_root_spec("root=/dev/vda rw");
        for current in [mounted("rootfs", "rootfs"), mounted("/dev/vdb", "ext4")] {
            assert!(needs_root_switch(&current, &desired, false));
        }
    }

    #[test]
    fn virtiofs_root_switches_until_real_root_is_mounted() {
        let desired = parse_root_spec("root=rootfs rootfstype=virtiofs");
        assert!(needs_root_switch(
            &mounted("tmpfs", "tmpfs"),
            &desired,
            false
        ));
        assert!(!needs_root_switch(
            &mounted("rootfs", "virtiofs"),
            &desired,
            false
        ));
    }

    #[test]
    fn topmost_root_mount_counts() {
        let mounts = "rootfs / rootfs rw 0 0\n/dev/root / ext4 rw 0 0\nproc /proc proc rw 0 0\n";
        assert_eq!(find_root_mount(mounts), Some(mounted("/dev/root", "ext4")));
        assert_eq!(find_root_mount(""), None);
    }

    #[test]
    fn character_device_is_not_a_root_device() {
        assert!(!root_is_on_device("/dev/null"));
        assert!(!root_is_on_device("/nonexistent"));
    }
}
