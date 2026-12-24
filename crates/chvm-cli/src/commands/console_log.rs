//! Reading a VM's console log while it grows.

use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use chvm_lib::vm::state::RuntimeState;
use chvm_lib::vm::VmManager;

/// The line guest init reports the exit code with. It is meant for chvm.
const EXIT_MARKER: &[u8] = b"CHVM_EXIT_CODE=";
/// Most to read at once, so that a huge log is not held in memory.
const CHUNK: u64 = 1024 * 1024;

/// A console log, read from its beginning in raw bytes and without the exit
/// marker. Continues with the new log if the VM is started again.
pub struct ConsoleLog {
    path: PathBuf,
    file: Option<File>,
    filter: MarkerFilter,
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
            file: None,
            filter: MarkerFilter::default(),
        }
    }

    /// Everything written since the last call.
    pub fn read_new(&mut self) -> std::io::Result<Vec<u8>> {
        let mut output = Vec::new();
        loop {
            let mut chunk = Vec::new();
            if let Some(file) = &mut self.file {
                file.take(CHUNK).read_to_end(&mut chunk)?;
            }
            if chunk.is_empty() && !self.open_next()? {
                return Ok(output);
            }
            self.filter.push(&chunk, &mut output);
        }
    }

    /// Open the log if it is not open, or has been replaced by that of a new
    /// run. Returns whether there is a new file to read.
    fn open_next(&mut self) -> std::io::Result<bool> {
        let next = match File::open(&self.path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        if let Some(current) = &self.file {
            if current.metadata()?.ino() == next.metadata()?.ino() {
                return Ok(false);
            }
        }
        self.file = Some(next);
        Ok(true)
    }

    /// What is left if the log does not end with a newline.
    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.filter.held)
    }
}

/// Drops lines consisting of the exit marker. Everything else passes at once,
/// including unfinished lines such as prompts, unless they may still turn out
/// to be a marker.
#[derive(Default)]
struct MarkerFilter {
    held: Vec<u8>,
    /// The current line has been passed in part.
    in_line: bool,
}

impl MarkerFilter {
    fn push(&mut self, data: &[u8], output: &mut Vec<u8>) {
        for piece in data.split_inclusive(|b| *b == b'\n') {
            if self.in_line {
                output.extend_from_slice(piece);
                self.in_line = !piece.ends_with(b"\n");
                continue;
            }
            self.held.extend_from_slice(piece);
            if self.held.ends_with(b"\n") {
                if !is_marker(&self.held) {
                    output.append(&mut self.held);
                }
                self.held.clear();
            } else if !may_become_marker(&self.held) {
                output.append(&mut self.held);
                self.in_line = true;
            }
        }
    }
}

fn is_marker(line: &[u8]) -> bool {
    line.strip_prefix(EXIT_MARKER).is_some_and(|value| {
        let value = value.trim_ascii_end();
        !value.is_empty() && value.iter().all(u8::is_ascii_digit)
    })
}

fn may_become_marker(start: &[u8]) -> bool {
    match start.strip_prefix(EXIT_MARKER) {
        Some(value) => {
            let digits = value.strip_suffix(b"\r").unwrap_or(value);
            digits.len() <= 3 && digits.iter().all(u8::is_ascii_digit)
        }
        None => EXIT_MARKER.starts_with(start),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_marker_lines_are_dropped_however_the_log_is_cut() {
        let log = b"boot\xff\r\nCHVM_EXIT\nx CHVM_EXIT_CODE=1\nCHVM_EXIT_CODE=12x\n\n\
                    CHVM_EXIT_CODE=0\r\n[init] off\nCHVM_EXIT_CODE=7\n$ ";
        let expected = b"boot\xff\r\nCHVM_EXIT\nx CHVM_EXIT_CODE=1\nCHVM_EXIT_CODE=12x\n\n\
                         [init] off\n$ ";
        for size in 1..log.len() {
            let mut filter = MarkerFilter::default();
            let mut output = Vec::new();
            for chunk in log.chunks(size) {
                filter.push(chunk, &mut output);
            }
            assert_eq!(output, expected, "chunks of {size}");
        }
    }

    #[test]
    fn prompts_are_shown_at_once() {
        let mut filter = MarkerFilter::default();
        let mut output = Vec::new();
        filter.push(b"login: ", &mut output);
        assert_eq!(output, b"login: ");
        filter.push(b"CHVM_EXIT_CODE=1\n", &mut output);
        assert_eq!(output, b"login: CHVM_EXIT_CODE=1\n");
    }

    #[test]
    fn follows_a_growing_and_then_replaced_log() {
        let dir = std::env::temp_dir().join(format!("chvm-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("console.log");
        let mut log = ConsoleLog::new(path.clone());
        assert!(log.read_new().unwrap().is_empty());

        std::fs::write(&path, b"one\n").unwrap();
        assert_eq!(log.read_new().unwrap(), b"one\n");
        std::fs::write(&path, b"one\ntwo\nCHVM_EX").unwrap();
        assert_eq!(log.read_new().unwrap(), b"two\n");
        assert_eq!(log.finish(), b"CHVM_EX");

        std::fs::rename(&path, dir.join("console.log.1")).unwrap();
        std::fs::write(&path, b"new\n").unwrap();
        assert_eq!(log.read_new().unwrap(), b"new\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
