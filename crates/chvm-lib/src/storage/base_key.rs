//! Identity of everything chvm bakes into a shared base image besides the
//! rootfs itself. It is part of the base's file name, so changing any of it
//! yields a new base instead of silently reusing (or replacing) an old one.

use sha2::{Digest, Sha256};

use crate::storage::image::guest_bootstrap_key;

/// Bump when the way bases are built changes in a way the inputs don't show.
/// 2: keys of version 1 could be those of other binaries than were injected.
const LAYOUT_VERSION: &str = "2";

/// Key for a base built on this host right now. Fails if a binary that every
/// guest needs is missing.
pub(super) fn current(inject_mycelium: bool) -> anyhow::Result<String> {
    let injected = guest_bootstrap_key(inject_mycelium)?;
    let key = hex_digest(format!("{LAYOUT_VERSION} {injected}").as_bytes());
    Ok(key[..16].to_string())
}

pub(super) fn hex_digest(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_follows_the_binary_that_gets_injected() {
        let _env = crate::storage::image::INIT_BIN_ENV.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let init = dir.path().join("chvm-init");
        std::env::set_var("CHVM_INIT_BIN", &init);
        let missing = current(false);
        std::fs::write(&init, b"init").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&init, mode).unwrap();
        let keys = [current(false), current(false)].map(Result::unwrap);
        std::fs::write(&init, b"init v2").unwrap();
        let changed = current(false).unwrap();
        std::env::remove_var("CHVM_INIT_BIN");

        assert!(missing.is_err());
        assert_eq!(keys[0], keys[1]);
        assert_eq!(keys[0].len(), 16);
        assert_ne!(keys[0], changed);
    }
}
