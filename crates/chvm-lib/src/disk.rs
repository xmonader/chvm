//! Named data disks, which outlive the VMs they are attached to.
//!
//! ```text
//! disks/             root 0700
//!   <name>.img       sparse raw image with an ext4 filesystem
//! ```
//!
//! A VM refers to its disks by name. Removing a VM never touches them.

use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{ChvmError, Result};
use crate::paths::{create_private_dir, set_dir_access};
use crate::storage::publish::{publish_new, staging_path};
use crate::utils::FileLock;
use crate::vm::state::MountConfig;

/// The name is the serial number of the virtio-blk device, by which the guest
/// finds the disk, and that has room for 20 bytes.
pub const MAX_NAME_LEN: usize = 20;
/// Smaller ext4 filesystems get no journal, which a killed VM relies on.
pub const MIN_SIZE: u64 = 16 << 20;
/// A VM has a limited number of PCI slots for its devices.
pub const MAX_PER_VM: usize = 8;

const SUFFIX: &str = ".img";

/// A data disk as attached to a VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskConfig {
    pub name: String,
    /// Where the guest mounts it.
    pub target: String,
    #[serde(default)]
    pub read_only: bool,
    /// The image file; valid for the current run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl std::str::FromStr for DiskConfig {
    type Err = String;

    /// `NAME:/path`, optionally with `:ro` or `:rw`.
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let parts: Vec<&str> = s.split(':').collect();
        let (name, target, option) = match parts[..] {
            [name, target] => (name, target, "rw"),
            [name, target, option] => (name, target, option),
            _ => return Err(format!("invalid disk {s:?}: expected NAME:/PATH[:ro]")),
        };
        validate_name(name)?;
        let read_only = match option {
            "ro" => true,
            "rw" => false,
            _ => {
                return Err(format!(
                    "invalid disk option {option:?} in {s:?}: expected ro or rw"
                ))
            }
        };
        Ok(Self {
            name: name.to_string(),
            target: normalize_target(target)?,
            read_only,
            path: None,
        })
    }
}

/// Fail unless `name` can be a file name and a serial number as it is.
pub fn validate_name(name: &str) -> std::result::Result<(), String> {
    let is_valid = name.len() <= MAX_NAME_LEN
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if is_valid {
        return Ok(());
    }
    Err(format!(
        "invalid disk name {name:?}: use up to {MAX_NAME_LEN} letters, digits, '_', '.' and '-', \
         starting with a letter or digit"
    ))
}

/// `target` without redundant slashes and dots. It must be a directory that a
/// disk can be mounted on.
fn normalize_target(target: &str) -> std::result::Result<String, String> {
    let invalid = |why: &str| Err(format!("invalid disk mount path {target:?}: {why}"));
    if !target.starts_with('/') || target.contains('\0') {
        return invalid("must be an absolute path");
    }
    let path = Path::new(target);
    if path.components().any(|c| c == Component::ParentDir) {
        return invalid("must not contain '..'");
    }
    let path: PathBuf = path.components().collect();
    if path == Path::new("/") {
        return invalid("the root filesystem cannot be replaced");
    }
    if ["/proc", "/sys", "/dev"]
        .iter()
        .any(|system| path.starts_with(system))
    {
        return invalid("/proc, /sys and /dev belong to the system");
    }
    path.into_os_string()
        .into_string()
        .or_else(|_| invalid("not valid UTF-8"))
}

