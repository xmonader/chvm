use std::fs::File;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context;
use tracing::{debug, error, info, warn};

use crate::oci::root_dir::RootDir;
use crate::paths::Paths;
use crate::utils::invoking_user_home;

/// Overhead multiplier for ext4 image (filesystem metadata + free space).
const IMAGE_SIZE_OVERHEAD: f64 = 1.5;
/// Minimum ext4 image size (512 MB) so Ubuntu-based guests can install
/// basic packages like OpenSSH without exhausting the writable layer.
const MIN_IMAGE_SIZE: u64 = 512 * 1024 * 1024;

/// Kernel modules needed for vsock and virtiofs (host-side relative paths).
/// NOTE: Keep in sync with GUEST_KERNEL_MODULES in chvm-init/src/helpers.rs
/// (the guest side uses just filenames for loading from /lib/modules/).
const KERNEL_MODULES: &[&str] = &[
    "net/vmw_vsock/vsock.ko",
    "net/vmw_vsock/vmw_vsock_virtio_transport_common.ko",
    "net/vmw_vsock/vmw_vsock_virtio_transport.ko",
    "fs/fuse/virtiofs.ko",
];

/// Target the static guest binaries are built for.
const GUEST_TARGET: &str = "x86_64-unknown-linux-musl";

/// RAII guard that unmounts a mount point on drop.
struct MountGuard {
    mount_point: std::path::PathBuf,
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg(&self.mount_point).output();
        let _ = std::fs::remove_dir_all(&self.mount_point);
    }
}

