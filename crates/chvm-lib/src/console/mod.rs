//! Interactive serial console client (rescue path).
//!
//! cloud-hypervisor is launched with `--serial pty`; it allocates a PTY and
//! reports the slave path through the API socket (`vm.info` →
//! `config.serial.file`). The guest kernel is booted with
//! `console=ttyS0 console=hvc0`, so kernel messages and early panics are
//! visible on the serial port even when guest init or the vsock path is
//! broken, and chvm-init spawns a rescue `/bin/sh` on `/dev/ttyS0`.
//!
//! This module is the client side of that path:
//!
//! - [`serial_pty_path`] asks a running VMM for its serial PTY path.
//! - [`console`] splices the local terminal to the PTY: stdin goes to the
//!   serial port, serial output goes to stdout, Ctrl-Q exits, and the
//!   terminal is restored via a drop guard.
//!
//! The raw-mode guard is a copy of the one in `vsock/proxy.rs` (the `chvm
//! attach` path), kept separate so the two paths can evolve independently.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest};
use tokio::signal::unix::{signal, SignalKind};

use crate::error::{ChvmError, Result};

/// Byte that detaches from the serial console (Ctrl-Q, minicom-style).
const EXIT_BYTE: u8 = 0x11;

/// Input to hold for a guest that is not reading. Far more than anyone types,
/// so only piped input ever has to wait.
const MAX_PENDING_INPUT: usize = 1024 * 1024;

/// Extract the workload's exit code from a VM's console log.
///
/// Guest init writes `CHVM_EXIT_CODE=<n>` (0..=255, 128+signal for a death by
/// signal) as its last output before powering off. Returns the value of the
/// last such line; a line must be terminated, and contain nothing else.
/// `None` means the guest never got that far, e.g. it crashed, was killed, or
/// has an init that predates the marker.
///
/// The workload writes to the same log and can print the marker itself, but
/// not after init has. Code that must not be fooled should only trust the
/// result once the VMM has exited on its own.
pub fn parse_exit_code(console_log: &[u8]) -> Option<i32> {
    // What follows the last newline is an unterminated line.
    let end = console_log.iter().rposition(|b| *b == b'\n')?;
    console_log[..end].rsplit(|b| *b == b'\n').find_map(|line| {
        let digits = line
            .strip_suffix(b"\r")
            .unwrap_or(line)
            .strip_prefix(b"CHVM_EXIT_CODE=")?;
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let code: u8 = std::str::from_utf8(digits).ok()?.parse().ok()?;
        Some(code.into())
    })
}

/// RAII guard that puts the local terminal into raw mode and restores the
/// original settings on drop. Returns `None` when stdin is not a TTY.
struct RawModeGuard {
    original: libc::termios,
}

impl RawModeGuard {
    fn enable() -> Option<Self> {
        unsafe {
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
                return None;
            }
            let mut raw = original;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(Self { original })
        }
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
        }
    }
}

/// Query a running VMM for the PTY path of its serial console.
///
/// `api_socket` is the VM's cloud-hypervisor API socket (e.g.
/// `<state_dir>/api.sock`). Fails with a clear error when the VM is not
/// running (socket unreachable) or the VMM was not launched with
/// `--serial pty`.
pub async fn serial_pty_path(api_socket: &Path) -> Result<PathBuf> {
    let socket = api_socket.to_str().ok_or_else(|| {
        ChvmError::ApiError(format!(
            "API socket path is not valid UTF-8: {}",
            api_socket.display()
        ))
    })?;
    crate::hypervisor::api::serial_pty_path(socket).await
}

/// Open the VM's end of the serial line and claim it for this process.
///
/// Two clients would each receive a random part of the output, hence the
/// lock. It is on the PTY itself, so it is per VM and goes away with us.
fn open_pty(path: &Path) -> Result<AsyncFd<File>> {
    let with_context = |e: std::io::Error| {
        ChvmError::Io(std::io::Error::new(
            e.kind(),
            format!("failed to open serial console PTY {}: {e}", path.display()),
        ))
    };
    let pty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(with_context)?;
    if unsafe { libc::flock(pty.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = std::io::Error::last_os_error();
        return Err(if e.kind() == std::io::ErrorKind::WouldBlock {
            ChvmError::Other("the serial console is in use by another `chvm console`".into())
        } else {
            with_context(e)
        });
    }
    // SAFETY: the `AsyncFd` owns the file, which therefore stays open, and it is
    // only ever borrowed immutably, so its descriptor never changes.
    unsafe { AsyncFd::register(pty) }.map_err(|e| with_context(e.into()))
}

/// Why the relay between the terminal and the serial line ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    Detached,
    InputClosed,
    OutputClosed,
    VmClosed,
}

