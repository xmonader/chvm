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

/// Reap children for the lifetime of the VM. Runs on its own thread, started
/// before anything that spawns processes.
pub fn run_reaper() {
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

/// Power off the VM.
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

    println!("[init] Powering off (exit code: {exit_code})...");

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

    // Try ACPI poweroff
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .write(true)
        .open("/sys/power/state")
    {
        use std::io::Write;
        println!("[init] Triggering ACPI poweroff...");
        let _ = f.write_all(b"poweroff");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    // Try sysrq poweroff
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .write(true)
        .open("/proc/sysrq-trigger")
    {
        use std::io::Write;
        println!("[init] Triggering sysrq poweroff...");
        let _ = f.write_all(b"o");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    // Unmount remaining
    for path in &["/dev", "/sys", "/proc"] {
        let _ = nix::mount::umount2(*path, nix::mount::MntFlags::MNT_DETACH);
    }

    // Reboot syscall with POWER_OFF
    println!("[init] Triggering reboot syscall poweroff...");
    unsafe {
        libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF);
    }

    // Should not reach here
    println!("[init] Power off failed, halting...");
    loop {
        unsafe {
            libc::pause();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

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