pub(crate) fn create_empty_ext4_image(
    image_path: &Path,
    size: u64,
    label: &str,
) -> anyhow::Result<()> {
    let f = std::fs::File::create(image_path)?;
    f.set_len(size)?;
    drop(f);

    let output = Command::new("mkfs.ext4")
        .args(["-F", "-L", label])
        .arg(image_path)
        .output()?;
    if !output.status.success() {
        anyhow::bail!(
            "mkfs.ext4 failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    Ok(())
}

fn required_ext4_image_size(rootfs_path: &Path) -> anyhow::Result<u64> {
    let size = calculate_dir_size(rootfs_path)?;
    Ok(std::cmp::max(
        (size as f64 * IMAGE_SIZE_OVERHEAD) as u64,
        MIN_IMAGE_SIZE,
    ))
}

pub(crate) fn resolve_ext4_image_size(
    rootfs_path: &Path,
    requested_size: Option<u64>,
) -> anyhow::Result<u64> {
    let required_size = required_ext4_image_size(rootfs_path)?;
    match requested_size {
        Some(size) if size < required_size => anyhow::bail!(
            "requested disk size {} bytes is too small; need at least {} bytes",
            size,
            required_size
        ),
        Some(size) => Ok(size),
        None => Ok(required_size),
    }
}

/// Create an ext4 block image from a rootfs directory.
pub fn create_ext4_image(
    image_path: &Path,
    rootfs_path: &Path,
    inject_mycelium: bool,
    requested_size: Option<u64>,
) -> anyhow::Result<()> {
    let size = resolve_ext4_image_size(rootfs_path, requested_size)?;

    info!(image = %image_path.display(), size = size, "Creating ext4 block image");

    create_empty_ext4_image(image_path, size, "rootfs")?;

    // Mount and copy rootfs
    let mount_point = image_path.with_extension("mnt");
    std::fs::create_dir_all(&mount_point)?;

    let output = Command::new("mount")
        .args(["-o", "loop"])
        .arg(image_path)
        .arg(&mount_point)
        .output()?;
    if !output.status.success() {
        std::fs::remove_file(image_path)?;
        anyhow::bail!(
            "mount failed (try running with sudo/doas): {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let build_result = (|| -> anyhow::Result<()> {
        // RAII guard ensures umount + cleanup even on panic/early return
        let _guard = MountGuard {
            mount_point: mount_point.clone(),
        };

        // Copy rootfs contents (cp -a preserves permissions/symlinks/devices)
        let cp_output = Command::new("cp")
            .arg("-a")
            .arg(format!("{}/.", rootfs_path.display()))
            .arg(format!("{}/", mount_point.display()))
            .output()?;

        if !cp_output.status.success() {
            anyhow::bail!("cp failed: {}", String::from_utf8_lossy(&cp_output.stderr));
        }

        try_inject_guest_bootstrap(&mount_point, inject_mycelium)
    })();

    if let Err(e) = build_result {
        let _ = std::fs::remove_file(image_path);
        return Err(e);
    }

    // _guard handles umount + cleanup on drop
    info!(image = %image_path.display(), "Block image created");
    Ok(())
}

/// Inject guest runtime binaries into a rootfs tree.
///
/// Only logs a failure, which leaves a rootfs that cannot boot. Prefer
/// [`try_inject_runtime_binaries`].
pub fn inject_runtime_binaries(rootfs_path: &Path, inject_mycelium: bool) {
    if let Err(e) = try_inject_runtime_binaries(rootfs_path, inject_mycelium) {
        error!(rootfs = %rootfs_path.display(), error = %format!("{e:#}"), "Failed to inject guest runtime binaries");
    }
}

/// Inject chvm-init, and mycelium when requested, into a rootfs tree. Both are
/// mandatory: a guest without them does not boot or has no network.
pub fn try_inject_runtime_binaries(
    rootfs_path: &Path,
    inject_mycelium: bool,
) -> anyhow::Result<()> {
    let root = open_rootfs(rootfs_path)?;
    inject_helper(&root, "chvm-init", &find_helper(&CHVM_INIT, &[])?)?;
    if inject_mycelium {
        inject_helper(&root, "usr/bin/mycelium", &find_helper(&MYCELIUM, &[])?)?;
    }
    Ok(())
}

/// Inject everything a guest needs to boot.
///
/// Only logs a failure, which leaves a rootfs that cannot boot. Prefer
/// [`try_inject_guest_bootstrap`].
pub(crate) fn inject_guest_bootstrap(rootfs_path: &Path, inject_mycelium: bool) {
    if let Err(e) = try_inject_guest_bootstrap(rootfs_path, inject_mycelium) {
        error!(rootfs = %rootfs_path.display(), error = %format!("{e:#}"), "Failed to inject guest bootstrap");
    }
}

/// Inject everything a guest needs to boot. BusyBox and kernel modules are
/// optional on the host, but failing to write one that exists is an error.
pub(crate) fn try_inject_guest_bootstrap(
    rootfs_path: &Path,
    inject_mycelium: bool,
) -> anyhow::Result<()> {
    try_inject_runtime_binaries(rootfs_path, inject_mycelium)?;
    let root = open_rootfs(rootfs_path)?;
    match find_helper(&BUSYBOX, &[]) {
        Ok(busybox) => inject_busybox_ip_tools(&root, &busybox)?,
        Err(e) => warn!(error = %format!("{e:#}"), "Guest gets no fallback network tools"),
    }
    inject_host_kernel_modules(&root)
}

/// Inject one helper binary into a rootfs tree.
///
/// Only logs a failure. Prefer [`try_inject_binary`].
pub(crate) fn inject_binary(
    mount_point: &Path,
    dest_rel: &str,
    name: &str,
    search_paths: &[&str],
    home_suffix: Option<&str>,
) {
    if let Err(e) = try_inject_binary(mount_point, dest_rel, name, search_paths, home_suffix) {
        error!(rootfs = %mount_point.display(), error = %format!("{e:#}"), "Failed to inject {name}");
    }
}

/// Inject one helper binary into a rootfs tree at `dest_rel`.
///
/// `search_paths` and `home_suffix` (relative to the invoking user's home) add
/// locations after the standard ones. Relative search paths are ignored: they
/// would let the current directory choose what runs in the guest.
pub(crate) fn try_inject_binary(
    mount_point: &Path,
    dest_rel: &str,
    name: &str,
    search_paths: &[&str],
    home_suffix: Option<&str>,
) -> anyhow::Result<()> {
    let extra: Vec<PathBuf> = search_paths
        .iter()
        .map(PathBuf::from)
        .chain(home_suffix.and_then(|suffix| invoking_user_home().map(|h| h.join(suffix))))
        .filter(|path| path.is_absolute())
        .collect();
    let spec = [CHVM_INIT, MYCELIUM, BUSYBOX]
        .into_iter()
        .find(|spec| spec.name == name)
        .unwrap_or(HelperSpec {
            name,
            env: None,
            system_dirs: &[],
        });
    inject_helper(
        &open_rootfs(mount_point)?,
        dest_rel,
        &find_helper(&spec, &extra)?,
    )
}

/// A host binary that gets copied into guests.
struct HelperSpec<'a> {
    name: &'a str,
    /// Environment variable that names the binary explicitly.
    env: Option<&'a str>,
    /// Distribution directories that may also provide it.
    system_dirs: &'a [&'a str],
}

