//! Standard streams of the workload.
//!
//! The workload runs on pipes, or on a PTY if the VM has a terminal. A thread
//! copies what it writes to the console, which the hypervisor stores in the
//! VM's log file on the host. `chvm logs` and a foreground `chvm run` read it
//! there. So the output needs no client, cannot be held up by a slow one, and
//! is complete once the VM is off.
//!
//! The console also carries the messages of the kernel and of init. To tell
//! them apart, output is written in records:
//!
//! ```text
//! 0x1e  key (8)  stream (1)  length (3 hex digits)  data
//! ```
//!
//! The key is the start of the random one announced at boot, see
//! [`crate::signal::announce_exit_key`]; a record is thus not confused with
//! anything else that is written to the console. A record is written at once and
//! is small enough for the kernel to pass it on in one piece, so its own
//! messages can only come between two records.
//!
//! NOTE: Keep in sync with chvm-lib/src/console/records.rs
//!
//! Input comes from the client of `chvm run -i` over vsock.

use std::fs::File;
use std::io::BufReader;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use crate::cmdline_parser::StdioConfig;
use crate::exec_handler::{relay_input, send_frame, FRAME_ERROR};
use crate::process::Stream;
use crate::pty;
use crate::user::User;

const RECORD_START: u8 = 0x1e;
const RECORD_KEY_LEN: usize = 8;
const HEADER_LEN: usize = 1 + RECORD_KEY_LEN + 1 + 3;
/// The kernel splits longer writes to a terminal.
const MAX_RECORD: usize = 2048;
const MAX_DATA: usize = MAX_RECORD - HEADER_LEN;

const STDOUT: u8 = b'O';
const STDERR: u8 = b'E';
/// Why init could not run the workload.
const FAILURE: u8 = b'F';

/// How long a client that is to provide the input may take to connect.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the start of the workload waits for the client's terminal. It works
/// without, only what is typed until then may look odd.
const TERMINAL_TIMEOUT: Duration = Duration::from_secs(10);
/// Once all processes are gone, output is complete after this much silence. A
/// PTY passes on what was written to it with a slight delay.
const QUIET: Duration = Duration::from_millis(50);
/// Limit for writing the remaining output before powering off.
const FINISH_TIMEOUT: Duration = Duration::from_secs(5);

fn record(key: &str, stream: u8, data: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(HEADER_LEN + data.len());
    record.push(RECORD_START);
    record.extend_from_slice(&key.as_bytes()[..RECORD_KEY_LEN.min(key.len())]);
    record.push(stream);
    record.extend_from_slice(format!("{:03x}", data.len()).as_bytes());
    record.extend_from_slice(data);
    record
}

/// Write to the console directly, as stdout has a buffer that would split
/// records.
fn write_record(stream: u8, data: &[u8]) {
    let record = record(crate::signal::exit_key(), stream, data);
    let written = unsafe {
        libc::write(
            libc::STDOUT_FILENO,
            record.as_ptr().cast(),
            record.len() as _,
        )
    };
    // Nothing can be done about a console that does not work.
    let _ = written;
}

/// Tell the user why the workload does not run.
pub fn report_failure(message: &str) {
    let message = format!("{message}\n");
    write_record(FAILURE, &message.as_bytes()[..message.len().min(MAX_DATA)]);
}

/// The input of the workload, until a client has taken it or it is closed.
enum Input {
    None,
    Pipe(File),
    Terminal(File),
}

fn input() -> MutexGuard<'static, Input> {
    static INPUT: Mutex<Input> = Mutex::new(Input::None);
    INPUT.lock().unwrap_or_else(|e| e.into_inner())
}

static CLIENT_CONNECTED: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// If a client with a terminal is about to connect, wait for it. It has then
/// switched its terminal to raw mode, so that keys reach the workload at once.
pub fn wait_for_terminal(config: &StdioConfig) {
    if !config.client || !config.terminal {
        return;
    }
    let (connected, changed) = &CLIENT_CONNECTED;
    let connected = connected.lock().unwrap_or_else(|e| e.into_inner());
    let waited = changed.wait_timeout_while(connected, TERMINAL_TIMEOUT, |connected| !*connected);
    if waited.is_ok_and(|(_, timeout)| timeout.timed_out()) {
        eprintln!("[init] Warning: No client has connected, starting without");
    }
}

/// The workload's end of its standard streams.
pub struct WorkloadStdio {
    stdin: Option<OwnedFd>,
    stdout: OwnedFd,
    stderr: OwnedFd,
    terminal: bool,
}

