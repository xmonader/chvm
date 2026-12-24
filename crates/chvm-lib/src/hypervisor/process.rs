use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use nix::unistd::Pid;
use tokio::process::{Child, Command};
use tracing::{debug, info, warn};

use crate::error::{ChvmError, Result};
use crate::network::HeldPorts;
use crate::utils::{process_matches, processes_where};
use crate::vm::state::{RootfsType, VmConfig};

const API_SOCKET: &str = "api.sock";
/// cloud-hypervisor's own log.
pub const VMM_LOG: &str = "cloud-hypervisor.log";
/// What cloud-hypervisor printed, e.g. why it rejected its arguments.
pub const STDERR_LOG: &str = "cloud-hypervisor.stderr.log";

/// Push a `--flag value` pair onto the args list.
fn push_arg(args: &mut Vec<String>, flag: &str, value: impl Into<String>) {
    args.push(flag.into());
    args.push(value.into());
}

/// Build the cloud-hypervisor command line arguments from VmConfig.
pub fn build_args(config: &VmConfig, vm_dir: &Path) -> Vec<String> {
    let socket_path = vm_dir.join(API_SOCKET);
    let console_path = vm_dir.join(BOOT_DIR).join("console.log");
    let ch_log_path = vm_dir.join(VMM_LOG);

    let mut args = Vec::new();
    push_arg(&mut args, "--api-socket", socket_path.to_string_lossy());
    push_arg(&mut args, "--cpus", format!("boot={}", config.vcpu));
    push_arg(
        &mut args,
        "--memory",
        format!("size={}M,shared=on", config.memory_mb),
    );
    push_arg(&mut args, "--kernel", &config.kernel.path);
    push_arg(&mut args, "--cmdline", &config.kernel.cmdline);

    if let Some(ref initrd) = config.kernel.initrd_path {
        push_arg(&mut args, "--initramfs", initrd);
    }

    let mut fs_entries = Vec::new();
    match config.rootfs.rootfs_type {
        RootfsType::VirtioFs => {
            fs_entries.push(format!("tag=rootfs,socket={}", config.rootfs.source));
        }
        RootfsType::VirtioBlock => {
            // image_type is explicit and mandatory: cloud-hypervisor v52+
            // auto-detects raw and disables sector-0 writes, breaking ext4
            // root filesystems; qcow2 overlays must be declared as well
            // (auto-detection is deprecated). Format comes from the storage
            // backend (raw is the default when absent).
            //
            // qcow2 overlays reference a backing file, and cloud-hypervisor
            // v54 only follows backing chains when `backing_files=on` is
            // given (the default is off, which rejects any qcow2 with a
            // backing file as MaxNestingDepthExceeded). Raw images have no
            // chain, so the flag is only meaningful (and only added) for
            // qcow2.
            let format = config.rootfs.block_format.as_deref().unwrap_or("raw");
            let disk = if format == "qcow2" {
                format!(
                    "path={},image_type={format},backing_files=on",
                    config.rootfs.source
                )
            } else {
                format!("path={},image_type={format}", config.rootfs.source)
            };
            push_arg(&mut args, "--disk", disk);
        }
    }

    // Guest init stdio goes to console.log through the virtio console (hvc0).
    // The serial port is a PTY allocated by cloud-hypervisor: kernel messages
    // and panics land there even if guest init or the vsock path is broken,
    // and `chvm console` attaches to it as a rescue shell.
    push_arg(
        &mut args,
        "--console",
        format!("file={}", console_path.display()),
    );
    push_arg(&mut args, "--serial", "pty");

    if let Some(ref tap) = config.network.tap_device {
        let mut net_arg = format!("tap={tap}");
        if let Some(ref mac) = config.network.mac_address {
            net_arg.push_str(&format!(",mac={mac}"));
        }
        push_arg(&mut args, "--net", net_arg);
    }

    for mount in &config.mounts {
        if let Some(ref socket) = mount.socket {
            let tag = mount.tag.as_deref().unwrap_or(&mount.target);
            fs_entries.push(format!("tag={tag},socket={socket}"));
        }
    }

    if !fs_entries.is_empty() {
        args.push("--fs".into());
        args.extend(fs_entries);
    }

    if config.vsock_cid > 0 {
        let vsock_sock = vm_dir.join("vsock.sock");
        push_arg(
            &mut args,
            "--vsock",
            format!("cid={},socket={}", config.vsock_cid, vsock_sock.display()),
        );
    }

    push_arg(&mut args, "--log-file", ch_log_path.to_string_lossy());

    args
}