const CHVM_INIT: HelperSpec = HelperSpec {
    name: "chvm-init",
    env: Some("CHVM_INIT_BIN"),
    system_dirs: &[],
};
const MYCELIUM: HelperSpec = HelperSpec {
    name: "mycelium",
    env: Some("CHVM_MYCELIUM_BIN"),
    system_dirs: &["/usr/bin"],
};
const BUSYBOX: HelperSpec = HelperSpec {
    name: "busybox",
    env: Some("CHVM_BUSYBOX_BIN"),
    system_dirs: &["/usr/bin", "/bin"],
};

/// Directories that only an administrator can write to.
const HELPER_DIRS: &[&str] = &["/usr/local/lib/chvm", "/usr/local/bin", "/usr/lib/chvm"];

/// An opened helper binary. Checks and copy use the same descriptor, so the
/// file cannot be swapped in between.
struct Helper {
    path: PathBuf,
    file: File,
    size: u64,
}

fn open_rootfs(rootfs_path: &Path) -> anyhow::Result<RootDir> {
    RootDir::open(rootfs_path)
        .with_context(|| format!("failed to open rootfs {}", rootfs_path.display()))
}

fn find_helper(spec: &HelperSpec, extra: &[PathBuf]) -> anyhow::Result<Helper> {
    let trusted_uids = helper_owners();
    if let Some((var, path)) = spec
        .env
        .and_then(|var| std::env::var_os(var).map(|path| (var, PathBuf::from(path))))
    {
        anyhow::ensure!(path.is_absolute(), "{var} must be an absolute path");
        return open_helper(&path, trusted_uids.as_deref())
            .with_context(|| format!("cannot use {} from {var}", spec.name));
    }

    let exe = std::env::current_exe().ok();
    let mut candidates = helper_candidates(spec, exe.as_deref(), &Paths::resolve().base);
    candidates.extend_from_slice(extra);
    find_helper_in(spec.name, &candidates, trusted_uids.as_deref())
}

/// Fixed locations of a helper, most specific first. Never the current
/// directory: chvm runs as root from wherever the user happens to be.
fn helper_candidates(spec: &HelperSpec, exe: Option<&Path>, data_dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(exe_dir) = exe.and_then(Path::parent) {
        // Running from a cargo target dir: <target>/[<triple>/]<profile>/chvm.
        // Prefer the static guest build over the one for the host.
        if exe_dir.ends_with("release") || exe_dir.ends_with("debug") {
            for target in exe_dir.ancestors().skip(1).take(2) {
                for profile in ["release", "debug"] {
                    dirs.push(target.join(GUEST_TARGET).join(profile));
                }
            }
        }
        dirs.push(exe_dir.to_path_buf());
    }
    dirs.push(data_dir.join("bin"));
    if let Some(home) = invoking_user_home() {
        dirs.push(home.join(".chvm/bin"));
    }
    dirs.extend(
        HELPER_DIRS
            .iter()
            .chain(spec.system_dirs)
            .map(PathBuf::from),
    );
    dirs.into_iter().map(|dir| dir.join(spec.name)).collect()
}

fn find_helper_in(
    name: &str,
    candidates: &[PathBuf],
    trusted_uids: Option<&[u32]>,
) -> anyhow::Result<Helper> {
    let mut refused = Vec::new();
    for path in candidates {
        match open_helper(path, trusted_uids) {
            Ok(helper) => return Ok(helper),
            Err(e) if is_not_found(&e) => {}
            Err(e) => {
                let reason = format!("{e:#}");
                warn!(path = %path.display(), reason = %reason, "Not using {name} binary");
                refused.push(reason);
            }
        }
    }
    if refused.is_empty() {
        let searched: Vec<_> = candidates.iter().map(|p| p.display().to_string()).collect();
        anyhow::bail!("{name} binary not found (searched {})", searched.join(", "));
    }
    anyhow::bail!("no usable {name} binary: {}", refused.join("; "))
}

fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        )
    })
}

/// Users whose files root may run in a guest; `None` when not root, where
/// chvm has no more rights than whoever wrote the file.
fn helper_owners() -> Option<Vec<u32>> {
    crate::permissions::is_root().then(|| {
        let mut uids = vec![0];
        uids.extend(crate::paths::invoker_ids().map(|(uid, _)| uid));
        uids
    })
}

