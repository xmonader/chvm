use std::collections::HashSet;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use tracing::{info, warn};

use crate::storage::publish::{publish_new, staging_path};
use crate::storage::traits::*;
use crate::utils::FileLock;

/// Per-VM qcow2 overlay disk, created on top of the shared base image.
const OVERLAY_DISK_NAME: &str = "rootfs.qcow2";
/// Per-VM full ext4 disk: the legacy (pre-overlay) layout, also used as the
/// fallback when qemu-img is unavailable.
const FULL_DISK_NAME: &str = "rootfs.img";

/// Shared base images are named `rootfs-<key>.ext4.img`. Bases from before the
/// key existed are `rootfs.ext4.img`; existing VMs keep using theirs.
const BASE_PREFIX: &str = "rootfs";
const BASE_SUFFIX: &str = ".ext4.img";
/// OCI image cache, relative to the data dir.
const IMAGES_DIR: &str = "images";
/// Per-VM directories, relative to the data dir.
const VMS_DIR: &str = "vms";
/// Bases of user-supplied rootfs directories, relative to the data dir.
const LOCAL_BASES_DIR: &str = "base-images";

/// Virtio-block storage backend.
pub struct BlockStorage;

#[async_trait::async_trait]
impl StorageBackend for BlockStorage {
    fn name(&self) -> &str {
        "block"
    }

    async fn prepare(&self, config: &PrepareConfig) -> anyhow::Result<StorageResult> {
        let full_disk = config.state_dir.join(FULL_DISK_NAME);
        let overlay_disk = config.state_dir.join(OVERLAY_DISK_NAME);
        let requested = config.block_disk_size_bytes;

        match disk_plan(
            full_disk.try_exists()?,
            overlay_disk.try_exists()?,
            super::overlay::qemu_img().is_some(),
        ) {
            DiskPlan::ReuseFull => {
                if let Some(size) = requested {
                    grow_raw_disk(&full_disk, size)?;
                }
                Ok(disk_result(&full_disk, None))
            }
            DiskPlan::ReuseOverlay => {
                let base = super::overlay::backing_file(&overlay_disk)?.ok_or_else(|| {
                    anyhow::anyhow!("{} has no backing file", overlay_disk.display())
                })?;
                mark_base_immutable(&base).map_err(|e| {
                    anyhow::anyhow!("base image {} of this VM's disk: {e}", base.display())
                })?;
                if let Some(size) = requested {
                    super::overlay::resize_grow_only(&overlay_disk, size)?;
                }
                Ok(disk_result(
                    &overlay_disk,
                    Some(super::overlay::QCOW2_FORMAT),
                ))
            }
            DiskPlan::CreateOverlay => {
                // The lock is held until the overlay references the base.
                let (base, _lock) = ensure_base_image(config)?;
                info!(
                    vm_id = %config.vm_id,
                    disk = %overlay_disk.display(),
                    "Creating per-VM qcow2 overlay disk"
                );
                super::overlay::create_overlay(
                    &base,
                    &overlay_disk,
                    super::overlay::BASE_FORMAT_RAW,
                    requested,
                )?;
                Ok(disk_result(
                    &overlay_disk,
                    Some(super::overlay::QCOW2_FORMAT),
                ))
            }
            DiskPlan::CopyFull => {
                warn!(
                    vm_id = %config.vm_id,
                    "qemu-img not found; falling back to a full per-VM disk copy (install qemu-img for instant qcow2 overlays)"
                );
                let (base, _lock) = ensure_base_image(config)?;
                full_copy_disk(&base, &full_disk, requested)?;
                Ok(disk_result(&full_disk, None))
            }
        }
    }

    async fn cleanup(&self, vm_id: &str) -> anyhow::Result<()> {
        // Only per-VM disks inside the VM dir are removed. The shared base
        // image lives in the image cache and is never touched here.
        let vm_dir = crate::paths::Paths::resolve().vm_dir(vm_id);
        remove_vm_disks(&vm_dir)
    }
}

fn disk_result(disk: &Path, format: Option<&str>) -> StorageResult {
    StorageResult {
        block_device: Some(disk.to_string_lossy().to_string()),
        block_format: format.map(str::to_string),
        socket_path: None,
        virtiofs_pid: None,
        overlay_dir: None,
        overlay_backing_dir: None,
    }
}

/// How to provide a VM's disk at start.
#[derive(Debug, PartialEq, Eq)]
enum DiskPlan {
    ReuseFull,
    ReuseOverlay,
    CreateOverlay,
    CopyFull,
}

