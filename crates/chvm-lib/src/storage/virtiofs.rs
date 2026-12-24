use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tracing::info;

use crate::storage::image::{
    create_empty_ext4_image, try_inject_binary, try_inject_guest_bootstrap,
};
use crate::storage::publish::{publish_new, staging_path};
use crate::storage::traits::*;

/// Virtio-FS storage backend using virtiofsd from its default locations.
pub struct VirtioFsStorage;

#[async_trait::async_trait]
impl StorageBackend for VirtioFsStorage {
    fn name(&self) -> &str {
        "virtiofs"
    }

    async fn prepare(&self, config: &PrepareConfig) -> anyhow::Result<StorageResult> {
        VirtioFsBackend::new(None).prepare(config).await
    }

    async fn cleanup(&self, vm_id: &str) -> anyhow::Result<()> {
        VirtioFsBackend::new(None).cleanup(vm_id).await
    }
}

/// Virtio-FS storage backend honouring the configured `virtiofsd_bin`.
pub struct VirtioFsBackend {
    virtiofsd_bin: Option<String>,
}

impl VirtioFsBackend {
    pub fn new(virtiofsd_bin: Option<String>) -> Self {
        Self { virtiofsd_bin }
    }
}

#[async_trait::async_trait]
impl StorageBackend for VirtioFsBackend {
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
            try_inject_guest_bootstrap(&merged_dir, config.inject_mycelium)?;
        } else if config.inject_mycelium {
            try_inject_binary(
                &merged_dir,
                "usr/bin/mycelium",
                "mycelium",
                &["/usr/local/bin/mycelium", "/usr/bin/mycelium"],
                Some(".chvm/bin/mycelium"),
            )?;
        }

        // Start virtiofsd
        let socket_path = storage_dir.join("virtiofsd.sock");
        let virtiofsd_bin = find_virtiofsd_path(self.virtiofsd_bin.as_deref())?;
        let pid =
            launch_virtiofsd(&virtiofsd_bin, &merged_dir, ROOTFS_OPTIONS, &socket_path).await?;

        mounts.keep();
        Ok(StorageResult {
            block_device: None,
            block_format: None,
            socket_path: Some(socket_path.to_string_lossy().to_string()),
            virtiofs_pid: Some(pid),
            overlay_dir: Some(overlay_dir.to_string_lossy().to_string()),
            overlay_backing_dir,
        })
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

/// A host directory shared with a guest by a running virtiofsd.
#[derive(Debug)]
pub struct PreparedVolume {
    /// Canonical host directory. This, never the socket, is what belongs in
    /// the VM's persisted mount configuration.
    pub source: PathBuf,
    /// vhost-user socket for the hypervisor; valid for this run only.
    pub socket_path: PathBuf,
    pub virtiofsd_pid: i32,
}

/// Share the host directory `source` with a guest, without any overlay: guest
/// writes land in `source`. With `read_only`, virtiofsd itself refuses writes,
/// whatever the guest does; if it cannot, this fails.
///
/// `virtiofsd.log` is written next to `socket_path`, whose parent directory is
/// created if needed.
pub async fn prepare_volume(
    source: &Path,
    read_only: bool,
    socket_path: &Path,
    virtiofsd_bin: Option<&str>,
) -> anyhow::Result<PreparedVolume> {
    let source = validate_volume_source(source)?;
    let virtiofsd_bin = find_virtiofsd_path(virtiofsd_bin)?;
    let options: &[&str] = if read_only {
        require_readonly_support(&virtiofsd_bin)?;
        &["--readonly"]
    } else {
        &[]
    };
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let virtiofsd_pid = launch_virtiofsd(&virtiofsd_bin, &source, options, socket_path).await?;
    Ok(PreparedVolume {
        source,
        socket_path: socket_path.to_path_buf(),
        virtiofsd_pid,
    })
}

/// Resolve a volume's host path to a canonical (hence absolute) directory.
/// Callable at create time so a bad `-v` fails before the VM exists.
pub fn validate_volume_source(source: &Path) -> anyhow::Result<PathBuf> {
    let resolved = std::fs::canonicalize(source)
        .map_err(|e| anyhow::anyhow!("volume source {}: {e}", source.display()))?;
    if !std::fs::metadata(&resolved)?.is_dir() {
        anyhow::bail!("volume source {} is not a directory", source.display());
    }
    Ok(resolved)
}

