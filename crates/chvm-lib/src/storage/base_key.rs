//! Identity of everything chvm bakes into a shared base image besides the
//! rootfs itself. It is part of the base's file name, so changing any of it
//! yields a new base instead of silently reusing (or replacing) an old one.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::utils::invoking_user_home;

/// Bump when the way bases are built changes in a way the inputs don't show.
const LAYOUT_VERSION: &str = "1";

// NOTE: the lists below mirror what storage/image.rs injects and where it
// looks for it, in the same order. Keep them in sync.
const CHVM_INIT_PATHS: &[&str] = &[
    "./bin/chvm-init",
    "./target/x86_64-unknown-linux-musl/release/chvm-init",
    "./target/x86_64-unknown-linux-musl/debug/chvm-init",
    "./target/release/chvm-init",
    "./target/debug/chvm-init",
    "/usr/local/bin/chvm-init",
];
const MYCELIUM_PATHS: &[&str] = &[
    "./bin/mycelium",
    "/usr/local/bin/mycelium",
    "/usr/bin/mycelium",
];
const BUSYBOX_PATHS: &[&str] = &[
    "./bin/busybox",
    "/usr/local/bin/busybox",
    "/usr/bin/busybox",
    "/bin/busybox",
];
const KERNEL_MODULES: &[&str] = &[
    "net/vmw_vsock/vsock.ko",
    "net/vmw_vsock/vmw_vsock_virtio_transport_common.ko",
    "net/vmw_vsock/vmw_vsock_virtio_transport.ko",
    "fs/fuse/virtiofs.ko",
];
const MODULE_SUFFIXES: &[&str] = &["", ".zst", ".xz", ".gz"];

/// Content hashes of the injected files; `None` where the host has no such
/// file and nothing is injected.
#[derive(Debug, Clone)]
struct Injected {
    chvm_init: Option<String>,
    busybox: Option<String>,
    /// Outer `None`: the VM does not use mycelium.
    mycelium: Option<Option<String>>,
    /// In `KERNEL_MODULES` order. Modules embed the version of the kernel
    /// they are for, so their contents identify it.
    modules: Vec<Option<String>>,
}

/// Key for a base built on this host right now.
pub(super) fn current(inject_mycelium: bool) -> anyhow::Result<String> {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")?;
    let modules_dir = Path::new("/lib/modules")
        .join(release.trim())
        .join("kernel");
    let injected = Injected {
        chvm_init: hash_first(CHVM_INIT_PATHS, Some(".chvm/bin/chvm-init"))?,
        busybox: hash_first(BUSYBOX_PATHS, None)?,
        mycelium: if inject_mycelium {
            Some(hash_first(MYCELIUM_PATHS, Some(".chvm/bin/mycelium"))?)
        } else {
            None
        },
        modules: hash_modules(&modules_dir)?,
    };
    Ok(key(&injected))
}

fn key(injected: &Injected) -> String {
    let inputs = serde_json::json!([
        LAYOUT_VERSION,
        injected.chvm_init,
        injected.busybox,
        injected.mycelium.is_some(),
        injected.mycelium.as_ref().and_then(Option::as_ref),
        injected.modules,
    ]);
    hex_digest(inputs.to_string().as_bytes())[..16].to_string()
}

fn hash_modules(modules_dir: &Path) -> anyhow::Result<Vec<Option<String>>> {
    KERNEL_MODULES
        .iter()
        .map(|module| {
            hash_first_path(
                MODULE_SUFFIXES
                    .iter()
                    .map(|suffix| modules_dir.join(format!("{module}{suffix}"))),
            )
        })
        .collect()
}

fn hash_first(paths: &[&str], home_suffix: Option<&str>) -> anyhow::Result<Option<String>> {
    let in_home = home_suffix.and_then(|suffix| invoking_user_home().map(|h| h.join(suffix)));
    hash_first_path(paths.iter().map(PathBuf::from).chain(in_home))
}

/// Hash the first candidate that exists.
fn hash_first_path(
    mut candidates: impl Iterator<Item = PathBuf>,
) -> anyhow::Result<Option<String>> {
    let Some(path) = candidates.find(|path| path.exists()) else {
        return Ok(None);
    };
    let content =
        std::fs::read(&path).map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
    Ok(Some(hex_digest(&content)))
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
    fn every_injected_input_changes_the_key() {
        let hash = |s: &str| Some(hex_digest(s.as_bytes()));
        let original = Injected {
            chvm_init: hash("init"),
            busybox: hash("busybox"),
            mycelium: None,
            modules: vec![hash("vsock"), None],
        };
        let variants = [
            original.clone(),
            Injected {
                chvm_init: hash("init v2"),
                ..original.clone()
            },
            Injected {
                busybox: None,
                ..original.clone()
            },
            Injected {
                mycelium: Some(None),
                ..original.clone()
            },
            Injected {
                mycelium: Some(hash("mycelium")),
                ..original.clone()
            },
            Injected {
                mycelium: Some(hash("mycelium v2")),
                ..original.clone()
            },
            Injected {
                modules: vec![None, hash("vsock")],
                ..original.clone()
            },
        ];
        let keys: std::collections::HashSet<String> = variants.iter().map(key).collect();
        assert_eq!(keys.len(), variants.len());
        assert_eq!(key(&original), key(&original.clone()));
        assert_eq!(key(&original).len(), 16);
    }

    #[test]
    fn modules_are_identified_by_content_in_any_packaging() {
        let dir = tempfile::tempdir().unwrap();
        assert!(hash_modules(dir.path())
            .unwrap()
            .iter()
            .all(Option::is_none));

        let module = dir.path().join("fs/fuse/virtiofs.ko.zst");
        std::fs::create_dir_all(module.parent().unwrap()).unwrap();
        std::fs::write(&module, b"6.8").unwrap();
        let before = hash_modules(dir.path()).unwrap();
        std::fs::write(&module, b"6.9").unwrap();
        let after = hash_modules(dir.path()).unwrap();

        assert!(before[3].is_some());
        assert_ne!(before, after);
    }
}
