//! Data disks, and the order in which they and the volumes are mounted.
//!
//! A disk that is not where it was asked for must stop the VM: the workload
//! would write to the root filesystem instead, and that is lost with the VM.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nix::mount::{mount, umount2, MntFlags, MsFlags};

use crate::cmdline_parser::{DiskMount, VolumeMount};
use crate::mounts;

/// How long a disk may take to show up.
const DEVICE_TIMEOUT: Duration = Duration::from_secs(5);

/// Where disks have been mounted, for [`unmount_all`].
static MOUNTED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

enum Mount<'a> {
    Volume(&'a VolumeMount),
    Disk(&'a DiskMount),
}

impl Mount<'_> {
    fn target(&self) -> &str {
        match self {
            Mount::Volume(volume) => &volume.target,
            Mount::Disk(disk) => &disk.target,
        }
    }
}

/// Volumes and disks, a directory before what is mounted inside it, so that
/// neither hides the other. Without disks the volumes keep their order.
fn in_order<'a>(volumes: &'a [VolumeMount], disks: &'a [DiskMount]) -> Vec<Mount<'a>> {
    let mut all: Vec<Mount> = volumes
        .iter()
        .map(Mount::Volume)
        .chain(disks.iter().map(Mount::Disk))
        .collect();
    if !disks.is_empty() {
        all.sort_by_key(|m| Path::new(m.target()).components().count());
    }
    all
}

/// Mount the volumes and data disks, stopping at the first one that fails.
pub fn mount_all(volumes: &[VolumeMount], disks: &[DiskMount]) -> Result<(), String> {
    if disks.is_empty() {
        return mounts::mount_volumes(volumes);
    }
    let mut mounted = Vec::new();
    for next in in_order(volumes, disks) {
        match next {
            Mount::Volume(volume) => mounts::mount_volume(volume)?,
            Mount::Disk(disk) => mounted.push((disk, mount_disk(disk)?)),
        }
    }
    // Symlinks in the image can make two paths one, or lead to where a mount
    // is not seen, such as "/".
    for (disk, device) in mounted {
        if !is_on(Path::new(&disk.target), &device) {
            return Err(format!(
                "data disk {} is not visible at {}: is a part of that path a symlink?",
                disk.serial, disk.target
            ));
        }
    }
    Ok(())
}

fn is_on(path: &Path, device: &Path) -> bool {
    match (std::fs::metadata(path), std::fs::metadata(device)) {
        (Ok(dir), Ok(device)) => dir.dev() == device.rdev(),
        _ => false,
    }
}

/// Mount a disk and return its device.
fn mount_disk(disk: &DiskMount) -> Result<PathBuf, String> {
    let DiskMount {
        serial,
        target,
        read_only,
    } = disk;
    let device = wait_for_device(serial)?;
    println!(
        "[init] Mounting data disk {serial} ({}) at {target}",
        device.display()
    );
    std::fs::create_dir_all(target)
        .map_err(|e| format!("Failed to create mount target {target}: {e}"))?;
    let resolved = std::fs::canonicalize(target)
        .map_err(|e| format!("Failed to resolve mount target {target}: {e}"))?;
    let is_system = ["/proc", "/sys", "/dev"]
        .iter()
        .any(|system| resolved.starts_with(system));
    if is_system || resolved == Path::new("/") {
        return Err(format!(
            "cannot mount data disk {serial} at {target}: it leads to {}",
            resolved.display()
        ));
    }
    let flags = match read_only {
        true => MsFlags::MS_RDONLY,
        false => MsFlags::empty(),
    };
    mount(Some(&device), &resolved, Some("ext4"), flags, None::<&str>).map_err(|e| {
        let advice = match read_only {
            true => {
                "; if the VM that last wrote to it was killed, attach it once without :ro \
                     to recover it"
            }
            false => "",
        };
        format!("Failed to mount data disk {serial} at {target}: {e}{advice}")
    })?;
    MOUNTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(resolved);
    Ok(device)
}

