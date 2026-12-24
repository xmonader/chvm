use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::error::{ChvmError, Result};
use crate::vm::manager::ExecOptions;
use crate::vsock::protocol::*;

/// Bounds one connection attempt.
const VSOCK_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait for a guest that is still booting to start listening.
const GUEST_READY_TIMEOUT: Duration = Duration::from_secs(15);
/// How long to wait for the hypervisor's socket. It appears within moments of
/// the launch, so its continued absence means there is no VM.
const SOCKET_READY_TIMEOUT: Duration = Duration::from_secs(2);
/// Longest accepted reply to CONNECT ("OK <port>").
const MAX_HANDSHAKE_REPLY: usize = 64;
/// Most output [`exec_capture`] will hold.
const MAX_CAPTURE: usize = 1024 * 1024;
/// Exit code for a client whose reader went away: what a shell reports for a
/// process killed by SIGPIPE.
const EXIT_SIGPIPE: i32 = 128 + libc::SIGPIPE;

enum ConnectFailure {
    /// The hypervisor's socket cannot be connected to (yet).
    NoSocket(std::io::Error),
    /// The hypervisor is there, but nothing listens in the guest (yet).
    NotListening,
    Fatal(ChvmError),
}

/// Make one attempt to reach a guest port through Cloud Hypervisor's Unix
/// socket: send "CONNECT <port>\n", expect "OK <port>\n".
async fn try_connect(socket: &Path, port: u32) -> std::result::Result<UnixStream, ConnectFailure> {
    use std::io::ErrorKind;

    let mut stream = UnixStream::connect(socket)
        .await
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound | ErrorKind::ConnectionRefused => ConnectFailure::NoSocket(e),
            ErrorKind::WouldBlock => ConnectFailure::NotListening,
            _ => ConnectFailure::Fatal(connect_error(socket, &e)),
        })?;
    // The hypervisor answers for a port nobody listens on by closing the
    // connection, so any I/O error from here on means "not listening".
    stream
        .write_all(format!("CONNECT {port}\n").as_bytes())
        .await
        .map_err(|_| ConnectFailure::NotListening)?;

    // Byte by byte: whatever follows the newline belongs to the guest.
    let mut reply = Vec::new();
    loop {
        match stream.read_u8().await {
            Ok(b'\n') => break,
            Ok(byte) if reply.len() < MAX_HANDSHAKE_REPLY => reply.push(byte),
            Ok(_) => {
                return Err(ConnectFailure::Fatal(ChvmError::VsockError(
                    "malformed reply to vsock CONNECT".into(),
                )))
            }
            Err(_) => return Err(ConnectFailure::NotListening),
        }
    }
    if !reply.starts_with(b"OK") {
        return Err(ConnectFailure::Fatal(ChvmError::VsockError(format!(
            "vsock CONNECT failed: {}",
            String::from_utf8_lossy(&reply).trim()
        ))));
    }
    Ok(stream)
}

fn connect_error(socket: &Path, e: &std::io::Error) -> ChvmError {
    ChvmError::VsockError(format!("failed to connect to {}: {e}", socket.display()))
}

/// Connect to a guest port, retrying for up to `wait` while the guest is not
/// listening yet. Only the connection is retried, never a request: once one
/// has been sent, the guest may have acted on it.
async fn connect_vsock(socket: &Path, port: u32, wait: Duration) -> Result<UnixStream> {
    let start = Instant::now();
    let mut backoff = Duration::from_millis(50);
    loop {
        let left = wait.saturating_sub(start.elapsed());
        let attempt =
            tokio::time::timeout(left.min(VSOCK_HANDSHAKE_TIMEOUT), try_connect(socket, port));
        let failure = match attempt.await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(failure)) => failure,
            Err(_) => ConnectFailure::NotListening,
        };
        let (limit, error) = match failure {
            ConnectFailure::Fatal(e) => return Err(e),
            ConnectFailure::NoSocket(e) => {
                (wait.min(SOCKET_READY_TIMEOUT), connect_error(socket, &e))
            }
            ConnectFailure::NotListening => (wait, not_ready_error(socket)),
        };
        if start.elapsed() + backoff >= limit {
            return Err(error);
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_millis(500));
    }
}

fn not_ready_error(socket: &Path) -> ChvmError {
    // The socket lives in the VM's state directory, which is named by its ID.
    let vm = socket
        .parent()
        .and_then(|dir| dir.file_name())
        .map_or("<vm>".into(), |id| id.to_string_lossy());
    ChvmError::VsockError(format!("guest agent not ready; see `chvm logs {vm}`"))
}

async fn send_request(stream: &mut UnixStream, request: &impl serde::Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(request)?;
    bytes.push(b'\n');
    stream
        .write_all(&bytes)
        .await
        .map_err(|e| ChvmError::VsockError(format!("failed to send request: {e}")))
}