fn open_helper(path: &Path, trusted_uids: Option<&[u32]>) -> anyhow::Result<Helper> {
    let file = File::options()
        .read(true)
        // Do not hang on a FIFO.
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let meta = file.metadata()?;
    anyhow::ensure!(meta.is_file(), "{} is not a regular file", path.display());
    if let Some(uids) = trusted_uids {
        anyhow::ensure!(
            uids.contains(&meta.uid()),
            "{} is owned by uid {}, not by root or the invoking user",
            path.display(),
            meta.uid()
        );
        anyhow::ensure!(
            meta.mode() & 0o022 == 0,
            "{path} is writable by other users (fix with: chmod go-w {path})",
            path = path.display()
        );
    }
    Ok(Helper {
        path: path.to_path_buf(),
        size: meta.len(),
        file,
    })
}

fn inject_helper(root: &RootDir, dest_rel: &str, helper: &Helper) -> anyhow::Result<()> {
    let copied = root
        .write_file(Path::new(dest_rel), &mut &helper.file, 0o755)
        .with_context(|| {
            format!(
                "failed to copy {} to /{dest_rel} in the rootfs",
                helper.path.display()
            )
        })?;
    anyhow::ensure!(
        copied == helper.size,
        "copied {copied} of {} bytes of {}",
        helper.size,
        helper.path.display()
    );
    info!(path = %helper.path.display(), "Injected /{dest_rel}");
    Ok(())
}

/// Inject a static BusyBox into the guest and expose iproute-compatible applets.
fn inject_busybox_ip_tools(root: &RootDir, busybox: &Helper) -> anyhow::Result<()> {
    inject_helper(root, "chvm-bin/busybox", busybox)?;
    for applet in ["ip", "route", "ifconfig"] {
        let link = format!("chvm-bin/{applet}");
        root.write_symlink(Path::new("busybox"), Path::new(&link))
            .with_context(|| format!("failed to create busybox applet link /{link}"))?;
    }
    Ok(())
}

fn inject_host_kernel_modules(root: &RootDir) -> anyhow::Result<()> {
    let uname = Command::new("uname").arg("-r").output().ok();
    let version = uname
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    if version.is_empty() {
        debug!("Could not determine kernel version, skipping module injection");
        return Ok(());
    }

    // Check if the host kernel has modules at all. Custom-built kernels
    // with CONFIG_MODULES=n won't have a /lib/modules/<version>/ directory,
    // and all drivers are built-in -- no injection needed.
    let modules_dir = format!("/lib/modules/{version}/kernel");
    let mod_base = Path::new(&modules_dir);
    if !mod_base.exists() {
        info!(
            version = %version,
            "No kernel modules directory found (custom kernel with built-in drivers?), skipping module injection"
        );
        return Ok(());
    }
    inject_kernel_modules(root, mod_base)
}

fn inject_kernel_modules(root: &RootDir, mod_base: &Path) -> anyhow::Result<()> {
    for module in KERNEL_MODULES {
        let Some(filename) = Path::new(module).file_name() else {
            continue;
        };
        // Reading or decompressing can fail without harm: the guest kernel may
        // have the driver built in.
        let content = match read_kernel_module(&mod_base.join(module)) {
            Ok(Some(content)) => content,
            Ok(None) => continue,
            Err(e) => {
                warn!(module = %module, error = %format!("{e:#}"), "Skipping unreadable kernel module");
                continue;
            }
        };
        root.write_file(
            &Path::new("lib/modules").join(filename),
            &mut content.as_slice(),
            0o644,
        )
        .with_context(|| format!("failed to write kernel module {module}"))?;
        debug!(module = %module, "Injected kernel module");
    }
    Ok(())
}