fn wait_for_device(serial: &str) -> Result<PathBuf, String> {
    let deadline = Instant::now() + DEVICE_TIMEOUT;
    loop {
        if let Some(name) = find_device(Path::new("/sys/block"), serial) {
            let device = Path::new("/dev").join(name);
            if device.exists() {
                return Ok(device);
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "there is no virtio-blk device with the serial number {serial}: \
                 does the kernel have CONFIG_VIRTIO_BLK?"
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The name of the block device with this serial number.
fn find_device(sys_block: &Path, serial: &str) -> Option<std::ffi::OsString> {
    std::fs::read_dir(sys_block)
        .ok()?
        .flatten()
        .find_map(|entry| {
            let found = std::fs::read_to_string(entry.path().join("serial")).ok()?;
            (found.trim_end_matches(['\n', '\0']) == serial).then(|| entry.file_name())
        })
}

/// Unmount the data disks, the last mounted first. Called when all processes
/// have been ended.
pub fn unmount_all() {
    let targets = std::mem::take(&mut *MOUNTED.lock().unwrap_or_else(|e| e.into_inner()));
    for target in targets.iter().rev() {
        let table = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        // Volumes and whatever the workload has mounted inside it first.
        for inside in mounts_below(&table, target) {
            let _ = umount2(&inside, MntFlags::MNT_DETACH);
        }
        if let Err(e) = umount2(target, MntFlags::empty()) {
            eprintln!(
                "[init] Warning: Failed to unmount {}: {e}",
                target.display()
            );
            // Flushes the journal, unless a file is still open for writing.
            let flags = MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY;
            let none = None::<&str>;
            let _ = mount(none, target, none, flags, none);
            let _ = umount2(target, MntFlags::MNT_DETACH);
        }
    }
}

/// The mount points below `dir` in a mount table, the last mounted first.
fn mounts_below(table: &str, dir: &Path) -> Vec<PathBuf> {
    table
        .lines()
        .rev()
        .filter_map(|line| line.split(' ').nth(1))
        .map(|point| PathBuf::from(unescape(point)))
        .filter(|point| point.starts_with(dir) && point != dir)
        .collect()
}

/// Undo how /proc/self/mounts writes spaces and the like: `\040`.
fn unescape(field: &str) -> String {
    let mut parts = field.split('\\');
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        match part.get(..3).and_then(|o| u8::from_str_radix(o, 8).ok()) {
            Some(byte) => {
                out.push(char::from(byte));
                out.push_str(&part[3..]);
            }
            None => {
                out.push('\\');
                out.push_str(part);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn volume(target: &str) -> VolumeMount {
        VolumeMount {
            tag: "mount0".into(),
            target: target.into(),
        }
    }

    fn disk(target: &str) -> DiskMount {
        DiskMount {
            serial: "d".into(),
            target: target.into(),
            read_only: false,
        }
    }

    #[test]
    fn a_directory_is_mounted_before_what_is_inside_it() {
        let volumes = [volume("/data/logs"), volume("/opt")];
        let disks = [disk("/data")];
        let order: Vec<String> = in_order(&volumes, &disks)
            .iter()
            .map(|m| m.target().to_string())
            .collect();
        assert_eq!(order, ["/opt", "/data", "/data/logs"]);

        let order: Vec<String> = in_order(&volumes, &[])
            .iter()
            .map(|m| m.target().to_string())
            .collect();
        assert_eq!(order, ["/data/logs", "/opt"]);
    }

    #[test]
    fn a_disk_is_found_by_its_serial_number() {
        let sys = tempfile::tempdir().unwrap();
        for (name, serial) in [("vda", None), ("vdb", Some("other")), ("vdc", Some("data"))] {
            let dir = sys.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            if let Some(serial) = serial {
                std::fs::write(dir.join("serial"), serial).unwrap();
            }
        }
        assert_eq!(find_device(sys.path(), "data"), Some("vdc".into()));
        assert_eq!(find_device(sys.path(), "dat"), None);
    }

    #[test]
    fn mounts_inside_a_disk_are_found_last_first() {
        let table = "x /data ext4 rw 0 0\ny /data/a\\040b virtiofs rw 0 0\nz /datab tmpfs rw 0 0\n\
                     w /data/c tmpfs rw 0 0\n";
        assert_eq!(
            mounts_below(table, Path::new("/data")),
            [PathBuf::from("/data/c"), PathBuf::from("/data/a b")]
        );
    }
}
