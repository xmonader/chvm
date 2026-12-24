use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use nix::unistd::Pid;
use serde_json::{json, Value};
use tokio::process::{Child, Command};
use tracing::{debug, info, warn};

use crate::error::{ChvmError, Result};
use crate::hypervisor::api;
use crate::network::HeldPorts;
use crate::utils::{process_matches, processes_where};
use crate::vm::state::{RootfsType, VmConfig};

const API_SOCKET: &str = "api.sock";
/// How long a VMM whose API has failed gets to exit by itself.
const EXIT_GRACE: Duration = Duration::from_secs(1);
/// cloud-hypervisor's own log.
pub const VMM_LOG: &str = "cloud-hypervisor.log";
/// What cloud-hypervisor printed, e.g. why it rejected its arguments.
pub const STDERR_LOG: &str = "cloud-hypervisor.stderr.log";

/// The command line of cloud-hypervisor.
///
/// Every user of the host can read it, so it must not say anything about the
/// VM. The VM is described through the API instead, see [`vm_config`].
pub fn build_args(vm_dir: &Path) -> Vec<String> {
    let path = |name| vm_dir.join(name).to_string_lossy().into_owned();
    vec![
        "--api-socket".into(),
        path(API_SOCKET),
        "--log-file".into(),
        path(VMM_LOG),
    ]
}

/// Describe `config` as the `VmConfig` of the cloud-hypervisor API.
///
/// The kernel command line in it holds the command and the environment of the
/// VM, so this goes through the API socket, which only root can use.
pub fn vm_config(config: &VmConfig, vm_dir: &Path) -> Value {
    let console_path = vm_dir.join(BOOT_DIR).join("console.log");

    let mut payload = json!({
        "kernel": config.kernel.path,
        "cmdline": config.kernel.cmdline,
    });
    if let Some(ref initrd) = config.kernel.initrd_path {
        payload["initramfs"] = json!(initrd);
    }

    let mut vm = json!({
        "cpus": { "boot_vcpus": config.vcpu, "max_vcpus": config.vcpu },
        "memory": { "size": u64::from(config.memory_mb) << 20, "shared": true },
        "payload": payload,
        // Guest init stdio goes to console.log through the virtio console
        // (hvc0). The serial port is a PTY allocated by cloud-hypervisor:
        // kernel messages and panics land there even if guest init or the
        // vsock path is broken, and `chvm console` attaches to it as a rescue
        // shell.
        "console": { "mode": "File", "file": console_path },
        "serial": { "mode": "Pty" },
    });

    let mut fs = Vec::new();
    match config.rootfs.rootfs_type {
        RootfsType::VirtioFs => {
            fs.push(json!({ "tag": "rootfs", "socket": config.rootfs.source }));
        }
        RootfsType::VirtioBlock => {
            // image_type is explicit and mandatory: cloud-hypervisor v52+
            // auto-detects raw and disables sector-0 writes, breaking ext4
            // root filesystems; qcow2 overlays must be declared as well
            // (auto-detection is deprecated). Format comes from the storage
            // backend (raw is the default when absent).
            //
            // qcow2 overlays reference a backing file, and cloud-hypervisor
            // v54 only follows backing chains when `backing_files` is set
            // (the default is off, which rejects any qcow2 with a backing
            // file as MaxNestingDepthExceeded). Raw images have no chain.
            let qcow2 = config.rootfs.block_format.as_deref() == Some("qcow2");
            vm["disks"] = json!([{
                "path": config.rootfs.source,
                "image_type": if qcow2 { "Qcow2" } else { "Raw" },
                "backing_files": qcow2,
            }]);
        }
    }

    attach_data_disks(&mut vm, config);

    if let Some(ref tap) = config.network.tap_device {
        let mut net = json!({ "tap": tap });
        if let Some(ref mac) = config.network.mac_address {
            net["mac"] = json!(mac);
        }
        vm["net"] = json!([net]);
        // The second NIC of `mycelium-host`, which only ever comes with the
        // first one. With offloads, which the API leaves off: mycelium writes
        // merged packets to its TUN whose partial checksum is wrong. Neither
        // the host nor a guest that takes them as partial ever looks at it,
        // but a host that has to finish the checksum for the guest sends
        // nothing but corrupt segments.
        if let (Some(link), Some(nets)) =
            (&config.network.mycelium_host.link, vm["net"].as_array_mut())
        {
            nets.push(json!({
                "tap": link.tap_device,
                "mac": link.mac_address,
                "mtu": link.mtu,
                "offload_csum": true,
                "offload_tso": true,
            }));
        }
    }

    for mount in &config.mounts {
        if let Some(ref socket) = mount.socket {
            let tag = mount.tag.as_deref().unwrap_or(&mount.target);
            fs.push(json!({ "tag": tag, "socket": socket }));
        }
    }

    if !fs.is_empty() {
        vm["fs"] = Value::Array(fs);
    }

    if config.vsock_cid > 0 {
        vm["vsock"] = json!({
            "cid": config.vsock_cid,
            "socket": vm_dir.join("vsock.sock"),
        });
    }

    vm
}

