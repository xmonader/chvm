use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Context;
use sha2::{Digest, Sha256};
use tracing::{debug, error, info, warn};

use crate::oci::root_dir::RootDir;
use crate::paths::Paths;
use crate::permissions::{invoker_uid, is_root};
use crate::utils::find_command;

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

/// ext4 allocates file content in blocks of this size.
const BLOCK_SIZE: u64 = 4096;
/// Size of an ext4 inode on disk.
const INODE_SIZE: u64 = 256;
/// Free inodes to leave on top of the ones the rootfs needs.
const SPARE_INODES: u64 = 16 * 1024;

/// A mounted image under construction. Unmounts and removes the mount point
/// on drop; call [`MountedImage::unmount`] to learn whether that worked.
struct MountedImage {
    mount_point: PathBuf,
    mounted: bool,
}

impl MountedImage {
    fn mount(image_path: &Path) -> anyhow::Result<Self> {
        // Keep the full image name, which is unique per process: concurrent
        // builds must not mount on top of each other.
        let mut mount_point = image_path.as_os_str().to_os_string();
        mount_point.push(".mnt");
        let mount_point = PathBuf::from(mount_point);
        std::fs::create_dir_all(&mount_point)?;
        let mut image = Self {
            mount_point,
            mounted: false,
        };

        let output = Command::new("mount")
            .args(["-o", "loop"])
            .arg(image_path)
            .arg(&image.mount_point)
            .output()
            .context("failed to run mount")?;
        if !output.status.success() {
            anyhow::bail!(
                "mount failed (try running with sudo/doas): {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        image.mounted = true;
        Ok(image)
    }

    fn unmount(mut self) -> anyhow::Result<()> {
        self.release()
    }

    fn release(&mut self) -> anyhow::Result<()> {
        if self.mounted {
            umount(&self.mount_point)?;
            self.mounted = false;
        }
        remove_mount_point(&self.mount_point)
    }
}

impl Drop for MountedImage {
    fn drop(&mut self) {
        if self.mount_point.exists() {
            if let Err(e) = self.release() {
                warn!(error = %format!("{e:#}"), "Failed to clean up image mount");
            }
        }
    }
}

fn umount(mount_point: &Path) -> anyhow::Result<()> {
    let output = Command::new("umount")
        .arg(mount_point)
        .output()
        .context("failed to run umount")?;
    anyhow::ensure!(
        output.status.success(),
        "umount {} failed: {}",
        mount_point.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Remove an unmounted mount point. Never recursive: if the image is somehow
/// still mounted, a recursive delete would empty it.
fn remove_mount_point(mount_point: &Path) -> anyhow::Result<()> {
    std::fs::remove_dir(mount_point)
        .with_context(|| format!("failed to remove mount point {}", mount_point.display()))
}

pub(crate) fn create_empty_ext4_image(
    image_path: &Path,
    size: u64,
    label: &str,
) -> anyhow::Result<()> {
    format_ext4_image(image_path, size, label, None)
}

/// Create a sparse file and format it. `inodes` overrides the inode count
/// mkfs.ext4 derives from the size. No file is left behind on failure.
fn format_ext4_image(
    image_path: &Path,
    size: u64,
    label: &str,
    inodes: Option<u64>,
) -> anyhow::Result<()> {
    let mkfs = find_command("mkfs.ext4", &["/usr/sbin/mkfs.ext4", "/sbin/mkfs.ext4"])
        .ok_or_else(|| anyhow::anyhow!("mkfs.ext4 not found, install e2fsprogs"))?;

    let result = (|| {
        File::create(image_path)?.set_len(size)?;

        let mut cmd = Command::new(mkfs);
        cmd.args(["-F", "-L", label]);
        if let Some(inodes) = inodes {
            cmd.args(["-I", &INODE_SIZE.to_string(), "-N", &inodes.to_string()]);
        }
        let output = cmd
            .arg(image_path)
            .output()
            .context("failed to run mkfs.ext4")?;
        anyhow::ensure!(
            output.status.success(),
            "mkfs.ext4 failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(image_path);
    }
    result
}

/// What a directory tree occupies once copied to ext4.
#[derive(Debug, Default, PartialEq)]
struct TreeUsage {
    /// Content size with every inode rounded up to whole blocks.
    bytes: u64,
    inodes: u64,
}

impl TreeUsage {
    fn required_inodes(&self) -> u64 {
        self.inodes + self.inodes / 4 + SPARE_INODES
    }

    fn required_image_size(&self) -> u64 {
        let inodes = self.required_inodes();
        let content = (self.bytes as f64 * IMAGE_SIZE_OVERHEAD) as u64 + inodes * INODE_SIZE;
        // ext4 cannot hold more inodes than blocks.
        let for_inodes = inodes * BLOCK_SIZE + inodes * BLOCK_SIZE / 8;
        content.max(for_inodes).max(MIN_IMAGE_SIZE)
    }
}

/// Inode count for an image: what the tree needs, or the usual ext4 density
/// (one inode per 16 KiB) when the image is larger than that.
fn inode_count(usage: &TreeUsage, image_size: u64) -> u64 {
    usage.required_inodes().max(image_size / (16 * 1024))
}

fn resolve_ext4_image_size(usage: &TreeUsage, requested_size: Option<u64>) -> anyhow::Result<u64> {
    let required_size = usage.required_image_size();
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

/// Create an ext4 block image from a rootfs directory. Neither the image nor
/// its mount point is left behind on failure.
pub fn create_ext4_image(
    image_path: &Path,
    rootfs_path: &Path,
    inject_mycelium: bool,
    requested_size: Option<u64>,
) -> anyhow::Result<()> {
    let usage = tree_usage(rootfs_path)
        .with_context(|| format!("failed to measure rootfs {}", rootfs_path.display()))?;
    let size = resolve_ext4_image_size(&usage, requested_size)?;

    info!(image = %image_path.display(), size = size, inodes = usage.inodes, "Creating ext4 block image");

    format_ext4_image(image_path, size, "rootfs", Some(inode_count(&usage, size)))?;

    if let Err(e) = fill_image(image_path, rootfs_path, inject_mycelium) {
        let _ = std::fs::remove_file(image_path);
        return Err(e);
    }

    info!(image = %image_path.display(), "Block image created");
    Ok(())
}

fn fill_image(image_path: &Path, rootfs_path: &Path, inject_mycelium: bool) -> anyhow::Result<()> {
    let image = MountedImage::mount(image_path)?;

    // Copy rootfs contents (cp -a preserves permissions/symlinks/devices)
    let output = Command::new("cp")
        .arg("-a")
        .arg(format!("{}/.", rootfs_path.display()))
        .arg(format!("{}/", image.mount_point.display()))
        .output()
        .context("failed to run cp")?;
    if !output.status.success() {
        anyhow::bail!("cp failed: {}", String::from_utf8_lossy(&output.stderr));
    }

    try_inject_guest_bootstrap(&image.mount_point, inject_mycelium)?;

    // An image that did not unmount cleanly must not be used as a base.
    image.unmount()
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

/// Identifies the content that [`try_inject_guest_bootstrap`] would inject now,
/// for caching its result. Fails if a mandatory binary is missing.
pub(crate) fn guest_bootstrap_key(inject_mycelium: bool) -> anyhow::Result<String> {
    let mut helpers = vec![Some(find_helper(&CHVM_INIT, &[])?)];
    helpers.push(match inject_mycelium {
        true => Some(find_helper(&MYCELIUM, &[])?),
        false => None,
    });
    helpers.push(find_helper(&BUSYBOX, &[]).ok());
    bootstrap_key_of(&helpers, host_modules_dir().as_deref())
}

fn bootstrap_key_of(
    helpers: &[Option<Helper>],
    modules_dir: Option<&Path>,
) -> anyhow::Result<String> {
    let mut parts = Vec::new();
    for helper in helpers {
        parts.push(match helper {
            Some(helper) => {
                let mut hasher = Sha256::new();
                std::io::copy(&mut &helper.file, &mut hasher)
                    .with_context(|| format!("cannot read {}", helper.path.display()))?;
                hasher.finalize().to_vec()
            }
            None => Vec::new(),
        });
    }
    for module in KERNEL_MODULES {
        // An unreadable module is not injected.
        let content = modules_dir.and_then(|dir| read_kernel_module(&dir.join(module)).ok()?);
        parts.push(content.map_or(Vec::new(), |c| Sha256::digest(c).to_vec()));
    }
    let mut key = Sha256::new();
    for part in parts {
        key.update([part.len() as u8]);
        key.update(part);
    }
    let key = key.finalize();
    Ok(key[..8].iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Inject one helper binary into a rootfs tree at `dest_rel`.
///
/// `search_paths` are locations to try after the standard ones. Relative ones
/// are ignored: they would let the current directory choose what runs in the
/// guest.
pub(crate) fn try_inject_binary(
    mount_point: &Path,
    dest_rel: &str,
    name: &str,
    search_paths: &[&str],
) -> anyhow::Result<()> {
    let extra: Vec<PathBuf> = search_paths
        .iter()
        .map(PathBuf::from)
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

/// The chvm-init that guests would get now, for checking the installation. A
/// normal user learns what root would accept when they run chvm with sudo.
pub fn find_chvm_init() -> anyhow::Result<PathBuf> {
    let trust = match is_root() {
        true => Trust::of_this_process(),
        false => Trust::Root {
            invoker: Some(nix::unistd::getuid().as_raw()),
        },
    };
    Ok(find_helper_trusting(&CHVM_INIT, &[], trust)?.path)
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
    find_helper_trusting(spec, extra, Trust::of_this_process())
}

fn find_helper_trusting(
    spec: &HelperSpec,
    extra: &[PathBuf],
    trust: Trust,
) -> anyhow::Result<Helper> {
    if let Some((var, path)) = spec
        .env
        .and_then(|var| std::env::var_os(var).map(|path| (var, PathBuf::from(path))))
    {
        anyhow::ensure!(path.is_absolute(), "{var} must be an absolute path");
        return open_helper(&path, trust.owners(true).as_deref())
            .with_context(|| format!("cannot use {} from {var}", spec.name));
    }

    let exe = std::env::current_exe().ok();
    let mut candidates = helper_candidates(spec, exe.as_deref(), &Paths::resolve().base);
    candidates.extend(extra.iter().cloned().map(Candidate::system));
    find_helper_in(spec.name, &candidates, trust)
}

/// Fixed locations of a helper, most specific first. Never the current
/// directory: chvm runs as root from wherever the user happens to be.
fn helper_candidates(spec: &HelperSpec, exe: Option<&Path>, data_dir: &Path) -> Vec<Candidate> {
    let mut own_builds: Vec<PathBuf> = Vec::new();
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(exe_dir) = exe.and_then(Path::parent) {
        // Running from a cargo target dir: <target>/[<triple>/]<profile>/chvm.
        // Prefer the static guest build over the one for the host.
        if exe_dir.ends_with("release") || exe_dir.ends_with("debug") {
            for target in exe_dir.ancestors().skip(1).take(2) {
                for profile in ["release", "debug"] {
                    own_builds.push(target.join(GUEST_TARGET).join(profile));
                }
            }
            own_builds.push(exe_dir.to_path_buf());
        } else {
            dirs.push(exe_dir.to_path_buf());
        }
    }
    dirs.push(data_dir.join("bin"));
    dirs.extend(
        HELPER_DIRS
            .iter()
            .chain(spec.system_dirs)
            .map(PathBuf::from),
    );
    let in_dir = |dir: PathBuf| dir.join(spec.name);
    let own_builds = own_builds.into_iter().map(|dir| Candidate {
        path: in_dir(dir),
        own_build: true,
    });
    let mut candidates: Vec<Candidate> = Vec::new();
    for candidate in own_builds.chain(dirs.into_iter().map(in_dir).map(Candidate::system)) {
        // An installed chvm is itself in one of the usual directories.
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

fn find_helper_in(name: &str, candidates: &[Candidate], trust: Trust) -> anyhow::Result<Helper> {
    let mut refused = Vec::new();
    for Candidate { path, own_build } in candidates {
        match open_helper(path, trust.owners(*own_build).as_deref()) {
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
        let searched: Vec<_> = candidates
            .iter()
            .map(|c| c.path.display().to_string())
            .collect();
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

/// A place to look for a helper.
#[derive(Debug, PartialEq)]
struct Candidate {
    path: PathBuf,
    /// In the cargo target directory that the running chvm is in as well, so
    /// whoever could write the helper could also write chvm.
    own_build: bool,
}

impl Candidate {
    fn system(path: PathBuf) -> Self {
        Self {
            path,
            own_build: false,
        }
    }
}

/// Whose files may run in a guest.
#[derive(Debug, Clone, Copy)]
enum Trust {
    /// Without root, chvm has no more rights than whoever wrote the file.
    Anyone,
    /// Root's, and those of the user who called sudo or doas where that user
    /// chose the file: a cargo build, or a path given explicitly.
    Root { invoker: Option<u32> },
}

impl Trust {
    fn of_this_process() -> Self {
        match is_root() {
            true => Self::Root {
                invoker: invoker_uid(),
            },
            false => Self::Anyone,
        }
    }

    /// The accepted owners; `None` for any.
    fn owners(self, chosen_by_invoker: bool) -> Option<Vec<u32>> {
        match self {
            Self::Anyone => None,
            Self::Root { invoker } => {
                let invoker = invoker.filter(|_| chosen_by_invoker);
                Some(std::iter::once(0).chain(invoker).collect())
            }
        }
    }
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
            "{} is owned by uid {}, not by {}",
            path.display(),
            meta.uid(),
            if uids.len() > 1 {
                "root or the invoking user"
            } else {
                "root"
            }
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
    match host_modules_dir() {
        Some(dir) => inject_kernel_modules(root, &dir),
        None => {
            info!("Host kernel has no modules (built-in drivers?), skipping module injection");
            Ok(())
        }
    }
}

/// Modules of the running kernel. A custom kernel with CONFIG_MODULES=n has no
/// such directory, and needs no injection.
fn host_modules_dir() -> Option<PathBuf> {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
    let dir = Path::new("/lib/modules")
        .join(release.trim())
        .join("kernel");
    dir.exists().then_some(dir)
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

/// Measure a tree as `cp -a` will copy it: symlinks are entries of their own
/// and hard links to the same file count once.
fn tree_usage(root: &Path) -> std::io::Result<TreeUsage> {
    let mut usage = TreeUsage::default();
    let mut linked = HashSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            // Does not follow symlinks.
            let meta = entry.metadata()?;
            if meta.is_dir() {
                pending.push(entry.path());
            } else if meta.nlink() > 1 && !linked.insert((meta.dev(), meta.ino())) {
                continue;
            }
            usage.inodes += 1;
            // Count at least a block per inode for directories, long symlinks
            // and extended attributes.
            usage.bytes += meta.len().div_ceil(BLOCK_SIZE).max(1) * BLOCK_SIZE;
        }
    }
    Ok(usage)
}

/// Serializes the tests that change `CHVM_INIT_BIN`.
#[cfg(test)]
pub(super) static INIT_BIN_ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    fn the_bootstrap_key_follows_the_content() {
        let f = fixture();
        let module = f.host.join(KERNEL_MODULES[0]);
        std::fs::create_dir_all(module.parent().unwrap()).unwrap();
        let key = |init: &[u8], busybox: Option<&[u8]>, vsock: &[u8]| {
            let open = |name: &str, content: &[u8]| {
                let path = f.helpers.join(name);
                std::fs::write(&path, content).unwrap();
                open_helper(&path, None).unwrap()
            };
            std::fs::write(&module, vsock).unwrap();
            let helpers = [Some(open("i", init)), busybox.map(|b| open("b", b))];
            bootstrap_key_of(&helpers, Some(&f.host)).unwrap()
        };
        let original = key(b"1", Some(b"b"), b"m");
        assert_eq!(key(b"1", Some(b"b"), b"m"), original);
        assert_ne!(key(b"2", Some(b"b"), b"m"), original);
        assert_ne!(key(b"1", None, b"m"), original);
        assert_ne!(key(b"1", Some(b"b"), b"n"), original);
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
        let candidate = Candidate::system(f.helpers.join("chvm-init"));
        let err = find_helper_in("chvm-init", &[candidate], Trust::Anyone)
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
                assert!(found.iter().all(|c| c.path.is_absolute()), "{found:?}");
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
            let own = |path: PathBuf| Candidate {
                path,
                own_build: true,
            };
            assert!(found.contains(&own(
                "/src/target/x86_64-unknown-linux-musl/release/chvm-init".into()
            )));
            assert!(found.contains(&own(Path::new(exe).with_file_name("chvm-init"))));
            assert!(found.contains(&Candidate::system("/data/bin/chvm-init".into())));
        }
        let installed = helper_candidates(
            &CHVM_INIT,
            Some(Path::new("/home/u/.cargo/bin/chvm")),
            Path::new("/data"),
        );
        assert!(installed.iter().all(|c| !c.own_build));
        assert_eq!(installed[0].path, Path::new("/home/u/.cargo/bin/chvm-init"));

        let path = Path::new("/usr/local/bin/chvm-init");
        let exe = Path::new("/usr/local/bin/chvm");
        let found = helper_candidates(&CHVM_INIT, Some(exe), Path::new("/data"));
        assert_eq!(found.iter().filter(|c| c.path == path).count(), 1);
    }

    #[test]
    fn root_takes_files_of_the_invoking_user_only_where_they_chose_them() {
        let f = fixture();
        let me = nix::unistd::getuid().as_raw();
        let path = f.helpers.join("chvm-init");
        write_mode(&path, b"x", 0o755);
        let find = |own_build, invoker| {
            let path = path.clone();
            let candidate = Candidate { path, own_build };
            find_helper_in("chvm-init", &[candidate], Trust::Root { invoker })
        };
        assert!(find(true, Some(me)).is_ok());
        if me != 0 {
            assert!(find(false, Some(me)).is_err());
            assert!(find(true, None).is_err());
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
        let trust = Trust::Root { invoker: Some(me) };
        let [bad, good] = [bad, good].map(|path| Candidate {
            path,
            own_build: true,
        });
        let candidates = [bad, good];
        let found = find_helper_in("x", &candidates, trust).unwrap();
        assert_eq!(found.path, candidates[1].path);
        assert!(find_helper_in("x", &candidates[..1], trust).is_err());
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

    #[test]
    fn a_mount_point_that_still_has_content_is_never_emptied() {
        let f = fixture();
        std::fs::write(f.host.join("data"), b"image content").unwrap();
        assert!(remove_mount_point(&f.host).is_err());

        // Not a mount, so umount fails like it would for a busy one.
        let image = MountedImage {
            mount_point: f.host.clone(),
            mounted: true,
        };
        assert!(image.unmount().is_err());
        assert_eq!(
            std::fs::read(f.host.join("data")).unwrap(),
            b"image content"
        );
    }

    #[test]
    fn tree_usage_counts_inodes_and_rounds_to_blocks() {
        let f = fixture();
        std::fs::create_dir(f.rootfs.join("d")).unwrap();
        std::fs::write(f.rootfs.join("d/one"), b"1").unwrap();
        std::fs::write(f.rootfs.join("d/big"), vec![0; 4097]).unwrap();
        std::fs::hard_link(f.rootfs.join("d/big"), f.rootfs.join("link")).unwrap();
        symlink("/nonexistent", f.rootfs.join("sym")).unwrap();

        let dir_blocks = std::fs::metadata(f.rootfs.join("d"))
            .unwrap()
            .len()
            .div_ceil(BLOCK_SIZE)
            .max(1);
        assert_eq!(
            tree_usage(&f.rootfs).unwrap(),
            TreeUsage {
                bytes: (dir_blocks + 1 + 2 + 1) * BLOCK_SIZE,
                inodes: 4,
            }
        );
    }

    #[test]
    fn requested_size_must_fit_the_tree() {
        let usage = TreeUsage::default();
        assert_eq!(
            resolve_ext4_image_size(&usage, None).unwrap(),
            MIN_IMAGE_SIZE
        );
        assert!(resolve_ext4_image_size(&usage, Some(MIN_IMAGE_SIZE - 1)).is_err());
        assert_eq!(
            resolve_ext4_image_size(&usage, Some(MIN_IMAGE_SIZE * 2)).unwrap(),
            MIN_IMAGE_SIZE * 2
        );
    }

    /// Formats real (sparse) images; needs no root, only e2fsprogs.
    #[test]
    fn formatted_images_have_room_for_every_inode() {
        let (Some(_), Some(dumpe2fs)) = (
            find_command("mkfs.ext4", &["/usr/sbin/mkfs.ext4"]),
            find_command("dumpe2fs", &["/usr/sbin/dumpe2fs"]),
        ) else {
            return;
        };
        let f = fixture();
        let image = f.host.join("image");
        for inodes in [10, 100_000, 1_000_000] {
            // The worst case: nothing but tiny files.
            let usage = TreeUsage {
                bytes: inodes * BLOCK_SIZE,
                inodes,
            };
            let size = resolve_ext4_image_size(&usage, None).unwrap();
            format_ext4_image(&image, size, "rootfs", Some(inode_count(&usage, size))).unwrap();

            let output = Command::new(&dumpe2fs)
                .arg("-h")
                .arg(&image)
                .output()
                .unwrap();
            let header = String::from_utf8_lossy(&output.stdout).into_owned();
            let field = |name: &str| -> u64 {
                header
                    .lines()
                    .find_map(|l| l.strip_prefix(name))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap()
            };
            assert!(field("Free inodes:") > inodes);
            assert!(field("Free blocks:") * field("Block size:") > usage.bytes);
        }
    }

    #[test]
    fn a_failed_build_leaves_nothing_behind() {
        if crate::permissions::is_root() {
            return;
        }
        // Without root the loop mount fails after the image was formatted.
        let f = fixture();
        let image = f.host.join(".rootfs.ext4.img.tmp-1");
        assert!(create_ext4_image(&image, &f.rootfs, false, None).is_err());
        assert_eq!(std::fs::read_dir(&f.host).unwrap().count(), 0);
    }
}
