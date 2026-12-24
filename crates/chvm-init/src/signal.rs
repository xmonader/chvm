use std::cell::Cell;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use nix::sys::signal::Signal;
use nix::unistd::Pid;

use crate::process;

static SHUTDOWN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const SIGTERM_TIMEOUT: Duration = Duration::from_secs(3);
const SIGKILL_TIMEOUT: Duration = Duration::from_secs(1);

/// The most that is set aside of the time given by a shutdown request for what
/// follows the workload: ending all other processes and syncing.
const MAX_SHUTDOWN_RESERVE: Duration = Duration::from_secs(5);
/// Far more than the host asks for, and safe to add to the clock.
const MAX_SHUTDOWN_GRACE: Duration = Duration::from_secs(7 * 86400);

/// Deadlines set by a shutdown request.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Shutdown {
    /// When the workload gets killed.
    kill_at: Instant,
    /// When the VM should be off.
    off_at: Instant,
}

impl Shutdown {
    fn new(now: Instant, grace: Duration) -> Self {
        let grace = grace.min(MAX_SHUTDOWN_GRACE);
        let reserve = (grace / 4).min(MAX_SHUTDOWN_RESERVE);
        Self {
            kill_at: now + (grace - reserve),
            off_at: now + grace,
        }
    }
}

/// How long the processes besides the workload may take to exit after SIGTERM
/// and after SIGKILL, if the VM should be off in `remaining`.
fn child_timeouts(remaining: Option<Duration>) -> (Duration, Duration) {
    let remaining = remaining.unwrap_or(Duration::MAX);
    (
        SIGTERM_TIMEOUT.min(remaining / 2),
        SIGKILL_TIMEOUT.min(remaining / 4),
    )
}

/// The main workload, as seen by a shutdown request.
struct Workload {
    pid: Option<i32>,
    shutdown: Option<Shutdown>,
}

fn workload() -> MutexGuard<'static, Workload> {
    static WORKLOAD: Mutex<Workload> = Mutex::new(Workload {
        pid: None,
        shutdown: None,
    });
    WORKLOAD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run the main workload to completion and return its exit code.
///
/// Takes the command so that init's copies of its streams are closed once it
/// runs.
pub fn run_workload(mut cmd: Command) -> std::io::Result<i32> {
    let child = {
        let mut workload = workload();
        if workload.shutdown.is_some() {
            drop(workload);
            // The thread that took the request is powering off.
            park();
        }
        let child = process::spawn(&mut cmd, process::Kind::Normal)?;
        workload.pid = Some(child.pid());
        child
    };
    drop(cmd);
    Ok(child.wait())
}

