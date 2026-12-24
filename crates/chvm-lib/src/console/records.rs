//! What is in a VM's console log.
//!
//! The log is what the guest writes to its virtio console: messages of the
//! kernel and of guest init as plain text, and the output of the workload in
//! records:
//!
//! ```text
//! 0x1e  key (8)  stream (1)  length (3 hex digits)  data
//! ```
//!
//! The key is the start of the one init announces before anything else, see
//! [`super::exit_code`]. Without it, nothing counts as a record.
//!
//! NOTE: Keep in sync with chvm-init/src/workload.rs

use std::io::Result;

use super::exit_code::{is_marker, may_become_marker, parse_key};

const START: u8 = 0x1e;
const KEY_LEN: usize = 8;
const HEADER_LEN: usize = 1 + KEY_LEN + 1 + 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Stdout,
    Stderr,
    /// Why guest init could not run the workload.
    Failure,
    /// The kernel and guest init, without the markers meant for chvm and
    /// without carriage returns.
    Boot,
}

/// Splits the log of one run, given in pieces of any size, by source.
///
/// Everything is passed on as soon as it is clear what it is; at most a header
/// or marker is held back. The guest can write anything, but no input needs
/// more memory than that.
#[derive(Default)]
pub struct Demux {
    key: Option<Vec<u8>>,
    header: Vec<u8>,
    /// The record being read and how much of it is missing.
    record: Option<(Source, usize)>,
    text: MarkerFilter,
}

impl Demux {
    pub fn push(
        &mut self,
        mut data: &[u8],
        sink: &mut dyn FnMut(Source, &[u8]) -> Result<()>,
    ) -> Result<()> {
        while !data.is_empty() {
            if let Some((source, missing)) = self.record {
                let (now, rest) = data.split_at(missing.min(data.len()));
                sink(source, now)?;
                self.record = Some((source, missing - now.len())).filter(|(_, left)| *left > 0);
                data = rest;
            } else if !self.header.is_empty() {
                let (now, rest) = data.split_at((HEADER_LEN - self.header.len()).min(data.len()));
                self.header.extend_from_slice(now);
                data = rest;
                if self.header.len() == HEADER_LEN {
                    let header = std::mem::take(&mut self.header);
                    if let Some(record) = self.parse_header(&header) {
                        self.record = Some(record).filter(|(_, len)| *len > 0);
                    } else {
                        // Just a byte that looks like a start.
                        self.push_text(&header[..1], sink)?;
                        self.push(&header[1..], sink)?;
                    }
                }
            } else {
                let start = data.iter().position(|b| *b == START);
                let (text, rest) = data.split_at(start.unwrap_or(data.len()));
                self.push_text(text, sink)?;
                if let Some((start, rest)) = rest.split_first() {
                    self.header.push(*start);
                    data = rest;
                } else {
                    data = rest;
                }
            }
        }
        Ok(())
    }

    /// Pass on what was held back, at the end of the log.
    pub fn finish(&mut self, sink: &mut dyn FnMut(Source, &[u8]) -> Result<()>) -> Result<()> {
        let mut rest = std::mem::take(&mut self.text.held);
        rest.append(&mut self.header);
        send_text(rest, sink)
    }

    fn parse_header(&self, header: &[u8]) -> Option<(Source, usize)> {
        let (key, rest) = header[1..].split_at(KEY_LEN);
        if self.key.as_deref() != Some(key) {
            return None;
        }
        let source = match rest[0] {
            b'O' => Source::Stdout,
            b'E' => Source::Stderr,
            b'F' => Source::Failure,
            _ => return None,
        };
        let len = std::str::from_utf8(&rest[1..]).ok()?;
        Some((source, usize::from_str_radix(len, 16).ok()?))
    }

