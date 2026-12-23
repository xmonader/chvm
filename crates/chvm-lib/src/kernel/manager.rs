use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use tracing::info;

use super::extract::{extract_vmlinux, validate_bootable_kernel};
use crate::error::{ChvmError, Result};

/// Name of the symlink that designates the default kernel.
const DEFAULT_KERNEL: &str = "vmlinux";

/// Kernel capability information.
#[derive(Debug, Clone)]
pub struct KernelCapabilities {
    pub has_ipv6: bool,
    pub has_tun: bool,
    pub has_virtiofs: bool,
    pub can_boot_virtiofs_root: bool,
    pub has_virtio_block: bool,
    pub has_vsock: bool,
}

/// Information about a kernel file.
#[derive(Debug, Clone)]
pub struct KernelInfo {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub is_symlink: bool,
    pub symlink_target: Option<String>,
    pub capabilities: Option<KernelCapabilities>,
}

/// Manages kernel selection, downloading, and extraction.
pub struct KernelManager {
    kernel_dir: PathBuf,
}

impl KernelManager {
    pub fn new(kernel_dir: &Path) -> Self {
        Self {
            kernel_dir: kernel_dir.to_path_buf(),
        }
    }

    /// Select the best kernel for the given network mode.
    pub fn select_kernel(&self, network_mode: &str) -> Result<String> {
        let kernels = self.list_kernels()?;
        if kernels.is_empty() {
            return Err(ChvmError::KernelNotFound(format!(
                "no kernels found in {}. Run 'chvm setup all' or 'chvm kernel extract-host'",
                self.kernel_dir.display()
            )));
        }

        // For mycelium, prefer kernel with IPv6 + TUN
        if network_mode == "mycelium" {
            let default = self.kernel_dir.join("vmlinux");
            if default.exists() && self.kernel_supports_runtime(&default, true) {
                return Ok(default.to_string_lossy().to_string());
            }

            let mycelium_kernel = self.kernel_dir.join("vmlinux-mycelium");
            if mycelium_kernel.exists() {
                return Ok(mycelium_kernel.to_string_lossy().to_string());
            }

            if let Some(custom) = self.find_custom_kernel(&kernels) {
                return Ok(custom.to_string_lossy().to_string());
            }

            let host_kernel = self.kernel_dir.join("vmlinux-host");
            if host_kernel.exists() {
                return Ok(host_kernel.to_string_lossy().to_string());
            }

            // Try to extract host kernel
            if let Ok(path) = self.extract_host_kernel() {
                return Ok(path);
            }
        }

        // Default: vmlinux symlink or first available
        let default = self.kernel_dir.join("vmlinux");
        if default.exists() && self.kernel_supports_runtime(&default, false) {
            return Ok(default.to_string_lossy().to_string());
        }

        if let Some(custom) = self.find_custom_kernel(&kernels) {
            return Ok(custom.to_string_lossy().to_string());
        }

        if default.exists() {
            return Ok(default.to_string_lossy().to_string());
        }

        kernels
            .first()
            .map(|k| k.path.to_string_lossy().to_string())
            .ok_or_else(|| ChvmError::KernelNotFound("no suitable kernel found".into()))
    }

    /// List all available kernels.
    pub fn list_kernels(&self) -> Result<Vec<KernelInfo>> {
        let entries = match std::fs::read_dir(&self.kernel_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };

        let mut kernels = Vec::new();
        for entry in entries.flatten() {
            // Use file_type() from DirEntry which does lstat (detects symlinks correctly)
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => continue,
            };
            if ft.is_dir() {
                continue;
            }

            // Staging files of an interrupted extraction or default change.
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }

            let path = entry.path();
            let is_symlink = ft.is_symlink();

            // Use symlink_metadata to get size without following symlinks,
            // but for size reporting follow the link to get actual file size
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