/// Add the data disks after the root disk, if there is one. The guest tells
/// them apart by their serial numbers, not by their order.
fn attach_data_disks(vm: &mut Value, config: &VmConfig) {
    let disks = config.disks.iter().filter_map(|disk| {
        Some(json!({
            "path": disk.path.as_ref()?,
            "image_type": "Raw",
            "backing_files": false,
            "serial": disk.name,
            "readonly": disk.read_only,
        }))
    });
    for disk in disks {
        match vm.get_mut("disks").and_then(Value::as_array_mut) {
            Some(all) => all.push(disk),
            None => vm["disks"] = json!([disk]),
        }
    }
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
    config: Value,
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

    let args = build_args(vm_dir);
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
        config: vm_config(config, vm_dir),
    })
}

impl Vmm {
    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// Boot the VM and wait until it runs. On error the process has been killed
    /// and reaped.
    pub async fn wait_until_running(mut self, timeout: Duration) -> Result<()> {
        let problem = tokio::select! {
            exit = self.child.wait() => self.exit_problem(exit),
            started = start_vm(&self.api_socket, &self.config, timeout) => match started {
                Ok(()) => None,
                // The request may have failed because the process is ending,
                // which says more.
                Err(e) => match tokio::time::timeout(EXIT_GRACE, self.child.wait()).await {
                    Ok(exit) => self.exit_problem(exit),
                    Err(_) => Some(format!("cloud-hypervisor could not start the VM: {e}")),
                },
            },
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

    /// Why the process ending during the start is a failure, if it is one.
    fn exit_problem(&self, exit: std::io::Result<ExitStatus>) -> Option<String> {
        match exit {
            // A short workload can be done before we have looked.
            Ok(_) if self.ran_to_completion() => None,
            Ok(status) => Some(format!("cloud-hypervisor exited while starting ({status})")),
            Err(e) => Some(format!("cannot wait for cloud-hypervisor: {e}")),
        }
    }

    fn ran_to_completion(&self) -> bool {
        crate::console::exit_code::read(&self.console_log).is_some()
    }
}

/// Once the API of the VMM answers, create and boot the VM, and wait until it
/// reports it as running.
async fn start_vm(api_socket: &Path, config: &Value, timeout: Duration) -> Result<()> {
    const POLL: Duration = Duration::from_millis(10);
    let socket = api_socket.to_string_lossy();
    while api::ping(&socket).await.is_err() {
        tokio::time::sleep(POLL).await;
    }
    api::create_and_boot(&socket, config, timeout).await?;
    loop {
        if let Ok(info) = api::vm_info(&socket).await {
            if info["state"] == "Running" {
                return Ok(());
            }
        }
        tokio::time::sleep(POLL).await;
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
                lan: None,
                mycelium_host: Default::default(),
            },
            init: InitConfig {
                cmd: vec!["/bin/sh".into()],
                env: vec![],
                working_dir: Some("/".into()),
                user: None,
                stdio: StdioOptions::default(),
            },
            mounts,
            disks: vec![],
            log_path: None,
            vsock_cid: 3,
            state_dir: Some("/vm".into()),
        }
    }

