use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;

use crate::process::{self, Kind, PumpEnd, Stream};

/// One line of JSON from the host: either a command to run, or
/// `{"shutdown":true,"grace_ms":20000}`.
///
/// NOTE: Keep in sync with ExecRequest and ShutdownRequest in
/// chvm-lib/src/vsock/protocol.rs
/// (chvm-init is a separate guest binary and can't depend on chvm-lib).
#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    shutdown: bool,
    #[serde(default = "default_grace_ms")]
    grace_ms: u64,
    cmd: Option<Vec<String>>,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    working_dir: Option<String>,
}

fn default_grace_ms() -> u64 {
    20_000
}

// Exec response framing: [1 byte type][4 bytes big-endian u32 length][payload].
// NOTE: Keep in sync with the FRAME_* constants in
// chvm-lib/src/vsock/protocol.rs.
const FRAME_STDOUT: u8 = 1;
const FRAME_STDERR: u8 = 2;
const FRAME_EXIT: u8 = 3;
const FRAME_ERROR: u8 = 4;
const FRAME_SHUTDOWN_ACK: u8 = 5;

/// Bounds the request, so a client that never sends '\n' can't OOM PID 1.
const MAX_REQUEST_BYTES: u64 = 1 << 20;
/// Bounds how long a client may hold a handler slot without a request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an abandoned command gets between SIGTERM and SIGKILL.
const ABANDONED_GRACE: Duration = Duration::from_secs(2);

fn send_frame(w: &mut impl Write, frame_type: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut header = [0u8; 5];
    header[0] = frame_type;
    header[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&header)?;
    w.write_all(payload)?;
    w.flush()
}

fn send_failure(w: &mut impl Write, msg: &str, code: i32) {
    let _ = send_frame(w, FRAME_ERROR, msg.as_bytes());
    let _ = send_frame(w, FRAME_EXIT, &code.to_be_bytes());
}

fn send_start_failure(w: &mut impl Write, e: &std::io::Error) {
    let code = crate::helpers::spawn_failure_code(e);
    send_failure(w, &format!("failed to start: {e}"), code);
}

fn read_request(conn: &File) -> std::io::Result<Request> {
    let timeout = libc::timeval {
        tv_sec: REQUEST_TIMEOUT.as_secs() as _,
        tv_usec: 0,
    };
    // Best-effort: without the timeout a silent client merely holds its slot.
    unsafe {
        libc::setsockopt(
            conn.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const timeout).cast(),
            std::mem::size_of_val(&timeout) as libc::socklen_t,
        );
    }
    let mut line = String::new();
    BufReader::new(conn.take(MAX_REQUEST_BYTES)).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