    fn push_text(
        &mut self,
        text: &[u8],
        sink: &mut dyn FnMut(Source, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut output = Vec::new();
        let key = self.text.push(text, &mut output);
        if self.key.is_none() {
            // The first one is init's.
            self.key = key.map(|key| key[..KEY_LEN].to_vec());
        }
        send_text(output, sink)
    }
}

fn send_text(mut text: Vec<u8>, sink: &mut dyn FnMut(Source, &[u8]) -> Result<()>) -> Result<()> {
    text.retain(|b| *b != b'\r');
    if text.is_empty() {
        return Ok(());
    }
    sink(Source::Boot, &text)
}

/// Drops lines consisting of an exit marker. Everything else passes at once,
/// including unfinished lines such as prompts, unless they may still turn out
/// to be a marker.
#[derive(Default)]
struct MarkerFilter {
    held: Vec<u8>,
    /// The current line has been passed in part.
    in_line: bool,
}

impl MarkerFilter {
    /// Returns the exit key if there is one in what was dropped.
    fn push(&mut self, data: &[u8], output: &mut Vec<u8>) -> Option<Vec<u8>> {
        let mut key = None;
        for piece in data.split_inclusive(|b| *b == b'\n') {
            if self.in_line {
                output.extend_from_slice(piece);
                self.in_line = !piece.ends_with(b"\n");
                continue;
            }
            self.held.extend_from_slice(piece);
            if self.held.ends_with(b"\n") {
                if is_marker(&self.held) {
                    key = key.or_else(|| parse_key(self.held.trim_ascii_end()).map(Into::into));
                } else {
                    output.append(&mut self.held);
                }
                self.held.clear();
            } else if !may_become_marker(&self.held) {
                output.append(&mut self.held);
                self.in_line = true;
            }
        }
        key
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "CHVM_EXIT_KEY=0123456789abcdef";

    fn record(stream: char, data: &[u8]) -> Vec<u8> {
        let mut record = format!("\x1e01234567{stream}{:03x}", data.len()).into_bytes();
        record.extend_from_slice(data);
        record
    }

    /// The output by source, for a log cut into chunks of `size`.
    fn split(log: &[u8], size: usize) -> [Vec<u8>; 4] {
        let mut output: [Vec<u8>; 4] = Default::default();
        let mut sink = |source: Source, data: &[u8]| {
            output[source as usize].extend_from_slice(data);
            Ok(())
        };
        let mut demux = Demux::default();
        for chunk in log.chunks(size) {
            demux.push(chunk, &mut sink).unwrap();
        }
        demux.finish(&mut sink).unwrap();
        output
    }

    #[test]
    fn sources_are_separated_however_the_log_is_cut() {
        let fake = "\x1e76543210O003abc";
        let binary: Vec<u8> = (0..=255).collect();
        let log = [
            format!("early {fake}\r\n{KEY}\n[init] sta").as_bytes(),
            &record('O', b"a\r\n"),
            &record('O', &binary),
            // Its own output is no message of the kernel, whatever it says.
            &record('E', format!("\n{KEY}\n").as_bytes()),
            &record('O', b""),
            format!("rting\n{fake}\n\x1e01234567X001\n").as_bytes(),
            &record('F', b"no\n"),
            b"CHVM_EXIT_CODE=0123456789abcdef:0\n\x1e",
        ]
        .concat();
        for size in 1..log.len() {
            let [out, err, failure, boot] = split(&log, size);
            assert_eq!(out, [b"a\r\n", &binary[..]].concat(), "chunks of {size}");
            assert_eq!(err, format!("\n{KEY}\n").as_bytes());
            assert_eq!(failure, b"no\n");
            let expected = format!("early {fake}\n[init] starting\n{fake}\n\x1e01234567X001\n\x1e");
            assert_eq!(String::from_utf8(boot).unwrap(), expected);
        }
    }

    #[test]
    fn a_record_cut_off_by_a_crash_is_shown_as_far_as_it_goes() {
        let mut log = format!("{KEY}\n").into_bytes();
        log.extend(&record('O', b"hello")[..16]);
        assert_eq!(split(&log, 100)[0], b"hel");
    }

    #[test]
    fn only_marker_lines_are_dropped_from_the_boot_log() {
        let code = "CHVM_EXIT_CODE=0123456789abcdef:0";
        let near = format!("CHVM_EXIT\nx {code}\n{code}0x\nCHVM_EXIT_CODE=12\n{code}-\n\n");
        let log = format!("boot\r\n{KEY}\r\n{near}{code}\r\n[init] off\n{code}\n$ ");
        let expected = format!("boot\n{near}[init] off\n$ ");
        for size in 1..log.len() {
            assert_eq!(split(log.as_bytes(), size)[3], expected.as_bytes());
        }
    }

    #[test]
    fn unfinished_lines_are_shown_at_once() {
        let mut filter = MarkerFilter::default();
        let mut output = Vec::new();
        filter.push(b"login: ", &mut output);
        assert_eq!(output, b"login: ");
        let marker = b"CHVM_EXIT_CODE=0123456789abcdef:1\n";
        filter.push(marker, &mut output);
        assert_eq!(output, [b"login: ", &marker[..]].concat());
    }
}
