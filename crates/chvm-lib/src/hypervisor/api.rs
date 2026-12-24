use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::Request;
use hyper_util::rt::TokioIo;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::UnixStream;
use tracing::debug;

use crate::error::{ChvmError, Result};

/// Serial console configuration as reported by `vm.info` under `config.serial`
/// (cloud-hypervisor's `ConsoleConfig`).
///
/// With `--serial pty`, cloud-hypervisor allocates a PTY at VM start and
/// reports the slave path in `file` (mode `Pty`). The `path` field is also
/// accepted so the parser keeps working if a future CH version renames the
/// field.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct SerialConsoleInfo {
    /// PTY path for `mode: "Pty"`.
    #[serde(default)]
    pub file: Option<PathBuf>,
    /// Tolerated alias for `file`.
    #[serde(default)]
    pub path: Option<PathBuf>,
    /// Console output mode, e.g. "Pty", "Off", "File", "Tty".
    #[serde(default)]
    pub mode: Option<String>,
}

impl SerialConsoleInfo {
    /// The PTY path, if this serial console is a PTY and the VMM reported one.
    fn pty_path(&self) -> Option<PathBuf> {
        self.file.clone().or_else(|| self.path.clone())
    }
}

/// Subset of the `vm.info` `config` object we care about. Unknown fields
/// (cpus, memory, net, ...) are ignored.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct VmConfigInfo {
    #[serde(default)]
    pub serial: Option<SerialConsoleInfo>,
}

/// Typed `GET /vm.info` response (only the fields chvm uses).
#[derive(Debug, Clone, serde::Deserialize)]
pub struct VmInfo {
    #[serde(default)]
    pub config: Option<VmConfigInfo>,
}

impl VmInfo {
    /// Extract the serial PTY path for a VMM launched with `--serial pty`.
    ///
    /// Returns a clear error when the VM was not launched with a PTY serial
    /// console: the serial config is absent (cloud-hypervisor too old to
    /// report it, or not configured) or has no allocated PTY path yet.
    pub fn serial_pty_path(&self) -> Result<PathBuf> {
        let serial = self.config.as_ref().and_then(|c| c.serial.as_ref());
        let Some(serial) = serial else {
            return Err(ChvmError::ApiError(
                "VM has no serial console configured (cloud-hypervisor too \
                 old, or not launched with --serial pty)"
                    .into(),
            ));
        };
        serial.pty_path().ok_or_else(|| {
            let mode = serial.mode.as_deref().unwrap_or("unknown");
            ChvmError::ApiError(format!(
                "serial console has no PTY path (mode={mode}); is this VM \
                 running a cloud-hypervisor with --serial pty?"
            ))
        })
    }
}

/// For requests answered from memory.
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// For requests that first have to stop the VM or its devices.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// Make an HTTP request to the Cloud Hypervisor API via Unix socket. `timeout`
/// covers all of it: a stuck VMM still accepts connections.
async fn api_request(
    socket_path: &str,
    method: &str,
    path: &str,
    timeout: Duration,
) -> Result<Vec<u8>> {
    send(socket_path, method, path, Vec::new(), timeout).await
}

async fn send(
    socket_path: &str,
    method: &str,
    path: &str,
    body: Vec<u8>,
    timeout: Duration,
) -> Result<Vec<u8>> {
    tokio::time::timeout(timeout, exchange(socket_path, method, path, body))
        .await
        .map_err(|_| {
            ChvmError::ApiError(format!(
                "cloud-hypervisor did not answer {path} within {timeout:?}"
            ))
        })?
}

async fn exchange(socket_path: &str, method: &str, path: &str, body: Vec<u8>) -> Result<Vec<u8>> {
    let stream = UnixStream::connect(socket_path)
        .await
        .map_err(|e| ChvmError::ApiError(format!("failed to connect to API socket: {e}")))?;

    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| ChvmError::ApiError(format!("handshake failed: {e}")))?;

    tokio::spawn(async move {
        if let Err(e) = conn.await {
            debug!(error = %e, "API connection error");
        }
    });

    let req = Request::builder()
        .method(method)
        .uri(format!("http://localhost{path}"))
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(body)))
        .map_err(|e| ChvmError::ApiError(format!("failed to build request: {e}")))?;

    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| ChvmError::ApiError(format!("request failed: {e}")))?;

    let status = resp.status();
    let body = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| ChvmError::ApiError(format!("failed to read response: {e}")))?
        .to_bytes()
        .to_vec();

    if status.as_u16() >= 400 {
        let msg = error_message(&body);
        return Err(ChvmError::ApiError(format!("{status}: {msg}")));
    }

    Ok(body)
}

/// cloud-hypervisor answers with its chain of errors as a JSON array.
fn error_message(body: &[u8]) -> String {
    match serde_json::from_slice::<Vec<String>>(body) {
        Ok(chain) => chain.join(": "),
        Err(_) => String::from_utf8_lossy(body).into_owned(),
    }
}

/// Ping the VMM to check it's alive.
pub async fn ping(socket_path: &str) -> Result<()> {
    api_request(socket_path, "GET", "/api/v1/vmm.ping", QUERY_TIMEOUT).await?;
    Ok(())
}

/// Create the VM that `config`, a `VmConfig` of cloud-hypervisor, describes,
/// and boot it.
pub async fn create_and_boot(
    socket_path: &str,
    config: &serde_json::Value,
    timeout: Duration,
) -> Result<()> {
    let body = serde_json::to_vec(config)?;
    send(socket_path, "PUT", "/api/v1/vm.create", body, timeout).await?;
    send(socket_path, "PUT", "/api/v1/vm.boot", Vec::new(), timeout).await?;
    Ok(())
}