/// Fail if the disks of a VM cannot all be mounted beside its volumes.
pub fn check_attachments(disks: &[DiskConfig], volumes: &[MountConfig]) -> Result<()> {
    if disks.len() > MAX_PER_VM {
        return Err(ChvmError::ConfigError(format!(
            "a VM can have at most {MAX_PER_VM} data disks"
        )));
    }
    let volumes: Vec<PathBuf> = volumes
        .iter()
        .map(|volume| Path::new(&volume.target).components().collect())
        .collect();
    for (i, disk) in disks.iter().enumerate() {
        // Also what comes from somewhere else than the command line.
        validate_name(&disk.name).map_err(ChvmError::ConfigError)?;
        normalize_target(&disk.target).map_err(ChvmError::ConfigError)?;
        let earlier = &disks[..i];
        if earlier.iter().any(|other| other.name == disk.name) {
            return Err(ChvmError::ConfigError(format!(
                "disk {} is attached twice",
                disk.name
            )));
        }
        if earlier.iter().any(|other| other.target == disk.target)
            || volumes.iter().any(|v| v == Path::new(&disk.target))
        {
            return Err(ChvmError::ConfigError(format!(
                "disk {}: something else is mounted at {} already",
                disk.name, disk.target
            )));
        }
    }
    Ok(())
}

