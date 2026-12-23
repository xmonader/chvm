use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;

use crate::process::{self, Kind, Stream, Tracked};

/// In-band resize escape: \x01RSZ (SOH + "RSZ").
/// NOTE: Keep in sync with RESIZE_MAGIC in chvm-lib/src/vsock/protocol.rs
/// NOTE: see protocol.rs for known limitation with binary stdin data.
const RESIZE_MAGIC: [u8; 4] = [0x01, 0x52, 0x53, 0x5a];
const RESIZE_MSG_LEN: usize = 8;

/// The host sends a resize message in one piece. A magic prefix that is not
/// continued within this time is therefore input, e.g. a typed Ctrl-A.
const PARTIAL_MAGIC_TIMEOUT: Duration = Duration::from_millis(50);

/// How long an abandoned shell gets between SIGHUP and SIGKILL.
const ABANDONED_GRACE: Duration = Duration::from_secs(2);

/// Apply a terminal window size to a PTY master fd.
fn apply_winsize(master_fd: i32, rows: u16, cols: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        if libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws) == -1 {
            eprintln!("TIOCSWINSZ failed: {}", std::io::Error::last_os_error());
        }
    }
}

/// State-machine parser that detects in-band resize messages in a byte stream.
struct ResizeParser {
    buf: [u8; RESIZE_MSG_LEN],
    pos: usize,
}

impl ResizeParser {
    fn new() -> Self {
        Self {
            buf: [0u8; RESIZE_MSG_LEN],
            pos: 0,
        }
    }

    /// Whether the input so far ends in what may be the start of a message.
    fn holds_partial_magic(&self) -> bool {
        (1..RESIZE_MAGIC.len()).contains(&self.pos)
    }

    /// Give up on a partial magic and release it as data.
    fn flush_partial_magic(&mut self, out: &mut Vec<u8>) {
        if self.holds_partial_magic() {
            out.extend_from_slice(&self.buf[..self.pos]);
            self.pos = 0;
        }
    }

    /// Feed a single byte. Returns an action: Forward, Resize, or Buffered.
    /// When a partial magic match fails, returns the buffered bytes via `flush`
    /// followed by re-checking the current byte.
    fn feed(&mut self, byte: u8, out: &mut Vec<u8>) -> Option<(u16, u16)> {
        if self.pos < 4 {
            // Matching magic bytes
            if byte == RESIZE_MAGIC[self.pos] {
                self.buf[self.pos] = byte;
                self.pos += 1;
                return None;
            }
            // Mismatch: flush buffered magic bytes as data
            out.extend_from_slice(&self.buf[..self.pos]);
            self.pos = 0;
            // Check if current byte starts a new match
            if byte == RESIZE_MAGIC[0] {
                self.buf[0] = byte;
                self.pos = 1;
            } else {
                out.push(byte);
            }
            None
        } else {
            // Accumulating payload (rows + cols)
            self.buf[self.pos] = byte;
            self.pos += 1;
            if self.pos == RESIZE_MSG_LEN {
                let rows = u16::from_be_bytes([self.buf[4], self.buf[5]]);
                let cols = u16::from_be_bytes([self.buf[6], self.buf[7]]);
                self.pos = 0;
                if rows == 0 || cols == 0 {
                    None
                } else {
                    Some((rows, cols))
                }
            } else {
                None
            }
        }
    }
}

pub fn handle_shell(conn: OwnedFd, overloaded: bool) {
    let mut conn = File::from(conn);
    if overloaded {
        let _ = writeln!(conn, "too many exec/attach sessions in this VM\r");
        return;
    }
    if let Err(e) = serve_shell(&conn) {
        let _ = writeln!(conn, "{e}\r");
    }
}

