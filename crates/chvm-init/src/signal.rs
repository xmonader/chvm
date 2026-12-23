use std::cell::Cell;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nix::sys::signal::Signal;
use nix::unistd::Pid;

use crate::process;

static SHUTDOWN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const SIGTERM_TIMEOUT: Duration = Duration::from_secs(3);
const SIGKILL_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the workload may take to exit after a shutdown request. The host's
/// own deadline for the VM to disappear must be longer than this plus
/// SIGTERM_TIMEOUT and SIGKILL_TIMEOUT.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// The main workload, as seen by a shutdown request.
struct Workload {
    pid: Option<i32>,
    shutdown_requested: bool,
}

fn workload() -> MutexGuard<'static, Workload> {
    static WORKLOAD: Mutex<Workload> = Mutex::new(Workload {
        pid: None,
        shutdown_requested: false,
    });
    WORKLOAD.lock().unwrap_or_else(|e| e.into_inner())
}

/// Run the main workload to completion and return its exit code.
pub fn run_workload(cmd: &mut Command) -> std::io::Result<i32> {
    let child = {
        let mut workload = workload();
        if workload.shutdown_requested {
            drop(workload);
            // The thread that took the request is powering off.
            park();
        }
        let child = process::spawn(cmd, process::Kind::Normal)?;
        workload.pid = Some(child.pid());
        child
    };
    Ok(child.wait())
}

#[cfg(test)]
pub fn workload_started() -> bool {
    workload().pid.is_some()
}

/// Shut the VM down on behalf of the host: SIGTERM the workload, SIGKILL it if
/// it outlives the grace period. The main thread then sees it exit and powers
/// off as it always does, so the workload's real status is what gets recorded.
pub fn shutdown_workload() {
    let pid = {
        let mut workload = workload();
        if std::mem::replace(&mut workload.shutdown_requested, true) {
            return;
        }
        workload.pid
    };
    let Some(pid) = pid else {
        // Still booting; the workload never ran.
        poweroff(128 + libc::SIGTERM);
    };

    process::signal_child(pid, libc::SIGTERM, false);
    // A stopped process only acts on SIGTERM once it is continued.
    process::signal_child(pid, libc::SIGCONT, false);
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    while process::is_running(pid) {
        if Instant::now() >= deadline {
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
/// then SIGKILL stragglers.
fn terminate_all_children() {
    process::close_for_shutdown();

    println!("[init] Sending SIGTERM to all child processes...");
    let _ = nix::sys::signal::kill(Pid::from_raw(-1), Signal::SIGTERM);

    if wait_for_children(SIGTERM_TIMEOUT) {
        return;
    }

    println!("[init] Sending SIGKILL to remaining child processes...");
    let _ = nix::sys::signal::kill(Pid::from_raw(-1), Signal::SIGKILL);

    wait_for_children(SIGKILL_TIMEOUT);
}

/// Exit code reported when init itself fails before running the workload, as
/// `docker run` does.
pub const EXIT_INIT_FAILED: i32 = 125;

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

    // Sync filesystems
    unsafe {
        libc::sync();
    }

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

/// The line that tells the host how the workload ended.
/// NOTE: Keep in sync with parse_exit_code in chvm-lib/src/console/mod.rs
fn exit_marker(exit_code: i32) -> String {
    format!("CHVM_EXIT_CODE={}\n", exit_code & 0xff)
}

/// Write the exit marker as init's last console output, wait until the host
/// has it, then send stdout and stderr to /dev/null.
fn announce_exit_code(exit_code: i32) {
    use std::io::Write;

    // Keeps other init threads from writing in between.
    let mut stdout = std::io::stdout().lock();
    let _stderr = std::io::stderr().lock();
    unsafe {
        // SYSLOG_ACTION_CONSOLE_LEVEL: only emergencies, so that a kernel
        // message cannot land in the middle of the line.
        libc::klogctl(8, std::ptr::null_mut(), 1);
    }
    let _ = stdout.write_all(exit_marker(exit_code).as_bytes());
    let _ = stdout.flush();
    unsafe {
        libc::tcdrain(libc::STDOUT_FILENO);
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
        assert_eq!(exit_marker(0), "CHVM_EXIT_CODE=0\n");
        assert_eq!(exit_marker(143), "CHVM_EXIT_CODE=143\n");
        assert_eq!(exit_marker(-1), "CHVM_EXIT_CODE=255\n");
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