/// Get VM info.
pub async fn vm_info(socket_path: &str) -> Result<serde_json::Value> {
    let body = api_request(socket_path, "GET", "/api/v1/vm.info", QUERY_TIMEOUT).await?;
    let info: serde_json::Value = serde_json::from_slice(&body)?;
    Ok(info)
}

/// Get VM info as a typed response.
pub async fn vm_info_typed(socket_path: &str) -> Result<VmInfo> {
    let body = api_request(socket_path, "GET", "/api/v1/vm.info", QUERY_TIMEOUT).await?;
    let info: VmInfo = serde_json::from_slice(&body)?;
    Ok(info)
}

/// Query the running VMM for the PTY path of its serial console.
///
/// Works for any VMM launched with `--serial pty`; the PTY is allocated at
/// VM start and reported via `vm.info` (`config.serial.file`). Fails with a
/// clear error when the socket is unreachable (VM not running) or the VMM
/// has no PTY serial console.
pub async fn serial_pty_path(socket_path: &str) -> Result<PathBuf> {
    let info = vm_info_typed(socket_path).await?;
    info.serial_pty_path()
}

/// Get VM counters (network and block device statistics).
pub async fn vm_counters(socket_path: &str) -> Result<serde_json::Value> {
    let body = api_request(socket_path, "GET", "/api/v1/vm.counters", QUERY_TIMEOUT).await?;
    let counters: serde_json::Value = serde_json::from_slice(&body)?;
    Ok(counters)
}

/// Gracefully shutdown the VM (powers off the guest but leaves the VMM process
/// running so it can be rebooted). Use `vmm_shutdown` to also exit the process.
pub async fn shutdown(socket_path: &str) -> Result<()> {
    api_request(socket_path, "PUT", "/api/v1/vm.shutdown", SHUTDOWN_TIMEOUT).await?;
    Ok(())
}

/// Shut down the whole cloud-hypervisor VMM, terminating the process. This is
/// what `stop` wants: it powers off the guest and makes the process exit
/// promptly instead of lingering until SIGKILL.
pub async fn vmm_shutdown(socket_path: &str) -> Result<()> {
    api_request(socket_path, "PUT", "/api/v1/vmm.shutdown", SHUTDOWN_TIMEOUT).await?;
    Ok(())
}

/// Power button (ACPI).
pub async fn power_button(socket_path: &str) -> Result<()> {
    api_request(
        socket_path,
        "PUT",
        "/api/v1/vm.power-button",
        SHUTDOWN_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// Reboot the VM.
pub async fn reboot(socket_path: &str) -> Result<()> {
    api_request(socket_path, "PUT", "/api/v1/vm.reboot", SHUTDOWN_TIMEOUT).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sample `vm.info` payload shaped like cloud-hypervisor v54 responds
    /// for a VM launched with `--serial pty --console file=...`.
    const VM_INFO_SERIAL_PTY: &str = r#"{
        "config": {
            "console": {
                "file": "/var/lib/chvm/vms/abc123/console.log",
                "mode": "File",
                "iommu": false,
                "socket": null
            },
            "serial": {
                "file": "/dev/pts/12",
                "mode": "Pty",
                "iommu": false,
                "socket": null
            },
            "cpus": { "boot_vcpus": 1, "max_vcpus": 1 },
            "memory": { "size": 536870912 }
        },
        "state": "Running",
        "memory_actual_size": 536870912,
        "device_tree": null
    }"#;

    #[tokio::test]
    async fn a_silent_vmm_does_not_block_forever() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("api.sock");
        // Connections are accepted by the kernel, but never served.
        let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let timeout = Duration::from_millis(50);
        let err = api_request(&socket.to_string_lossy(), "GET", "/x", timeout)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("did not answer /x"), "{err}");
    }

    #[test]
    fn a_chain_of_errors_reads_as_one_line() {
        let body = br#"["The VM could not boot","Invalid \"bzImage\""]"#;
        assert_eq!(
            error_message(body),
            "The VM could not boot: Invalid \"bzImage\""
        );
        assert_eq!(error_message(b"no JSON"), "no JSON");
    }

    #[test]
    fn vm_info_parses_serial_pty_path() {
        let info: VmInfo = serde_json::from_str(VM_INFO_SERIAL_PTY).unwrap();
        let path = info.serial_pty_path().unwrap();
        assert_eq!(path, PathBuf::from("/dev/pts/12"));
    }

    #[test]
    fn vm_info_serial_pty_path_accepts_path_alias() {
        // Tolerate a future CH that renames the field to `path`.
        let payload = r#"{
            "config": { "serial": { "path": "/dev/pts/7", "mode": "Pty" } },
            "state": "Running"
        }"#;
        let info: VmInfo = serde_json::from_str(payload).unwrap();
        assert_eq!(info.serial_pty_path().unwrap(), PathBuf::from("/dev/pts/7"));
    }

    #[test]
    fn vm_info_serial_off_has_no_pty_path() {
        let payload = r#"{
            "config": { "serial": { "file": null, "mode": "Off", "socket": null } },
            "state": "Running"
        }"#;
        let info: VmInfo = serde_json::from_str(payload).unwrap();
        let err = info.serial_pty_path().unwrap_err();
        assert!(err.to_string().contains("mode=Off"), "unexpected: {err}");
    }

    #[test]
    fn vm_info_missing_serial_is_clear_error() {
        let payload = r#"{ "config": { "cpus": { "boot_vcpus": 1 } }, "state": "Running" }"#;
        let info: VmInfo = serde_json::from_str(payload).unwrap();
        let err = info.serial_pty_path().unwrap_err();
        assert!(
            err.to_string().contains("no serial console configured"),
            "unexpected: {err}"
        );
    }
}