/// The data disks in a data directory.
#[derive(Debug, Clone)]
pub struct Disks {
    dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskInfo {
    pub name: String,
    /// Capacity in bytes.
    pub size: u64,
    /// Bytes it takes up on the host.
    pub used: u64,
}

impl Disks {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The image file of the disk `name`.
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}{SUFFIX}"))
    }

    /// The image file of a disk that exists.
    pub fn existing(&self, name: &str) -> Result<PathBuf> {
        validate_name(name).map_err(ChvmError::ConfigError)?;
        let path = self.path(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => Ok(path),
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Err(ChvmError::ConfigError(format!(
                "there is no disk {name}: create it with: chvm disk create {name} --size SIZE"
            ))),
        }
    }

    /// Create an empty disk. It appears only once it is complete.
    pub fn create(&self, name: &str, size: u64) -> Result<()> {
        validate_name(name).map_err(ChvmError::ConfigError)?;
        if size < MIN_SIZE {
            return Err(ChvmError::ConfigError(format!(
                "a disk needs at least {}M",
                MIN_SIZE >> 20
            )));
        }
        // A virtio-blk device has whole sectors only.
        let size = size
            .checked_next_multiple_of(4096)
            .ok_or_else(|| ChvmError::ConfigError("size is too large".into()))?;
        create_private_dir(&self.dir)?;
        set_dir_access(&self.dir, false)?;

        let _lock = FileLock::exclusive(&self.dir.join(".create"))?;
        self.remove_leftovers()?;
        let path = self.path(name);
        let exists = || ChvmError::ConfigError(format!("disk {name} already exists"));
        if path.symlink_metadata().is_ok() {
            return Err(exists());
        }
        let staged = staging_path(&path);
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)?;
        // ext4 labels have 16 bytes.
        let label = &name[..name.len().min(16)];
        crate::storage::image::create_empty_ext4_image(&staged, size, label)
            .map_err(|e| ChvmError::StorageError(format!("disk {name}: {e:#}")))?;
        publish_new(&staged, &path).map_err(|e| match e.kind() {
            ErrorKind::AlreadyExists => exists(),
            _ => e.into(),
        })
    }

    /// What an interrupted [`Self::create`] has left. The caller holds its lock.
    fn remove_leftovers(&self) -> std::io::Result<()> {
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().ends_with(".building") {
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    /// All disks, sorted by name.
    pub fn list(&self) -> Result<Vec<DiskInfo>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut disks = Vec::new();
        for entry in entries {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str().and_then(|n| n.strip_suffix(SUFFIX)) else {
                continue;
            };
            if validate_name(name).is_err() {
                continue;
            }
            let meta = match entry.metadata() {
                // Removed meanwhile.
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                meta => meta?,
            };
            disks.push(DiskInfo {
                name: name.to_string(),
                size: meta.len(),
                used: meta.blocks() * 512,
            });
        }
        disks.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(disks)
    }

    /// Delete a disk. Whether no VM has it is for the caller to see to.
    pub(crate) fn delete(&self, name: &str) -> Result<()> {
        let path = self.existing(name)?;
        std::fs::remove_file(&path)?;
        crate::storage::publish::sync_parent_dir(&path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(spec: &str) -> std::result::Result<DiskConfig, String> {
        spec.parse()
    }

    #[test]
    fn specs_are_parsed() {
        let parsed = disk("data:/var//lib/./db/:ro").unwrap();
        assert_eq!(parsed.name, "data");
        assert_eq!(parsed.target, "/var/lib/db");
        assert!(parsed.read_only);
        assert!(!disk("data:/a").unwrap().read_only);
        assert!(!disk("data:/a:rw").unwrap().read_only);
        // Only the three system directories themselves and what is in them.
        disk("data:/devel").unwrap();
    }

    #[test]
    fn what_cannot_be_mounted_safely_is_refused() {
        for spec in [
            "data",
            "data:/a:ro:x",
            "data:/a:noexec",
            "data:a",
            "data:",
            ":/a",
            "../x:/a",
            "a/b:/a",
            ".hidden:/a",
            "-x:/a",
            "aaaaaaaaaaaaaaaaaaaaa:/a",
            "data:/",
            "data://",
            "data:/./",
            "data:/a/../..",
            "data:/proc",
            "data://proc/sys",
            "data:/sys/fs",
            "data:/dev",
        ] {
            assert!(disk(spec).is_err(), "{spec}");
        }
        disk("aaaaaaaaaaaaaaaaaaaa:/a").unwrap();
    }

    #[test]
    fn attachments_must_not_collide() {
        let volume: MountConfig = "/host:/v/".parse().unwrap();
        let check = |specs: &[&str]| {
            let disks: Vec<_> = specs.iter().map(|s| disk(s).unwrap()).collect();
            check_attachments(&disks, std::slice::from_ref(&volume))
        };
        check(&["a:/a", "b:/a/b", "c:/v/c"]).unwrap();
        for specs in [&["a:/a", "a:/b"][..], &["a:/a", "b:/a/"], &["a:/v"]] {
            assert!(check(specs).is_err(), "{specs:?}");
        }
        let many: Vec<String> = (0..=MAX_PER_VM).map(|i| format!("d{i}:/{i}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert!(check(&many).is_err());
    }

    #[test]
    fn a_disk_appears_complete_or_not_at_all() {
        let tmp = tempfile::tempdir().unwrap();
        let disks = Disks::new(tmp.path().join("disks"));
        assert!(disks.list().unwrap().is_empty());
        assert!(disks.create("small", MIN_SIZE - 1).is_err());
        assert!(disks.create("../x", MIN_SIZE).is_err());
        let err = disks.existing("data").unwrap_err().to_string();
        assert!(err.contains("chvm disk create data"), "{err}");

        // A crashed creation is neither listed nor kept.
        std::fs::create_dir_all(tmp.path().join("disks")).unwrap();
        let left = staging_path(&disks.path("old"));
        std::fs::write(&left, b"half").unwrap();
        assert!(disks.list().unwrap().is_empty());

        disks.create("data", MIN_SIZE + 1).unwrap();
        assert!(!left.exists());
        let info = &disks.list().unwrap()[0];
        assert_eq!((info.name.as_str(), info.size), ("data", MIN_SIZE + 4096));
        assert!(info.used < info.size, "not sparse: {info:?}");
        let mode = std::fs::metadata(disks.path("data")).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
        let superblock = std::fs::read(disks.path("data")).unwrap();
        assert_eq!(superblock[1080..1082], [0x53, 0xef], "not ext4");

        let err = disks.create("data", MIN_SIZE).unwrap_err().to_string();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(disks.list().unwrap()[0].size, MIN_SIZE + 4096);

        disks.delete("data").unwrap();
        assert!(disks.list().unwrap().is_empty());
        assert!(disks.delete("data").is_err());
    }

    /// State of VMs from before there were disks loads, and VMs without disks
    /// are stored as before.
    #[test]
    fn vms_without_disks_are_stored_as_before() {
        let state = crate::vm::state::tests::sample_runtime_state();
        let json = serde_json::to_value(&state).unwrap();
        assert!(json["vm_config"].get("disks").is_none());
        let loaded: crate::vm::state::RuntimeState = serde_json::from_value(json).unwrap();
        assert!(loaded.vm_config.disks.is_empty());
    }
}
