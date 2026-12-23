//! Resource limits for untrusted image content.

use std::cell::Cell;
use std::io::{self, Read};
use std::rc::Rc;

use tracing::warn;

const MAX_BYTES_VAR: &str = "CHVM_MAX_IMAGE_BYTES";
const MAX_ENTRIES_VAR: &str = "CHVM_MAX_IMAGE_ENTRIES";

/// Tar metadata (headers, long names, pax records) allowed in front of one
/// entry. The tar crate buffers these records in memory.
const MAX_ENTRY_METADATA: u64 = 16 * 1024 * 1024;

/// How much one image may unpack to.
#[derive(Debug, Clone, Copy)]
pub struct ImageLimits {
    pub max_bytes: u64,
    pub max_entries: u64,
}

impl Default for ImageLimits {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024 * 1024,
            max_entries: 5_000_000,
        }
    }
}

impl ImageLimits {
    /// Defaults, overridden by `CHVM_MAX_IMAGE_BYTES` and
    /// `CHVM_MAX_IMAGE_ENTRIES` (plain numbers).
    pub fn from_env() -> Self {
        let default = Self::default();
        let read = |var, default| parse(var, std::env::var(var).ok().as_deref(), default);
        Self {
            max_bytes: read(MAX_BYTES_VAR, default.max_bytes),
            max_entries: read(MAX_ENTRIES_VAR, default.max_entries),
        }
    }
}

fn parse(var: &str, value: Option<&str>, default: u64) -> u64 {
    let Some(value) = value else {
        return default;
    };
    value.trim().parse().unwrap_or_else(|_| {
        warn!("Ignoring invalid {var}={value}, using {default}");
        default
    })
}

/// Counts what has been unpacked so far, across all layers of one image.
pub(crate) struct Meter {
    limits: ImageLimits,
    stream_bytes: Cell<u64>,
    content_bytes: Cell<u64>,
    entries: Cell<u64>,
    metadata_left: Cell<Option<u64>>,
}

impl Meter {
    pub fn new(limits: ImageLimits) -> Rc<Self> {
        Rc::new(Self {
            limits,
            stream_bytes: Cell::new(0),
            content_bytes: Cell::new(0),
            entries: Cell::new(0),
            metadata_left: Cell::new(None),
        })
    }

    /// Count everything read from `inner`, the decompressed tar stream.
    pub fn reader<R: Read>(self: &Rc<Self>, inner: R) -> MeteredReader<R> {
        MeteredReader {
            inner,
            meter: self.clone(),
        }
    }

    /// Run `next`, which advances to the next tar entry, with a cap on the
    /// metadata it may read. The previous entry must be fully consumed.
    pub fn metadata<T>(&self, next: impl FnOnce() -> T) -> T {
        self.metadata_left.set(Some(MAX_ENTRY_METADATA));
        let result = next();
        self.metadata_left.set(None);
        result
    }

    /// Count an entry of `size` bytes. Sparse files can claim far more content
    /// than the stream carries, so sizes are limited separately.
    pub fn count_entry(&self, size: u64) -> io::Result<()> {
        self.entries.set(self.entries.get() + 1);
        if self.entries.get() > self.limits.max_entries {
            return Err(io::Error::other(format!(
                "image has more than {} entries (raise {MAX_ENTRIES_VAR} to allow it)",
                self.limits.max_entries
            )));
        }
        self.count_bytes(&self.content_bytes, size)
    }

    fn count_bytes(&self, counter: &Cell<u64>, n: u64) -> io::Result<()> {
        counter.set(counter.get().saturating_add(n));
        if counter.get() > self.limits.max_bytes {
            return Err(io::Error::other(format!(
                "image unpacks to more than {} bytes (raise {MAX_BYTES_VAR} to allow it)",
                self.limits.max_bytes
            )));
        }
        Ok(())
    }
}

pub(crate) struct MeteredReader<R> {
    inner: R,
    meter: Rc<Meter>,
}

impl<R: Read> Read for MeteredReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.meter.count_bytes(&self.meter.stream_bytes, n as u64)?;
        if let Some(left) = self.meter.metadata_left.get() {
            let left = left
                .checked_sub(n as u64)
                .ok_or_else(|| io::Error::other("tar entry metadata is too large"))?;
            self.meter.metadata_left.set(Some(left));
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environment_values_override_defaults() {
        assert_eq!(parse("X", None, 7), 7);
        assert_eq!(parse("X", Some("42"), 7), 42);
        assert_eq!(parse("X", Some("lots"), 7), 7);
    }

    #[test]
    fn reading_past_the_byte_limit_fails() {
        let meter = Meter::new(ImageLimits {
            max_bytes: 10,
            max_entries: 1,
        });
        let mut out = Vec::new();
        let err = meter
            .reader(io::repeat(0))
            .read_to_end(&mut out)
            .unwrap_err();
        assert!(err.to_string().contains(MAX_BYTES_VAR));
    }
}