fn require_readonly_support(virtiofsd_bin: &str) -> anyhow::Result<()> {
    let output = Command::new(virtiofsd_bin)
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| anyhow::anyhow!("failed to run {virtiofsd_bin}: {e}"))?;
    if !help_lists_readonly(&String::from_utf8_lossy(&output.stdout)) {
        anyhow::bail!(
            "{virtiofsd_bin} has no --readonly option, so a read-only volume cannot be \
             enforced; install a newer virtiofsd or mount the volume without :ro"
        );
    }
    Ok(())
}

fn help_lists_readonly(help: &str) -> bool {
    help.split_whitespace().any(|word| word == "--readonly")
}

/// Guests see the file capabilities of the image's programs (such as `ping`)
/// only with extended attributes.
const ROOTFS_OPTIONS: &[&str] = &["--xattr"];

fn virtiofsd_args(shared_dir: &Path, options: &[&str], socket_path: &Path) -> Vec<OsString> {
    let option = |name: &str, path: &Path| {
        let mut arg = OsString::from(name);
        arg.push(path);
        arg
    };
    let mut args = vec![
        option("--socket-path=", socket_path),
        option("--shared-dir=", shared_dir),
        "--cache=auto".into(),
    ];
    args.extend(options.iter().map(OsString::from));
    args
}

/// Start virtiofsd and wait until its socket is ready, returning its PID.
///
/// It leads its own session, so terminal signals aimed at the CLI do not reach
/// it and `killpg(pid)` stops it with its sandbox child. Its stderr is appended
/// to `virtiofsd.log` (the socket path with a `.log` extension).
async fn launch_virtiofsd(
    virtiofsd_bin: &str,
    shared_dir: &Path,
    options: &[&str],
    socket_path: &Path,
) -> anyhow::Result<i32> {
    // SIGKILL leaves the socket behind, and a stale one looks ready.
    match std::fs::remove_file(socket_path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            anyhow::bail!("cannot remove stale socket {}: {e}", socket_path.display())
        }
        _ => {}
    }

    let log_path = socket_path.with_extension("log");
    let log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_start = log.metadata()?.len();

    let mut command = Command::new(virtiofsd_bin);
    command
        .args(virtiofsd_args(shared_dir, options, socket_path))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    // SAFETY: setsid(2) is async-signal-safe and touches no shared state.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid()?;
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to start {virtiofsd_bin}: {e}"))?;
    let pid = child.id() as i32;

    // Readiness is the socket file, never a connection: vhost-user accepts a
    // single session. virtiofsd binds it before entering its sandbox, which can
    // still fail, so it must also be alive one poll after the socket appeared.
    let mut socket_seen = false;
    for _ in 0..50 {
        if let Some(status) = child.try_wait()? {
            anyhow::bail!(
                "virtiofsd exited before it became ready ({status}): {}",
                log_since(&log_path, log_start)
            );
        }
        if socket_seen {
            info!(pid, socket = %socket_path.display(), "virtiofsd started");
            return Ok(pid);
        }
        socket_seen = socket_path.exists();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let _ = nix::sys::signal::killpg(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    );
    let _ = child.wait();
    anyhow::bail!(
        "virtiofsd socket {} did not become ready: {}",
        socket_path.display(),
        log_since(&log_path, log_start)
    )
}

