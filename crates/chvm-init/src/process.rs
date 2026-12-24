//! Child process handling for PID 1.
//!
//! Every process init starts goes through [`spawn`], for three reasons:
//!
//! 1. **Signal state.** Init blocks SIGCHLD in every thread so the reaper can
//!    collect it with `sigtimedwait`, and `std::process` children inherit the
//!    mask. A shell with SIGCHLD blocked never wakes from `wait`, so
//!    `sh -c 'cmd & wait'` hangs. The child's mask and dispositions are reset
//!    before exec.
//! 2. **Exit codes.** The reaper calls `waitpid(-1)`, so nobody else can
//!    reliably `wait()`. A child is registered under the same lock the reaper
//!    holds while reaping, so its status can be neither missed nor confused
//!    with that of an earlier process that had the same PID.
//! 3. **Failed execs.** When exec fails, `Command::spawn` waits for the forked
//!    child itself and panics if that wait fails. Holding the lock keeps the
//!    reaper from stealing that child.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// What a child is, which decides how it is treated at shutdown.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Gets SIGTERM and time to exit.
    Normal,
    /// Interactive shell. These ignore SIGTERM, so they are killed outright
    /// instead of making every shutdown run into the SIGTERM timeout.
    Interactive,
}

struct Entry {
    kind: Kind,
    exit_code: Option<i32>,
    /// Eventfd owned by the [`Tracked`] handle, which unregisters the entry
    /// before closing it.
    exit_event: RawFd,
}

struct Registry {
    children: Mutex<HashMap<i32, Entry>>,
    exited: Condvar,
    /// Set once at shutdown; [`spawn`] refuses to start anything after that.
    closed: AtomicBool,
}

type Children = MutexGuard<'static, HashMap<i32, Entry>>;

fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(|| Registry {
        children: Mutex::new(HashMap::new()),
        exited: Condvar::new(),
        closed: AtomicBool::new(false),
    })
}

fn lock_children() -> Children {
    registry()
        .children
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Like [`lock_children`] but gives up, for the shutdown path: it must make
/// progress even if a thread is stuck (or panicked) while holding the lock.
fn try_lock_children(timeout: Duration) -> Option<Children> {
    let deadline = Instant::now() + timeout;
    loop {
        match registry().children.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if Instant::now() >= deadline => return None,
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(5))
            }
        }
    }
}

/// A child whose exit status will be delivered by the reaper.
pub struct Tracked {
    pub child: Child,
    exit_event: OwnedFd,
}