/// Create the workload's streams and start logging its output. From here on,
/// clients can send input.
pub fn prepare(config: &StdioConfig) -> std::io::Result<WorkloadStdio> {
    let (stdio, input_end, outputs) = create(config)?;
    let claimable = config.client && matches!(input_end, Input::Pipe(_));
    *input() = input_end;
    if claimable {
        crate::signal::spawn_thread("input-timeout", || {
            std::thread::sleep(CLIENT_TIMEOUT);
            // A client that has connected has taken it.
            *input() = Input::None;
        });
    }

    let quit = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if quit < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let log = LOG.get_or_init(|| Log {
        quit: unsafe { OwnedFd::from_raw_fd(quit) },
        done: Mutex::new(false),
        finished: Condvar::new(),
    });
    std::thread::Builder::new()
        .name("log".into())
        .spawn(move || {
            copy_output(outputs, log.quit.as_raw_fd(), write_record);
            *log.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
            log.finished.notify_all();
        })?;
    Ok(stdio)
}

fn create(config: &StdioConfig) -> std::io::Result<(WorkloadStdio, Input, Vec<Stream>)> {
    if config.terminal {
        let (master, slave) = pty::open()?;
        if let Some((rows, cols)) = config.size {
            pty::set_size(&master, rows, cols);
        }
        let output = Stream::new(master.try_clone()?, STDOUT);
        let stdio = WorkloadStdio {
            stdin: Some(slave.try_clone()?.into()),
            stdout: slave.try_clone()?.into(),
            stderr: slave.into(),
            terminal: true,
        };
        return Ok((stdio, Input::Terminal(master), vec![output]));
    }

    let (stdin, input) = if config.stdin {
        let (read, write) = pipe()?;
        set_nonblocking(write.as_raw_fd());
        (Some(read), Input::Pipe(write.into()))
    } else {
        (None, Input::None)
    };
    let (stdout, stdout_write) = pipe()?;
    let (stderr, stderr_write) = pipe()?;
    let stdio = WorkloadStdio {
        stdin,
        stdout: stdout_write,
        stderr: stderr_write,
        terminal: false,
    };
    let outputs = vec![Stream::new(stdout, STDOUT), Stream::new(stderr, STDERR)];
    Ok((stdio, input, outputs))
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

pub fn set_nonblocking(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
}

impl WorkloadStdio {
    /// Let `cmd` run on these streams, in a session of its own.
    pub fn connect(self, cmd: &mut Command) {
        cmd.stdin(self.stdin.map_or_else(Stdio::null, Stdio::from))
            .stdout(self.stdout)
            .stderr(self.stderr);
        pty::new_session(cmd, self.terminal);
    }

    /// Give the streams to the user. Images commonly log by opening
    /// /dev/stdout, which checks the permissions of what is behind it.
    pub fn give_to(&self, user: &User) {
        let fds = self.stdin.iter().chain([&self.stdout, &self.stderr]);
        for fd in fds {
            user.own(fd.as_raw_fd());
        }
    }
}

struct Log {
    /// Eventfd: all processes have ended.
    quit: OwnedFd,
    done: Mutex<bool>,
    finished: Condvar,
}

static LOG: OnceLock<Log> = OnceLock::new();

/// Wait until everything the workload has written is on the console. All
/// processes must have ended.
pub fn finish_log() {
    let Some(log) = LOG.get() else {
        return;
    };
    let one = 1u64;
    unsafe { libc::write(log.quit.as_raw_fd(), (&raw const one).cast(), 8) };
    let done = log.done.lock().unwrap_or_else(|e| e.into_inner());
    let _ = log
        .finished
        .wait_timeout_while(done, FINISH_TIMEOUT, |done| !*done);
}

/// Pass the output to `sink` until all streams are closed. Processes that the
/// workload leaves behind may keep them open, so once `quit` is readable, stop
/// when nothing more comes.
fn copy_output(mut streams: Vec<Stream>, quit: RawFd, mut sink: impl FnMut(u8, &[u8])) {
    let mut quitting = false;
    let mut buf = [0u8; MAX_DATA];
    while streams.iter().any(Stream::is_open) {
        let pollfd = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = vec![pollfd(if quitting { -1 } else { quit })];
        fds.extend(streams.iter().map(|s| pollfd(s.fd())));
        let timeout = if quitting {
            QUIET.as_millis() as i32
        } else {
            -1
        };
        match unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } {
            0 => return,
            // EINTR, or a transient ENOMEM.
            -1 => {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            _ => {}
        }
        quitting |= fds[0].revents != 0;
        for (stream, _) in (streams.iter_mut().zip(&fds[1..])).filter(|(_, fd)| fd.revents != 0) {
            let n = stream.read(&mut buf);
            if n > 0 {
                sink(stream.tag(), &buf[..n]);
            }
        }
    }
}

/// Pass what a client sends on to the workload.
///
/// When the client of a pipe goes away, the workload sees the end of its input,
/// as there will be no other client. A terminal stays open.
pub fn serve_input(mut client: BufReader<File>) {
    *(CLIENT_CONNECTED.0.lock()).unwrap_or_else(|e| e.into_inner()) = true;
    CLIENT_CONNECTED.1.notify_all();
    let taken = {
        let mut input = input();
        match &*input {
            Input::Terminal(master) => master.try_clone().map(|master| (master, true)).ok(),
            Input::Pipe(_) => match std::mem::replace(&mut *input, Input::None) {
                Input::Pipe(pipe) => Some((pipe, false)),
                _ => None,
            },
            Input::None => None,
        }
    };
    match taken {
        Some((target, terminal)) => relay_input(&mut client, Some(target), terminal),
        None => {
            let message = b"the command does not take input any more";
            let _ = send_frame(client.get_mut(), FRAME_ERROR, message);
        }
    }
}

/// Make the console pass on output unchanged. By default it would turn every
/// newline into CR LF.
pub fn set_console_raw() {
    unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDOUT_FILENO, &mut termios) == 0 {
            libc::cfmakeraw(&mut termios);
            libc::tcsetattr(libc::STDOUT_FILENO, libc::TCSANOW, &termios);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::{self, Kind};
    use std::io::Write;
    use std::time::Instant;

    const PLAIN: StdioConfig = StdioConfig {
        stdin: false,
        terminal: false,
        client: false,
        size: None,
    };

    /// Run a script on the streams. Returns its stdout and stderr.
    fn run(config: &StdioConfig, script: &str, typed: &[u8]) -> [Vec<u8>; 2] {
        crate::process::tests::start_reaper();
        let (stdio, input, outputs) = create(config).unwrap();
        let quit = unsafe { OwnedFd::from_raw_fd(libc::eventfd(0, libc::EFD_CLOEXEC)) };
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        stdio.connect(&mut cmd);
        let child = process::spawn(&mut cmd, Kind::Normal).unwrap();
        drop(cmd);
        match input {
            Input::Pipe(mut f) => f.write_all(typed).unwrap(),
            Input::Terminal(ref f) => {
                (&*f).write_all(typed).unwrap();
            }
            Input::None => {}
        }
        std::thread::scope(|scope| {
            scope.spawn(|| {
                child.wait();
                let one = 1u64.to_ne_bytes();
                unsafe { libc::write(quit.as_raw_fd(), one.as_ptr().cast(), 8) };
            });
            let mut output = [Vec::new(), Vec::new()];
            copy_output(outputs, quit.as_raw_fd(), |stream, data| {
                output[usize::from(stream == STDERR)].extend_from_slice(data);
            });
            output
        })
    }

    #[test]
    fn records_fit_into_one_write() {
        let record = record("0123456789abcdef", STDERR, &[0xff; MAX_DATA]);
        assert_eq!(record.len(), MAX_RECORD);
        assert_eq!(&record[..HEADER_LEN], b"\x1e01234567E7f3");
    }

    #[test]
    fn output_is_complete_and_separated() {
        let [out, err] = run(
            &PLAIN,
            "head -c 1000000 /dev/zero; printf 'a\\r\\n' >&2",
            b"",
        );
        assert_eq!(out, vec![0; 1_000_000]);
        assert_eq!(err, b"a\r\n");
    }

    #[test]
    fn a_background_process_holding_the_streams_does_not_block() {
        let start = Instant::now();
        let [out, _] = run(&PLAIN, "sleep 20 & echo hi", b"");
        assert_eq!(out, b"hi\n");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn stdin_is_empty_or_what_is_sent() {
        assert_eq!(run(&PLAIN, "cat; echo end", b"")[0], b"end\n");
        let config = StdioConfig {
            stdin: true,
            ..PLAIN
        };
        assert_eq!(run(&config, "cat", b"\x00\x01data")[0], b"\x00\x01data");
    }

    #[test]
    fn a_terminal_is_the_controlling_one_and_has_its_size() {
        let config = StdioConfig {
            terminal: true,
            size: Some((33, 101)),
            ..PLAIN
        };
        let script = "stty size </dev/tty; stty -echo; read x; echo \"got $x\" >&2";
        let [out, err] = run(&config, script, b"typed\n");
        let out = String::from_utf8_lossy(&out);
        assert!(out.contains("33 101\r\n"), "{out:?}");
        assert!(out.ends_with("got typed\r\n"), "{out:?}");
        assert!(err.is_empty());
    }
}