/// The end of what was logged after byte `start`, for error messages.
fn log_since(log_path: &Path, start: u64) -> String {
    const MAX_TAIL: usize = 2048;
    let log = std::fs::read(log_path).unwrap_or_default();
    let new = log.get(start as usize..).unwrap_or_default();
    let tail = String::from_utf8_lossy(&new[new.len().saturating_sub(MAX_TAIL)..]);
    match tail.trim() {
        "" => format!("no output, see {}", log_path.display()),
        text => text.to_string(),
    }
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

    /// Write an executable stand-in for virtiofsd. `$sock` is its socket path.
    fn fake_virtiofsd(dir: &Path, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("fake-virtiofsd");
        let script = format!("#!/bin/sh\nsock=${{1#--socket-path=}}\n{body}\n");
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A concurrently forked test child may briefly hold the script open
        // for writing, which makes exec fail with ETXTBSY.
        for _ in 0..100 {
            match Command::new(&bin).arg("--help").output() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                _ => break,
            }
        }
        bin.to_string_lossy().into_owned()
    }

    fn kill_session(pid: i32) {
        nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn stale_socket_does_not_hide_a_dead_virtiofsd() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("virtiofsd.sock");
        std::fs::write(&socket, b"stale").unwrap();
        std::fs::write(dir.path().join("virtiofsd.log"), b"previous run\n").unwrap();
        let bin = fake_virtiofsd(dir.path(), "echo 'bad shared dir' >&2; exit 3");

        let err = launch_virtiofsd(&bin, dir.path(), &[], &socket)
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("bad shared dir"), "{err}");
        assert!(!err.contains("previous run"), "{err}");
        assert!(!socket.exists());
    }

    #[tokio::test]
    async fn virtiofsd_dying_right_after_binding_is_not_ready() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("virtiofsd.sock");
        let bin = fake_virtiofsd(
            dir.path(),
            r#"[ "$1" = --help ] && exit; : > "$sock"; echo 'sandbox failed' >&2; exit 1"#,
        );

        let err = launch_virtiofsd(&bin, dir.path(), &[], &socket)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("sandbox failed"), "{err}");
    }

    #[tokio::test]
    async fn virtiofsd_is_launched_in_its_own_session() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("virtiofsd.sock");
        let bin = fake_virtiofsd(
            dir.path(),
            r#"[ "$1" = --help ] && exit; : > "$sock"; sleep 60"#,
        );

        let pid = launch_virtiofsd(&bin, dir.path(), &[], &socket)
            .await
            .unwrap();
        let session = nix::unistd::getsid(Some(nix::unistd::Pid::from_raw(pid)));
        kill_session(pid);

        assert_eq!(session.unwrap().as_raw(), pid);
    }

    #[test]
    fn options_follow_the_common_arguments() {
        let args = |options| virtiofsd_args(Path::new("/srv"), options, Path::new("/s.sock"));
        let common = ["--socket-path=/s.sock", "--shared-dir=/srv", "--cache=auto"];
        assert_eq!(args(&[]), common);
        assert_eq!(args(ROOTFS_OPTIONS)[..3], common);
        assert_eq!(args(ROOTFS_OPTIONS)[3..], ["--xattr"]);
    }

    #[test]
    fn volume_source_must_be_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap().join("data");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"").unwrap();

        assert_eq!(validate_volume_source(&link).unwrap(), real);
        assert!(validate_volume_source(&file).is_err());
        assert!(validate_volume_source(&dir.path().join("missing")).is_err());
    }

    /// Prints its arguments to stderr (the log) and pretends to serve.
    const SERVE: &str = r#"echo "args: $*" >&2; : > "$sock"; sleep 60"#;

    #[tokio::test]
    async fn volume_shares_the_host_directory_itself() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().canonicalize().unwrap().join("data");
        std::fs::create_dir(&source).unwrap();
        let socket = dir.path().join("mount-0/storage/virtiofsd.sock");
        let bin = fake_virtiofsd(
            dir.path(),
            &format!(r#"[ "$1" = --help ] && {{ echo "  --readonly"; exit; }}; {SERVE}"#),
        );

        let volume = prepare_volume(&source, true, &socket, Some(&bin))
            .await
            .unwrap();
        kill_session(volume.virtiofsd_pid);

        assert_eq!(volume.source, source);
        assert_eq!(volume.socket_path, socket);
        let log = std::fs::read_to_string(socket.with_extension("log")).unwrap();
        assert!(log.contains(&format!("--shared-dir={} ", source.display())));
        assert!(log.contains("--readonly"));
    }

    #[tokio::test]
    async fn read_only_volume_is_refused_without_virtiofsd_support() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("virtiofsd.sock");
        let bin = fake_virtiofsd(
            dir.path(),
            &format!(r#"[ "$1" = --help ] && {{ echo "  --cache <CACHE>"; exit; }}; {SERVE}"#),
        );

        let err = prepare_volume(dir.path(), true, &socket, Some(&bin))
            .await
            .unwrap_err();

        assert!(err.to_string().contains("--readonly"), "{err}");
        assert!(!socket.exists(), "nothing may be shared read-write");
    }
}