/// Serve one connection. When `overloaded`, only a shutdown request is
/// honoured, so that a VM full of exec sessions can still be stopped.
pub fn handle_exec(conn: OwnedFd, overloaded: bool) {
    let mut conn = File::from(conn);
    let req = match read_request(&conn) {
        Ok(r) => r,
        Err(e) => return send_failure(&mut conn, &format!("invalid request: {e}"), -1),
    };

    if req.shutdown {
        println!("[init] Shutdown requested by the host");
        let _ = send_frame(&mut conn, FRAME_SHUTDOWN_ACK, &[]);
        drop(conn);
        crate::signal::shutdown_workload(Duration::from_millis(req.grace_ms));
        return;
    }
    if overloaded {
        return send_failure(&mut conn, "too many exec/attach sessions in this VM", -1);
    }
    let argv = req.cmd.unwrap_or_default();
    if argv.is_empty() {
        return send_failure(&mut conn, "no command specified", -1);
    }
    let env = crate::helpers::build_env("/root", &req.env);
    let working_dir = req.working_dir.as_deref().unwrap_or_default();
    let mut cmd = match crate::helpers::user_command(&argv, &env, working_dir) {
        Ok(cmd) => cmd,
        Err(e) => return send_start_failure(&mut conn, &e),
    };
    // Without this the command would inherit init's console and hang on read.
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    // Its own group, so that everything it started can be ended together.
    cmd.process_group(0);

    let mut child = match process::spawn(&mut cmd, Kind::Normal) {
        Ok(child) => child,
        Err(e) => return send_start_failure(&mut conn, &e),
    };

    let mut streams = Vec::new();
    if let Some(stdout) = child.child.stdout.take() {
        streams.push(Stream::new(stdout, FRAME_STDOUT));
    }
    if let Some(stderr) = child.child.stderr.take() {
        streams.push(Stream::new(stderr, FRAME_STDERR));
    }
    let client = conn.as_raw_fd();
    match process::pump(&child, &mut streams, Some(client), |tag, data| {
        send_frame(&mut conn, tag, data)
    }) {
        PumpEnd::Exited(code) => {
            let _ = send_frame(&mut conn, FRAME_EXIT, &code.to_be_bytes());
        }
        PumpEnd::Disconnected => child.terminate_group(libc::SIGTERM, ABANDONED_GRACE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::process::Command;
    use std::thread::JoinHandle;
    use std::time::Instant;

    fn request(json: &str, overloaded: bool) -> (UnixStream, JoinHandle<()>) {
        crate::process::tests::start_reaper();
        let (mut host, guest) = UnixStream::pair().unwrap();
        let handler = std::thread::spawn(move || handle_exec(guest.into(), overloaded));
        host.write_all(json.as_bytes()).unwrap();
        host.write_all(b"\n").unwrap();
        (host, handler)
    }

    fn sh(script: &str) -> (UnixStream, JoinHandle<()>) {
        let cmd = serde_json::json!({"cmd": ["/bin/sh", "-c", script]});
        request(&cmd.to_string(), false)
    }

    fn read_frames(host: &mut UnixStream) -> Vec<(u8, Vec<u8>)> {
        let mut frames = Vec::new();
        let mut header = [0u8; 5];
        while host.read_exact(&mut header).is_ok() {
            let len = u32::from_be_bytes(header[1..].try_into().unwrap());
            let mut payload = vec![0; len as usize];
            host.read_exact(&mut payload).unwrap();
            frames.push((header[0], payload));
        }
        frames
    }

    fn exit_code(frames: &[(u8, Vec<u8>)]) -> i32 {
        let (kind, payload) = frames.last().unwrap();
        assert_eq!(*kind, FRAME_EXIT);
        i32::from_be_bytes(payload.as_slice().try_into().unwrap())
    }

    #[test]
    fn relays_output_and_exit_code() {
        let (mut host, handler) = sh("echo out; echo err >&2; exit 9");
        let frames = read_frames(&mut host);
        assert!(frames.contains(&(FRAME_STDOUT, b"out\n".to_vec())));
        assert!(frames.contains(&(FRAME_STDERR, b"err\n".to_vec())));
        assert_eq!(exit_code(&frames), 9);
        handler.join().unwrap();
    }

    #[test]
    fn environment_of_the_request_wins() {
        let (mut host, _) = request(
            r#"{"cmd":["sh","-c","echo $PATH $HOME $TERM"],"env":["PATH=/bin:/x","HOME=/h"]}"#,
            false,
        );
        let frames = read_frames(&mut host);
        assert_eq!(frames[0], (FRAME_STDOUT, b"/bin:/x /h xterm\n".to_vec()));
    }

    #[test]
    fn stdin_is_empty() {
        let (mut host, _) = sh("cat; echo done");
        let frames = read_frames(&mut host);
        assert_eq!(frames[0], (FRAME_STDOUT, b"done\n".to_vec()));
        assert_eq!(exit_code(&frames), 0);
    }

    #[test]
    fn disconnect_ends_a_silent_command_and_the_handler() {
        let (mut host, handler) = sh("echo $$; exec >&- 2>&-; sleep 30; sleep 30");
        let mut frame = [0u8; 64];
        let n = host.read(&mut frame).unwrap();
        let n = if n == 5 {
            n + host.read(&mut frame[n..]).unwrap()
        } else {
            n
        };
        let pid: i32 = std::str::from_utf8(&frame[5..n])
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(process::is_running(pid));
        let start = Instant::now();
        drop(host);
        handler.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!process::is_running(pid));
    }

    #[test]
    fn bad_requests_get_an_error_frame() {
        for json in ["{", "{}", r#"{"cmd":[]}"#] {
            let (mut host, _) = request(json, false);
            let frames = read_frames(&mut host);
            assert_eq!(frames[0].0, FRAME_ERROR, "{json}");
            assert_eq!(exit_code(&frames), -1);
        }
    }

    #[test]
    fn missing_command_exits_127() {
        let (mut host, _) = request(r#"{"cmd":["/nonexistent"]}"#, false);
        let frames = read_frames(&mut host);
        assert_eq!(frames[0].0, FRAME_ERROR);
        assert_eq!(exit_code(&frames), 127);
    }

    #[test]
    fn overloaded_server_refuses_commands() {
        let (mut host, _) = request(r#"{"cmd":["true"]}"#, true);
        assert_eq!(read_frames(&mut host)[0].0, FRAME_ERROR);
    }

    /// The only test that may touch the global workload state.
    #[test]
    fn shutdown_terminates_the_workload_and_kills_it_in_time() {
        crate::process::tests::start_reaper();
        let (output, stdout) = UnixStream::pair().unwrap();
        let mut output = BufReader::new(output).lines();
        let workload = std::thread::spawn(move || {
            let script = "trap 'echo term' TERM; echo ready; while :; do sleep 0.05; done";
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script]).stdout(OwnedFd::from(stdout));
            crate::signal::run_workload(&mut cmd).unwrap()
        });
        assert_eq!(output.next().unwrap().unwrap(), "ready");

        // Honoured even when the server is overloaded.
        let (mut host, first) = request(r#"{"shutdown":true}"#, true);
        assert_eq!(read_frames(&mut host), [(FRAME_SHUTDOWN_ACK, vec![])]);
        assert_eq!(output.next().unwrap().unwrap(), "term");
        assert!(!workload.is_finished());

        // A later request shortens the time.
        let start = Instant::now();
        let (mut host, second) = request(r#"{"shutdown":true,"grace_ms":400}"#, true);
        assert_eq!(read_frames(&mut host), [(FRAME_SHUTDOWN_ACK, vec![])]);
        assert_eq!(workload.join().unwrap(), 128 + libc::SIGKILL);
        assert!(start.elapsed() < Duration::from_secs(5));
        first.join().unwrap();
        second.join().unwrap();
    }
}