/// Directory with files the VMM may open only while it starts.
///
/// When a guest resets itself, as a panicking kernel does with `panic=1`,
/// cloud-hypervisor boots the VM again in the same process and has no option
/// not to. It re-creates its console file first, so once this directory is
/// gone the reboot fails and ends the VMM, which is what chvm wants: no VM runs
/// its workload twice, and the console log of the crash is not overwritten.
const BOOT_DIR: &str = "boot";

/// Guest output of the current run. The previous one has `.1` appended.
fn console_log_path(config: &VmConfig, vm_dir: &Path) -> PathBuf {
    match config.log_path.as_deref() {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => vm_dir.join("console.log"),
    }
}

/// A launched cloud-hypervisor whose VM may not be running yet.
pub struct Vmm {
    child: Child,
    pid: i32,
    api_socket: PathBuf,
    vm_dir: PathBuf,
    console_log: PathBuf,
}

/// Launch cloud-hypervisor in a session of its own, so that neither Ctrl-C nor
/// a closing terminal reaches it. It keeps `ports` until it exits.
pub fn spawn(config: &VmConfig, vm_dir: &Path, ch_bin: &str, ports: HeldPorts) -> Result<Vmm> {
    let console_log = console_log_path(config, vm_dir);
    let stderr_log = vm_dir.join(STDERR_LOG);
    for log in [&console_log, &vm_dir.join(VMM_LOG), &stderr_log] {
        rotate(log)?;
    }
    // Exists from the start, so that it can be followed.
    std::fs::File::create(&console_log)?;
    let boot_dir = vm_dir.join(BOOT_DIR);
    let _ = std::fs::remove_dir_all(&boot_dir);
    std::fs::create_dir(&boot_dir)?;
    std::os::unix::fs::symlink(
        std::path::absolute(&console_log)?,
        boot_dir.join("console.log"),
    )?;

    let args = build_args(config, vm_dir);
    debug!(bin = %ch_bin, args = ?args, "Launching cloud-hypervisor");
    let output = std::fs::File::create(&stderr_log)?;
    let mut command = Command::new(ch_bin);
    command
        .args(&args)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(output)
        .kill_on_drop(false);
    // SAFETY: setsid(2), umask(2) and fcntl(2) are async-signal-safe and touch
    // no shared state.
    unsafe {
        command.pre_exec(move || {
            // Only here, so that no other child of ours inherits them.
            for port in &ports.0 {
                fcntl(port.as_raw_fd(), FcntlArg::F_SETFD(FdFlag::empty()))?;
            }
            nix::unistd::setsid()?;
            // Whoever can connect to its sockets controls the VM.
            nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
            Ok(())
        });
    }
    let child = command
        .spawn()
        .map_err(|e| ChvmError::ProcessError(format!("failed to start {ch_bin}: {e}")))?;
    let pid = child
        .id()
        .ok_or_else(|| ChvmError::ProcessError("cloud-hypervisor has no PID".into()))?;

    Ok(Vmm {
        child,
        pid: pid as i32,
        api_socket: vm_dir.join(API_SOCKET),
        vm_dir: vm_dir.to_path_buf(),
        console_log,
    })
}

impl Vmm {
    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// Wait until the VM runs. On error the process has been killed and reaped.
    pub async fn wait_until_running(mut self, timeout: Duration) -> Result<()> {
        let problem = tokio::select! {
            exit = self.child.wait() => match exit {
                // A short workload can be done before we have looked.
                Ok(_) if self.ran_to_completion() => None,
                Ok(status) => Some(format!("cloud-hypervisor exited while starting ({status})")),
                Err(e) => Some(format!("cannot wait for cloud-hypervisor: {e}")),
            },
            () = vm_running(&self.api_socket) => None,
            () = tokio::time::sleep(timeout) => {
                Some(format!("the VM was not running after {} seconds", timeout.as_secs()))
            }
        };
        if let Some(problem) = problem {
            self.kill().await;
            let logs = [STDERR_LOG, VMM_LOG].map(|name| log_tail(&self.vm_dir.join(name)));
            return Err(ChvmError::ProcessError(problem + &logs.concat()));
        }

        if let Err(e) = std::fs::remove_dir_all(self.vm_dir.join(BOOT_DIR)) {
            warn!(error = %e, "The VM will reboot instead of stopping if its kernel panics");
        }
        info!(pid = self.pid, "Cloud Hypervisor started");
        // Reap it when it exits.
        tokio::spawn(async move { self.child.wait().await });
        Ok(())
    }

