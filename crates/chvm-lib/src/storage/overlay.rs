//! qcow2 copy-on-write overlay disks on top of immutable shared base images.
//!
//! A VM's disk is a qcow2 overlay that stores only the blocks differing from
//! a read-only base ext4 image shared by all VMs of the same image. Overlay
//! creation is instantaneous (~200 KB) instead of a full per-VM copy.
//!
//! Rules (see the qcow2 snapshot design doc):
//! - Bases are immutable: `chmod 0444` after build, never modify them while
//!   overlays reference them.
//! - The backing format is passed explicitly (`-F raw` for our ext4 bases);
//!   without it qemu warns and guesses, which is a security footgun, and
//!   declaring the wrong format makes qemu-img refuse the backing file.
//! - Backing paths are absolute so instance dirs can be moved around.
//! - Resizing is grow-only (the guest grows the filesystem to match); shrinking corrupts the guest filesystem.

use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tracing::{info, warn};

use super::publish::{publish_new, staging_path};

/// Disk image format reported for overlays (cloud-hypervisor `image_type=`).
pub const QCOW2_FORMAT: &str = "qcow2";

/// Env var overriding the qemu-img binary location (used by tests).
const QEMU_IMG_ENV: &str = "CHVM_QEMU_IMG";

/// Resolve the qemu-img binary: env override first, then PATH lookup.
pub fn qemu_img() -> Option<PathBuf> {
    if let Ok(override_path) = std::env::var(QEMU_IMG_ENV) {
        let path = PathBuf::from(&override_path);
        if path.is_file() {
            return Some(path);
        }
        warn!(
            path = %override_path,
            "{QEMU_IMG_ENV} is set but does not point to a file, falling back to PATH lookup"
        );
    }
    which::which("qemu-img").ok()
}

/// Backing-file format of the ext4 bases chvm builds (raw filesystem image).
pub const BASE_FORMAT_RAW: &str = "raw";

/// Argument vector for `qemu-img create` (pure, for testability).
fn create_args(base: &Path, dest: &Path, backing_format: &str, size_bytes: u64) -> Vec<String> {
    vec![
        "create".to_string(),
        "-f".to_string(),
        QCOW2_FORMAT.to_string(),
        "-F".to_string(),
        backing_format.to_string(),
        "-b".to_string(),
        base.to_string_lossy().into_owned(),
        dest.to_string_lossy().into_owned(),
        size_bytes.to_string(),
    ]
}

/// Argument vector for `qemu-img resize` (pure, for testability).
fn resize_args(disk: &Path, size_bytes: u64) -> Vec<String> {
    vec![
        "resize".to_string(),
        disk.to_string_lossy().into_owned(),
        size_bytes.to_string(),
    ]
}

/// The qcow2 header fields chvm needs, read directly so that inspecting disks
/// works without qemu-img.
#[derive(Debug, PartialEq, Eq)]
struct Qcow2Header {
    virtual_size: u64,
    backing_file: Option<PathBuf>,
}

fn read_header(disk: &Path) -> anyhow::Result<Qcow2Header> {
    let mut file = std::fs::File::open(disk)
        .map_err(|e| anyhow::anyhow!("open disk {}: {e}", disk.display()))?;
    parse_header(&mut file)
        .map_err(|e| anyhow::anyhow!("{} is not a usable qcow2 disk: {e}", disk.display()))
}

/// Layout (big-endian): magic at 0, backing name offset at 8 and length at
/// 16, virtual size at 24. The format limits the name to 1023 bytes.
fn parse_header(disk: &mut (impl Read + Seek)) -> anyhow::Result<Qcow2Header> {
    let mut header = [0u8; 32];
    disk.read_exact(&mut header)?;
    if &header[..4] != b"QFI\xfb" {
        anyhow::bail!("bad magic");
    }
    let be64 = |at: usize| u64::from_be_bytes(header[at..at + 8].try_into().unwrap());
    let name_offset = be64(8);
    let name_len = u32::from_be_bytes(header[16..20].try_into().unwrap()) as usize;

    let backing_file = if name_offset == 0 {
        None
    } else {
        if name_len == 0 || name_len > 1023 {
            anyhow::bail!("bad backing file name length {name_len}");
        }
        let mut name = vec![0u8; name_len];
        disk.seek(SeekFrom::Start(name_offset))?;
        disk.read_exact(&mut name)?;
        Some(PathBuf::from(OsString::from_vec(name)))
    };
    Ok(Qcow2Header {
        virtual_size: be64(24),
        backing_file,
    })
}