/// A disk that exists holds the VM's data and is always reused, whatever base
/// a new VM would get today and whether or not qemu-img is still installed.
fn disk_plan(full_exists: bool, overlay_exists: bool, have_qemu_img: bool) -> DiskPlan {
    if full_exists {
        DiskPlan::ReuseFull
    } else if overlay_exists {
        DiskPlan::ReuseOverlay
    } else if have_qemu_img {
        DiskPlan::CreateOverlay
    } else {
        DiskPlan::CopyFull
    }
}

/// Remove the per-VM disk files from `vm_dir`. The shared base image is never
/// inside a VM dir, so it can never be reached from here.
fn remove_vm_disks(vm_dir: &Path) -> anyhow::Result<()> {
    for name in [OVERLAY_DISK_NAME, FULL_DISK_NAME] {
        let disk = vm_dir.join(name);
        if disk.exists() {
            std::fs::remove_file(&disk)?;
            info!(path = %disk.display(), "Removed per-VM disk");
        }
    }
    Ok(())
}

/// Where chvm keeps its data, given a VM's `<data>/vms/<id>` directory.
fn data_dir_of(state_dir: &Path) -> PathBuf {
    state_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| crate::paths::Paths::resolve().base)
}

/// Directory for the bases of a rootfs. An OCI image's rootfs lives at
/// `<data>/images/<digest>/rootfs` and its bases go next to it, so they are
/// removed with the image cache entry. A user-supplied directory is not ours
/// to write around; its bases go under `<data>/base-images/<path hash>/`.
fn base_image_dir(data_dir: &Path, rootfs_path: &Path) -> anyhow::Result<PathBuf> {
    let rootfs = std::fs::canonicalize(rootfs_path)
        .map_err(|e| anyhow::anyhow!("rootfs {}: {e}", rootfs_path.display()))?;
    if let (Ok(images), Some(parent)) = (
        std::fs::canonicalize(data_dir.join(IMAGES_DIR)),
        rootfs.parent(),
    ) {
        if parent.starts_with(&images) && parent != images {
            return Ok(parent.to_path_buf());
        }
    }
    let path_hash = &super::base_key::hex_digest(rootfs.as_os_str().as_encoded_bytes())[..16];
    Ok(data_dir.join(LOCAL_BASES_DIR).join(path_hash))
}

fn base_image_path(base_dir: &Path, key: &str) -> PathBuf {
    base_dir.join(format!("{BASE_PREFIX}-{key}{BASE_SUFFIX}"))
}

/// Return the base image for this rootfs and everything injected into it,
/// building it if needed, together with the lock that keeps it from being
/// garbage-collected. Hold the lock until the VM's disk exists.
fn ensure_base_image(config: &PrepareConfig) -> anyhow::Result<(PathBuf, FileLock)> {
    let rootfs = Path::new(&config.rootfs_path);
    let base_dir = base_image_dir(&data_dir_of(&config.state_dir), rootfs)?;
    std::fs::create_dir_all(&base_dir)?;

    let key = super::base_key::current(config.inject_mycelium)?;
    let base = base_image_path(&base_dir, &key);
    let lock = build_base_once(&base, |staged| {
        // Natural size: the per-VM disk on top carries the requested size.
        super::image::create_ext4_image(staged, rootfs, config.inject_mycelium, None)?;
        if super::base_key::current(config.inject_mycelium)? != key {
            anyhow::bail!("chvm guest binaries changed while building the base image; try again");
        }
        Ok(())
    })?;
    Ok((base, lock))
}

/// Shared base images under `data_dir` that no VM disk refers to, for garbage
/// collection. Delete them with [`remove_unreferenced_base_image`], which
/// checks again under the base's lock.
///
/// Fails if any VM's disk cannot be inspected, since its base would then look
/// unused.
pub fn unreferenced_base_images(data_dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut referenced = HashSet::new();
    for vm_dir in subdirs(&data_dir.join(VMS_DIR))? {
        let overlay = vm_dir.join(OVERLAY_DISK_NAME);
        if !overlay.try_exists()? {
            continue;
        }
        if let Some(base) = super::overlay::backing_file(&overlay)? {
            referenced.insert(std::fs::canonicalize(&base).unwrap_or(base));
        }
    }

    let mut unreferenced = Vec::new();
    for parent in [IMAGES_DIR, LOCAL_BASES_DIR] {
        for dir in subdirs(&data_dir.join(parent))? {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                if entry.file_type()?.is_file()
                    && is_base_image_name(&entry.file_name().to_string_lossy())
                    && !referenced.contains(&std::fs::canonicalize(entry.path())?)
                {
                    unreferenced.push(entry.path());
                }
            }
        }
    }
    unreferenced.sort();
    Ok(unreferenced)
}

