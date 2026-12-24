//! Sessions with the host: commands to run, input for the workload, and
//! requests to shut down.
//!
//! A session starts with one line of JSON from the host. After it, both sides
//! send frames: `[1 byte type][4 bytes big-endian u32 length][payload]`.
//!
//! NOTE: Keep in sync with chvm-lib/src/vsock/protocol.rs
//! (chvm-init is a separate guest binary and can't depend on chvm-lib).

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::Deserialize;

use crate::process::{self, Kind, PumpEnd, Stream};
use crate::pty;

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    shutdown: bool,
    #[serde(default = "default_grace_ms")]
    grace_ms: u64,
    /// The client asks which IPv4 address the guest has.
    #[serde(default)]
    address: bool,
    /// The client provides the input of the workload.
    #[serde(default)]
    input: bool,
    /// Run an interactive shell instead of `cmd`.
    #[serde(default)]
    shell: bool,
    #[serde(default)]
    cmd: Vec<String>,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    working_dir: Option<String>,
    /// The client sends input for the command.
    #[serde(default)]
    stdin: bool,
    /// Run the command on a terminal with this many rows and columns.
    #[serde(default)]
    tty: Option<(u16, u16)>,
}

fn default_grace_ms() -> u64 {
    20_000
}

// Guest to host.
const FRAME_STDOUT: u8 = 1;
const FRAME_STDERR: u8 = 2;
const FRAME_EXIT: u8 = 3;
pub const FRAME_ERROR: u8 = 4;
const FRAME_SHUTDOWN_ACK: u8 = 5;
// Host to guest.
/// Input; an empty one means the end of it.
const FRAME_STDIN: u8 = 16;
/// Rows and columns, each a big-endian u16.
const FRAME_RESIZE: u8 = 17;

/// Bounds the request, so a client that never sends '\n' can't OOM PID 1.
const MAX_REQUEST_BYTES: u64 = 1 << 20;
/// Bounds one frame from the host.
const MAX_INPUT_FRAME: usize = 1 << 20;
/// Bounds how long a client may hold a handler slot without a request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an abandoned command gets to exit before SIGKILL.
const ABANDONED_GRACE: Duration = Duration::from_secs(2);

pub fn send_frame(w: &mut impl Write, frame_type: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(frame_type);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    w.write_all(&frame)
}

/// `None` once the host is gone.
fn read_frame(r: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    r.read_exact(&mut header).ok()?;
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_INPUT_FRAME {
        return None;
    }
    let mut payload = vec![0; len];
    r.read_exact(&mut payload).ok()?;
    Some((header[0], payload))
}

fn send_failure(w: &mut impl Write, msg: &str, code: i32) {
    let _ = send_frame(w, FRAME_ERROR, msg.as_bytes());
    let _ = send_frame(w, FRAME_EXIT, &code.to_be_bytes());
}

fn send_start_failure(w: &mut impl Write, e: &std::io::Error) {
    let code = crate::helpers::spawn_failure_code(e);
    send_failure(w, &format!("failed to start: {e}"), code);
}

/// Best-effort: without the timeout a silent client merely holds its slot.
fn set_read_timeout(conn: &File, timeout: Duration) {
    let timeout = libc::timeval {
        tv_sec: timeout.as_secs() as _,
        tv_usec: 0,
    };
    unsafe {
        libc::setsockopt(
            conn.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const timeout).cast(),
            std::mem::size_of_val(&timeout) as libc::socklen_t,
        );
    }
}

fn read_request(client: &mut BufReader<File>) -> std::io::Result<Request> {
    set_read_timeout(client.get_ref(), REQUEST_TIMEOUT);
    let mut line = String::new();
    client
        .by_ref()
        .take(MAX_REQUEST_BYTES)
        .read_line(&mut line)?;
    set_read_timeout(client.get_ref(), Duration::ZERO);
    Ok(serde_json::from_str(&line)?)
}

/// Serve one connection. When `overloaded`, no more commands are run, but a VM
/// full of exec sessions can still be stopped.
pub fn handle_connection(conn: OwnedFd, overloaded: bool) {
    let mut conn = File::from(conn);
    // Input may follow the request at once, so all reads go through this.
    let Ok(mut client) = conn.try_clone().map(BufReader::new) else {
        return;
    };
    let req = match read_request(&mut client) {
        Ok(r) => r,
        Err(e) => return send_failure(&mut conn, &format!("invalid request: {e}"), -1),
    };

    if req.shutdown {
        println!("[init] Shutdown requested by the host");
        let _ = send_frame(&mut conn, FRAME_SHUTDOWN_ACK, &[]);
        drop((conn, client));
        crate::signal::shutdown_workload(Duration::from_millis(req.grace_ms));
        return;
    }
    if req.address {
        let address = crate::network::ipv4_of("eth0").unwrap_or_default();
        let _ = send_frame(&mut conn, FRAME_STDOUT, address.as_bytes());
        let _ = send_frame(&mut conn, FRAME_EXIT, &0i32.to_be_bytes());
        return;
    }
    if req.input {
        drop(conn);
        return crate::workload::serve_input(client);
    }
    if overloaded {
        return send_failure(&mut conn, "too many exec/attach sessions in this VM", -1);
    }
    let command = if req.shell {
        shell_command()
    } else if req.cmd.is_empty() {
        return send_failure(&mut conn, "no command specified", -1);
    } else {
        let env = crate::helpers::build_env("/root", &req.env);
        let working_dir = req.working_dir.as_deref().unwrap_or_default();
        crate::helpers::user_command(&req.cmd, &env, working_dir)
    };
    if let Err(e) = command.and_then(|cmd| run_command(cmd, &req, &mut conn, client)) {
        send_start_failure(&mut conn, &e);
    }
}

