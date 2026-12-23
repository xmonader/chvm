//! Serial rescue console.
//!
//! The kernel is booted with `console=ttyS0 console=hvc0` and the
//! hypervisor exposes ttyS0 through a PTY that `chvm console` attaches to
//! from the host. To make that port useful even when the main command,
//! networking, or the vsock servers are broken, we spawn a `/bin/sh`
//! session leader with its stdio wired to `/dev/ttyS0`. This is a pure
//! best-effort rescue path: every failure is a silent warning and never
//! blocks boot.

use std::fs::File;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;

use crate::process::{self, Kind, Tracked};

const SERIAL_DEVICE: &str = "/dev/ttyS0";
const RESCUE_SHELL: &str = "/bin/sh";
const RESPAWN_DELAY: Duration = Duration::from_secs(1);

/// Keep a rescue shell running on the serial port.
///
/// Runs on a background thread for the lifetime of the init process. If the
/// shell exits (e.g. the user types `exit` on the console), it is respawned
/// after a short delay so a later `chvm console` always finds a shell. At
/// shutdown it is killed first, and spawning another one is refused.
pub fn run_rescue_shell() {
    if !std::path::Path::new(RESCUE_SHELL).exists() {
        println!("[init] No {RESCUE_SHELL} in this image, serial rescue console disabled");
        return;
    }
    loop {
        // Opened anew for every shell: when a session leader exits, the kernel
        // hangs up its terminal, which invalidates all open descriptors.
        let tty = match open_tty() {
            Ok(tty) => tty,
            // The serial device only exists when the kernel has the 8250
            // driver; without it there is simply no rescue console.
            Err(e) => {
                eprintln!(
                    "[init] Warning: cannot open {SERIAL_DEVICE}, serial rescue console disabled: {e}"
                );
                return;
            }
        };
        match spawn_shell(tty) {
            Ok(shell) => {
                let code = shell.wait();
                if process::is_shutting_down() {
                    return;
                }
                eprintln!("[init] Serial rescue shell exited ({code}), respawning");
            }
            Err(_) if process::is_shutting_down() => return,
            Err(e) => eprintln!("[init] Warning: serial rescue shell failed: {e}"),
        }
        std::thread::sleep(RESPAWN_DELAY);
    }
}

fn open_tty() -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(SERIAL_DEVICE)
}

/// Start `/bin/sh` as a session leader with the terminal as its stdio and
/// controlling terminal, so that Ctrl-C and job control work.
fn spawn_shell(tty: File) -> std::io::Result<Tracked> {
    let mut cmd = Command::new(RESCUE_SHELL);
    cmd.stdin(tty.try_clone()?)
        .stdout(tty.try_clone()?)
        .stderr(tty);
    // SAFETY: pre_exec runs in the forked child before exec; the closure
    // only makes async-signal-safe calls and does not allocate.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // Best-effort: a shell without job control still helps
            libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0);
            Ok(())
        });
    }
    process::spawn(&mut cmd, Kind::Interactive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::Instant;

    #[test]
    fn ctrl_c_interrupts_a_command_in_the_rescue_shell() {
        crate::process::tests::start_reaper();
        let (mut master, slave) = crate::shell_handler::open_pty().unwrap();
        let shell = spawn_shell(slave).unwrap();
        let start = Instant::now();
        master
            .write_all(b"echo ready-$((1+1)); sleep 30\n")
            .unwrap();
        let mut seen = String::new();
        let mut interrupted = false;
        while shell.wait_timeout(Duration::from_millis(50)).is_none() {
            assert!(start.elapsed() < Duration::from_secs(10), "{seen:?}");
            let mut buf = [0u8; 1024];
            if let Ok(n) = master.read(&mut buf) {
                seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            if seen.contains("ready-2") && !interrupted {
                interrupted = true;
                std::thread::sleep(Duration::from_millis(200));
                master.write_all(b"\x03").unwrap();
                std::thread::sleep(Duration::from_millis(200));
                master.write_all(b"exit 6\n").unwrap();
            }
        }
        assert!(interrupted);
        assert_eq!(shell.wait(), 6);
    }
}