/// Delete `base` if it is (still) an unreferenced base image of `data_dir`.
/// Returns whether it was deleted. Waits for a VM that is being prepared from
/// this base, so its new disk is taken into account.
pub fn remove_unreferenced_base_image(data_dir: &Path, base: &Path) -> anyhow::Result<bool> {
    let _lock = FileLock::exclusive(base)?;
    if !unreferenced_base_images(data_dir)?
        .iter()
        .any(|unreferenced| unreferenced == base)
    {
        return Ok(false);
    }
    std::fs::remove_file(base)?;
    info!(base = %base.display(), "Removed unreferenced base image");
    Ok(true)
}

/// `rootfs-<key>.ext4.img`, or `rootfs.ext4.img` from before the key existed.
fn is_base_image_name(name: &str) -> bool {
    name.strip_prefix(BASE_PREFIX)
        .and_then(|rest| rest.strip_suffix(BASE_SUFFIX))
        .is_some_and(|key| key.is_empty() || key.starts_with('-'))
}

fn subdirs(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

/// Run `build` for `base` unless it exists. Concurrent callers serialize on
/// the base's lock and all but the first reuse the result. A published base is
/// never replaced: disks of other VMs refer to its exact contents.
fn build_base_once(
    base: &Path,
    build: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<FileLock> {
    let lock = FileLock::exclusive(base)?;
    if base.try_exists()? {
        mark_base_immutable(base)?;
        return Ok(lock);
    }

    // Left over from a crashed build: the lock means nobody is using it.
    let staged = staging_path(base);
    let _ = std::fs::remove_file(&staged);
    if let Err(e) = build(&staged).and_then(|()| mark_base_immutable(&staged)) {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    publish_new(&staged, base)?;
    info!(base = %base.display(), "Created shared base ext4 image");
    Ok(lock)
}

/// Bases must never be modified while overlays reference them: writes to a
/// base corrupt every overlay. Works on the opened file and refuses symlinks,
/// so no other file's mode can be changed.
fn mark_base_immutable(base: &Path) -> anyhow::Result<()> {
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(base)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        anyhow::bail!("not a regular file");
    }
    if meta.permissions().mode() & 0o7777 != 0o444 {
        file.set_permissions(std::fs::Permissions::from_mode(0o444))?;
    }
    Ok(())
}

/// Full-disk fallback when qemu-img is unavailable: copy the shared base into
/// the VM dir as a writable per-VM disk, sparsely extended to the requested
/// size. `dest` appears only once complete.
fn full_copy_disk(base: &Path, dest: &Path, requested: Option<u64>) -> anyhow::Result<()> {
    let base_size = std::fs::metadata(base)?.len();
    let size = super::overlay::new_disk_size(base_size, requested)?;
    info!(base = %base.display(), dest = %dest.display(), size, "Copying full disk from base image");

    let staged = staging_path(dest);
    let _ = std::fs::remove_file(&staged);
    let copy = || -> std::io::Result<()> {
        std::fs::copy(base, &staged)?;
        // fs::copy mirrors the base's read-only permissions; the VM needs write.
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o644))?;
        std::fs::File::options()
            .write(true)
            .open(&staged)?
            .set_len(size)
    };
    if let Err(e) = copy() {
        let _ = std::fs::remove_file(&staged);
        return Err(e.into());
    }
    publish_new(&staged, dest)?;
    Ok(())
}