            kernels.push(KernelInfo {
                name: entry.file_name().to_string_lossy().to_string(),
                size,
                is_symlink,
                symlink_target: if is_symlink {
                    std::fs::read_link(&path)
                        .ok()
                        .map(|p| p.to_string_lossy().to_string())
                } else {
                    None
                },
                capabilities: None,
                path,
            });
        }

        Ok(kernels)
    }

    /// Make `kernel_name`, a kernel in the kernel directory, the default by
    /// atomically pointing the `vmlinux` symlink at it.
    pub fn set_default(&self, kernel_name: &str) -> Result<()> {
        if kernel_name == DEFAULT_KERNEL {
            return Err(ChvmError::Other(format!(
                "'{DEFAULT_KERNEL}' is the default link itself; name the kernel it should point to"
            )));
        }
        if kernel_name.is_empty() || kernel_name.starts_with('.') || kernel_name.contains('/') {
            return Err(ChvmError::Other(format!(
                "invalid kernel name '{kernel_name}': expected the name of a file in {}",
                self.kernel_dir.display()
            )));
        }

        let target = validate_bootable_kernel(&self.kernel_dir.join(kernel_name))?;

        // Replacing a real file here would delete a kernel, and possibly the
        // very one `kernel_name` links to.
        let link = self.kernel_dir.join(DEFAULT_KERNEL);
        if std::fs::symlink_metadata(&link).is_ok_and(|m| !m.is_symlink()) {
            return Err(ChvmError::Other(format!(
                "{} is a kernel, not a link to one; rename it first (for example to \
                 vmlinux-custom)",
                link.display()
            )));
        }

        let staged = self
            .kernel_dir
            .join(format!(".{DEFAULT_KERNEL}.tmp-{}", std::process::id()));
        let _ = std::fs::remove_file(&staged);
        std::os::unix::fs::symlink(kernel_name, &staged)?;
        if let Err(e) = std::fs::rename(&staged, &link) {
            let _ = std::fs::remove_file(&staged);
            return Err(e.into());
        }
        info!(kernel = %target.display(), "Default kernel set");
        Ok(())
    }

    /// Extract vmlinux from the running host's kernel.
    pub fn extract_host_kernel(&self) -> Result<String> {
        let version = running_kernel_release().ok_or_else(|| {
            ChvmError::KernelNotFound("could not determine the running kernel's version".into())
        })?;

        let possible_paths = [
            format!("/boot/vmlinuz-{version}"),
            format!("/boot/vmlinux-{version}"),
            "/boot/vmlinuz".into(),
            "/boot/vmlinux".into(),
        ];

        let kernel_image = possible_paths
            .iter()
            .find(|p| Path::new(p).exists())
            .ok_or_else(|| {
                ChvmError::KernelNotFound(format!(
                    "could not find host kernel image (tried /boot/vmlinuz-{version})"
                ))
            })?;

        info!(source = %kernel_image, "Extracting host kernel");

        std::fs::create_dir_all(&self.kernel_dir)?;
        let dest = self.kernel_dir.join("vmlinux-host");

        extract_vmlinux(Path::new(kernel_image), &dest)?;
        Ok(dest.to_string_lossy().to_string())
    }

    /// Detect kernel capabilities by checking embedded config.
    pub fn detect_capabilities(&self, kernel_path: &Path) -> Option<KernelCapabilities> {
        let config = extract_kernel_config(kernel_path)?;

        Some(kernel_capabilities_from_config(&config))
    }

    /// Check mycelium support.
    pub fn check_mycelium_support(&self) -> (bool, String) {
        let default = self.kernel_dir.join("vmlinux");
        if !default.exists() {
            return (
                false,
                "No default kernel found. Run 'chvm setup all' first.".into(),
            );
        }

        let host_kernel = self.kernel_dir.join("vmlinux-host");
        if host_kernel.exists() {
            return (true, "Host kernel available for mycelium support.".into());
        }

        if let Some(caps) = self.detect_capabilities(&default) {
            if caps.has_ipv6 && caps.has_tun {
                return (true, "Default kernel supports mycelium.".into());
            }
            let mut missing = Vec::new();
            if !caps.has_ipv6 {
                missing.push("IPv6 (CONFIG_IPV6)");
            }
            if !caps.has_tun {
                missing.push("TUN (CONFIG_TUN)");
            }
            return (
                false,
                format!(
                    "Default kernel missing: {}. Run 'chvm kernel extract-host'.",
                    missing.join(", ")
                ),
            );
        }

        (
            false,
            "Cannot verify kernel capabilities. If mycelium fails, run 'chvm kernel extract-host'."
                .into(),
        )
    }

    fn kernel_supports_runtime(&self, path: &Path, require_mycelium: bool) -> bool {
        if let Some(caps) = self.detect_capabilities(path) {
            let has_core = caps.has_vsock && caps.has_virtio_block;
            return if require_mycelium {
                has_core && caps.has_ipv6 && caps.has_tun
            } else {
                has_core
            };
        }

        let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let name = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();

        if name.contains("chvm") {
            return true;
        }
        if name.contains("firecracker") {
            return false;
        }
        if name.contains("host") {
            return false;
        }

        false
    }

    pub fn kernel_supports_virtiofs_root(&self, path: &Path) -> bool {
        if let Some(caps) = self.detect_capabilities(path) {
            return caps.can_boot_virtiofs_root;
        }

        let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let name = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();

        if name.contains("chvm") {
            return true;
        }
        if name.contains("host") {
            return false;
        }

        false
    }

    fn find_custom_kernel(&self, kernels: &[KernelInfo]) -> Option<PathBuf> {
        let mut candidates: Vec<&KernelInfo> = kernels
            .iter()
            .filter(|kernel| kernel.name.starts_with("vmlinux-chvm"))
            .collect();
        candidates.sort_by(|a, b| a.name.cmp(&b.name));
        candidates.last().map(|kernel| kernel.path.clone())
    }
}