    pub async fn kill(&mut self) {
        if let Err(e) = self.child.kill().await {
            warn!(pid = self.pid, error = %e, "Failed to kill cloud-hypervisor");
        }
    }

    fn ran_to_completion(&self) -> bool {
        crate::console::exit_code::read(&self.console_log).is_some()
    }
}

/// Completes once the VMM reports its VM as running.
async fn vm_running(api_socket: &Path) {
    let socket = api_socket.to_string_lossy();
    loop {
        if let Ok(info) = crate::hypervisor::api::vm_info(&socket).await {
            if info["state"] == "Running" {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn rotate(log: &Path) -> std::io::Result<()> {
    let mut previous = log.as_os_str().to_owned();
    previous.push(".1");
    match std::fs::rename(log, previous) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The end of a log for an error message; empty if there is nothing in it.
pub fn log_tail(log: &Path) -> String {
    const MAX_TAIL: usize = 2048;
    let data = std::fs::read(log).unwrap_or_default();
    let tail = String::from_utf8_lossy(&data[data.len().saturating_sub(MAX_TAIL)..]);
    match tail.trim() {
        "" => String::new(),
        tail => format!("\n--- {}\n{tail}", log.display()),
    }
}

fn has_api_socket(args: &[&[u8]], api_socket: &str) -> bool {
    args.windows(2)
        .any(|pair| pair[0] == b"--api-socket" && pair[1] == api_socket.as_bytes())
}

/// Whether `pid` is the VMM serving `api_socket`, which is unique to a VM. The
/// PID alone proves nothing, it may have been reused; and the binary can have
/// any name.
pub fn is_vmm(pid: i32, api_socket: &str) -> bool {
    process_matches(pid, |args| has_api_socket(args, api_socket))
}

/// All VMMs serving `api_socket`, recorded anywhere or not.
pub fn find_vmms(api_socket: &str) -> Vec<Pid> {
    processes_where(|args| has_api_socket(args, api_socket))
}

/// The cloud-hypervisor to launch: `CHVM_CH_BIN`, then the configured one, then
/// one installed on the host.
pub fn resolve_ch_binary(configured: Option<&str>) -> Result<String> {
    if let Some(bin) = env_ch_binary() {
        return Ok(bin);
    }
    if let Some(bin) = configured {
        if !Path::new(bin).exists() {
            return Err(ChvmError::HypervisorNotFound(format!(
                "cloud_hypervisor_bin {bin} does not exist"
            )));
        }
        return Ok(bin.to_string());
    }
    find_ch_binary().ok_or_else(|| {
        ChvmError::HypervisorNotFound("install it or set the CHVM_CH_BIN env var".into())
    })
}

fn env_ch_binary() -> Option<String> {
    std::env::var("CHVM_CH_BIN")
        .ok()
        .filter(|bin| Path::new(bin).exists())
}

/// Find an installed Cloud Hypervisor binary.
pub fn find_ch_binary() -> Option<String> {
    env_ch_binary().or_else(|| {
        crate::utils::find_command(
            "cloud-hypervisor",
            &[
                "/usr/local/bin/cloud-hypervisor",
                "/usr/bin/cloud-hypervisor",
            ],
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::state::{
        InitConfig, KernelConfig, MountConfig, NetworkConfig, RootfsConfig, StdioOptions,
    };

    fn sample_vm_config(rootfs_type: RootfsType, mounts: Vec<MountConfig>) -> VmConfig {
        VmConfig {
            id: "vm1".into(),
            name: "vm1".into(),
            vcpu: 1,
            memory_mb: 512,
            kernel: KernelConfig {
                path: "/kernel".into(),
                cmdline: "console=hvc0".into(),
                initrd_path: None,
            },
            rootfs: RootfsConfig {
                source: "/rootfs.sock".into(),
                rootfs_type,
                read_only: false,
                block_disk_size_bytes: None,
                writable_quota_bytes: None,
                block_format: None,
            },
            network: NetworkConfig {
                mode: crate::vm::state::NetworkMode::None,
                tap_device: None,
                mac_address: None,
                ip_address: None,
                gateway: None,
                port_forwards: vec![],
                mycelium_peers: vec![],
                mycelium_key: None,
            },
            init: InitConfig {
                cmd: vec!["/bin/sh".into()],
                env: vec![],
                working_dir: Some("/".into()),
                user: None,
                stdio: StdioOptions::default(),
            },
            mounts,
            log_path: None,
            vsock_cid: 3,
            state_dir: Some("/vm".into()),
        }
    }

    #[test]
    fn build_args_uses_single_fs_flag_for_rootfs_and_mounts() {
        let config = sample_vm_config(
            RootfsType::VirtioFs,
            vec![
                MountConfig {
                    source: "/data".into(),
                    target: "/mnt/data".into(),
                    mount_type: None,
                    read_only: false,
                    tag: Some("mount0".into()),
                    socket: Some("/mount.sock".into()),
                },
                // Not being served
                "/data:/mnt/other".parse().unwrap(),
            ],
        );

        let args = build_args(&config, Path::new("/vm"));
        let fs_positions: Vec<_> = args
            .iter()
            .enumerate()
            .filter_map(|(idx, arg)| (arg == "--fs").then_some(idx))
            .collect();

        assert_eq!(fs_positions.len(), 1);
        let fs_index = fs_positions[0];
        assert_eq!(args[fs_index + 1], "tag=rootfs,socket=/rootfs.sock");
        assert_eq!(args[fs_index + 2], "tag=mount0,socket=/mount.sock");
        assert!(args[fs_index + 3].starts_with("--"));
    }

    #[test]
    fn build_args_marks_block_rootfs_as_raw_image() {
        let config = sample_vm_config(RootfsType::VirtioBlock, vec![]);

        let args = build_args(&config, Path::new("/vm"));
        let disk_positions: Vec<_> = args
            .iter()
            .enumerate()
            .filter_map(|(idx, arg)| (arg == "--disk").then_some(idx))
            .collect();

        assert_eq!(disk_positions.len(), 1);
        assert_eq!(
            args[disk_positions[0] + 1],
            "path=/rootfs.sock,image_type=raw"
        );
    }

    #[test]
    fn build_args_enables_backing_files_for_qcow2_overlays() {
        // cloud-hypervisor v54 rejects qcow2 images with a backing file
        // unless backing_files=on is passed (default is off).
        let mut config = sample_vm_config(RootfsType::VirtioBlock, vec![]);
        config.rootfs.block_format = Some("qcow2".into());

        let args = build_args(&config, Path::new("/vm"));
        let disk_positions: Vec<_> = args
            .iter()
            .enumerate()
            .filter_map(|(idx, arg)| (arg == "--disk").then_some(idx))
            .collect();

        assert_eq!(disk_positions.len(), 1);
        assert_eq!(
            args[disk_positions[0] + 1],
            "path=/rootfs.sock,image_type=qcow2,backing_files=on"
        );
    }

    #[test]
    fn build_args_uses_serial_pty_for_rescue_console() {
        let config = sample_vm_config(RootfsType::VirtioFs, vec![]);

        let args = build_args(&config, Path::new("/vm"));
        let serial_positions: Vec<_> = args
            .iter()
            .enumerate()
            .filter_map(|(idx, arg)| (arg == "--serial").then_some(idx))
            .collect();

        assert_eq!(serial_positions.len(), 1);
        assert_eq!(args[serial_positions[0] + 1], "pty");
    }

    #[test]
    fn build_args_keeps_console_log_for_guest_stdio() {
        let config = sample_vm_config(RootfsType::VirtioFs, vec![]);

        let args = build_args(&config, Path::new("/vm"));
        let console_positions: Vec<_> = args
            .iter()
            .enumerate()
            .filter_map(|(idx, arg)| (arg == "--console").then_some(idx))
            .collect();

        assert_eq!(console_positions.len(), 1);
        assert_eq!(args[console_positions[0] + 1], "file=/vm/boot/console.log");
    }

    /// Serve the hypervisor API at `socket`, answering everything with `body`.
    fn serve_api(socket: &Path, body: &'static str) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        })
    }

    struct Fixture {
        dir: tempfile::TempDir,
        config: VmConfig,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut config = sample_vm_config(RootfsType::VirtioFs, vec![]);
            config.state_dir = Some(dir.path().to_string_lossy().into());
            Self { dir, config }
        }

        fn spawn(&self, script: &str) -> Vmm {
            let bin = crate::utils::test_script(&self.dir.path().join("my-vmm"), script);
            spawn(&self.config, self.dir.path(), &bin, HeldPorts::default()).unwrap()
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }
    }

    const STAY: &str = "while :; do sleep 0.1; done";

    #[tokio::test]
    async fn an_exiting_vmm_is_reported_at_once_with_its_output() {
        let vm = Fixture::new();
        let vmm = vm.spawn("echo 'no such kernel' >&2; exit 3");
        let start = std::time::Instant::now();
        let error = vmm.wait_until_running(Duration::from_secs(30)).await;
        let error = error.unwrap_err().to_string();
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(error.contains("exit status: 3"), "{error}");
        assert!(error.contains("no such kernel"), "{error}");
    }

    #[tokio::test]
    async fn a_vmm_that_does_not_get_there_is_killed() {
        let vm = Fixture::new();
        // The socket is up, but the VM never runs.
        let api = serve_api(&vm.path("api.sock"), r#"{"state":"Created"}"#);
        let vmm = vm.spawn(STAY);
        let pid = vmm.pid();
        let error = vmm.wait_until_running(Duration::from_secs(1)).await;
        assert!(error.unwrap_err().to_string().contains("not running after"));
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        api.abort();
    }

    #[tokio::test]
    async fn a_running_vm_has_its_own_session_and_cannot_reboot() {
        let vm = Fixture::new();
        let api = serve_api(&vm.path("api.sock"), r#"{"state":"Running"}"#);
        std::fs::write(vm.path("console.log"), b"previous run").unwrap();
        let vmm = vm.spawn(STAY);
        let pid = Pid::from_raw(vmm.pid());
        assert!(vm.path("boot/console.log").exists());
        vmm.wait_until_running(Duration::from_secs(30))
            .await
            .unwrap();

        let session = nix::unistd::getsid(Some(pid));
        let socket = vm.path("api.sock").to_string_lossy().into_owned();
        let found = (is_vmm(pid.as_raw(), &socket), find_vmms(&socket));
        let prefix = &socket[..socket.len() - 1];
        let found_by_prefix = is_vmm(pid.as_raw(), prefix);
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).unwrap();
        api.abort();

        assert_eq!(session, Ok(pid));
        assert_eq!(found, (true, vec![pid]));
        assert!(!found_by_prefix);
        assert!(!vm.path("boot").exists());
        assert_eq!(std::fs::read(vm.path("console.log")).unwrap(), b"");
        assert_eq!(
            std::fs::read(vm.path("console.log.1")).unwrap(),
            b"previous run"
        );
    }

    #[tokio::test]
    async fn a_workload_that_is_already_done_counts_as_started() {
        let vm = Fixture::new();
        let boot_console = vm.path("boot/console.log");
        let vmm = vm.spawn(&format!(
            "printf 'CHVM_EXIT_KEY=%s\\nCHVM_EXIT_CODE=%s:0\\n' 0123456789abcdef 0123456789abcdef > '{}'",
            boot_console.display()
        ));
        vmm.wait_until_running(Duration::from_secs(30))
            .await
            .unwrap();
    }

    #[test]
    fn a_configured_binary_must_exist() {
        if std::env::var_os("CHVM_CH_BIN").is_some() {
            return;
        }
        assert_eq!(resolve_ch_binary(Some("/bin/sh")).unwrap(), "/bin/sh");
        assert!(resolve_ch_binary(Some("/nonexistent/ch")).is_err());
    }
}