/// Sparsely extend an existing raw disk; never shrinks it.
fn grow_raw_disk(disk: &Path, size: u64) -> anyhow::Result<()> {
    let file = std::fs::File::options().write(true).open(disk)?;
    let current = file.metadata()?.len();
    if size > current {
        file.set_len(size)?;
        file.sync_all()?;
        info!(disk = %disk.display(), size, "Extended full disk");
    } else if size < current {
        warn!(
            disk = %disk.display(),
            requested = size,
            current,
            "Requested disk size is smaller than the VM's disk; keeping its size"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_disks_are_always_reused() {
        for have_qemu_img in [false, true] {
            assert_eq!(disk_plan(true, false, have_qemu_img), DiskPlan::ReuseFull);
            assert_eq!(disk_plan(true, true, have_qemu_img), DiskPlan::ReuseFull);
            assert_eq!(
                disk_plan(false, true, have_qemu_img),
                DiskPlan::ReuseOverlay
            );
        }
        assert_eq!(disk_plan(false, false, true), DiskPlan::CreateOverlay);
        assert_eq!(disk_plan(false, false, false), DiskPlan::CopyFull);
    }

    #[test]
    fn bases_of_cached_images_live_in_the_image_cache_entry() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().canonicalize().unwrap();
        let rootfs = data.join("images/abc/rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        assert_eq!(
            base_image_dir(&data, &rootfs).unwrap(),
            data.join("images/abc")
        );
    }

    #[test]
    fn bases_of_local_rootfs_dirs_live_in_the_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(data.join("images")).unwrap();
        let mut dirs = Vec::new();
        for name in ["a", "b"] {
            let rootfs = dir.path().join(name).join("rootfs");
            std::fs::create_dir_all(&rootfs).unwrap();
            dirs.push(base_image_dir(&data, &rootfs).unwrap());
        }
        assert!(dirs.iter().all(|d| d.starts_with(data.join("base-images"))));
        assert_ne!(dirs[0], dirs[1]);
    }

    #[test]
    fn concurrent_first_uses_build_the_base_once() {
        let dir = tempfile::tempdir().unwrap();
        let base = base_image_path(dir.path(), "k");
        let builds = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    build_base_once(&base, |staged| {
                        builds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        std::fs::write(staged, b"base")?;
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        Ok(())
                    })
                    .unwrap();
                });
            }
        });
        assert_eq!(builds.into_inner(), 1);
        assert_eq!(std::fs::read(&base).unwrap(), b"base");
        assert_eq!(
            std::fs::metadata(&base).unwrap().permissions().mode() & 0o777,
            0o444
        );
    }

    #[test]
    fn failed_build_publishes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let base = base_image_path(dir.path(), "k");
        let result = build_base_once(&base, |staged| {
            std::fs::write(staged, b"half")?;
            anyhow::bail!("interrupted")
        });
        assert!(result.is_err());
        assert!(!base.exists());
        assert!(!staging_path(&base).exists());
    }

    #[test]
    fn marking_a_base_immutable_does_not_follow_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("rootfs-k.ext4.img");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        assert!(mark_base_immutable(&link).is_err());
        assert_eq!(
            std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn full_disk_copy_honours_the_requested_size() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::write(&base, vec![7u8; 4096]).unwrap();
        let disk = dir.path().join("rootfs.img");

        assert!(full_copy_disk(&base, &disk, Some(1024)).is_err());
        assert!(!disk.exists());

        full_copy_disk(&base, &disk, Some(1 << 20)).unwrap();
        assert_eq!(std::fs::metadata(&disk).unwrap().len(), 1 << 20);
        assert_eq!(std::fs::read(&disk).unwrap()[..4096], [7u8; 4096]);

        grow_raw_disk(&disk, 2 << 20).unwrap();
        grow_raw_disk(&disk, 4096).unwrap();
        assert_eq!(std::fs::metadata(&disk).unwrap().len(), 2 << 20);
    }

    #[test]
    fn full_copy_disk_copies_content_and_restores_writable_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("rootfs.ext4.img");
        std::fs::write(&base, b"fake ext4").unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o444)).unwrap();

        let dest = dir.path().join("rootfs.img");
        full_copy_disk(&base, &dest, None).unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), b"fake ext4");
        assert_eq!(
            std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn only_bases_without_an_overlay_are_collectable() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let image = data.join("images/abc");
        let local = data.join("base-images/def");
        let vm = data.join("vms/vm1");
        for d in [&image, &local, &vm] {
            std::fs::create_dir_all(d).unwrap();
        }
        let used = image.join("rootfs-1.ext4.img");
        let old = image.join("rootfs.ext4.img");
        let unused = local.join("rootfs-2.ext4.img");
        for base in [&used, &old, &unused] {
            std::fs::write(base, b"base").unwrap();
        }
        std::fs::write(image.join("layer-0.tar.gz"), b"").unwrap();
        std::fs::write(staging_path(&used), b"").unwrap();

        // A qcow2 header naming `used` as the backing file, right after it.
        let name = used.to_str().unwrap().as_bytes();
        let mut disk = b"QFI\xfb\0\0\0\x03".to_vec();
        disk.extend(32u64.to_be_bytes());
        disk.extend((name.len() as u32).to_be_bytes());
        disk.extend(16u32.to_be_bytes());
        disk.extend(4096u64.to_be_bytes());
        disk.extend(name);
        let overlay = vm.join(OVERLAY_DISK_NAME);
        std::fs::write(&overlay, disk).unwrap();

        assert_eq!(
            unreferenced_base_images(data).unwrap(),
            [unused.clone(), old.clone()]
        );
        assert!(!remove_unreferenced_base_image(data, &used).unwrap());
        assert!(remove_unreferenced_base_image(data, &unused).unwrap());
        assert!(used.exists() && !unused.exists());

        // An unreadable disk must not make its base look unused.
        std::fs::write(&overlay, b"damaged").unwrap();
        assert!(unreferenced_base_images(data).is_err());
        assert!(remove_unreferenced_base_image(data, &old).is_err());
        assert!(old.exists());
    }

    /// Env-gated integration test against the real qemu-img binary:
    /// CHVM_QEMU_IMG_IT=1 cargo test -p chvm-lib
    #[tokio::test]
    async fn prepare_creates_overlay_over_shared_base_and_reuses_it() {
        if std::env::var("CHVM_QEMU_IMG_IT").is_err() || super::super::overlay::qemu_img().is_none()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let rootfs = dir.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();
        // Pre-create a real raw base so no mkfs/mount (root) is needed. The
        // production base is a raw ext4 image, so the overlay must declare
        // `-F raw` — a qcow2 base here would mask format mismatches.
        let base_dir = base_image_dir(dir.path(), &rootfs).unwrap();
        std::fs::create_dir_all(&base_dir).unwrap();
        let init = dir.path().join("chvm-init");
        std::fs::write(&init, b"init").unwrap();
        std::fs::set_permissions(&init, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _env = super::super::image::INIT_BIN_ENV.lock().await;
        std::env::set_var("CHVM_INIT_BIN", &init);
        let base = base_image_path(&base_dir, &super::super::base_key::current(false).unwrap());
        let output = std::process::Command::new(super::super::overlay::qemu_img().unwrap())
            .args(["create", "-f", super::super::overlay::BASE_FORMAT_RAW])
            .arg(&base)
            .arg((64 * 1024 * 1024).to_string())
            .output()
            .unwrap();
        assert!(output.status.success());

        let vm_dir = dir.path().join("vms").join("vm1");
        std::fs::create_dir_all(&vm_dir).unwrap();
        let config = PrepareConfig {
            vm_id: "vm1".to_string(),
            rootfs_path: rootfs.to_string_lossy().to_string(),
            state_dir: vm_dir.clone(),
            read_only: false,
            tag: "rootfs".into(),
            inject_mycelium: false,
            inject_runtime_binaries: false,
            block_disk_size_bytes: None,
            writable_quota_bytes: None,
        };

        let result = BlockStorage.prepare(&config).await.unwrap();
        let disk = vm_dir.join(OVERLAY_DISK_NAME);
        assert_eq!(
            result.block_device.as_deref(),
            Some(disk.to_string_lossy().as_ref())
        );
        assert_eq!(
            result.block_format.as_deref(),
            Some(super::super::overlay::QCOW2_FORMAT)
        );
        assert_eq!(
            std::fs::metadata(&base).unwrap().permissions().mode() & 0o777,
            0o444,
            "base must be immutable after prepare"
        );
        let created_mtime = std::fs::metadata(&disk).unwrap().modified().unwrap();

        // Second prepare reuses the overlay instead of recreating it.
        BlockStorage.prepare(&config).await.unwrap();
        std::env::remove_var("CHVM_INIT_BIN");
        assert_eq!(
            std::fs::metadata(&disk).unwrap().modified().unwrap(),
            created_mtime,
            "existing overlay must not be recreated"
        );
        assert_eq!(
            super::super::overlay::backing_file(&disk).unwrap().unwrap(),
            base.canonicalize().unwrap()
        );
    }

    #[test]
    fn cleanup_removes_only_per_vm_disks() {
        let home = tempfile::tempdir().unwrap();
        let vm_dir = home.path().join("vms").join("vm-cleanup");
        std::fs::create_dir_all(&vm_dir).unwrap();
        std::fs::write(vm_dir.join(OVERLAY_DISK_NAME), b"overlay").unwrap();
        std::fs::write(vm_dir.join(FULL_DISK_NAME), b"full").unwrap();
        // A base lookalike outside the VM dir must survive cleanup.
        let lookalike = home.path().join("images").join("rootfs.ext4.img");
        std::fs::create_dir_all(lookalike.parent().unwrap()).unwrap();
        std::fs::write(&lookalike, b"base").unwrap();

        remove_vm_disks(&vm_dir).unwrap();

        assert!(!vm_dir.join(OVERLAY_DISK_NAME).exists());
        assert!(!vm_dir.join(FULL_DISK_NAME).exists());
        assert!(lookalike.exists());
    }
}