/// Read a host kernel module, decompressing it in memory. `None` when the host
/// has it in no known format.
fn read_kernel_module(plain: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    if plain.exists() {
        return Ok(Some(std::fs::read(plain)?));
    }
    let compressed = |suffix: &str| {
        let mut path = plain.as_os_str().to_os_string();
        path.push(suffix);
        Some(PathBuf::from(path)).filter(|path| path.exists())
    };
    if let Some(path) = compressed(".zst") {
        return Ok(Some(zstd::stream::decode_all(File::open(path)?)?));
    }
    if let Some(path) = compressed(".xz") {
        let output = Command::new("xz")
            .args(["-d", "-c"])
            .arg(&path)
            .output()
            .context("failed to run xz")?;
        anyhow::ensure!(
            output.status.success(),
            "xz failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(Some(output.stdout));
    }
    if let Some(path) = compressed(".gz") {
        let mut content = Vec::new();
        flate2::read::MultiGzDecoder::new(File::open(path)?).read_to_end(&mut content)?;
        return Ok(Some(content));
    }
    Ok(None)
}

fn calculate_dir_size(path: &Path) -> anyhow::Result<u64> {
    let mut size = 0u64;
    for entry in walkdir(path)? {
        if let Ok(meta) = std::fs::metadata(&entry) {
            if meta.is_file() {
                size += meta.len();
            }
        }
    }
    Ok(size)
}

fn walkdir(path: &Path) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let mut files = Vec::new();
    fn walk(path: &Path, files: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
        if path.is_dir() {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                let ft = entry.file_type()?;
                // Skip symlinks to avoid infinite loops
                if ft.is_symlink() {
                    continue;
                }
                let path = entry.path();
                if ft.is_dir() {
                    walk(&path, files)?;
                } else {
                    files.push(path);
                }
            }
        }
        Ok(())
    }
    walk(path, &mut files)?;
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    struct Fixture {
        _tmp: tempfile::TempDir,
        rootfs: PathBuf,
        host: PathBuf,
        helpers: PathBuf,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let [rootfs, host, helpers] = ["rootfs", "host", "helpers"].map(|d| {
            let dir = tmp.path().join(d);
            std::fs::create_dir(&dir).unwrap();
            dir
        });
        Fixture {
            _tmp: tmp,
            rootfs,
            host,
            helpers,
        }
    }

    fn write_mode(path: &Path, content: &[u8], mode: u32) {
        std::fs::write(path, content).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn helper(f: &Fixture, name: &str) -> Helper {
        let path = f.helpers.join(name);
        write_mode(&path, format!("guest {name}").as_bytes(), 0o755);
        open_helper(&path, None).unwrap()
    }

    /// Every path below `dir` with its mode and content.
    fn snapshot(dir: &Path) -> Vec<(PathBuf, u32, Vec<u8>)> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let content = if meta.is_file() {
                std::fs::read(&path).unwrap()
            } else {
                Vec::new()
            };
            out.push((path.clone(), meta.mode(), content));
            if meta.is_dir() {
                out.extend(snapshot(&path));
            }
        }
        out.sort();
        out
    }

    #[test]
    fn injection_never_leaves_a_hostile_rootfs() {
        let f = fixture();
        std::fs::create_dir_all(f.host.join("bin")).unwrap();
        for name in [
            "sudo",
            "bin/busybox",
            "bin/ip",
            "bin/mycelium",
            "bin/vsock.ko",
        ] {
            write_mode(&f.host.join(name), b"host", 0o600);
        }
        // Final component is a symlink to a host file ...
        symlink(f.host.join("sudo"), f.rootfs.join("chvm-init")).unwrap();
        // ... or a parent is a symlink to a host directory.
        symlink(f.host.join("bin"), f.rootfs.join("chvm-bin")).unwrap();
        std::fs::create_dir(f.rootfs.join("usr")).unwrap();
        symlink("../../host/bin", f.rootfs.join("usr/bin")).unwrap();
        std::fs::create_dir(f.rootfs.join("lib")).unwrap();
        symlink(f.host.join("bin"), f.rootfs.join("lib/modules")).unwrap();
        let mod_base = f.helpers.join("kernel");
        for module in KERNEL_MODULES {
            let src = mod_base.join(module);
            std::fs::create_dir_all(src.parent().unwrap()).unwrap();
            std::fs::write(src, b"module").unwrap();
        }
        let before = snapshot(&f.host);

        let root = open_rootfs(&f.rootfs).unwrap();
        inject_helper(&root, "chvm-init", &helper(&f, "chvm-init")).unwrap();
        inject_helper(&root, "usr/bin/mycelium", &helper(&f, "mycelium")).unwrap();
        inject_busybox_ip_tools(&root, &helper(&f, "busybox")).unwrap();
        inject_kernel_modules(&root, &mod_base).unwrap();

        assert_eq!(snapshot(&f.host), before);
        let init = f.rootfs.join("chvm-init");
        assert!(std::fs::symlink_metadata(&init).unwrap().is_file());
        assert_eq!(std::fs::read(&init).unwrap(), b"guest chvm-init");
        assert_eq!(std::fs::metadata(&init).unwrap().mode() & 0o777, 0o755);
        // The other targets landed at the same path inside the rootfs.
        let inside = f.rootfs.join(f.host.strip_prefix("/").unwrap()).join("bin");
        assert_eq!(std::fs::read(inside.join("ip")).unwrap(), b"guest busybox");
        assert_eq!(std::fs::read(inside.join("vsock.ko")).unwrap(), b"module");
        assert_eq!(
            std::fs::read(f.rootfs.join("host/bin/mycelium")).unwrap(),
            b"guest mycelium"
        );
    }

    #[test]
    fn injection_replaces_a_directory_at_the_destination() {
        let f = fixture();
        std::fs::create_dir_all(f.rootfs.join("chvm-init/sub")).unwrap();
        let root = open_rootfs(&f.rootfs).unwrap();
        inject_helper(&root, "chvm-init", &helper(&f, "chvm-init")).unwrap();
        assert!(f.rootfs.join("chvm-init").is_file());
    }

    #[test]
    fn a_short_copy_is_an_error() {
        let f = fixture();
        let mut short = helper(&f, "chvm-init");
        short.size += 1;
        let root = open_rootfs(&f.rootfs).unwrap();
        assert!(inject_helper(&root, "chvm-init", &short).is_err());
    }

    #[test]
    fn a_missing_helper_is_an_error() {
        let f = fixture();
        let err = find_helper_in("chvm-init", &[f.helpers.join("chvm-init")], None)
            .err()
            .unwrap();
        assert!(err.to_string().contains("chvm-init binary not found"));
    }

    #[test]
    fn helper_locations_do_not_depend_on_the_current_directory() {
        for spec in [CHVM_INIT, MYCELIUM, BUSYBOX] {
            for exe in [
                None,
                Some("/home/u/target/debug/chvm"),
                Some("/usr/bin/chvm"),
            ] {
                let found = helper_candidates(&spec, exe.map(Path::new), Path::new("/data"));
                assert!(found.iter().all(|p| p.is_absolute()), "{found:?}");
            }
        }
    }

    #[test]
    fn helper_locations_cover_cargo_builds() {
        for exe in [
            "/src/target/debug/chvm",
            "/src/target/x86_64-unknown-linux-musl/release/chvm",
        ] {
            let found = helper_candidates(&CHVM_INIT, Some(Path::new(exe)), Path::new("/data"));
            assert!(found.contains(&PathBuf::from(
                "/src/target/x86_64-unknown-linux-musl/release/chvm-init"
            )));
            assert!(found.contains(&Path::new(exe).with_file_name("chvm-init")));
        }
    }

    #[test]
    fn root_refuses_helpers_that_others_control() {
        let f = fixture();
        let me = nix::unistd::getuid().as_raw();
        let path = f.helpers.join("chvm-init");

        for mode in [0o775, 0o757] {
            write_mode(&path, b"x", mode);
            let err = open_helper(&path, Some(&[me])).err().unwrap();
            assert!(err.to_string().contains("writable by other users"));
        }
        write_mode(&path, b"x", 0o755);
        assert!(open_helper(&path, Some(&[me])).is_ok());
        let err = open_helper(&path, Some(&[me + 1])).err().unwrap();
        assert!(err.to_string().contains("owned by uid"));
    }

    #[test]
    fn an_unusable_helper_is_skipped_for_the_next_location() {
        let f = fixture();
        let me = nix::unistd::getuid().as_raw();
        let (bad, good) = (f.helpers.join("bad"), f.helpers.join("good"));
        write_mode(&bad, b"bad", 0o777);
        write_mode(&good, b"good", 0o755);
        let found = find_helper_in("x", &[bad.clone(), good.clone()], Some(&[me])).unwrap();
        assert_eq!(found.path, good);
        assert!(find_helper_in("x", &[bad], Some(&[me])).is_err());
    }

    #[test]
    fn compressed_kernel_modules_are_decompressed() {
        let f = fixture();
        let plain = f.helpers.join("a.ko");
        assert!(read_kernel_module(&plain).unwrap().is_none());

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, b"gz").unwrap();
        std::fs::write(f.helpers.join("a.ko.gz"), gz.finish().unwrap()).unwrap();
        assert_eq!(read_kernel_module(&plain).unwrap().unwrap(), b"gz");

        let zst = zstd::stream::encode_all(&b"zst"[..], 0).unwrap();
        std::fs::write(f.helpers.join("a.ko.zst"), zst).unwrap();
        assert_eq!(read_kernel_module(&plain).unwrap().unwrap(), b"zst");
    }
}
