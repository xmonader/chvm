//! Verification of content against OCI digests.

use std::io::{self, Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256, Sha512};

use crate::oci::registry::validate_digest;

/// Largest manifest, index or config blob to accept.
pub(crate) const MAX_METADATA_BLOB: u64 = 8 * 1024 * 1024;

enum Hasher {
    Sha256(Sha256),
    Sha512(Sha512),
}

/// Hashes content and compares it, and optionally its size, to a descriptor.
pub(crate) struct Verifier {
    hasher: Hasher,
    digest: String,
    size: Option<u64>,
    seen: u64,
}

impl Verifier {
    /// Fails when the digest is malformed or uses an unsupported algorithm.
    pub fn new(digest: &str, size: Option<u64>) -> anyhow::Result<Self> {
        validate_digest(digest)?;
        let hasher = if digest.starts_with("sha512:") {
            Hasher::Sha512(Sha512::new())
        } else {
            Hasher::Sha256(Sha256::new())
        };
        Ok(Self {
            hasher,
            digest: digest.to_string(),
            size,
            seen: 0,
        })
    }

    /// Fails as soon as the content is larger than declared.
    pub fn update(&mut self, data: &[u8]) -> io::Result<()> {
        self.seen += data.len() as u64;
        if self.size.is_some_and(|size| self.seen > size) {
            return Err(io::Error::other(format!(
                "content of {} is larger than its declared size of {} bytes",
                self.digest,
                self.size.unwrap_or_default()
            )));
        }
        match &mut self.hasher {
            Hasher::Sha256(h) => h.update(data),
            Hasher::Sha512(h) => h.update(data),
        }
        Ok(())
    }

    pub fn finish(self) -> anyhow::Result<()> {
        if let Some(size) = self.size {
            anyhow::ensure!(
                self.seen == size,
                "size mismatch for {}: expected {size} bytes, got {}",
                self.digest,
                self.seen
            );
        }
        let actual = match self.hasher {
            Hasher::Sha256(h) => format!("sha256:{}", hex(&h.finalize())),
            Hasher::Sha512(h) => format!("sha512:{}", hex(&h.finalize())),
        };
        anyhow::ensure!(
            actual == self.digest,
            "digest mismatch: expected {}, got {actual}",
            self.digest
        );
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn sha256_digest(data: &[u8]) -> String {
    format!("sha256:{}", hex(&Sha256::digest(data)))
}

pub(crate) fn verify_bytes(data: &[u8], digest: &str, size: Option<u64>) -> anyhow::Result<()> {
    let mut verifier = Verifier::new(digest, size)?;
    verifier.update(data)?;
    verifier.finish()
}

pub(crate) fn verify_file(path: &Path, digest: &str, size: Option<u64>) -> anyhow::Result<()> {
    copy_verified(
        &mut std::fs::File::open(path)?,
        &mut io::sink(),
        digest,
        size,
    )
}

/// Copy `from` to `to`, failing unless the content matches the descriptor.
pub(crate) fn copy_verified(
    from: &mut dyn Read,
    to: &mut dyn Write,
    digest: &str,
    size: Option<u64>,
) -> anyhow::Result<()> {
    let mut verifier = Verifier::new(digest, size)?;
    let mut buf = vec![0; 128 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return verifier.finish(),
            Ok(n) => {
                verifier.update(&buf[..n])?;
                to.write_all(&buf[..n])?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
}

/// The digest pinned in an image reference (`name@sha256:...`), if any.
pub(crate) fn pinned_digest(reference: &str) -> Option<&str> {
    reference.split_once('@').map(|(_, digest)| digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY_SHA256: &str =
        "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const EMPTY_SHA512: &str = "sha512:cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e";

    #[test]
    fn verifies_sha256_and_sha512() {
        for digest in [EMPTY_SHA256, EMPTY_SHA512] {
            verify_bytes(b"", digest, Some(0)).unwrap();
            assert!(verify_bytes(b"x", digest, None).is_err());
        }
        verify_bytes(b"data", &sha256_digest(b"data"), None).unwrap();
    }

    #[test]
    fn refuses_algorithms_it_cannot_verify() {
        let digest = format!("md5:{}", "a".repeat(32));
        assert!(verify_bytes(b"", &digest, None).is_err());
    }

    #[test]
    fn enforces_the_declared_size() {
        let digest = sha256_digest(b"data");
        assert!(verify_bytes(b"data", &digest, Some(3)).is_err());
        assert!(verify_bytes(b"data", &digest, Some(5)).is_err());
        // An endless source stops at the declared size.
        let err =
            copy_verified(&mut io::repeat(0), &mut io::sink(), &digest, Some(1000)).unwrap_err();
        assert!(err.to_string().contains("declared size"));
    }
}
