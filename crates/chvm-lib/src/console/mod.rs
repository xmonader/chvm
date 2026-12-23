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
//! The raw-mode guard and splice loop are ported from
//! `vsock/proxy.rs::interactive_session` (the `chvm attach` path) — kept
//! separate so the two paths can evolve independently.

use std::path::{Path, PathBuf};

use tokio::fs::OpenOptions;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::debug;

use crate::error::{ChvmError, Result};

/// Byte that detaches from the serial console (Ctrl-Q, minicom-style).
const EXIT_BYTE: u8 = 0x11;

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

/// Attach the local terminal to the serial console PTY at `pty_path`.
///
/// Runs until the user presses Ctrl-Q, stdin/stdout closes, or the PTY
/// returns EIO (which is what a serial port does when the VM has shut down
/// and cloud-hypervisor closed the PTY master). The terminal is always
/// restored to its original mode, including on panic-free error returns.
pub async fn console(pty_path: &Path) -> Result<()> {
    let pty = OpenOptions::new()
        .read(true)
        .write(true)
        .open(pty_path)
        .await
        .map_err(|e| {
            ChvmError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "failed to open serial console PTY {}: {e}",
                    pty_path.display()
                ),
            ))
        })?;

    eprintln!("Connected to serial console. Press Ctrl-Q to exit.");

    // Set terminal to raw mode so keystrokes are passed through unprocessed.
    // The guard restores the original settings when the splice ends.
    let _raw_guard = RawModeGuard::enable();

    let (mut pty_read, mut pty_write) = tokio::io::split(pty);

    // PTY -> stdout: ends on EOF or EIO (VM shut down).
    let pty_to_stdout = tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        loop {
            match pty_read.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let mut stdout = tokio::io::stdout();
                    if stdout.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    let _ = stdout.flush().await;
                }
                Err(e) if e.raw_os_error() == Some(libc::EIO) => {
                    eprintln!("\r\n[serial console closed: VM shut down]");
                    break;
                }
                Err(e) => {
                    debug!(error = %e, "serial console read failed");
                    break;
                }
            }
        }
    });

    // stdin -> PTY: ends on EOF or Ctrl-Q.
    let stdin_to_pty = tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        let mut stdin = tokio::io::stdin();
        loop {
            match stdin.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = &buf[..n];
                    let exit_at = chunk.iter().position(|b| *b == EXIT_BYTE);
                    let end = exit_at.unwrap_or(chunk.len());
                    if pty_write.write_all(&chunk[..end]).await.is_err() {
                        break;
                    }
                    if exit_at.is_some() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let _ = tokio::select! {
        r = pty_to_stdout => r,
        r = stdin_to_pty => r,
    };

    // _raw_guard is dropped here, restoring terminal settings.
    eprintln!("Disconnected from serial console.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