fn extract_kernel_config(kernel_path: &Path) -> Option<HashMap<String, String>> {
    // Try embedded IKCONFIG
    let data = std::fs::read(kernel_path).ok()?;
    let magic_start = b"IKCFG_ST";
    let magic_end = b"IKCFG_ED";

    let start = data
        .windows(magic_start.len())
        .position(|w| w == magic_start)?
        + magic_start.len();

    let end = data[start..]
        .windows(magic_end.len())
        .position(|w| w == magic_end)?
        + start;

    let config_data = &data[start..end];
    let mut decoder = GzDecoder::new(config_data);
    let mut decompressed = String::new();
    decoder.read_to_string(&mut decompressed).ok()?;

    Some(parse_kernel_config(&decompressed))
}

fn parse_kernel_config(data: &str) -> HashMap<String, String> {
    let mut config = HashMap::new();
    for line in data.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            config.insert(key.to_string(), value.to_string());
        }
    }
    config
}

fn kernel_capabilities_from_config(config: &HashMap<String, String>) -> KernelCapabilities {
    KernelCapabilities {
        has_ipv6: config
            .get("CONFIG_IPV6")
            .map(|v| v == "y" || v == "m")
            .unwrap_or(false),
        has_tun: config
            .get("CONFIG_TUN")
            .map(|v| v == "y" || v == "m")
            .unwrap_or(false),
        has_virtiofs: config
            .get("CONFIG_VIRTIO_FS")
            .map(|v| v == "y" || v == "m")
            .unwrap_or(false),
        can_boot_virtiofs_root: config
            .get("CONFIG_FUSE_FS")
            .zip(config.get("CONFIG_VIRTIO_FS"))
            .map(|(fuse, virtiofs)| fuse == "y" && virtiofs == "y")
            .unwrap_or(false),
        has_virtio_block: config
            .get("CONFIG_VIRTIO_BLK")
            .map(|v| v == "y" || v == "m")
            .unwrap_or(false),
        has_vsock: config
            .get("CONFIG_VSOCKETS")
            .map(|v| v == "y" || v == "m")
            .unwrap_or(false),
    }
}