    #[test]
    fn the_command_line_says_nothing_about_the_vm() {
        assert_eq!(
            build_args(Path::new("/vm")),
            [
                "--api-socket",
                "/vm/api.sock",
                "--log-file",
                "/vm/cloud-hypervisor.log"
            ]
        );
    }

    #[test]
    fn vm_config_lists_the_rootfs_and_the_served_mounts() {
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

        let vm = vm_config(&config, Path::new("/vm"));
        assert_eq!(
            vm["fs"],
            json!([
                { "tag": "rootfs", "socket": "/rootfs.sock" },
                { "tag": "mount0", "socket": "/mount.sock" },
            ])
        );
        assert!(vm.get("disks").is_none());
    }

    #[test]
    fn vm_config_says_what_format_a_disk_has() {
        let mut config = sample_vm_config(RootfsType::VirtioBlock, vec![]);
        let disk = |config: &VmConfig| vm_config(config, Path::new("/vm"))["disks"][0].clone();
        assert_eq!(
            disk(&config),
            json!({ "path": "/rootfs.sock", "image_type": "Raw", "backing_files": false })
        );
        // cloud-hypervisor v54 rejects qcow2 images with a backing file
        // unless backing_files is set (default is off).
        config.rootfs.block_format = Some("qcow2".into());
        assert_eq!(
            disk(&config),
            json!({ "path": "/rootfs.sock", "image_type": "Qcow2", "backing_files": true })
        );
    }

    #[test]
    fn vm_config_has_the_consoles_and_the_kernel_command_line() {
        let config = sample_vm_config(RootfsType::VirtioFs, vec![]);

        let vm = vm_config(&config, Path::new("/vm"));
        // A serial PTY for the rescue console, and a file for guest stdio.
        assert_eq!(vm["serial"], json!({ "mode": "Pty" }));
        assert_eq!(
            vm["console"],
            json!({ "mode": "File", "file": "/vm/boot/console.log" })
        );
        assert_eq!(vm["payload"]["cmdline"], "console=hvc0");
        assert_eq!(vm["memory"]["size"], 512 << 20);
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

    #[test]
    fn data_disks_follow_the_root_disk_with_their_serial_numbers() {
        let disk = |name: &str, read_only| crate::disk::DiskConfig {
            name: name.into(),
            target: format!("/{name}"),
            read_only,
            path: Some(format!("/disks/{name}.img")),
        };
        let data = |name: &str, read_only: bool| {
            json!({
                "path": format!("/disks/{name}.img"),
                "image_type": "Raw",
                "backing_files": false,
                "serial": name,
                "readonly": read_only,
            })
        };
        for rootfs_type in [RootfsType::VirtioBlock, RootfsType::VirtioFs] {
            let mut config = sample_vm_config(rootfs_type, vec![]);
            let without = vm_config(&config, Path::new("/vm"));
            config.disks = vec![disk("a", false), disk("b", true)];
            let mut with = vm_config(&config, Path::new("/vm"));

            let mut disks = match without.get("disks") {
                Some(root) => root.as_array().unwrap().clone(),
                None => Vec::new(),
            };
            assert_eq!(
                disks.len(),
                usize::from(rootfs_type == RootfsType::VirtioBlock)
            );
            disks.extend([data("a", false), data("b", true)]);
            assert_eq!(with["disks"], Value::Array(disks));
            // Nothing else is different.
            match without.get("disks") {
                Some(root) => with["disks"] = root.clone(),
                None => drop(with.as_object_mut().unwrap().remove("disks")),
            }
            assert_eq!(with, without);
        }
    }
}
