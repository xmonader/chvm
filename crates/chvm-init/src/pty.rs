//! Pseudo-terminals for the workload and for exec sessions.

use std::fs::File;
use std::io::{Error, Result};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

/// Open a new PTY and return its master, which is non-blocking, and slave.
pub fn open() -> Result<(File, File)> {
    let open = |path: &std::ffi::CStr, flags| {
        let flags = flags | libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
        match unsafe { libc::open(path.as_ptr(), flags) } {
            -1 => Err(Error::last_os_error()),
            fd => Ok(unsafe { File::from_raw_fd(fd) }),
        }
    };
    let master = open(c"/dev/ptmx", libc::O_NONBLOCK)?;
    let mut number: libc::c_int = 0;
    let unlock: libc::c_int = 0;
    let fd = master.as_raw_fd();
    if unsafe { libc::ioctl(fd, libc::TIOCGPTN as _, &mut number) } < 0
        || unsafe { libc::ioctl(fd, libc::TIOCSPTLCK as _, &unlock) } < 0
    {
        return Err(Error::last_os_error());
    }
    let path = std::ffi::CString::new(format!("/dev/pts/{number}"))?;
    let slave = open(&path, 0)?;
    Ok((master, slave))
}

/// Set the window size. The foreground process gets SIGWINCH if it changes.
/// Zeros, as from a terminal that does not know its size, are ignored.
pub fn set_size(master: &File, rows: u16, cols: u16) {
    if rows == 0 || cols == 0 {
        return;
    }
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) };
}

/// Run a command in a session of its own. With `terminal`, its stdin becomes
/// the controlling terminal, which job control and Ctrl-C need.
pub fn new_session(cmd: &mut Command, terminal: bool) {
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1
                || (terminal && libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1)
            {
                return Err(Error::last_os_error());
            }
            Ok(())
        });
    }
}
