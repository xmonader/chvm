use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::signal::unix::{signal, SignalKind};
use tokio::time::Instant;

use crate::error::{ChvmError, Result};
use crate::terminal::{self, RawMode};
use crate::vm::manager::ExecOptions;
use crate::vm::state::StdioOptions;
use crate::vsock::protocol::*;

/// Bounds one connection attempt.
const VSOCK_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait for a guest that is still booting to start listening.
const GUEST_READY_TIMEOUT: Duration = Duration::from_secs(15);
/// How long to wait for the hypervisor's socket. It appears within moments of
/// the launch, so its continued absence means there is no VM.
const SOCKET_READY_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the client of a workload tries to connect, which nobody waits for.
/// Guest init closes the workload's stdin after about as long.
const INPUT_READY_TIMEOUT: Duration = Duration::from_secs(60);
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
        backoff = (backoff * 2).min(Duration::from_millis(100));
    }
}

fn not_ready_error(socket: &Path) -> ChvmError {
    // The socket lives in the VM's state directory, which is named by its ID.
    let vm = socket
        .parent()
        .and_then(|dir| dir.file_name())
        .map_or("<vm>".into(), |id| id.to_string_lossy());
    ChvmError::VsockError(format!(
        "guest agent not ready; see `chvm logs --boot {vm}`"
    ))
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

async fn open_session(vsock_path: &str, request: &SessionRequest) -> Result<UnixStream> {
    let mut stream =
        connect_vsock(Path::new(vsock_path), VSOCK_PORT_EXEC, GUEST_READY_TIMEOUT).await?;
    send_request(&mut stream, request).await?;
    Ok(stream)
}

fn exec_request(opts: &ExecOptions) -> SessionRequest {
    SessionRequest {
        cmd: opts.cmd.clone(),
        env: opts.env.clone(),
        working_dir: opts.working_dir.clone(),
        stdin: opts.stdio.stdin,
        tty: opts.stdio.tty.then(|| terminal::size().unwrap_or_default()),
        ..Default::default()
    }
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

/// Execute a command in a running VM on our own standard streams.
///
/// Returns the command's exit code, or 141 if our own output was closed. If
/// this ends early, so does the command. Input may still be read in a runtime
/// thread afterwards, so the caller should end the process with
/// `std::process::exit`.
pub async fn exec_command(vsock_path: &str, opts: &ExecOptions) -> Result<i32> {
    run_session(vsock_path, &exec_request(opts), false).await
}

/// Open an interactive shell in a running VM. Ctrl-P Ctrl-Q ends the session,
/// and with it the shell, whatever is running in it.
pub async fn interactive_shell(vsock_path: &str) -> Result<i32> {
    let request = SessionRequest {
        shell: true,
        stdin: true,
        tty: Some(terminal::size().unwrap_or_default()),
        ..Default::default()
    };
    run_session(vsock_path, &request, true).await
}

async fn run_session(vsock_path: &str, request: &SessionRequest, detachable: bool) -> Result<i32> {
    let stream = open_session(vsock_path, request).await?;
    if detachable {
        eprintln!("Attached. Detach with Ctrl-P Ctrl-Q.");
    }
    let (reader, writer) = stream.into_split();
    let stdio = StdioOptions {
        stdin: request.stdin,
        tty: request.tty.is_some(),
    };
    // Before raw mode, so that no signal can end us without restoring it.
    let interactive = stdio.stdin && stdio.tty;
    let mut signals = interactive.then(FatalSignals::new).transpose()?;
    let _raw_mode = interactive.then(RawMode::enable).transpose()?;
    let (mut stdout, mut stderr) = (tokio::io::stdout(), tokio::io::stderr());
    tokio::select! {
        code = relay_output(BufReader::new(reader), &mut stdout, &mut stderr) => code,
        end = send_input(writer, tokio::io::stdin(), stdio, detachable) => Ok(end.exit_code()),
        signal = async { signals.as_mut().unwrap().next().await }, if signals.is_some() => {
            Ok(128 + signal)
        }
    }
}

/// The signals that end a process which does not handle them.
pub struct FatalSignals([(i32, tokio::signal::unix::Signal); 4]);

impl FatalSignals {
    pub fn new() -> std::io::Result<Self> {
        let catch =
            |kind: SignalKind| Ok::<_, std::io::Error>((kind.as_raw_value(), signal(kind)?));
        Ok(Self([
            catch(SignalKind::interrupt())?,
            catch(SignalKind::terminate())?,
            catch(SignalKind::hangup())?,
            catch(SignalKind::quit())?,
        ]))
    }

    /// The number of the next one.
    pub async fn next(&mut self) -> i32 {
        let [a, b, c, d] = &mut self.0;
        tokio::select! {
            _ = a.1.recv() => a.0,
            _ = b.1.recv() => b.0,
            _ = c.1.recv() => c.0,
            _ = d.1.recv() => d.0,
        }
    }
}

/// Why no more input is sent although the other side may want it.
#[derive(Debug, PartialEq, Eq)]
pub enum InputEnd {
    /// Ctrl-P Ctrl-Q was typed.
    Detached,
    /// The local terminal is gone.
    TerminalClosed,
}

impl InputEnd {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Detached => 0,
            Self::TerminalClosed => 128 + libc::SIGHUP,
        }
    }
}