pub(super) fn running_kernel_release() -> Option<String> {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
    Some(release.trim().to_string()).filter(|r| !r.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_capabilities_require_builtin_virtiofs_for_root_boot() {
        let config = HashMap::from([
            ("CONFIG_FUSE_FS".to_string(), "y".to_string()),
            ("CONFIG_VIRTIO_FS".to_string(), "m".to_string()),
            ("CONFIG_VIRTIO_BLK".to_string(), "y".to_string()),
            ("CONFIG_VSOCKETS".to_string(), "y".to_string()),
        ]);

        let caps = kernel_capabilities_from_config(&config);
        assert!(caps.has_virtiofs);
        assert!(!caps.can_boot_virtiofs_root);
    }

    #[test]
    fn kernel_capabilities_allow_builtin_virtiofs_root_boot() {
        let config = HashMap::from([
            ("CONFIG_FUSE_FS".to_string(), "y".to_string()),
            ("CONFIG_VIRTIO_FS".to_string(), "y".to_string()),
            ("CONFIG_VIRTIO_BLK".to_string(), "y".to_string()),
            ("CONFIG_VSOCKETS".to_string(), "y".to_string()),
        ]);

        let caps = kernel_capabilities_from_config(&config);
        assert!(caps.can_boot_virtiofs_root);
    }

    #[test]
    fn kernel_supports_virtiofs_root_rejects_unknown_host_kernel() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = KernelManager::new(tmp.path());
        let kernel = tmp.path().join("vmlinux-host-unknown");
        std::fs::write(&kernel, b"kernel").unwrap();

        assert!(!manager.kernel_supports_virtiofs_root(&kernel));
    }

    #[test]
    fn kernel_supports_virtiofs_root_accepts_unknown_chvm_kernel() {
        let tmp = tempfile::tempdir().unwrap();
        let manager = KernelManager::new(tmp.path());
        let kernel = tmp.path().join("vmlinux-chvm-unknown");
        std::fs::write(&kernel, b"kernel").unwrap();

        assert!(manager.kernel_supports_virtiofs_root(&kernel));
    }

    const ELF: &[u8] = b"\x7fELF kernel";

    /// A kernel directory holding ELF files with the given names.
    fn kernel_dir(names: &[&str]) -> (tempfile::TempDir, KernelManager) {
        let dir = tempfile::tempdir().unwrap();
        for name in names {
            std::fs::write(dir.path().join(name), ELF).unwrap();
        }
        let manager = KernelManager::new(dir.path());
        (dir, manager)
    }

    #[test]
    fn set_default_links_atomically_and_can_be_changed() {
        let (dir, manager) = kernel_dir(&["vmlinux-a", "vmlinux-b"]);
        for name in ["vmlinux-a", "vmlinux-b"] {
            manager.set_default(name).unwrap();
            let link = std::fs::read_link(dir.path().join("vmlinux")).unwrap();
            assert_eq!(link, Path::new(name));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
    }

    #[test]
    fn set_default_rejects_bad_targets_and_keeps_the_current_default() {
        let (dir, manager) = kernel_dir(&["vmlinux-a"]);
        std::fs::write(dir.path().join("notes.txt"), b"text").unwrap();
        manager.set_default("vmlinux-a").unwrap();

        for bad in [
            "vmlinux",
            "",
            ".",
            "..",
            "../vmlinux-a",
            "/bin/sh",
            "notes.txt",
            "missing",
        ] {
            assert!(manager.set_default(bad).is_err(), "{bad:?}");
            let link = std::fs::read_link(dir.path().join("vmlinux")).unwrap();
            assert_eq!(link, Path::new("vmlinux-a"));
        }
    }

    #[test]
    fn set_default_does_not_delete_a_real_default_kernel() {
        let (dir, manager) = kernel_dir(&["vmlinux", "vmlinux-a"]);
        assert!(manager.set_default("vmlinux-a").is_err());
        assert_eq!(std::fs::read(dir.path().join("vmlinux")).unwrap(), ELF);
    }

    #[test]
    fn staging_files_are_not_listed() {
        let (_dir, manager) = kernel_dir(&["vmlinux-a", ".vmlinux.tmp-1", ".tmpXyz"]);
        let kernels = manager.list_kernels().unwrap();
        assert_eq!(kernels.len(), 1);
        assert_eq!(kernels[0].name, "vmlinux-a");
    }
}