/// An interactive shell for `chvm attach`.
fn shell_command() -> std::io::Result<Command> {
    let shell = ["/bin/bash", "/bin/ash"]
        .into_iter()
        .find(|s| std::path::Path::new(s).exists())
        .unwrap_or("/bin/sh");
    // Not every image has a /root, and a shell in / beats none.
    let has_home = std::fs::read_dir("/root").is_ok();
    let env = crate::helpers::build_env("/root", &["PS1=# ".into()]);
    crate::helpers::user_command(
        &[shell.into(), "-i".into()],
        &env,
        if has_home { "/root" } else { "/" },
    )
}

/// Run a command for a client and tell it the exit code. Fails if the command
/// could not be started. It is ended when the client goes away.
fn run_command(
    mut cmd: Command,
    req: &Request,
    conn: &mut File,
    mut client: BufReader<File>,
) -> std::io::Result<()> {
    let mut master = None;
    if let Some((rows, cols)) = req.tty {
        let (pty_master, slave) = pty::open()?;
        pty::set_size(&pty_master, rows, cols);
        cmd.stdin(slave.try_clone()?);
        cmd.stdout(slave.try_clone()?);
        cmd.stderr(slave);
        pty::new_session(&mut cmd, true);
        master = Some(pty_master);
    } else {
        cmd.stdin(if req.stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        // Its own group, so that everything it started can be ended together.
        cmd.process_group(0);
    }
    let terminal = master.is_some();
    let output = master.as_ref().map(File::try_clone).transpose()?;

    // Interactive shells ignore SIGTERM, but not the loss of their terminal.
    let (kind, abandoned_signal) = if terminal {
        (Kind::Interactive, libc::SIGHUP)
    } else {
        (Kind::Normal, libc::SIGTERM)
    };
    let mut child = process::spawn(&mut cmd, kind)?;
    // A PTY ends only once every descriptor of its other side is closed.
    drop(cmd);

    let mut streams = Vec::new();
    if let Some(output) = output {
        streams.push(Stream::new(output, FRAME_STDOUT));
    }
    if let Some(stdout) = child.child.stdout.take() {
        streams.push(Stream::new(stdout, FRAME_STDOUT));
    }
    if let Some(stderr) = child.child.stderr.take() {
        streams.push(Stream::new(stderr, FRAME_STDERR));
    }
    let input = master.or_else(|| {
        let stdin = child.child.stdin.take()?;
        crate::workload::set_nonblocking(stdin.as_raw_fd());
        Some(OwnedFd::from(stdin).into())
    });

    let child = &child;
    std::thread::scope(|scope| {
        let relay = std::thread::Builder::new().spawn_scoped(scope, move || {
            relay_input(&mut client, input, terminal);
            // The client is gone. This does nothing if the command is too.
            child.terminate_group(abandoned_signal, ABANDONED_GRACE);
        });
        if let Err(e) = relay {
            eprintln!("[init] Cannot serve a session: {e}");
            child.terminate_group(abandoned_signal, ABANDONED_GRACE);
        }

        match process::pump(child, &mut streams, |tag, data| send_frame(conn, tag, data)) {
            PumpEnd::Exited(code) => {
                let _ = send_frame(conn, FRAME_EXIT, &code.to_be_bytes());
            }
            PumpEnd::Disconnected => child.terminate_group(abandoned_signal, ABANDONED_GRACE),
        }
        // Unblocks relay_input, which may be waiting for the client.
        unsafe { libc::shutdown(conn.as_raw_fd(), libc::SHUT_RD) };
    });
    Ok(())
}

/// Pass the input frames of a client on to `target` until the client is gone.
/// What cannot be delivered any more is discarded.
pub fn relay_input(client: &mut BufReader<File>, mut target: Option<File>, terminal: bool) {
    while let Some((kind, data)) = read_frame(client) {
        match (kind, &mut target) {
            // A terminal has no end, it only passes on what is typed.
            (FRAME_STDIN, _) if data.is_empty() && !terminal => target = None,
            (FRAME_STDIN, Some(file)) => {
                if !write_input(client.get_ref().as_raw_fd(), file, &data) {
                    target = None;
                }
            }
            (FRAME_RESIZE, Some(file)) if terminal => {
                if let [r1, r0, c1, c0] = data[..] {
                    let (rows, cols) = ([r1, r0], [c1, c0]);
                    pty::set_size(file, u16::from_be_bytes(rows), u16::from_be_bytes(cols));
                }
            }
            _ => {}
        }
    }
}

/// Write to a non-blocking pipe or PTY without losing sight of the client: a
/// program that does not read its input leaves it full, and a plain write would
/// then block long after the session is over. False once either side is gone.
fn write_input(client: RawFd, target: &mut File, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        match target.write(data) {
            Ok(n) => {
                data = &data[n..];
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
        let pollfd = |fd, events| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let mut fds = [
            pollfd(target.as_raw_fd(), libc::POLLOUT),
            pollfd(client, libc::POLLRDHUP),
        ];
        unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if fds[0].revents == 0 && fds[1].revents != 0 {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::thread::JoinHandle;
    use std::time::Instant;

    fn request(json: &str, overloaded: bool) -> (UnixStream, JoinHandle<()>) {
        crate::process::tests::start_reaper();
        let (mut host, guest) = UnixStream::pair().unwrap();
        let handler = std::thread::spawn(move || handle_connection(guest.into(), overloaded));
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

    fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::new();
        send_frame(&mut frame, kind, payload).unwrap();
        frame
    }

    fn stdout(frames: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let frames = frames.iter().filter(|(kind, _)| *kind == FRAME_STDOUT);
        frames.flat_map(|(_, data)| data.clone()).collect()
    }

    #[test]
    fn input_is_passed_on_up_to_its_end() {
        let (mut host, handler) = request(r#"{"cmd":["cat"],"stdin":true}"#, false);
        let input: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let mut writer = host.try_clone().unwrap();
        let sent = input.clone();
        std::thread::spawn(move || {
            for chunk in sent.chunks(30_000) {
                writer.write_all(&frame(FRAME_STDIN, chunk)).unwrap();
            }
            writer.write_all(&frame(FRAME_STDIN, b"")).unwrap();
        });
        let frames = read_frames(&mut host);
        assert_eq!(exit_code(&frames), 0);
        assert!(stdout(&frames) == input);
        handler.join().unwrap();
    }

    #[test]
    fn a_command_that_ignores_its_input_ends_normally() {
        let (mut host, handler) = request(r#"{"cmd":["sleep","0.3"],"stdin":true}"#, false);
        let mut writer = host.try_clone().unwrap();
        let input = std::thread::spawn(move || {
            while writer.write_all(&frame(FRAME_STDIN, &[0; 30_000])).is_ok() {}
        });
        assert_eq!(exit_code(&read_frames(&mut host)), 0);
        handler.join().unwrap();
        input.join().unwrap();
    }

    /// Read until the output contains `text`.
    fn expect(host: &mut UnixStream, text: &str) -> String {
        host.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut seen = String::new();
        while !seen.contains(text) {
            let (kind, data) = read_frame(host).unwrap_or_else(|| panic!("ended: {seen:?}"));
            assert_eq!(kind, FRAME_STDOUT, "{seen:?}");
            seen.push_str(&String::from_utf8_lossy(&data));
        }
        seen
    }

    fn type_in(host: &mut UnixStream, text: &[u8]) {
        host.write_all(&frame(FRAME_STDIN, text)).unwrap();
    }

    #[test]
    fn a_shell_has_a_terminal_and_ends_despite_background_jobs() {
        let (mut host, handler) = request(r#"{"shell":true,"stdin":true,"tty":[33,101]}"#, false);
        type_in(&mut host, b"stty size; sleep 20 & echo ready-$((1+1))\n");
        assert!(expect(&mut host, "ready-2").contains("33 101"));
        host.write_all(&frame(FRAME_RESIZE, &[0, 40, 0, 120]))
            .unwrap();
        type_in(&mut host, b"stty size; echo again-$((1+1))\n");
        assert!(expect(&mut host, "again-2").contains("40 120"));
        let start = Instant::now();
        // Twice, since bash may warn about running jobs the first time.
        type_in(&mut host, b"exit 4\nexit 4\n");
        assert_eq!(exit_code(&read_frames(&mut host)), 4);
        handler.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn disconnect_ends_the_shell_also_while_the_pty_is_full() {
        for fill in [false, true] {
            let (mut host, handler) = request(r#"{"shell":true,"stdin":true,"tty":[0,0]}"#, false);
            type_in(
                &mut host,
                b"stty raw -echo; echo pid=$$= go; exec sleep 30\n",
            );
            let seen = expect(&mut host, "= go\n");
            let pid: i32 = seen
                .split("pid=")
                .find_map(|s| s.split('=').next()?.parse().ok())
                .unwrap();
            assert!(process::is_running(pid));
            if fill {
                host.set_write_timeout(Some(Duration::from_millis(300)))
                    .unwrap();
                // Nobody reads this; stop once everything in between is full.
                while host.write_all(&frame(FRAME_STDIN, &[b'x'; 4096])).is_ok() {}
            }
            let start = Instant::now();
            drop(host);
            handler.join().unwrap();
            assert!(start.elapsed() < Duration::from_secs(5));
            assert!(!process::is_running(pid));
        }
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
            crate::signal::run_workload(cmd).unwrap()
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
