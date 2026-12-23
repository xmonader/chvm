use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tracing::info;

use crate::storage::image::{create_empty_ext4_image, inject_binary, inject_guest_bootstrap};
use crate::storage::publish::{publish_new, staging_path};
use crate::storage::traits::*;

/// Virtio-FS storage backend using virtiofsd.
pub struct VirtioFsStorage;

#[async_trait::async_trait]
impl StorageBackend for VirtioFsStorage {
    fn name(&self) -> &str {
        "virtiofs"
    }

    async fn prepare(&self, config: &PrepareConfig) -> anyhow::Result<StorageResult> {
        let storage_dir = config.state_dir.join("storage");
        std::fs::create_dir_all(&storage_dir)?;

        // Set up overlay filesystem
        let overlay_dir = storage_dir.join("overlay");
        let quota_backing_dir = overlay_dir.join("quota-backing");
        let quota_backing_img = overlay_dir.join("quota-backing.img");
        let merged_dir = overlay_dir.join("merged");
        std::fs::create_dir_all(&merged_dir)?;

        // Unmounts everything mounted so far unless preparation completes.
        let mut mounts = MountStack::default();

        let (upper_dir, work_dir, overlay_backing_dir) =
            if let Some(quota_bytes) = config.writable_quota_bytes {
                std::fs::create_dir_all(&quota_backing_dir)?;
                ensure_quota_image(&quota_backing_img, &quota_backing_dir, quota_bytes).await?;
                mounts.mount(
                    &[
                        "-o".as_ref(),
                        "loop".as_ref(),
                        quota_backing_img.as_os_str(),
                    ],
                    &quota_backing_dir,
                    "quota backing mount",
                )?;
                (
                    quota_backing_dir.join("upper"),
                    quota_backing_dir.join("work"),
                    Some(quota_backing_dir.to_string_lossy().to_string()),
                )
            } else {
                (overlay_dir.join("upper"), overlay_dir.join("work"), None)
            };
        std::fs::create_dir_all(&upper_dir)?;
        std::fs::create_dir_all(&work_dir)?;

        // Mount overlay
        let overlay_opts =
            overlay_mount_options(Path::new(&config.rootfs_path), &upper_dir, &work_dir)?;
        mounts.mount(
            &[
                "-t".as_ref(),
                "overlay".as_ref(),
                "overlay".as_ref(),
                "-o".as_ref(),
                overlay_opts.as_ref(),
            ],
            &merged_dir,
            "overlay mount",
        )?;

        if config.inject_runtime_binaries {
            inject_guest_bootstrap(Path::new(&merged_dir), config.inject_mycelium);
        } else if config.inject_mycelium {
            inject_binary(
                Path::new(&merged_dir),
                "usr/bin/mycelium",
                "mycelium",
                &[
                    "./bin/mycelium",
                    "/usr/local/bin/mycelium",
                    "/usr/bin/mycelium",
                ],
                Some(".chvm/bin/mycelium"),
            );
        }

        // Start virtiofsd
        let socket_path = storage_dir.join("virtiofsd.sock");
        let virtiofsd_bin = find_virtiofsd_path(None)?;
        let mut child = Command::new(&virtiofsd_bin)
            .args([
                &format!("--socket-path={}", socket_path.display()),
                &format!("--shared-dir={}", merged_dir.display()),
                "--cache=auto",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;

        let pid = child.id() as i32;

        // Wait for socket (use tokio::time::sleep to avoid blocking the async runtime)
        for _ in 0..50 {
            if socket_path.exists() {
                info!(pid = pid, socket = %socket_path.display(), "virtiofsd started");
                mounts.keep();
                return Ok(StorageResult {
                    block_device: None,
                    block_format: None,
                    socket_path: Some(socket_path.to_string_lossy().to_string()),
                    virtiofs_pid: Some(pid),
                    overlay_dir: Some(overlay_dir.to_string_lossy().to_string()),
                    overlay_backing_dir,
                });
            }
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("virtiofsd exited before socket became ready: {status}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!(
            "virtiofsd socket did not become ready: {}",
            socket_path.display()
        )
    }

    async fn cleanup(&self, _vm_id: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

pub fn find_virtiofsd_path(configured: Option<&str>) -> anyhow::Result<String> {
    if let Some(path) = configured {
        if Path::new(path).exists() {
            return Ok(path.to_string());
        }
    }

    crate::utils::find_command(
        "virtiofsd",
        &[
            "/usr/libexec/virtiofsd",
            "/usr/lib/virtiofsd",
            "/usr/lib/qemu/virtiofsd",
            "/usr/local/bin/virtiofsd",
            "/usr/bin/virtiofsd",
        ],
    )
    .ok_or_else(|| anyhow::anyhow!("virtiofsd not found. Install virtiofsd."))
}

/// Mounts made while preparing storage; unmounted in reverse order on drop so
/// every early return leaves the host clean.
#[derive(Default)]
struct MountStack {
    mounted: Vec<PathBuf>,
}

impl MountStack {
    fn mount(&mut self, args: &[&OsStr], target: &Path, what: &str) -> anyhow::Result<()> {
        let output = Command::new("mount").args(args).arg(target).output()?;
        if !output.status.success() {
            anyhow::bail!(
                "{what} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        self.mounted.push(target.to_path_buf());
        Ok(())
    }

    /// Preparation succeeded: the mounts now belong to the VM.
    fn keep(mut self) {
        self.mounted.clear();
    }
}

impl Drop for MountStack {
    fn drop(&mut self) {
        for target in self.mounted.iter().rev() {
            let _ = Command::new("umount").arg(target).output();
        }
    }
}

/// Build the overlayfs option string. `,` separates mount options and `:`
/// separates lower layers, and mount(8) offers no dependable escaping for
/// both, so paths containing them (or an escape/quote) are rejected.
fn overlay_mount_options(lower: &Path, upper: &Path, work: &Path) -> anyhow::Result<String> {
    for path in [lower, upper, work] {
        let text = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("path is not valid UTF-8: {}", path.display()))?;
        if let Some(c) = text
            .chars()
            .find(|c| matches!(c, ',' | ':' | '\\' | '"') || c.is_control())
        {
            anyhow::bail!(
                "path {text:?} contains {c:?}, which cannot be used in overlay mount options; \
                 use a path without it"
            );
        }
    }
    Ok(format!(
        "lowerdir={},upperdir={},workdir={}",
        lower.display(),
        upper.display(),
        work.display()
    ))
}

/// What to do about a VM's writable-quota image when it starts.
#[derive(Debug, PartialEq, Eq)]
enum QuotaImageAction {
    Create,
    Reuse,
}

/// The image holds the VM's data, so an existing one is only ever reused, and
/// never while something still has it mounted: two mounts of one ext4 image
/// corrupt it.
fn quota_image_action(
    image_exists: bool,
    in_use_by: Option<&str>,
) -> anyhow::Result<QuotaImageAction> {
    match (in_use_by, image_exists) {
        (Some(user), _) => anyhow::bail!(
            "the VM's storage-quota image is still in use by {user}; \
             unmount it before starting the VM"
        ),
        (None, true) => Ok(QuotaImageAction::Reuse),
        (None, false) => Ok(QuotaImageAction::Create),
    }
}

async fn ensure_quota_image(image: &Path, mount_dir: &Path, size: u64) -> anyhow::Result<()> {
    // A lazy unmount from a stop just before may still be releasing the loop
    // device; give it a moment.
    let mut in_use = quota_image_user(image, mount_dir)?;
    for _ in 0..20 {
        if in_use.is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        in_use = quota_image_user(image, mount_dir)?;
    }

    if quota_image_action(image.try_exists()?, in_use.as_deref())? == QuotaImageAction::Create {
        let staged = staging_path(image);
        if let Err(e) = create_empty_ext4_image(&staged, size, "chvm-upper") {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
        publish_new(&staged, image)?;
        info!(image = %image.display(), size, "Created writable-quota image");
    }
    Ok(())
}

/// Describe what still uses the quota image: a mount on `mount_dir`, or a loop
/// device backed by `image` (e.g. a lazily detached mount held by a process).
fn quota_image_user(image: &Path, mount_dir: &Path) -> anyhow::Result<Option<String>> {
    let mount_dir = std::fs::canonicalize(mount_dir)?;
    let mountinfo = std::fs::read("/proc/self/mountinfo")?;
    if is_mount_point(&mountinfo, &mount_dir) {
        return Ok(Some(format!("the mount at {}", mount_dir.display())));
    }

    let Ok(image) = std::fs::canonicalize(image) else {
        return Ok(None);
    };
    let Ok(devices) = std::fs::read_dir("/sys/block") else {
        return Ok(None);
    };
    for device in devices.flatten() {
        if let Ok(backing) = std::fs::read(device.path().join("loop/backing_file")) {
            if backing.trim_ascii_end() == image.as_os_str().as_bytes() {
                return Ok(Some(format!(
                    "/dev/{}",
                    device.file_name().to_string_lossy()
                )));
            }
        }
    }
    Ok(None)
}

/// Whether `/proc/<pid>/mountinfo` content lists `target` as a mount point.
fn is_mount_point(mountinfo: &[u8], target: &Path) -> bool {
    // Field 5 is the mount point, with space, tab, newline and backslash
    // written as octal escapes.
    let mut escaped = Vec::new();
    for &b in target.as_os_str().as_bytes() {
        match b {
            b' ' | b'\t' | b'\n' | b'\\' => escaped.extend(format!("\\{b:03o}").into_bytes()),
            _ => escaped.push(b),
        }
    }
    mountinfo
        .split(|&b| b == b'\n')
        .filter_map(|line| line.split(|&b| b == b' ').nth(4))
        .any(|mount_point| mount_point == escaped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_image_is_created_only_when_missing() {
        assert_eq!(
            quota_image_action(false, None).unwrap(),
            QuotaImageAction::Create
        );
        assert_eq!(
            quota_image_action(true, None).unwrap(),
            QuotaImageAction::Reuse
        );
    }

    #[test]
    fn quota_image_in_use_is_refused() {
        for exists in [false, true] {
            let err = quota_image_action(exists, Some("/dev/loop7")).unwrap_err();
            assert!(err.to_string().contains("/dev/loop7"), "{err}");
        }
    }

    #[tokio::test]
    async fn existing_quota_image_keeps_its_data() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("quota-backing.img");
        std::fs::write(&image, b"vm data").unwrap();

        ensure_quota_image(&image, dir.path(), 64 * 1024 * 1024)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&image).unwrap(), b"vm data");
    }

    #[tokio::test]
    async fn quota_image_survives_a_second_start() {
        if which::which("mkfs.ext4").is_err() {
            eprintln!("mkfs.ext4 not available, skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("quota-backing.img");
        let size = 16 * 1024 * 1024;

        ensure_quota_image(&image, dir.path(), size).await.unwrap();
        assert_eq!(std::fs::metadata(&image).unwrap().len(), size);
        assert!(!staging_path(&image).exists());
        // Every mkfs run generates a new filesystem UUID.
        let first = std::fs::read(&image).unwrap();

        ensure_quota_image(&image, dir.path(), size).await.unwrap();
        assert!(first == std::fs::read(&image).unwrap());
    }

    #[test]
    fn mount_points_are_matched_exactly_and_unescaped() {
        let info = b"36 35 98:0 / /vms/a\\040b/quota-backing rw - ext4 /dev/loop0 rw\n\
                     37 35 98:0 / /vms/c rw - ext4 /dev/loop1 rw\n";
        assert!(is_mount_point(info, Path::new("/vms/a b/quota-backing")));
        assert!(is_mount_point(info, Path::new("/vms/c")));
        assert!(!is_mount_point(info, Path::new("/vms")));
        assert!(!is_mount_point(info, Path::new("/vms/c/d")));
    }

    #[test]
    fn overlay_options_reject_separator_characters() {
        let ok = overlay_mount_options(
            Path::new("/img/root fs"),
            Path::new("/vm/upper"),
            Path::new("/vm/work"),
        )
        .unwrap();
        assert_eq!(
            ok,
            "lowerdir=/img/root fs,upperdir=/vm/upper,workdir=/vm/work"
        );

        for bad in ["/a,upperdir=/etc", "/a:/b", "/a\\b", "/a\"b", "/a\nb"] {
            assert!(
                overlay_mount_options(Path::new(bad), Path::new("/u"), Path::new("/w")).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }
}