fn serve_shell(conn: &File) -> Result<(), Box<dyn std::error::Error>> {
    let (master, slave) = open_pty().map_err(|e| format!("Failed to open PTY: {e}"))?;
    let shell = spawn_shell(slave).map_err(|e| format!("Failed to start shell: {e}"))?;

    let input = conn.try_clone()?;
    let input_master = master.try_clone()?;
    std::thread::scope(|scope| {
        let relay = std::thread::Builder::new().spawn_scoped(scope, || {
            relay_input(&input, input_master);
            // The client is gone. This does nothing if the shell is too.
            shell.terminate_group(libc::SIGHUP, ABANDONED_GRACE);
        });
        if relay.is_err() {
            shell.terminate_group(libc::SIGHUP, ABANDONED_GRACE);
        }

        // Ends when the shell exits, even if background jobs keep the PTY open.
        process::pump(&shell, &mut [Stream::new(master, 0)], None, |_, data| {
            (&*conn).write_all(data)
        });
        // Unblocks relay_input, which may be waiting for the client.
        unsafe { libc::shutdown(conn.as_raw_fd(), libc::SHUT_RDWR) };
        relay.map(|_| ())
    })?;
    Ok(())
}

/// Start an interactive shell on a PTY slave, in a session of its own.
///
/// Takes the slave so that init's copies are closed on return, as the master
/// reports the end of output only once every slave descriptor is gone.
fn spawn_shell(slave: File) -> std::io::Result<Tracked> {
    let shell = ["/bin/bash", "/bin/ash", "/bin/sh"]
        .iter()
        .find(|s| std::path::Path::new(s).exists())
        .unwrap_or(&"/bin/sh");

    let mut cmd = Command::new(shell);
    cmd.arg("-i");
    cmd.envs(crate::helpers::build_env("/root", &[]));
    cmd.env("PS1", "# ");
    cmd.stdin(slave.try_clone()?);
    cmd.stdout(slave.try_clone()?);
    cmd.stderr(slave);

    // Create a new session and set the PTY slave as the controlling terminal
    unsafe {
        cmd.pre_exec(|| {
            // Create a NEW session, make bash the session leader
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // TIOCSCTTY tells the kernel that this PTY slave (already stdin
            // here) is now the controlling terminal of the session. This is
            // necessary for signal handling (e.g. Ctrl-C) to work correctly.
            if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // Not every image has a /root, and a shell in / beats none.
            if libc::chdir(c"/root".as_ptr()) != 0 {
                libc::chdir(c"/".as_ptr());
            }
            Ok(())
        });
    }
    process::spawn(&mut cmd, Kind::Interactive)
}

/// Wait until `fd` is readable. False on timeout.
fn wait_readable(fd: RawFd, timeout: Duration) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut pfd, 1, timeout.as_millis() as libc::c_int) != 0 }
}

/// Write to the PTY without losing sight of the client: a program that does
/// not read its input leaves the PTY full, and a plain write would then block
/// long after the session is over. False once either side is gone.
fn write_input(client: &File, master: &mut File, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        match master.write(data) {
            Ok(n) => {
                data = &data[n..];
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => return false,
        }
        let mut fds = [
            libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            },
            libc::pollfd {
                fd: client.as_raw_fd(),
                events: libc::POLLRDHUP,
                revents: 0,
            },
        ];
        unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if fds[0].revents == 0 && fds[1].revents != 0 {
            return false;
        }
    }
    true
}

/// Copy the client's input to the PTY, applying the resize messages in it,
/// until the client hangs up or the PTY is closed.
fn relay_input(client: &File, mut master: File) {
    let mut client = client;
    let mut buf = [0u8; 4096];
    let mut parser = ResizeParser::new();
    let mut data = Vec::with_capacity(buf.len());
    loop {
        if parser.holds_partial_magic() && !wait_readable(client.as_raw_fd(), PARTIAL_MAGIC_TIMEOUT)
        {
            data.clear();
            parser.flush_partial_magic(&mut data);
            if !write_input(client, &mut master, &data) {
                return;
            }
        }
        let n = match client.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        data.clear();
        for &byte in &buf[..n] {
            if let Some((rows, cols)) = parser.feed(byte, &mut data) {
                // Pass on what was typed before the resize first
                if !write_input(client, &mut master, &data) {
                    return;
                }
                data.clear();
                apply_winsize(master.as_raw_fd(), rows, cols);
            }
        }
        if !write_input(client, &mut master, &data) {
            return;
        }
    }
}