/// Relay between the serial line and the local input and output.
///
/// All directions are independent: output arrives while nothing is typed, and
/// [`EXIT_BYTE`] works even if the guest does not read its input.
async fn relay(
    pty: &AsyncFd<File>,
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> std::io::Result<End> {
    let mut from_pty = [0u8; 4096];
    let mut from_input = [0u8; 4096];
    let mut to_pty: Vec<u8> = Vec::new();
    let mut input_open = true;

    loop {
        if !input_open && to_pty.is_empty() {
            return Ok(End::InputClosed);
        }
        tokio::select! {
            read = pty.async_io(Interest::READABLE, |mut f| f.read(&mut from_pty)) => {
                let n = match read {
                    // A hung-up line reads as end of file or as EIO
                    Ok(0) => return Ok(End::VmClosed),
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => return Ok(End::VmClosed),
                    Err(e) => return Err(e),
                    Ok(n) => n,
                };
                if output.write_all(&from_pty[..n]).await.is_err()
                    || output.flush().await.is_err()
                {
                    return Ok(End::OutputClosed);
                }
            }
            written = pty.async_io(Interest::WRITABLE, |mut f| f.write(&to_pty)),
                if !to_pty.is_empty() =>
            {
                match written {
                    Ok(n) => drop(to_pty.drain(..n)),
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => return Ok(End::VmClosed),
                    Err(e) => return Err(e),
                }
            }
            read = input.read(&mut from_input), if input_open && to_pty.len() < MAX_PENDING_INPUT => {
                let typed = &from_input[..read.unwrap_or(0)];
                if typed.is_empty() {
                    input_open = false;
                }
                match typed.iter().position(|b| *b == EXIT_BYTE) {
                    None => to_pty.extend_from_slice(typed),
                    Some(at) => {
                        // Pass on what was typed before it, if the guest
                        // takes it right away.
                        to_pty.extend_from_slice(&typed[..at]);
                        let _ = pty.get_ref().write(&to_pty);
                        return Ok(End::Detached);
                    }
                }
            }
        }
    }
}

/// Attach the local terminal to the serial console PTY at `pty_path`.
///
/// Runs until the user presses Ctrl-Q, stdin or stdout closes, the VM shuts
/// down, or SIGINT, SIGTERM or SIGHUP arrives, and returns the exit code for
/// the process: 0, or 128+signal. The terminal is restored in every case.
///
/// Fails if another client is attached to the same VM.
///
/// A read of stdin may still be blocked in a runtime thread afterwards, so the
/// caller should end the process with `std::process::exit`.
pub async fn console(pty_path: &Path) -> Result<i32> {
    let pty = open_pty(pty_path)?;

    // Before raw mode, so that no signal can end us without restoring it
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;

    eprintln!("Connected to serial console. Press Ctrl-Q to exit.");

    // Set terminal to raw mode so keystrokes are passed through unprocessed.
    let raw_guard = RawModeGuard::enable();
    let end = tokio::select! {
        end = relay(&pty, tokio::io::stdin(), tokio::io::stdout()) => Ok(end),
        _ = interrupt.recv() => Err(libc::SIGINT),
        _ = terminate.recv() => Err(libc::SIGTERM),
        _ = hangup.recv() => Err(libc::SIGHUP),
    };
    drop(raw_guard);

    let code = match end {
        Ok(end) => {
            if end? == End::VmClosed {
                eprintln!("\n[serial console closed: VM shut down]");
            }
            0
        }
        Err(signal) => 128 + signal,
    };
    eprintln!("Disconnected from serial console.");
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::FromRawFd;
    use std::time::Duration;

    /// A PTY as the hypervisor sets it up: raw, with the master on its side.
    fn hypervisor_pty() -> (File, PathBuf) {
        let (mut master, mut slave) = (-1, -1);
        let mut name = [0u8; 64];
        unsafe {
            let mut raw: libc::termios = std::mem::zeroed();
            libc::cfmakeraw(&mut raw);
            let ok = libc::openpty(
                &mut master,
                &mut slave,
                name.as_mut_ptr().cast(),
                &raw,
                std::ptr::null(),
            );
            assert_eq!(ok, 0);
            libc::close(slave);
            let path = std::ffi::CStr::from_bytes_until_nul(&name).unwrap();
            (
                File::from_raw_fd(master),
                PathBuf::from(path.to_str().unwrap()),
            )
        }
    }

    async fn within<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .expect("console relay is stuck")
    }

    #[tokio::test]
    async fn both_directions_work_while_the_other_is_idle() {
        let (mut vm, path) = hypervisor_pty();
        let pty = open_pty(&path).unwrap();
        let (mut keyboard, input) = tokio::io::duplex(64);
        let (output, mut screen) = tokio::io::duplex(64);
        let relay = tokio::spawn(async move { relay(&pty, input, output).await });

        let mut buf = [0u8; 16];
        vm.write_all(b"boot").unwrap();
        let n = within(screen.read(&mut buf)).await.unwrap();
        assert_eq!(&buf[..n], b"boot");

        keyboard.write_all(b"ls\r").await.unwrap();
        let typed = tokio::task::spawn_blocking(move || {
            let n = vm.read(&mut buf).unwrap();
            (vm, buf[..n].to_vec())
        });
        let (vm, typed) = within(typed).await.unwrap();
        assert_eq!(typed, b"ls\r");

        keyboard.write_all(b"x\x11y").await.unwrap();
        assert_eq!(within(relay).await.unwrap().unwrap(), End::Detached);
        drop(vm);
    }

    #[tokio::test]
    async fn detach_works_when_the_guest_does_not_read() {
        let (_vm, path) = hypervisor_pty();
        let pty = open_pty(&path).unwrap();
        let mut input = vec![b'x'; 200_000];
        input.push(EXIT_BYTE);
        let end = within(relay(&pty, &input[..], tokio::io::sink())).await;
        assert_eq!(end.unwrap(), End::Detached);
    }

    #[tokio::test]
    async fn vm_shutdown_ends_the_relay() {
        let (vm, path) = hypervisor_pty();
        let pty = open_pty(&path).unwrap();
        let (_keyboard, input) = tokio::io::duplex(64);
        let relay = tokio::spawn(async move { relay(&pty, input, tokio::io::sink()).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(vm);
        assert_eq!(within(relay).await.unwrap().unwrap(), End::VmClosed);
    }

    #[tokio::test]
    async fn second_client_is_refused_until_the_first_leaves() {
        let (_vm, path) = hypervisor_pty();
        let first = open_pty(&path).unwrap();
        let err = open_pty(&path).unwrap_err();
        assert!(err.to_string().contains("in use"), "{err}");
        drop(first);
        assert!(open_pty(&path).is_ok());
    }

    #[test]
    fn exit_code_is_taken_from_the_last_complete_line() {
        let cases: &[(&[u8], Option<i32>)] = &[
            (b"", None),
            (b"no marker\n", None),
            (b"CHVM_EXIT_CODE=0\n", Some(0)),
            (b"boot\r\nCHVM_EXIT_CODE=143\r\n", Some(143)),
            (
                b"CHVM_EXIT_CODE=1\nCHVM_EXIT_CODE=2\n[ 1.0] reboot: Power down\n",
                Some(2),
            ),
            // Unterminated, so possibly cut short.
            (b"CHVM_EXIT_CODE=1", None),
            (b"CHVM_EXIT_CODE=7\nCHVM_EXIT_CODE=1", Some(7)),
            // Not a line of its own, or not a valid code.
            (b"x CHVM_EXIT_CODE=1\n", None),
            (b"CHVM_EXIT_CODE=1 \n", None),
            (b"CHVM_EXIT_CODE=\n", None),
            (b"CHVM_EXIT_CODE=+1\n", None),
            (b"CHVM_EXIT_CODE=256\n", None),
            // Binary output around the marker.
            (b"\xff\xfe\x00\nCHVM_EXIT_CODE=5\n\xc3\x28", Some(5)),
            (b"CHVM_EXIT_CODE=\xff\n", None),
        ];
        for (log, expected) in cases {
            assert_eq!(
                parse_exit_code(log),
                *expected,
                "{:?}",
                String::from_utf8_lossy(log)
            );
        }
    }
}