/// Send the input of the workload of a VM that has just been started, and the
/// size of the terminal if it has one, which is in raw mode meanwhile.
///
/// Only returns when the client is to leave or if input cannot be sent.
/// Dropping the future closes the workload's stdin, unless it is a terminal,
/// and restores ours.
pub async fn provide_input(vsock_path: &str, stdio: StdioOptions) -> Result<InputEnd> {
    let mut stream =
        connect_vsock(Path::new(vsock_path), VSOCK_PORT_EXEC, INPUT_READY_TIMEOUT).await?;
    let interactive = stdio.stdin && stdio.tty;
    // Not before we are connected, as Ctrl-C can stop the VM until then, but
    // before the request, on which guest init starts the workload.
    let _raw_mode = interactive.then(RawMode::enable).transpose()?;
    let request = SessionRequest {
        input: true,
        ..Default::default()
    };
    send_request(&mut stream, &request).await?;
    let (mut reader, writer) = stream.into_split();
    let refusal = async {
        match read_frame(&mut reader).await {
            Ok((FRAME_ERROR, message)) => {
                ChvmError::VsockError(String::from_utf8_lossy(&message).into_owned())
            }
            // The VM is shutting down.
            _ => std::future::pending().await,
        }
    };
    tokio::select! {
        end = send_input(writer, tokio::io::stdin(), stdio, interactive) => Ok(end),
        error = refusal => Err(error),
    }
}

/// Send our input and the size of our terminal to the guest. Keeps the
/// connection open after the end of the input, as closing it ends the session.
async fn send_input(
    mut guest: impl AsyncWrite + Unpin,
    mut input: impl AsyncRead + Unpin,
    stdio: StdioOptions,
    detachable: bool,
) -> InputEnd {
    let result: std::io::Result<InputEnd> = async {
        let mut resized = signal(SignalKind::window_change())?;
        let mut open = stdio.stdin;
        let mut keys = DetachKeys::default();
        let mut buf = vec![0u8; 32 * 1024];
        if stdio.tty {
            // It may have changed since the request.
            send_size(&mut guest).await?;
        }
        loop {
            tokio::select! {
                read = input.read(&mut buf), if open => {
                    let typed = &buf[..read.unwrap_or(0)];
                    if typed.is_empty() {
                        if stdio.tty {
                            return Ok(InputEnd::TerminalClosed);
                        }
                        open = false;
                        guest.write_all(&encode_frame(FRAME_STDIN, b"")).await?;
                        continue;
                    }
                    let mut passed = Vec::new();
                    let detach = if detachable {
                        keys.filter(typed, &mut passed)
                    } else {
                        passed.extend_from_slice(typed);
                        false
                    };
                    if !passed.is_empty() {
                        guest.write_all(&encode_frame(FRAME_STDIN, &passed)).await?;
                    }
                    if detach {
                        return Ok(InputEnd::Detached);
                    }
                }
                Some(()) = resized.recv(), if stdio.tty => send_size(&mut guest).await?,
                else => std::future::pending().await,
            }
        }
    }
    .await;
    match result {
        Ok(end) => end,
        // The guest does not take any more. How the session ends is seen
        // elsewhere.
        Err(_) => std::future::pending().await,
    }
}