/// Read one `[type][length][payload]` frame.
async fn read_frame(reader: &mut (impl AsyncRead + Unpin)) -> Result<(u8, Vec<u8>)> {
    let mut header = [0u8; FRAME_HEADER_LEN];
    // End of file here means the connection closed before the final frame.
    reader.read_exact(&mut header).await.map_err(|_| {
        ChvmError::VsockError(
            "connection closed without receiving exit status (guest may have crashed)".into(),
        )
    })?;
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_FRAME_PAYLOAD {
        return Err(ChvmError::VsockError(format!(
            "exec frame too large ({len} bytes)"
        )));
    }
    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|e| ChvmError::VsockError(format!("truncated exec frame: {e}")))?;
    Ok((header[0], payload))
}

fn decode_exit(payload: &[u8]) -> i32 {
    payload.try_into().map_or(1, i32::from_be_bytes)
}

async fn start_exec(vsock_path: &str, opts: &ExecOptions) -> Result<BufReader<UnixStream>> {
    let mut stream =
        connect_vsock(Path::new(vsock_path), VSOCK_PORT_EXEC, GUEST_READY_TIMEOUT).await?;
    let request = ExecRequest {
        cmd: opts.cmd.clone(),
        env: opts.env.clone(),
        working_dir: opts.working_dir.clone(),
    };
    send_request(&mut stream, &request).await?;
    Ok(BufReader::new(stream))
}

/// Copy a command's output to `stdout` and `stderr` until it exits.
async fn relay_output(
    mut guest: impl AsyncRead + Unpin,
    stdout: &mut (impl AsyncWrite + Unpin),
    stderr: &mut (impl AsyncWrite + Unpin),
) -> Result<i32> {
    loop {
        let (kind, payload) = read_frame(&mut guest).await?;
        let written = match kind {
            FRAME_STDOUT => write_flushed(stdout, &payload).await,
            FRAME_STDERR => write_flushed(stderr, &payload).await,
            FRAME_ERROR => {
                let message = format!("{}\n", String::from_utf8_lossy(&payload));
                write_flushed(stderr, message.as_bytes()).await
            }
            FRAME_EXIT => return Ok(decode_exit(&payload)),
            _ => Ok(()), // unknown frame type: ignore for forward compat
        };
        match written {
            Ok(()) => {}
            // Whoever read our output is gone. Returning closes the
            // connection, on which the guest ends the command.
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(EXIT_SIGPIPE),
            Err(e) => return Err(e.into()),
        }
    }
}

async fn write_flushed(writer: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> std::io::Result<()> {
    writer.write_all(data).await?;
    writer.flush().await
}

/// Execute a command in a running VM and print output.
///
/// Returns the command's exit code, or 141 if our own output was closed.
pub async fn exec_command(vsock_path: &str, opts: &ExecOptions) -> Result<i32> {
    let guest = start_exec(vsock_path, opts).await?;
    relay_output(guest, &mut tokio::io::stdout(), &mut tokio::io::stderr()).await
}

/// Execute a command in a running VM and capture output as a string.
/// Returns (exit_code, captured_output); more than 1 MiB of output is an error.
pub async fn exec_capture(vsock_path: &str, opts: &ExecOptions) -> Result<(i32, String)> {
    capture_output(start_exec(vsock_path, opts).await?).await
}

async fn capture_output(mut guest: impl AsyncRead + Unpin) -> Result<(i32, String)> {
    let mut captured = Vec::new();
    loop {
        let (kind, payload) = read_frame(&mut guest).await?;
        match kind {
            FRAME_STDOUT | FRAME_STDERR => {
                if captured.len() + payload.len() > MAX_CAPTURE {
                    return Err(ChvmError::VsockError(format!(
                        "command produced more than {MAX_CAPTURE} bytes of output"
                    )));
                }
                captured.extend_from_slice(&payload);
            }
            FRAME_EXIT => {
                let output = String::from_utf8_lossy(&captured).into_owned();
                return Ok((decode_exit(&payload), output));
            }
            _ => {}
        }
    }
}

/// Ask the guest to shut down gracefully.
///
/// Returns `Ok` as soon as the guest has acknowledged the request. It then
/// sends SIGTERM to the workload, and SIGKILL in time to also end all other
/// processes, sync its filesystems and power off within `grace`. The caller
/// waits for the VMM to exit.
///
/// Everything here, including waiting for a guest that is still booting, is
/// bounded by `timeout`. Fails if the guest cannot be reached or does not
/// answer in that time. Repeating the request can only shorten the time the
/// guest takes.
pub async fn request_guest_shutdown(
    vsock_socket: &Path,
    grace: Duration,
    timeout: Duration,
) -> Result<()> {
    let request = ShutdownRequest {
        shutdown: true,
        grace_ms: grace.as_millis().try_into().unwrap_or(u64::MAX),
    };
    let exchange = async {
        let mut stream = connect_vsock(vsock_socket, VSOCK_PORT_EXEC, timeout).await?;
        send_request(&mut stream, &request).await?;
        read_frame(&mut stream).await
    };
    let (kind, payload) = tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| ChvmError::VsockError("guest did not answer the shutdown request".into()))??;
    if kind == FRAME_SHUTDOWN_ACK {
        return Ok(());
    }
    Err(ChvmError::VsockError(format!(
        "guest refused to shut down: {}",
        String::from_utf8_lossy(&payload)
    )))
}

