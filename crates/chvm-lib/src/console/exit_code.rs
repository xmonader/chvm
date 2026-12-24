//! How the workload of a VM ended, as reported in the VM's console log.
//!
//! Guest init writes `CHVM_EXIT_KEY=<key>` before it runs anything, with a key
//! that is random for each boot, and `CHVM_EXIT_CODE=<key>:<n>` (0..=255,
//! 128+signal for a death by signal) as its last output before powering off.
//!
//! Processes in the guest can write to the console too. The key keeps chvm from
//! taking a line that one of them happens to print, such as from the log of
//! another VM, for the end of a VM that then crashes. A workload that wants to deceive can
//! still find the key in init's memory, but it could as well exit with the code
//! of its choice.
//!
//! NOTE: Keep in sync with chvm-init/src/signal.rs

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const KEY_PREFIX: &[u8] = b"CHVM_EXIT_KEY=";
const CODE_PREFIX: &[u8] = b"CHVM_EXIT_CODE=";
const KEY_LEN: usize = 16;
/// The longest of what can follow a prefix: a key, a colon and three digits.
const MAX_VALUE_LEN: usize = KEY_LEN + 4;

/// Only messages of a booting kernel come before the key.
const HEAD: u64 = 1024 * 1024;
/// The code is the last thing the guest writes, and the log can be huge.
const TAIL: u64 = 64 * 1024;

/// The exit code in the console log of one run. `None` means that the guest
/// never got that far, e.g. because it crashed or was killed.
pub fn read(console_log: &Path) -> Option<i32> {
    let mut log = File::open(console_log).ok()?;
    let mut head = Vec::new();
    (&log).take(HEAD).read_to_end(&mut head).ok()?;
    let key = complete_lines(&head)?.find_map(parse_key)?;

    let len = log.metadata().ok()?.len();
    log.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut tail = Vec::new();
    log.read_to_end(&mut tail).ok()?;
    let code = complete_lines(&tail)?
        .rev()
        .filter_map(parse_code)
        .find_map(|(its_key, code)| (its_key == key).then_some(code));
    code
}

/// Whether a line is meant for chvm and not for its users.
pub fn is_marker(line: &[u8]) -> bool {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    parse_key(line).is_some() || parse_code(line).is_some()
}

/// Whether a line that starts like this may still become a marker.
pub fn may_become_marker(start: &[u8]) -> bool {
    [KEY_PREFIX, CODE_PREFIX].iter().any(|prefix| {
        prefix.starts_with(start)
            || start.strip_prefix(*prefix).is_some_and(|value| {
                let value = value.strip_suffix(b"\r").unwrap_or(value);
                value.len() <= MAX_VALUE_LEN
                    && value.iter().all(|b| b.is_ascii_hexdigit() || *b == b':')
            })
    })
}

/// The lines that have been written completely, without their ends.
fn complete_lines(log: &[u8]) -> Option<impl DoubleEndedIterator<Item = &[u8]>> {
    let end = log.iter().rposition(|b| *b == b'\n')?;
    let lines = log[..end].split(|b| *b == b'\n');
    Some(lines.map(|line| line.strip_suffix(b"\r").unwrap_or(line)))
}

pub(super) fn parse_key(line: &[u8]) -> Option<&[u8]> {
    line.strip_prefix(KEY_PREFIX).filter(|key| is_key(key))
}

fn parse_code(line: &[u8]) -> Option<(&[u8], i32)> {
    let (key, code) = line.strip_prefix(CODE_PREFIX)?.split_at_checked(KEY_LEN)?;
    let digits = code.strip_prefix(b":")?;
    if !is_key(key) || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let code: u8 = std::str::from_utf8(digits).ok()?.parse().ok()?;
    Some((key, code.into()))
}

fn is_key(key: &[u8]) -> bool {
    key.len() == KEY_LEN && key.iter().all(u8::is_ascii_hexdigit)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "CHVM_EXIT_KEY=0123456789abcdef\n";

    fn read_log(log: &[u8]) -> Option<i32> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.log");
        std::fs::write(&path, log).unwrap();
        read(&path)
    }

    #[test]
    fn only_a_complete_marker_with_the_key_of_the_boot_counts() {
        let code = |value: &str| format!("CHVM_EXIT_CODE={value}\n");
        let (seven, two) = (code("0123456789abcdef:7"), code("0123456789abcdef:2"));
        let foreign = code("fedcba9876543210:0");
        for (output, expected) in [
            (String::new(), None),
            ("no marker\n".into(), None),
            (seven.clone(), Some(7)),
            (seven.replace('\n', "\r\n"), Some(7)),
            (format!("{two}{seven}[ 1.0] reboot\n$ "), Some(7)),
            // Printed by the workload.
            (foreign.clone(), None),
            (format!("{seven}{foreign}"), Some(7)),
            (code("0"), None),
            (format!("CHVM_EXIT_KEY=fedcba9876543210\n{foreign}"), None),
            // Possibly cut short.
            (seven.trim_end().into(), None),
            // Not a line of its own, or not a valid code.
            (format!("x {seven}"), None),
            (code("0123456789abcdef:7 "), None),
            (code("0123456789abcdef:"), None),
            (code("0123456789abcdef:+1"), None),
            (code("0123456789abcdef:256"), None),
            (code("0123456789abcdef"), None),
        ] {
            let log = format!("[ 0.1] Linux\r\n{KEY}{output}");
            assert_eq!(read_log(log.as_bytes()), expected, "{output:?}");
        }
        assert_eq!(read_log(seven.as_bytes()), None, "no key");
        assert_eq!(read(Path::new("/nonexistent")), None);
    }

    #[test]
    fn a_huge_or_binary_log_is_no_problem() {
        let mut log = KEY.as_bytes().to_vec();
        log.extend(b"\xff\x00\n".repeat(1024 * 1024));
        log.extend(b"CHVM_EXIT_CODE=0123456789abcdef:5\n\xc3\x28");
        assert_eq!(read_log(&log), Some(5));
    }
}