/// Size for a new disk on top of a `base_size` byte base: the requested size,
/// or the base's own. The disk cannot be smaller than the filesystem in it.
pub(super) fn new_disk_size(base_size: u64, requested: Option<u64>) -> anyhow::Result<u64> {
    match requested {
        Some(size) if size < base_size => anyhow::bail!(
            "requested disk size {size} bytes is smaller than the image's base disk \
             ({base_size} bytes); request at least {base_size} bytes"
        ),
        Some(size) => Ok(size),
        None => Ok(base_size),
    }
}

fn run(qemu_img: &Path, args: &[String], what: &str) -> anyhow::Result<()> {
    let output = Command::new(qemu_img).args(args).output()?;
    if !output.status.success() {
        anyhow::bail!(
            "qemu-img {what} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

/// Create a qcow2 overlay at `dest` with `base` as its backing file.
///
/// `backing_format` must match the base's actual format (`raw` for the ext4
/// bases chvm builds — declaring the wrong format makes qemu-img refuse the
/// backing file). The base path is canonicalized so the overlay records an
/// absolute backing path that survives moves of the VM dir. The virtual size
/// is `size_bytes`, or the base's size; less than the base is an error.
/// `dest` appears only once complete, and an existing one is never replaced.
pub fn create_overlay(
    base: &Path,
    dest: &Path,
    backing_format: &str,
    size_bytes: Option<u64>,
) -> anyhow::Result<()> {
    let qemu_img = qemu_img().ok_or_else(|| anyhow::anyhow!("qemu-img not found"))?;
    let base_abs = std::fs::canonicalize(base)
        .map_err(|e| anyhow::anyhow!("canonicalize base image {}: {e}", base.display()))?;
    let base_size = if backing_format == QCOW2_FORMAT {
        read_header(&base_abs)?.virtual_size
    } else {
        std::fs::metadata(&base_abs)?.len()
    };
    let size = new_disk_size(base_size, size_bytes)?;

    let staged = staging_path(dest);
    if let Err(e) = run(
        &qemu_img,
        &create_args(&base_abs, &staged, backing_format, size),
        "create",
    ) {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    publish_new(&staged, dest)?;
    info!(
        base = %base_abs.display(),
        dest = %dest.display(),
        size,
        "Created qcow2 overlay disk"
    );
    Ok(())
}

/// Grow an existing `disk` to `size_bytes` if that is larger than its current
/// virtual size. A smaller request is logged and skipped: the VM already owns
/// a disk that is big enough, and shrinking would corrupt it.
pub fn resize_grow_only(disk: &Path, size_bytes: u64) -> anyhow::Result<()> {
    let current = read_header(disk)?.virtual_size;
    if size_bytes <= current {
        if size_bytes < current {
            warn!(
                disk = %disk.display(),
                requested = size_bytes,
                current = current,
                "Requested disk size is smaller than the current virtual size; skipping resize"
            );
        }
        return Ok(());
    }

    let qemu_img = qemu_img().ok_or_else(|| anyhow::anyhow!("qemu-img not found"))?;
    run(&qemu_img, &resize_args(disk, size_bytes), "resize")?;
    info!(
        disk = %disk.display(),
        size = size_bytes,
        "Resized overlay disk (grow-only)"
    );
    Ok(())
}

/// Return the backing file recorded in `disk`, if any.
pub fn backing_file(disk: &Path) -> anyhow::Result<Option<PathBuf>> {
    Ok(read_header(disk)?.backing_file)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn create_args_passes_explicit_format_and_backing_file() {
        let args = create_args(
            Path::new("/data/images/digest/rootfs.ext4.img"),
            Path::new("/data/vms/vm1/rootfs.qcow2"),
            BASE_FORMAT_RAW,
            64 * MIB,
        );
        assert_eq!(
            args,
            vec![
                "create",
                "-f",
                "qcow2",
                "-F",
                "raw",
                "-b",
                "/data/images/digest/rootfs.ext4.img",
                "/data/vms/vm1/rootfs.qcow2",
                "67108864",
            ]
        );
    }

    #[test]
    fn resize_args_use_plain_bytes() {
        let args = resize_args(Path::new("/data/vms/vm1/rootfs.qcow2"), 128 * MIB);
        assert_eq!(
            args,
            vec![
                "resize",
                "/data/vms/vm1/rootfs.qcow2",
                &(128 * MIB).to_string(),
            ]
        );
    }

    fn header(name_offset: u64, name: &[u8], size: u64) -> std::io::Cursor<Vec<u8>> {
        let mut disk = b"QFI\xfb\0\0\0\x03".to_vec();
        disk.extend(name_offset.to_be_bytes());
        disk.extend((name.len() as u32).to_be_bytes());
        disk.extend(16u32.to_be_bytes());
        disk.extend(size.to_be_bytes());
        disk.resize(name_offset.max(104) as usize, 0);
        disk.extend(name);
        std::io::Cursor::new(disk)
    }

    #[test]
    fn header_reports_size_and_backing_file() {
        let parsed = parse_header(&mut header(512, b"/img/base", 128 * MIB)).unwrap();
        assert_eq!(parsed.virtual_size, 128 * MIB);
        assert_eq!(parsed.backing_file, Some(PathBuf::from("/img/base")));

        let parsed = parse_header(&mut header(0, b"", 64 * MIB)).unwrap();
        assert_eq!(parsed.backing_file, None);
    }

    #[test]
    fn header_rejects_other_and_truncated_files() {
        assert!(parse_header(&mut std::io::Cursor::new(vec![0u8; 4096])).is_err());
        assert!(parse_header(&mut std::io::Cursor::new(b"QFI\xfb".to_vec())).is_err());
        let mut cut = header(512, b"/img/base", MIB);
        cut.get_mut().truncate(515);
        assert!(parse_header(&mut cut).is_err());
    }

    #[test]
    fn new_disk_size_never_goes_below_the_base() {
        assert_eq!(new_disk_size(100, None).unwrap(), 100);
        assert_eq!(new_disk_size(100, Some(100)).unwrap(), 100);
        assert_eq!(new_disk_size(100, Some(250)).unwrap(), 250);
        let err = new_disk_size(100, Some(99)).unwrap_err().to_string();
        assert!(
            err.contains("99 bytes") && err.contains("100 bytes"),
            "{err}"
        );
    }

    fn qemu_img_tests_enabled() -> Option<PathBuf> {
        if std::env::var("CHVM_QEMU_IMG_IT").is_err() {
            return None;
        }
        qemu_img()
    }

    fn create_base(dir: &Path, name: &str, size: u64) -> PathBuf {
        let base = dir.join(name);
        std::process::Command::new(qemu_img().unwrap())
            .args(["create", "-f", BASE_FORMAT_RAW])
            .arg(&base)
            .arg(size.to_string())
            .output()
            .expect("run qemu-img create for base");
        base
    }

    fn virtual_size(disk: &Path) -> u64 {
        let output = std::process::Command::new(qemu_img().unwrap())
            .args(["info", "--output=json"])
            .arg(disk)
            .output()
            .expect("run qemu-img info");
        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("parse qemu-img info");
        json["virtual-size"].as_u64().expect("virtual-size")
    }

    /// Env-gated integration test against the real qemu-img binary:
    /// CHVM_QEMU_IMG_IT=1 cargo test -p chvm-lib
    #[test]
    fn creates_overlay_with_absolute_backing_file_and_grows() {
        let Some(_qemu) = qemu_img_tests_enabled() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let base = create_base(dir.path(), "base.qcow2", 64 * MIB);

        // A non-canonical base path must still be recorded absolute.
        let dotty_base = base.parent().unwrap().join(".").join("base.qcow2");
        let overlay = dir.path().join("vm").join("rootfs.qcow2");
        std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
        create_overlay(&dotty_base, &overlay, BASE_FORMAT_RAW, Some(128 * MIB)).unwrap();

        assert!(overlay.exists());
        assert!(
            overlay.metadata().unwrap().len() < MIB,
            "overlay should be small, got {} bytes",
            overlay.metadata().unwrap().len()
        );
        let backing = backing_file(&overlay).unwrap().unwrap();
        assert_eq!(backing, base.canonicalize().unwrap());
        assert!(backing.is_absolute());
        assert_eq!(virtual_size(&overlay), 128 * MIB);
    }

    /// Env-gated integration test against the real qemu-img binary.
    #[test]
    fn existing_overlay_is_grown_but_never_shrunk() {
        let Some(_qemu) = qemu_img_tests_enabled() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let base = create_base(dir.path(), "base.img", 64 * MIB);
        let overlay = dir.path().join("rootfs.qcow2");

        assert!(create_overlay(&base, &overlay, BASE_FORMAT_RAW, Some(32 * MIB)).is_err());
        assert!(!overlay.exists());

        create_overlay(&base, &overlay, BASE_FORMAT_RAW, None).unwrap();
        resize_grow_only(&overlay, 32 * MIB).unwrap();
        assert_eq!(virtual_size(&overlay), 64 * MIB);
        resize_grow_only(&overlay, 96 * MIB).unwrap();
        assert_eq!(virtual_size(&overlay), 96 * MIB);
        assert_eq!(read_header(&overlay).unwrap().virtual_size, 96 * MIB);
    }
}
