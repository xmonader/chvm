//! The terminal chvm runs in.

use std::io::{Error, Result};

/// Whether stdin is a terminal.
pub fn on_stdin() -> bool {
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
}

/// Rows and columns, if stdin is a terminal that knows them.
pub fn size() -> Option<(u16, u16)> {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ, &mut ws) != 0 {
            return None;
        }
        (ws.ws_row != 0 && ws.ws_col != 0).then_some((ws.ws_row, ws.ws_col))
    }
}

/// Puts the terminal on stdin into raw mode, so that keystrokes are passed on
/// unprocessed, and restores it when dropped.
///
/// A signal that ends the process would leave it raw: whoever uses this has to
/// catch them.
pub struct RawMode {
    original: libc::termios,
}

impl RawMode {
    /// Fails if stdin is not a terminal.
    pub fn enable() -> Result<Self> {
        unsafe {
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
                return Err(Error::last_os_error());
            }
            let mut raw = original;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                return Err(Error::last_os_error());
            }
            Ok(Self { original })
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
        }
    }
}
