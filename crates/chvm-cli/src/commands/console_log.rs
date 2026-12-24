//! Reading a VM's console log while it grows.

use std::fs::File;
use std::io::{ErrorKind, Read, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chvm_lib::console::records::{Demux, Source};
use chvm_lib::vm::state::RuntimeState;
use chvm_lib::vm::VmManager;

/// Most to read at once, so that a huge log is not held in memory.
const CHUNK: usize = 256 * 1024;

type Sink<'a> = &'a mut dyn FnMut(Source, &[u8]) -> Result<()>;

/// A console log, read from its beginning. Continues with the new log if the VM
/// is started again.
pub struct ConsoleLog {
    path: PathBuf,
    current: Option<Current>,
}

struct Current {
    file: File,
    demux: Demux,
    changes: Changes,
}

impl ConsoleLog {
    pub fn of(manager: &VmManager, state: &RuntimeState) -> Self {
        let path = match &state.vm_config.log_path {
            Some(path) => PathBuf::from(path),
            None => manager.paths.vm_dir(&state.id).join("console.log"),
        };
        Self::new(path)
    }

    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            current: None,
        }
    }

    /// Pass everything there is to `sink`, and then what is added for as long
    /// as `grows` says that there may be more. It is asked every `interval`.
    pub fn copy(
        &mut self,
        mut grows: impl FnMut() -> bool,
        interval: Duration,
        sink: Sink,
    ) -> Result<()> {
        loop {
            // Asked before reading, or the last output could be missed.
            let more = grows();
            let asked = Instant::now();
            loop {
                self.read_new(sink)?;
                let Some(left) = interval.checked_sub(asked.elapsed()).filter(|_| more) else {
                    break;
                };
                match &self.current {
                    Some(current) => current.changes.wait(left),
                    None => std::thread::sleep(left),
                }
            }
            if !more {
                return self.finish(sink);
            }
        }
    }

    /// Everything written since the last call.
    fn read_new(&mut self, sink: Sink) -> Result<()> {
        loop {
            self.read_current(sink)?;
            let Some(next) = self.next_file()? else {
                return Ok(());
            };
            // The VM has ended before its log was replaced, so this is all.
            self.read_current(sink)?;
            self.finish(sink)?;
            self.current = Some(Current {
                // Before the first read, so that no change is missed.
                changes: Changes::of(&self.path),
                file: next,
                demux: Demux::default(),
            });
        }
    }

    fn read_current(&mut self, sink: Sink) -> Result<()> {
        let Some(current) = &mut self.current else {
            return Ok(());
        };
        let mut chunk = vec![0; CHUNK];
        loop {
            match current.file.read(&mut chunk) {
                Ok(0) => return Ok(()),
                Ok(n) => current.demux.push(&chunk[..n], sink)?,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// The log if it is not open yet, or has been replaced by that of a new run.
    fn next_file(&self) -> Result<Option<File>> {
        let next = match File::open(&self.path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if let Some(current) = &self.current {
            let (old, new) = (current.file.metadata()?, next.metadata()?);
            if (old.dev(), old.ino()) == (new.dev(), new.ino()) {
                return Ok(None);
            }
        }
        Ok(Some(next))
    }

    fn finish(&mut self, sink: Sink) -> Result<()> {
        match &mut self.current {
            Some(current) => current.demux.finish(sink),
            None => Ok(()),
        }
    }
}

/// Wakes up when a file changes. Without inotify, of which a user can only have
/// so many, all waits take their full time.
struct Changes(Option<OwnedFd>);

impl Changes {
    fn of(path: &Path) -> Self {
        let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return Self(None);
        };
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Self(None);
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let events = libc::IN_MODIFY | libc::IN_CLOSE_WRITE | libc::IN_MOVE_SELF;
        let watch = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), events) };
        Self((watch >= 0).then_some(fd))
    }

    fn wait(&self, timeout: Duration) {
        let Some(fd) = &self.0 else {
            return std::thread::sleep(timeout);
        };
        let mut poll = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = timeout.as_millis() as i32 + 1;
        if unsafe { libc::poll(&mut poll, 1, millis) } > 0 {
            let mut events = [0u8; 4096];
            while unsafe { libc::read(poll.fd, events.as_mut_ptr().cast(), events.len()) } > 0 {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const KEY: &[u8] = b"CHVM_EXIT_KEY=0123456789abcdef\n";

    fn record(text: &str) -> Vec<u8> {
        format!("\x1e01234567O{:03x}{text}", text.len()).into_bytes()
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            let name = format!("chvm-log-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn new_output(log: &mut ConsoleLog) -> String {
        let mut output = Vec::new();
        let mut sink = |source, data: &[u8]| {
            if source == Source::Stdout {
                output.extend_from_slice(data);
            }
            Ok(())
        };
        log.read_new(&mut sink).unwrap();
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn follows_a_growing_and_then_replaced_log() {
        let dir = TestDir::new("replaced");
        let path = dir.0.join("console.log");
        let mut log = ConsoleLog::new(path.clone());
        assert_eq!(new_output(&mut log), "");

        let mut file = File::create(&path).unwrap();
        file.write_all(&[KEY, &record("one\n")].concat()).unwrap();
        assert_eq!(new_output(&mut log), "one\n");
        file.write_all(&record("two\n")).unwrap();
        assert_eq!(new_output(&mut log), "two\n");
        assert_eq!(new_output(&mut log), "");

        file.write_all(&record("end\n")).unwrap();
        std::fs::rename(&path, dir.0.join("console.log.1")).unwrap();
        std::fs::write(&path, [KEY, &record("new\n")].concat()).unwrap();
        assert_eq!(new_output(&mut log), "end\nnew\n");
    }

    #[test]
    fn copying_ends_with_everything_once_the_log_does_not_grow_any_more() {
        let dir = TestDir::new("end");
        let path = dir.0.join("console.log");
        std::fs::write(&path, [KEY, &record("a")].concat()).unwrap();
        let mut asked = 0;
        let grows = || {
            asked += 1;
            // Written just before the VM is found to have ended.
            let mut file = File::options().append(true).open(&path).unwrap();
            file.write_all(&record("b")).unwrap();
            asked < 3
        };
        let mut output = Vec::new();
        let mut log = ConsoleLog::new(path.clone());
        let mut sink = |_, data: &[u8]| {
            output.extend_from_slice(data);
            Ok(())
        };
        log.copy(grows, Duration::from_millis(10), &mut sink)
            .unwrap();
        assert_eq!(output, b"abbb");
    }
}