/// Open a new PTY and return its master, which is non-blocking, and slave.
pub fn open_pty() -> Result<(File, File), Box<dyn std::error::Error>> {
    unsafe {
        let master_fd = libc::open(
            c"/dev/ptmx".as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        );
        if master_fd < 0 {
            return Err(format!("open /dev/ptmx: {}", std::io::Error::last_os_error()).into());
        }

        // Get pts number
        let mut pts_num: libc::c_int = 0;
        if libc::ioctl(master_fd, libc::TIOCGPTN as _, &mut pts_num) < 0 {
            libc::close(master_fd);
            return Err("TIOCGPTN failed".into());
        }

        // Unlock
        let mut unlock: libc::c_int = 0;
        if libc::ioctl(master_fd, libc::TIOCSPTLCK as _, &mut unlock) < 0 {
            libc::close(master_fd);
            return Err("TIOCSPTLCK failed".into());
        }

        let slave_path = format!("/dev/pts/{pts_num}\0");
        let slave_fd = libc::open(
            slave_path.as_ptr() as _,
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        if slave_fd < 0 {
            libc::close(master_fd);
            return Err(format!("open slave: {}", std::io::Error::last_os_error()).into());
        }

        let master = std::fs::File::from_raw_fd(master_fd);
        let slave = std::fs::File::from_raw_fd(slave_fd);

        Ok((master, slave))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::thread::JoinHandle;
    use std::time::Instant;

    fn attach() -> (UnixStream, JoinHandle<()>) {
        crate::process::tests::start_reaper();
        let (host, guest) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let handler = std::thread::spawn(move || handle_shell(guest.into(), false));
        (host, handler)
    }

    /// Read until the output contains `text`.
    fn expect(host: &mut UnixStream, text: &str) -> String {
        let mut seen = String::new();
        let mut buf = [0u8; 4096];
        while !seen.contains(text) {
            let n = host.read(&mut buf).expect("timed out");
            assert_ne!(n, 0, "closed before {text:?}: {seen:?}");
            seen.push_str(&String::from_utf8_lossy(&buf[..n]));
        }
        seen
    }

    #[test]
    fn exit_ends_the_session_despite_background_jobs() {
        let (mut host, handler) = attach();
        host.write_all(&[0x01, 0x52, 0x53, 0x5a, 0, 33, 0, 101])
            .unwrap();
        host.write_all(b"stty size; sleep 20 & echo ready-$((1+1))\n")
            .unwrap();
        assert!(expect(&mut host, "ready-2").contains("33 101"));
        let start = Instant::now();
        // Twice, since bash may warn about running jobs the first time.
        host.write_all(b"exit\nexit\n").unwrap();
        // The host sees end of file although it did not close its side.
        let mut rest = Vec::new();
        host.read_to_end(&mut rest).unwrap();
        handler.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn disconnect_ends_the_shell_and_the_handler() {
        let (mut host, handler) = attach();
        host.write_all(b"echo pid=$$= end-$((1+1))\n").unwrap();
        let seen = expect(&mut host, "end-2");
        let pid: i32 = seen
            .split("pid=")
            .find_map(|s| s.split('=').next()?.parse().ok())
            .unwrap();
        assert!(process::is_running(pid));
        let start = Instant::now();
        drop(host);
        handler.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!process::is_running(pid));
    }

    #[test]
    fn disconnect_is_noticed_while_the_pty_is_full() {
        let (mut host, handler) = attach();
        host.write_all(b"stty raw -echo; echo go; exec sleep 30\n")
            .unwrap();
        expect(&mut host, "go\n");
        host.set_write_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        // Nobody reads this; stop once everything in between is full.
        while host.write_all(&[b'x'; 4096]).is_ok() {}
        let start = Instant::now();
        drop(host);
        handler.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn lone_ctrl_a_is_delivered_without_further_input() {
        let (mut host, handler) = attach();
        host.write_all(b"stty raw -echo; echo go; head -c 1 | od -An -tx1; stty sane\n")
            .unwrap();
        expect(&mut host, "go\n");
        host.write_all(&[0x01]).unwrap();
        expect(&mut host, "01");
        drop(host);
        handler.join().unwrap();
    }

    #[test]
    fn test_resize_constants_match_protocol() {
        // These bytes must match encode_resize() output in chvm-lib/src/vsock/protocol.rs
        // If this test fails, the two crates have diverged.
        assert_eq!(RESIZE_MAGIC, [0x01, 0x52, 0x53, 0x5a]); // SOH + "RSZ"
        assert_eq!(RESIZE_MSG_LEN, 8); // 4 magic + 2 rows + 2 cols
    }

    #[test]
    fn test_parser_passes_through_normal_data() {
        let mut parser = ResizeParser::new();
        let mut out = Vec::new();
        let data = b"hello world";
        for &b in data {
            assert!(parser.feed(b, &mut out).is_none());
        }
        assert_eq!(out, data);
    }

    #[test]
    fn test_parser_detects_resize_message() {
        let mut parser = ResizeParser::new();
        let mut out = Vec::new();
        let msg: [u8; 8] = [0x01, 0x52, 0x53, 0x5a, 0x00, 24, 0x00, 80];
        let mut resize = None;
        for &b in &msg {
            if let Some(r) = parser.feed(b, &mut out) {
                resize = Some(r);
            }
        }
        assert_eq!(resize, Some((24, 80)));
        assert!(out.is_empty());
    }

    #[test]
    fn test_parser_handles_partial_magic_mismatch() {
        let mut parser = ResizeParser::new();
        let mut out = Vec::new();
        // Start of magic then diverge: 0x01, 0x52, then 0x41 (not 0x53)
        let data = [0x01, 0x52, 0x41];
        for &b in &data {
            parser.feed(b, &mut out);
        }
        assert_eq!(out, &[0x01, 0x52, 0x41]);
    }

    #[test]
    fn test_parser_handles_split_across_reads() {
        let mut parser = ResizeParser::new();
        let msg: [u8; 8] = [0x01, 0x52, 0x53, 0x5a, 0x00, 30, 0x00, 120];

        // Feed first 3 bytes
        let mut out = Vec::new();
        for &b in &msg[..3] {
            assert!(parser.feed(b, &mut out).is_none());
        }
        assert!(out.is_empty());

        // Feed remaining 5 bytes
        let mut resize = None;
        for &b in &msg[3..] {
            if let Some(r) = parser.feed(b, &mut out) {
                resize = Some(r);
            }
        }
        assert_eq!(resize, Some((30, 120)));
        assert!(out.is_empty());
    }

    #[test]
    fn test_parser_0x01_in_normal_data() {
        let mut parser = ResizeParser::new();
        let mut out = Vec::new();
        // 0x01 followed by non-magic byte
        let data = [0x41, 0x01, 0x42];
        for &b in &data {
            parser.feed(b, &mut out);
        }
        assert_eq!(out, &[0x41, 0x01, 0x42]);
    }

    #[test]
    fn test_parser_back_to_back_resize() {
        let mut parser = ResizeParser::new();
        let mut out = Vec::new();
        let msg1: [u8; 8] = [0x01, 0x52, 0x53, 0x5a, 0x00, 24, 0x00, 80];
        let msg2: [u8; 8] = [0x01, 0x52, 0x53, 0x5a, 0x00, 40, 0x00, 132];

        let mut resizes = Vec::new();
        for &b in msg1.iter().chain(msg2.iter()) {
            if let Some(r) = parser.feed(b, &mut out) {
                resizes.push(r);
            }
        }
        assert_eq!(resizes, vec![(24, 80), (40, 132)]);
        assert!(out.is_empty());
    }

    #[test]
    fn test_parser_data_around_resize() {
        let mut parser = ResizeParser::new();
        let mut out = Vec::new();
        let msg: [u8; 8] = [0x01, 0x52, 0x53, 0x5a, 0x00, 24, 0x00, 80];

        // "AB" + resize + "CD"
        let mut resizes = Vec::new();
        for &b in [0x41, 0x42]
            .iter()
            .chain(msg.iter())
            .chain([0x43, 0x44].iter())
        {
            if let Some(r) = parser.feed(b, &mut out) {
                resizes.push(r);
            }
        }
        assert_eq!(resizes, vec![(24, 80)]);
        assert_eq!(out, &[0x41, 0x42, 0x43, 0x44]);
    }
}