impl Tracked {
    pub fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    /// Block until the child exits. Signal deaths are reported as 128+signal.
    pub fn wait(&self) -> i32 {
        let mut children = lock_children();
        loop {
            match children.get(&self.pid()) {
                Some(Entry {
                    exit_code: Some(code),
                    ..
                }) => return *code,
                Some(_) => {}
                // Unreachable: only Drop unregisters.
                None => return 1,
            }
            children = registry()
                .exited
                .wait(children)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn wait_timeout(&self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        let mut children = lock_children();
        loop {
            if let Some(code) = children.get(&self.pid()).and_then(|e| e.exit_code) {
                return Some(code);
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            children = registry()
                .exited
                .wait_timeout(children, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// End the child's process group: `signal` first, SIGKILL for whatever is
    /// left after `grace`. Does nothing if the child already exited, so that
    /// processes it deliberately left in the background survive.
    pub fn terminate_group(&self, signal: i32, grace: Duration) {
        if !signal_child(self.pid(), signal, true) {
            return;
        }
        let _ = self.wait_timeout(grace);
        // The leader may be gone while members that ignored the signal remain.
        // A PID is not reused while a process group of that number exists.
        unsafe { libc::kill(-self.pid(), libc::SIGKILL) };
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        lock_children().remove(&self.pid());
    }
}

/// Send a signal to a tracked child (or its process group) unless it has been
/// reaped. Done under the lock, so the PID cannot have been reused.
pub fn signal_child(pid: i32, signal: i32, group: bool) -> bool {
    let children = lock_children();
    if children.get(&pid).is_none_or(|e| e.exit_code.is_some()) {
        return false;
    }
    let target = if group { -pid } else { pid };
    unsafe { libc::kill(target, signal) == 0 }
}

/// Whether SIGHUP, as when a terminal is closed, is the way to end a process:
/// it runs on a terminal and ignores SIGTERM, as interactive shells do. Others
/// may take SIGHUP for something else, or not finish their work on SIGTERM.
pub fn needs_hangup(pid: i32) -> bool {
    let read = |file| std::fs::read_to_string(format!("/proc/{pid}/{file}")).unwrap_or_default();
    let ignored = (read("status").lines())
        .find_map(|line| line.strip_prefix("SigIgn:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .unwrap_or(0);
    // After the name, which can contain anything: state, parent, group,
    // session, and the controlling terminal or 0.
    let stat = read("stat");
    let terminal = (stat.rsplit(')').next())
        .and_then(|fields| fields.split_whitespace().nth(4))
        .is_some_and(|terminal| terminal != "0");
    terminal && ignored & (1 << (libc::SIGTERM - 1)) != 0
}

/// Whether a tracked child is still running.
pub fn is_running(pid: i32) -> bool {
    lock_children()
        .get(&pid)
        .is_some_and(|e| e.exit_code.is_none())
}

/// Give a command's child an empty signal mask and default dispositions.
fn reset_signals(cmd: &mut Command) {
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            // SIGKILL, SIGSTOP and libc-internal signals are refused; ignore.
            for sig in 1..=64 {
                libc::signal(sig, libc::SIG_DFL);
            }
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            if libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Start a child with clean signal state and register it with the reaper.
/// This is the only place in init that may call `Command::spawn`.
pub fn spawn(cmd: &mut Command, kind: Kind) -> std::io::Result<Tracked> {
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let exit_event = unsafe { OwnedFd::from_raw_fd(fd) };
    reset_signals(cmd);

    let mut children = lock_children();
    if is_shutting_down() {
        return Err(std::io::Error::other("the VM is shutting down"));
    }
    let child = cmd.spawn()?;
    children.insert(
        child.id() as i32,
        Entry {
            kind,
            exit_code: None,
            exit_event: exit_event.as_raw_fd(),
        },
    );
    drop(children);
    Ok(Tracked { child, exit_event })
}

/// Whether [`spawn`] has been closed for shutdown.
pub fn is_shutting_down() -> bool {
    registry().closed.load(Ordering::SeqCst)
}

/// Refuse new children from now on and kill the interactive shells.
pub fn close_for_shutdown() {
    registry().closed.store(true, Ordering::SeqCst);
    if let Some(children) = try_lock_children(Duration::from_secs(1)) {
        for (pid, entry) in children.iter() {
            if entry.kind == Kind::Interactive && entry.exit_code.is_none() {
                unsafe { libc::kill(*pid, libc::SIGKILL) };
            }
        }
    }
}

/// Reap every child that has exited and publish the status of tracked ones.
/// Orphans are reaped and forgotten. Returns true if no children remain.
pub fn reap_available() -> bool {
    reap_with(Some(lock_children()))
}

/// [`reap_available`] for the shutdown path; see [`try_lock_children`].
pub fn reap_for_shutdown() -> bool {
    reap_with(try_lock_children(Duration::from_millis(200)))
}

fn reap_with(mut children: Option<Children>) -> bool {
    let none_left = loop {
        let mut status = 0;
        // Raw waitpid: nix fails to decode deaths by real-time signals.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid == 0 {
            break false;
        }
        if pid < 0 {
            break true;
        }
        let code = if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else if libc::WIFSIGNALED(status) {
            128 + libc::WTERMSIG(status)
        } else {
            continue;
        };
        if let Some(entry) = children.as_mut().and_then(|c| c.get_mut(&pid)) {
            entry.exit_code = Some(code);
            let one = 1u64;
            unsafe { libc::write(entry.exit_event, (&raw const one).cast(), 8) };
        }
    };
    registry().exited.notify_all();
    none_left
}

/// How a [`pump`] ended.
#[derive(Debug, PartialEq, Eq)]
pub enum PumpEnd {
    Exited(i32),
    /// The sink failed; the child still runs.
    Disconnected,
}

/// An output stream of a child, with the tag handed to the sink.
pub struct Stream {
    file: Option<File>,
    tag: u8,
    /// Bytes that were already buffered when the child exited.
    owed: usize,
}

impl Stream {
    pub fn new(fd: impl Into<OwnedFd>, tag: u8) -> Self {
        Self {
            file: Some(File::from(fd.into())),
            tag,
            owed: 0,
        }
    }

    /// For poll(), which ignores the negative descriptor of a closed stream.
    pub fn fd(&self) -> RawFd {
        self.file.as_ref().map_or(-1, |f| f.as_raw_fd())
    }

    pub fn tag(&self) -> u8 {
        self.tag
    }

    pub fn is_open(&self) -> bool {
        self.file.is_some()
    }

    /// Read what is there once poll() has reported something. Returns 0 if
    /// there was nothing after all, or if the stream has ended and is closed.
    pub fn read(&mut self, buf: &mut [u8]) -> usize {
        let Some(file) = &mut self.file else {
            return 0;
        };
        match file.read(buf) {
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                0
            }
            // A PTY master reports EIO once every slave is closed.
            Ok(0) | Err(_) => {
                self.file = None;
                0
            }
            Ok(n) => {
                self.owed = self.owed.saturating_sub(n);
                n
            }
        }
    }
}

/// After the child exits, output is considered complete once the streams have
/// been silent for this long...
const DRAIN_QUIET: Duration = Duration::from_millis(200);
/// ...or, if a background process keeps writing, after this long.
const DRAIN_MAX: Duration = Duration::from_secs(2);

/// Relay a child's output to `sink` until the child has exited.
///
/// Waiting for end-of-file instead would hang when the command leaves a
/// background process holding its stdout, so the child's exit ends the relay
/// after a short drain. Everything the child itself wrote is delivered.
pub fn pump(
    child: &Tracked,
    streams: &mut [Stream],
    mut sink: impl FnMut(u8, &[u8]) -> std::io::Result<()>,
) -> PumpEnd {
    let mut exited: Option<(i32, Instant)> = None;
    let mut last_output = Instant::now();
    let mut buf = [0u8; 8192];

    loop {
        let mut timeout_ms = -1;
        if let Some((code, exited_at)) = exited {
            let now = Instant::now();
            let quiet_left = (last_output.max(exited_at) + DRAIN_QUIET).duration_since(now);
            let max_left = (exited_at + DRAIN_MAX).duration_since(now);
            let owed = streams.iter().any(|s| s.file.is_some() && s.owed > 0);
            if streams.iter().all(|s| s.file.is_none())
                || quiet_left.is_zero()
                || (max_left.is_zero() && !owed)
            {
                return PumpEnd::Exited(code);
            }
            timeout_ms = quiet_left.as_millis() as i32 + 1;
        }

        let pollfd = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let exit_fd = match exited {
            None => child.exit_event.as_raw_fd(),
            Some(_) => -1,
        };
        let mut fds = vec![pollfd(exit_fd)];
        fds.extend(streams.iter().map(|s| pollfd(s.fd())));
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) } < 0 {
            // EINTR, or a transient ENOMEM.
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }

        if fds[0].revents != 0 {
            exited = Some((child.wait(), Instant::now()));
            for s in streams.iter_mut().filter(|s| s.file.is_some()) {
                let mut pending: libc::c_int = 0;
                unsafe { libc::ioctl(s.fd(), libc::FIONREAD as _, &mut pending) };
                s.owed = pending.max(0) as usize;
            }
        }

        for (stream, pfd) in streams.iter_mut().zip(&fds[1..]) {
            if pfd.revents == 0 {
                continue;
            }
            let n = stream.read(&mut buf);
            if n > 0 {
                if sink(stream.tag, &buf[..n]).is_err() {
                    return PumpEnd::Disconnected;
                }
                last_output = Instant::now();
            }
        }
    }
}

/// Run a helper command to completion, returning its exit code and stderr.
/// Replaces `Command::output`, whose own `wait` would race the reaper.
pub fn run_captured(cmd: &mut Command) -> std::io::Result<(i32, String)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut tracked = spawn(cmd, Kind::Normal)?;
    let mut streams: Vec<Stream> = tracked
        .child
        .stderr
        .take()
        .map(|s| Stream::new(s, 0))
        .into_iter()
        .collect();
    let mut stderr = Vec::new();
    let end = pump(&tracked, &mut streams, |_, data| {
        // Enough for a diagnostic, without letting a tool exhaust memory.
        let room = 64 * 1024usize - stderr.len().min(64 * 1024);
        stderr.extend_from_slice(&data[..data.len().min(room)]);
        Ok(())
    });
    let code = match end {
        PumpEnd::Exited(code) => code,
        PumpEnd::Disconnected => 1,
    };
    Ok((code, String::from_utf8_lossy(&stderr).into_owned()))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::sync::Once;

    /// Stand-in for the PID-1 reaper thread. The test harness's main thread
    /// does not block SIGCHLD, so this polls instead of using sigtimedwait.
    pub fn start_reaper() {
        static START: Once = Once::new();
        START.call_once(|| {
            std::thread::spawn(|| loop {
                reap_available();
                std::thread::sleep(Duration::from_millis(2));
            });
        });
    }

    fn sh(script: &str) -> Command {
        start_reaper();
        let mut cmd = Command::new("/bin/sh");
        // Not inherited, or a background process would hold on to the test
        // run's own output.
        cmd.args(["-c", script])
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    fn pump_script(script: &str) -> (PumpEnd, Vec<u8>, Duration) {
        let mut child = spawn(sh(script).stdout(Stdio::piped()), Kind::Normal).unwrap();
        let mut streams = [Stream::new(child.child.stdout.take().unwrap(), 1)];
        let mut out = Vec::new();
        let start = Instant::now();
        let end = pump(&child, &mut streams, |_, d| {
            out.extend_from_slice(d);
            Ok(())
        });
        (end, out, start.elapsed())
    }

    fn sigblk_of_child(clean: bool) -> u64 {
        start_reaper();
        std::thread::spawn(move || {
            crate::signal::block_sigchld();
            let mut cmd = Command::new("/bin/grep");
            cmd.args(["SigBlk", "/proc/self/status"])
                .stdout(Stdio::piped());
            if !clean {
                // Same registration, without the reset, to prove the premise.
                let _children = lock_children();
                let mut child = cmd.spawn().unwrap();
                let mut text = String::new();
                let mut stdout = child.stdout.take().unwrap();
                stdout.read_to_string(&mut text).unwrap();
                child.wait().unwrap();
                return text;
            }
            let mut child = spawn(&mut cmd, Kind::Normal).unwrap();
            let mut text = String::new();
            let mut stdout = child.child.stdout.take().unwrap();
            stdout.read_to_string(&mut text).unwrap();
            assert_eq!(child.wait(), 0);
            text
        })
        .join()
        .map(|t| u64::from_str_radix(t.split_whitespace().nth(1).unwrap(), 16).unwrap())
        .unwrap()
    }

    #[test]
    fn spawned_child_has_sigchld_unblocked() {
        let sigchld = 1u64 << (libc::SIGCHLD - 1);
        assert_ne!(
            sigblk_of_child(false) & sigchld,
            0,
            "std leaks the parent's mask; without that this test proves nothing"
        );
        assert_eq!(sigblk_of_child(true), 0);
    }

    #[test]
    fn exit_codes_and_signal_deaths_are_reported() {
        assert_eq!(spawn(&mut sh("exit 42"), Kind::Normal).unwrap().wait(), 42);
        let killed = spawn(&mut sh("kill -TERM $$"), Kind::Normal).unwrap();
        assert_eq!(killed.wait(), 128 + libc::SIGTERM);
        // Real-time signals are not representable in nix's WaitStatus.
        let rt = spawn(&mut sh("kill -40 $$"), Kind::Normal).unwrap();
        assert_eq!(rt.wait(), 128 + 40);
    }

    #[test]
    fn failed_exec_is_an_error_even_with_a_busy_reaper() {
        start_reaper();
        for _ in 0..50 {
            let err = spawn(&mut Command::new("/nonexistent"), Kind::Normal)
                .err()
                .unwrap();
            assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        }
    }

    #[test]
    fn only_registered_children_are_remembered() {
        let child = spawn(&mut sh("exit 3"), Kind::Normal).unwrap();
        let pid = child.pid();
        assert_eq!(child.wait(), 3);
        assert!(!is_running(pid));
        assert!(!signal_child(pid, libc::SIGTERM, false));
        drop(child);
        assert!(!lock_children().contains_key(&pid));
    }

    #[test]
    fn pump_does_not_wait_for_background_holder_of_stdout() {
        let (end, out, took) = pump_script("echo hi; sleep 30 & exit 5");
        assert_eq!(end, PumpEnd::Exited(5));
        assert_eq!(out, b"hi\n");
        assert!(took < Duration::from_secs(5), "took {took:?}");
    }

    #[test]
    fn pump_is_bounded_when_background_process_keeps_writing() {
        let (end, _, took) = pump_script(
            "(i=0; while [ $i -lt 100 ]; do echo x; sleep 0.05; i=$((i+1)); done) & exit 0",
        );
        assert_eq!(end, PumpEnd::Exited(0));
        assert!(took < Duration::from_secs(4), "took {took:?}");
    }

    #[test]
    fn pump_delivers_everything_the_child_wrote() {
        let (end, out, _) = pump_script("head -c 3000000 /dev/zero");
        assert_eq!(end, PumpEnd::Exited(0));
        assert_eq!(out.len(), 3_000_000);
    }

    #[test]
    fn pump_waits_for_child_that_closed_its_output() {
        let (end, _, took) = pump_script("exec >&-; sleep 0.5; exit 7");
        assert_eq!(end, PumpEnd::Exited(7));
        assert!(took >= Duration::from_millis(450));
    }

    #[test]
    fn terminate_group_reaches_grandchildren_that_ignore_the_signal() {
        let mut cmd = sh("trap '' TERM; sleep 30 & echo $!; wait; sleep 30");
        cmd.stdout(Stdio::piped()).process_group(0);
        let mut child = spawn(&mut cmd, Kind::Normal).unwrap();
        let mut buf = [0u8; 32];
        let n = child.child.stdout.as_mut().unwrap().read(&mut buf).unwrap();
        let grandchild: i32 = std::str::from_utf8(&buf[..n])
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        child.terminate_group(libc::SIGTERM, Duration::from_millis(100));
        assert_eq!(child.wait(), 128 + libc::SIGKILL);
        let deadline = Instant::now() + Duration::from_secs(5);
        let alive = || {
            // An unreaped zombie of the host's init still answers kill(0).
            std::fs::read_to_string(format!("/proc/{grandchild}/stat"))
                .is_ok_and(|s| !s.contains(") Z "))
        };
        while alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!alive());
    }

    #[test]
    fn run_captured_returns_code_and_stderr() {
        let (code, stderr) = run_captured(&mut sh("echo oops >&2; exit 4")).unwrap();
        assert_eq!((code, stderr.as_str()), (4, "oops\n"));
    }

    #[test]
    fn only_a_process_on_a_terminal_that_ignores_sigterm_needs_a_hangup() {
        for (script, terminal, expected) in [
            ("trap '' TERM; echo; exec sleep 30", true, true),
            ("trap '' TERM; echo; exec sleep 30", false, false),
            (
                "trap 'exit 3' TERM; echo; while :; do sleep 0.1; done",
                true,
                false,
            ),
            ("echo; exec sleep 30", true, false),
        ] {
            let (_master, slave) = crate::pty::open().unwrap();
            let mut cmd = sh(script);
            cmd.stdin(slave).stdout(Stdio::piped());
            crate::pty::new_session(&mut cmd, terminal);
            let mut child = spawn(&mut cmd, Kind::Normal).unwrap();
            // The line comes once the signal is set up.
            let mut line = [0];
            (child.child.stdout.as_mut().unwrap())
                .read_exact(&mut line)
                .unwrap();
            assert_eq!(needs_hangup(child.pid()), expected, "{script} {terminal}");
            signal_child(child.pid(), libc::SIGKILL, true);
            child.wait();
        }
    }
}