async fn send_size(guest: &mut (impl AsyncWrite + Unpin)) -> std::io::Result<()> {
    match terminal::size() {
        Some((rows, cols)) => guest.write_all(&encode_resize(rows, cols)).await,
        None => Ok(()),
    }
}

/// Recognizes Ctrl-P Ctrl-Q. A Ctrl-P is held back until the next key.
#[derive(Default)]
struct DetachKeys {
    held: bool,
}

impl DetachKeys {
    /// Copy `typed` to `output` up to the sequence. Returns whether it came.
    fn filter(&mut self, typed: &[u8], output: &mut Vec<u8>) -> bool {
        const CTRL_P: u8 = 0x10;
        const CTRL_Q: u8 = 0x11;
        for &key in typed {
            if std::mem::take(&mut self.held) {
                if key == CTRL_Q {
                    return true;
                }
                output.push(CTRL_P);
            }
            if key == CTRL_P {
                self.held = true;
            } else {
                output.push(key);
            }
        }
        false
    }
}

/// Execute a command in a running VM and capture output as a string.
/// Returns (exit_code, captured_output); more than 1 MiB of output is an error.
pub async fn exec_capture(vsock_path: &str, opts: &ExecOptions) -> Result<(i32, String)> {
    let stream = open_session(vsock_path, &exec_request(opts)).await?;
    capture_output(BufReader::new(stream)).await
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

/// The guest's IPv4 address with its prefix length, `None` if it has none.
/// Unchecked text of the guest.
pub async fn guest_address(vsock_path: &str) -> Result<Option<String>> {
    let wait = Duration::from_secs(1);
    let mut stream = connect_vsock(Path::new(vsock_path), VSOCK_PORT_EXEC, wait).await?;
    send_request(&mut stream, &AddressRequest { address: true }).await?;
    let (code, output) = capture_output(BufReader::new(stream)).await?;
    if code != 0 {
        return Err(ChvmError::VsockError(
            "the guest cannot tell its address".into(),
        ));
    }
    Ok(Some(output.trim().to_string()).filter(|a| !a.is_empty()))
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
        encode_frame(kind, payload)
    }

    #[test]
    fn only_the_whole_key_sequence_detaches() {
        for (typed, passed, detaches) in [
            (&b"ab"[..], &b"ab"[..], false),
            (b"a\x10\x11b", b"a", true),
            (b"\x10x\x11", b"\x10x\x11", false),
            (b"\x10\x10\x11", b"\x10", true),
        ] {
            for size in 1..=typed.len() {
                let mut keys = DetachKeys::default();
                let mut output = Vec::new();
                let mut chunks = typed.chunks(size);
                let detached = chunks.any(|chunk| keys.filter(chunk, &mut output));
                assert_eq!((&output[..], detached), (passed, detaches));
            }
        }
    }

    #[tokio::test]
    async fn input_is_sent_up_to_its_end_and_the_session_stays_open() {
        let (host, mut guest) = tokio::io::duplex(64 * 1024);
        let stdio = StdioOptions {
            stdin: true,
            tty: false,
        };
        let mut sending = std::pin::pin!(send_input(host, &b"a\x10\x11\0"[..], stdio, false));
        let waited = tokio::time::timeout(Duration::from_millis(100), &mut sending).await;
        assert!(waited.is_err());
        for expected in [&b"a\x10\x11\0"[..], b""] {
            let (kind, data) = read_frame(&mut guest).await.unwrap();
            assert_eq!((kind, &data[..]), (FRAME_STDIN, expected));
        }
        let more = tokio::time::timeout(Duration::from_millis(50), guest.read_u8()).await;
        assert!(more.is_err(), "closed or sent more");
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
            "Vsock error: guest agent not ready; see `chvm logs --boot abc123`"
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