/// Shut the VM down within `grace` on behalf of the host: SIGTERM the workload
/// (and SIGHUP an interactive shell), and SIGKILL it if it takes too long. A repeated request can only shorten the
/// time. The main thread then sees it exit and powers
/// off as it always does, so the workload's real status is what gets recorded.
pub fn shutdown_workload(grace: Duration) {
    let shutdown = Shutdown::new(Instant::now(), grace);
    let pid = {
        let mut workload = workload();
        if let Some(earlier) = &mut workload.shutdown {
            if shutdown.off_at < earlier.off_at {
                *earlier = shutdown;
            }
            return;
        }
        workload.shutdown = Some(shutdown);
        workload.pid
    };
    let Some(pid) = pid else {
        // Still booting; the workload never ran.
        poweroff(128 + libc::SIGTERM);
    };

    process::signal_child(pid, libc::SIGTERM, false);
    if process::needs_hangup(pid) {
        process::signal_child(pid, libc::SIGHUP, false);
    }
    // A stopped process only acts on SIGTERM once it is continued.
    process::signal_child(pid, libc::SIGCONT, false);
    while process::is_running(pid) {
        if workload()
            .shutdown
            .is_some_and(|s| Instant::now() >= s.kill_at)
        {
            println!("[init] Workload ignored SIGTERM, killing it");
            process::signal_child(pid, libc::SIGKILL, false);
            return;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn park() -> ! {
    loop {
        unsafe { libc::pause() };
    }
}

/// Block SIGCHLD on the calling thread. Must be called on the main thread
/// before spawning any children so that SIGCHLD is inherited as blocked by
/// all threads, ensuring the reaper thread can reliably catch it via sigtimedwait.
pub fn block_sigchld() {
    let mut mask = nix::sys::signal::SigSet::empty();
    mask.add(nix::sys::signal::Signal::SIGCHLD);
    if let Err(e) =
        nix::sys::signal::sigprocmask(nix::sys::signal::SigmaskHow::SIG_BLOCK, Some(&mask), None)
    {
        eprintln!("[init] Warning: failed to block SIGCHLD: {e}");
    }
}

thread_local! {
    /// Set on threads the VM cannot live without.
    static ESSENTIAL: Cell<bool> = const { Cell::new(false) };
    /// Set on the thread that is powering off.
    static POWERING_OFF: Cell<bool> = const { Cell::new(false) };
}

/// Power off instead of leaving a dead VM behind when an essential thread
/// panics. A panic on the main thread ends PID 1, on which the kernel panics
/// and the VM hangs while still listed as running; without the reaper, no exit
/// would ever be noticed. A panic elsewhere, such as in the handler of one
/// session, ends only that thread.
///
/// The calling (main) thread is marked as essential.
pub fn install_panic_hook() {
    ESSENTIAL.set(true);
    std::panic::set_hook(Box::new(|info| {
        use std::io::Write;
        // Not eprintln, which panics itself if the console is gone.
        let _ = writeln!(std::io::stderr(), "[init] Internal error: {info}");
        if POWERING_OFF.get() {
            kernel_poweroff();
        }
        if ESSENTIAL.get() {
            crate::workload::report_failure("the guest init has crashed");
            poweroff(EXIT_INIT_FAILED);
        }
    }));
}

/// Start a background thread. A failure is logged and costs only the function
/// that the thread provides.
pub fn spawn_thread(name: &str, body: impl FnOnce() + Send + 'static) -> bool {
    let started = std::thread::Builder::new()
        .name(name.into())
        .spawn(body)
        .map_err(|e| eprintln!("[init] Warning: Failed to start {name} thread: {e}"));
    started.is_ok()
}

/// Reap children for the lifetime of the VM. Runs on its own thread, started
/// before anything that spawns processes.
pub fn run_reaper() {
    ESSENTIAL.set(true);
    let mut mask = nix::sys::signal::SigSet::empty();
    mask.add(Signal::SIGCHLD);
    // SIGCHLD stays pending while blocked, so no wakeup is lost; the timeout
    // is only a safety net.
    let timeout = libc::timespec {
        tv_sec: 5,
        tv_nsec: 0,
    };
    loop {
        unsafe { libc::sigtimedwait(mask.as_ref(), std::ptr::null_mut(), &timeout) };
        process::reap_available();
    }
}

/// Poll until all children are reaped or timeout expires. Returns true if none remain.
fn wait_for_children(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if process::reap_for_shutdown() {
            return true;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    false
}

/// Kill interactive shells, send SIGTERM to everything else, wait up to 3s,
/// then SIGKILL stragglers. Hurries if the host wants the VM off sooner.
fn terminate_all_children() {
    let shutdown = workload().shutdown;
    let remaining = shutdown.map(|s| s.off_at.saturating_duration_since(Instant::now()));
    let (sigterm_timeout, sigkill_timeout) = child_timeouts(remaining);
    process::close_for_shutdown();

    println!("[init] Sending SIGTERM to all child processes...");
    let _ = nix::sys::signal::kill(Pid::from_raw(-1), Signal::SIGTERM);

    if wait_for_children(sigterm_timeout) {
        return;
    }

    println!("[init] Sending SIGKILL to remaining child processes...");
    let _ = nix::sys::signal::kill(Pid::from_raw(-1), Signal::SIGKILL);

    wait_for_children(sigkill_timeout);
}

/// Exit code reported when init itself fails before running the workload, as
/// `docker run` does.
pub const EXIT_INIT_FAILED: i32 = 125;

/// Power off because the workload cannot be run, and tell the user why.
pub fn fail(exit_code: i32, message: &str) -> ! {
    eprintln!("[init] Fatal: {message}");
    crate::workload::report_failure(message);
    poweroff(exit_code)
}

/// End all processes, sync, report `exit_code` to the host and power off.
pub fn poweroff(exit_code: i32) -> ! {
    // kill(-1) below would take down the developer's session.
    if cfg!(test) {
        panic!("poweroff({exit_code}) called from a test");
    }

    // Prevent multiple concurrent shutdowns
    // if another thread has already initiated shutdown, just wait indefinitely
    if SHUTDOWN_IN_PROGRESS.swap(true, Ordering::SeqCst) {
        park();
    }

    POWERING_OFF.set(true);

    // Terminate all child processes before unmounting
    terminate_all_children();
    crate::workload::finish_log();

    // Sync filesystems
    unsafe {
        libc::sync();
    }

    // Cleanly, so that the next VM need not recover them.
    crate::disks::unmount_all();

    // Unmount in reverse order
    for path in &["/mnt", "/run", "/tmp", "/dev/pts"] {
        let _ = nix::mount::umount2(*path, nix::mount::MntFlags::MNT_DETACH);
    }

    // This line also ends whatever unfinished line a process left behind, so
    // that the marker is on a line of its own.
    println!("[init] Powering off (exit code: {exit_code})...");
    announce_exit_code(exit_code);
    // Nothing init prints reaches the console from here on.
    kernel_poweroff()
}

/// Random for each boot, see [`announce_exit_key`].
static EXIT_KEY: OnceLock<String> = OnceLock::new();

/// Tell the host the key that the exit marker of this boot will carry. Must
/// come before anything else that could write to the console runs: the host
/// believes the first key it finds.
///
/// Processes in the guest can write to the console too, so a marker alone could
/// be one that they printed, for example from another VM's log, before the VM
/// crashed. The workload's own output is kept apart with the same key, see
/// [`crate::workload`]. No process can read the console, and the key is not in
/// the kernel log either.
/// This is no protection from a workload that wants to lie: root in the guest
/// can read init's memory, or simply exit with another code.
pub fn announce_exit_key() {
    crate::workload::set_console_raw();
    let key = EXIT_KEY.get_or_init(|| format!("{:016x}", random()));
    write_console_line(&format!("CHVM_EXIT_KEY={key}\n"));
    // SYSLOG_ACTION_CONSOLE_ON: undo what write_console_line did.
    unsafe { libc::klogctl(7, std::ptr::null_mut(), 0) };
}

/// Empty if none was announced; the host then believes no marker or record.
pub fn exit_key() -> &'static str {
    EXIT_KEY.get().map_or("", String::as_str)
}

fn random() -> u64 {
    // This early, the default would wait for the kernel to gather entropy.
    const GRND_INSECURE: libc::c_uint = 4;
    let mut value = [0u8; 8];
    let n = unsafe { libc::getrandom(value.as_mut_ptr().cast(), value.len(), GRND_INSECURE) };
    if n == value.len() as isize {
        return u64::from_ne_bytes(value);
    }
    // A kernel before 5.6. Good enough against accidents.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |t| t.as_nanos() as u64)
}

/// The line that tells the host how the workload ended.
/// NOTE: Keep in sync with chvm-lib/src/console/exit_code.rs
fn exit_marker(key: &str, exit_code: i32) -> String {
    format!("CHVM_EXIT_CODE={key}:{}\n", exit_code & 0xff)
}

/// Write a line that no kernel message can land in the middle of, and wait
/// until the host has it. Leaves kernel messages off the console.
fn write_console_line(line: &str) {
    use std::io::Write;

    // Keeps other init threads from writing in between.
    let mut stdout = std::io::stdout().lock();
    let _stderr = std::io::stderr().lock();
    // SYSLOG_ACTION_CONSOLE_OFF: only emergencies.
    unsafe { libc::klogctl(6, std::ptr::null_mut(), 0) };
    let _ = stdout.write_all(line.as_bytes());
    let _ = stdout.flush();
    unsafe { libc::tcdrain(libc::STDOUT_FILENO) };
}

/// Write the exit marker as init's last console output, then send stdout and
/// stderr to /dev/null.
fn announce_exit_code(exit_code: i32) {
    let _stdout = std::io::stdout().lock();
    let _stderr = std::io::stderr().lock();
    write_console_line(&exit_marker(exit_key(), exit_code));
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if null >= 0 {
            libc::dup2(null, libc::STDOUT_FILENO);
            libc::dup2(null, libc::STDERR_FILENO);
        }
    }
}

fn kernel_poweroff() -> ! {
    // Sysrq first; it needs /proc and a kernel with CONFIG_MAGIC_SYSRQ
    if std::fs::write("/proc/sysrq-trigger", b"o").is_ok() {
        std::thread::sleep(Duration::from_millis(100));
    }

    // Unmount remaining
    for path in &["/dev", "/sys", "/proc"] {
        let _ = nix::mount::umount2(*path, nix::mount::MntFlags::MNT_DETACH);
    }

    unsafe {
        libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF);
    }
    park()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    #[test]
    fn exit_marker_is_one_line_with_a_byte_sized_code() {
        for (code, expected) in [(0, "k:0"), (143, "k:143"), (-1, "k:255")] {
            let expected = format!("CHVM_EXIT_CODE={expected}\n");
            assert_eq!(exit_marker("k", code), expected);
        }
    }

    #[test]
    fn shutdown_fits_into_the_time_given() {
        let now = Instant::now();
        for (grace_ms, kill_ms) in [(0, 0), (1000, 750), (5000, 3750), (60_000, 55_000)] {
            let shutdown = Shutdown::new(now, Duration::from_millis(grace_ms));
            assert_eq!(shutdown.kill_at, now + Duration::from_millis(kill_ms));
            assert_eq!(shutdown.off_at, now + Duration::from_millis(grace_ms));
            let reserve = shutdown.off_at - shutdown.kill_at;
            let (term, kill) = child_timeouts(Some(reserve));
            assert!(term + kill <= reserve);
        }
        // Does not overflow.
        Shutdown::new(now, Duration::from_millis(u64::MAX));
        assert_eq!(child_timeouts(None), (SIGTERM_TIMEOUT, SIGKILL_TIMEOUT));
    }

    /// Only one thread should win the shutdown guard.
    #[test]
    fn test_shutdown_guard_only_one_winner() {
        let flag = Arc::new(AtomicBool::new(false));
        let winners = Arc::new(AtomicUsize::new(0));

        let mut handles = vec![];
        for _ in 0..10 {
            let flag = Arc::clone(&flag);
            let winners = Arc::clone(&winners);
            handles.push(std::thread::spawn(move || {
                if !flag.swap(true, Ordering::SeqCst) {
                    winners.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(winners.load(Ordering::SeqCst), 1);
    }
}