/// RAII guard that restores terminal settings on drop.
struct RawModeGuard {
    original: libc::termios,
}

impl RawModeGuard {
    fn enable() -> Option<Self> {
        unsafe {
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
                return None;
            }
            let mut raw = original;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(Self { original })
        }
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
        }
    }
}

fn terminal_size() -> Option<(u16, u16)> {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ, &mut ws) != 0 {
            return None;
        }
        if ws.ws_row == 0 || ws.ws_col == 0 {
            return None;
        }
        Some((ws.ws_row, ws.ws_col))
    }
}

async fn send_resize(writer: &Arc<Mutex<OwnedWriteHalf>>) -> std::io::Result<()> {
    let Some((rows, cols)) = terminal_size() else {
        return Ok(());
    };
    let msg = encode_resize(rows, cols);
    let mut writer = writer.lock().await;
    writer.write_all(&msg).await
}

/// Open an interactive shell session to a running VM.
/// Detach with Ctrl+P, Ctrl+Q (same as Docker). Use a regular terminal, not IDE terminal.
pub async fn interactive_session(vsock_path: &str) -> Result<i32> {
    let stream =
        connect_vsock(Path::new(vsock_path), VSOCK_PORT_SHELL, GUEST_READY_TIMEOUT).await?;

    eprintln!("Attached. Detach with Ctrl+P, Ctrl+Q (use regular terminal, not IDE).");

    // Set terminal to raw mode so keystrokes are passed through unprocessed
    let _raw_guard = RawModeGuard::enable();

    // Bidirectional proxy: stdin <-> vsock, vsock <-> stdout
    let (mut reader, writer) = stream.into_split();
    let writer = Arc::new(Mutex::new(writer));

    let _ = send_resize(&writer).await;

    let stdout_handle = tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let mut stdout = tokio::io::stdout();
                    if stdout.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    let _ = stdout.flush().await;
                }
                Err(_) => break,
            }
        }
    });

    let resize_writer = writer.clone();
    let resize_handle = tokio::spawn(async move {
        #[cfg(unix)]
        {
            if let Ok(mut sigwinch) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
            {
                while sigwinch.recv().await.is_some() {
                    if send_resize(&resize_writer).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let stdin_writer = writer.clone();
    let stdin_handle = tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        let mut stdin = tokio::io::stdin();
        let mut saw_ctrl_p = false;
        loop {
            match stdin.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    // Check for Ctrl+P (0x10), Ctrl+Q (0x11) escape sequence
                    let mut i = 0;
                    while i < n {
                        if saw_ctrl_p {
                            if buf[i] == 0x11 {
                                // Ctrl+P, Ctrl+Q — detach
                                return;
                            }
                            // False alarm: send the buffered Ctrl+P, then this byte
                            let _ = stdin_writer.lock().await.write_all(&[0x10]).await;
                            saw_ctrl_p = false;
                        }

                        if buf[i] == 0x10 {
                            // Ctrl+P — buffer it, wait for next byte
                            saw_ctrl_p = true;
                            i += 1;
                            continue;
                        }

                        // Find the next Ctrl+P in the remaining buffer, or send everything
                        let start = i;
                        while i < n && buf[i] != 0x10 {
                            i += 1;
                        }
                        if stdin_writer
                            .lock()
                            .await
                            .write_all(&buf[start..i])
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                Err(_) => break,
            }
        }
    });

    let _ = tokio::select! {
        r = stdout_handle => r,
        r = stdin_handle => r,
    };

    resize_handle.abort();

    // _raw_guard is dropped here, restoring terminal settings
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut f = vec![kind];
        f.extend((payload.len() as u32).to_be_bytes());
        f.extend(payload);
        f
    }

    /// A stand-in for the hypervisor's socket in a directory named like a VM.
    struct FakeVmm {
        _root: tempfile::TempDir,
        socket: std::path::PathBuf,
    }

    impl FakeVmm {
        fn new() -> (Self, UnixListener) {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path().join("abc123");
            std::fs::create_dir(&dir).unwrap();
            let socket = dir.join("vsock.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            (
                Self {
                    _root: root,
                    socket,
                },
                listener,
            )
        }
    }

    async fn accept_connect(listener: &UnixListener) -> UnixStream {
        let (mut conn, _) = listener.accept().await.unwrap();
        while conn.read_u8().await.unwrap() != b'\n' {}
        conn
    }

    #[tokio::test]
    async fn handshake_survives_split_replies_and_keeps_guest_bytes() {
        let (vmm, listener) = FakeVmm::new();
        tokio::spawn(async move {
            let mut conn = accept_connect(&listener).await;
            conn.write_all(b"OK 10").await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            conn.write_all(b"73741824\nhello").await.unwrap();
        });
        let mut stream = connect_vsock(&vmm.socket, 1024, GUEST_READY_TIMEOUT)
            .await
            .unwrap();
        let mut rest = String::new();
        stream.read_to_string(&mut rest).await.unwrap();
        assert_eq!(rest, "hello");
    }

    #[tokio::test]
    async fn connect_retries_until_the_guest_listens() {
        let (vmm, listener) = FakeVmm::new();
        tokio::spawn(async move {
            for _ in 0..2 {
                drop(accept_connect(&listener).await);
            }
            let mut conn = accept_connect(&listener).await;
            conn.write_all(b"OK 1\n").await.unwrap();
        });
        assert!(connect_vsock(&vmm.socket, 1024, GUEST_READY_TIMEOUT)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn connect_gives_up_with_a_useful_message() {
        let (vmm, listener) = FakeVmm::new();
        tokio::spawn(async move {
            loop {
                drop(accept_connect(&listener).await);
            }
        });
        let err = connect_vsock(&vmm.socket, 1024, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Vsock error: guest agent not ready; see `chvm logs abc123`"
        );
    }

    #[tokio::test]
    async fn broken_stdout_ends_the_relay_with_141() {
        let (mut guest, host) = tokio::io::duplex(1024);
        let (mut out, reader) = tokio::net::unix::pipe::pipe().unwrap();
        drop(reader);
        guest.write_all(&frame(FRAME_STDOUT, b"y\n")).await.unwrap();
        let code = relay_output(host, &mut out, &mut tokio::io::sink())
            .await
            .unwrap();
        assert_eq!(code, 141);
    }

    #[tokio::test]
    async fn relay_separates_streams_and_returns_exit_code() {
        let mut input = frame(FRAME_STDOUT, b"out");
        input.extend(frame(FRAME_STDERR, b"err"));
        input.extend(frame(FRAME_ERROR, b"bad"));
        input.extend(frame(FRAME_EXIT, &7i32.to_be_bytes()));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = relay_output(&input[..], &mut out, &mut err).await.unwrap();
        assert_eq!(
            (code, &out[..], &err[..]),
            (7, &b"out"[..], &b"errbad\n"[..])
        );
    }

    #[tokio::test]
    async fn capture_is_capped_and_joins_split_characters() {
        let mut input = frame(FRAME_STDOUT, &[0xc3]);
        input.extend(frame(FRAME_STDOUT, &[0xa9]));
        input.extend(frame(FRAME_EXIT, &0i32.to_be_bytes()));
        assert_eq!(capture_output(&input[..]).await.unwrap(), (0, "é".into()));

        let big = frame(FRAME_STDOUT, &vec![b'x'; MAX_CAPTURE + 1]);
        assert!(capture_output(&big[..]).await.is_err());
    }

    /// Answer one shutdown request with `reply`, or never if it is `None`.
    async fn shutdown_against(reply: Option<Vec<u8>>) -> Result<()> {
        let (vmm, listener) = FakeVmm::new();
        tokio::spawn(async move {
            let mut conn = accept_connect(&listener).await;
            conn.write_all(b"OK 1\n").await.unwrap();
            let mut request = Vec::new();
            loop {
                match conn.read_u8().await.unwrap() {
                    b'\n' => break,
                    byte => request.push(byte),
                }
            }
            assert_eq!(request, br#"{"shutdown":true,"grace_ms":1500}"#);
            match reply {
                Some(bytes) => conn.write_all(&bytes).await.unwrap(),
                None => std::future::pending().await,
            }
        });
        let grace = Duration::from_millis(1500);
        request_guest_shutdown(&vmm.socket, grace, Duration::from_millis(500)).await
    }

    #[tokio::test]
    async fn shutdown_request_outcomes() {
        assert!(shutdown_against(Some(frame(FRAME_SHUTDOWN_ACK, b"")))
            .await
            .is_ok());
        let refusal = frame(FRAME_ERROR, b"invalid request");
        let err = shutdown_against(Some(refusal)).await.unwrap_err();
        assert!(err.to_string().contains("refused"), "{err}");
        assert!(shutdown_against(Some(vec![])).await.is_err());
        let err = shutdown_against(None).await.unwrap_err();
        assert!(err.to_string().contains("did not answer"), "{err}");
    }
}
