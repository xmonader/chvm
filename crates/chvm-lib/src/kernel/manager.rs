use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use tracing::{info, warn};

use super::extract::{extract_vmlinux, validate_bootable_kernel};
use crate::error::{ChvmError, Result};

/// Name of the symlink that designates the default kernel.
const DEFAULT_KERNEL: &str = "vmlinux";

/// Whether a kernel can run a VM, as far as we can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Suitability {
    Suitable,
    Unsuitable,
    /// Its config could not be found and its name says nothing.
    Unknown,
}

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

        let mycelium = network_mode == "mycelium";

        // The default is the user's explicit choice. Only pass over it when it
        // is known not to work, not when that merely cannot be determined.
        let default = self.kernel_dir.join(DEFAULT_KERNEL);
        if default.exists() {
            if self.kernel_suitability(&default, mycelium) != Suitability::Unsuitable {
                return Ok(default.to_string_lossy().to_string());
            }
            warn!(
                kernel = %default.display(),
                network_mode,
                "Default kernel lacks features this VM needs, looking for another"
            );
        }

        let mut candidates = Vec::new();
        if mycelium {
            candidates.push(self.kernel_dir.join("vmlinux-mycelium"));
        }
        candidates.extend(custom_kernels_newest_first(&kernels));
        if mycelium {
            candidates.push(self.kernel_dir.join("vmlinux-host"));
        }
        if let Some(kernel) = candidates.iter().find(|path| {
            path.exists() && self.kernel_suitability(path, mycelium) != Suitability::Unsuitable
        }) {
            return Ok(kernel.to_string_lossy().to_string());
        }

        if mycelium {
            if let Ok(path) = self.extract_host_kernel() {
                return Ok(path);
            }
        }

        // Nothing better: let the user's default, or whatever there is, try.
        if default.exists() {
            return Ok(default.to_string_lossy().to_string());
        }
        kernels
            .iter()
            .find(|k| k.path.exists())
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

        kernels.sort_by(|a, b| a.name.cmp(&b.name));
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

    /// Detect kernel capabilities from the kernel's build config, if found.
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
        if host_kernel.exists()
            && self.kernel_suitability(&host_kernel, true) != Suitability::Unsuitable
        {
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

    fn kernel_suitability(&self, path: &Path, mycelium: bool) -> Suitability {
        if let Some(caps) = self.detect_capabilities(path) {
            let core = caps.has_vsock && caps.has_virtio_block;
            return if core && (!mycelium || (caps.has_ipv6 && caps.has_tun)) {
                Suitability::Suitable
            } else {
                Suitability::Unsuitable
            };
        }

        let name = resolved_name(path);
        if name.contains("chvm") {
            Suitability::Suitable
        } else if name.contains("firecracker") {
            // Built without the vsock and virtio drivers chvm relies on.
            Suitability::Unsuitable
        } else {
            Suitability::Unknown
        }
    }

    pub fn kernel_supports_virtiofs_root(&self, path: &Path) -> bool {
        if let Some(caps) = self.detect_capabilities(path) {
            return caps.can_boot_virtiofs_root;
        }

        resolved_name(path).contains("chvm")
    }
}

/// File name of a kernel after following links.
fn resolved_name(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolved
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Kernels built by scripts/build-kernel.sh, `vmlinux-chvm-<version>`.
fn custom_kernels_newest_first(kernels: &[KernelInfo]) -> Vec<PathBuf> {
    let mut custom: Vec<_> = kernels
        .iter()
        .filter_map(|k| {
            let version = k.name.strip_prefix("vmlinux-chvm")?;
            Some((version_key(version), &k.name, &k.path))
        })
        .collect();
    custom.sort();
    custom
        .into_iter()
        .rev()
        .map(|(_, _, path)| path.clone())
        .collect()
}

/// Ordering key for `[-]6.6.70[-rcN][-suffix]`: numeric components, then the
/// release candidate number, with a release after all of its candidates.
fn version_key(version: &str) -> (Vec<u64>, u64) {
    let version = version.trim_start_matches('-');
    let end = version
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(version.len());
    let (numbers, suffix) = version.split_at(end);
    let components = numbers.split('.').map_while(|n| n.parse().ok()).collect();
    let candidate = suffix
        .strip_prefix("-rc")
        .and_then(|rc| {
            let digits = rc.find(|c: char| !c.is_ascii_digit()).unwrap_or(rc.len());
            rc[..digits].parse().ok()
        })
        .unwrap_or(u64::MAX);
    (components, candidate)
}

fn extract_kernel_config(kernel_path: &Path) -> Option<HashMap<String, String>> {
    let data = std::fs::read(kernel_path).ok()?;
    embedded_config(&data)
        .or_else(|| {
            host_config(
                kernel_release(&data)?,
                &running_kernel_release()?,
                Path::new("/"),
            )
        })
        .map(|config| parse_kernel_config(&config))
}

/// The config a CONFIG_IKCONFIG kernel carries.
fn embedded_config(data: &[u8]) -> Option<String> {
    let start = find(data, b"IKCFG_ST")? + b"IKCFG_ST".len();
    let end = start + find(&data[start..], b"IKCFG_ED")?;
    let mut config = String::new();
    GzDecoder::new(&data[start..end])
        .read_to_string(&mut config)
        .ok()?;
    Some(config)
}

/// The host's copy of the config of kernel `release`. Distribution kernels
/// usually have no embedded config, so this is what describes a kernel
/// extracted from the host. Going by the release in the kernel itself keeps a
/// config from being used for another kernel, e.g. after a host upgrade.
fn host_config(release: &str, running_release: &str, root: &Path) -> Option<String> {
    if release == running_release {
        if let Ok(file) = std::fs::File::open(root.join("proc/config.gz")) {
            let mut config = String::new();
            if GzDecoder::new(file).read_to_string(&mut config).is_ok() {
                return Some(config);
            }
        }
    }
    std::fs::read_to_string(root.join(format!("boot/config-{release}"))).ok()
}

/// Release (`uname -r`) from the `Linux version <release> (...` banner.
fn kernel_release(data: &[u8]) -> Option<&str> {
    const BANNER: &[u8] = b"Linux version ";
    let mut rest = data;
    while let Some(at) = find(rest, BANNER) {
        rest = &rest[at + BANNER.len()..];
        let head = &rest[..rest.len().min(128)];
        let Some(end) = head.iter().position(|&b| b == b' ') else {
            continue;
        };
        // Other strings match too (e.g. a "%s" format), and the release ends
        // up in a file name.
        if head[0].is_ascii_digit()
            && head[..end]
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || b"._-+~".contains(&b))
        {
            return std::str::from_utf8(&head[..end]).ok();
        }
    }
    None
}

pub(super) fn running_kernel_release() -> Option<String> {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok()?;
    Some(release.trim().to_string()).filter(|r| !r.is_empty())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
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

    /// A kernel image with an embedded config.
    fn kernel_with_config(config: &str) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        encoder.write_all(config.as_bytes()).unwrap();
        [ELF, b"IKCFG_ST", &encoder.finish().unwrap(), b"IKCFG_ED"].concat()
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
    fn explicit_default_wins_when_its_config_is_unknown() {
        let (dir, manager) = kernel_dir(&["vmlinux-mine", "vmlinux-chvm-6.6.70"]);
        manager.set_default("vmlinux-mine").unwrap();
        let default = dir.path().join("vmlinux").to_string_lossy().to_string();
        for mode in ["tap", "mycelium"] {
            assert_eq!(manager.select_kernel(mode).unwrap(), default);
        }
    }

    #[test]
    fn default_known_to_lack_drivers_is_passed_over() {
        let (dir, manager) = kernel_dir(&["vmlinux-chvm-6.6.70"]);
        let core = "CONFIG_VIRTIO_BLK=y\nCONFIG_VSOCKETS=y\n";
        std::fs::write(dir.path().join("vmlinux-mine"), kernel_with_config(core)).unwrap();
        manager.set_default("vmlinux-mine").unwrap();

        assert!(manager.select_kernel("tap").unwrap().ends_with("/vmlinux"));
        // No IPv6 and TUN.
        assert!(manager
            .select_kernel("mycelium")
            .unwrap()
            .ends_with("/vmlinux-chvm-6.6.70"));
    }

    #[test]
    fn newest_custom_kernel_is_chosen_numerically() {
        let (_dir, manager) =
            kernel_dir(&["vmlinux-chvm-6.6.9", "vmlinux-chvm-6.6.70", "vmlinux-chvm"]);
        assert!(manager
            .select_kernel("tap")
            .unwrap()
            .ends_with("/vmlinux-chvm-6.6.70"));
    }

    #[test]
    fn versions_order_numerically_with_candidates_before_releases() {
        let ascending = [
            "",
            "-5.15",
            "-6.6.9",
            "-6.6.70",
            "-6.10-rc2",
            "-6.10-rc10",
            "-6.10",
            "-6.10.1",
        ];
        for pair in ascending.windows(2) {
            assert!(version_key(pair[0]) < version_key(pair[1]), "{pair:?}");
        }
        assert_eq!(version_key("-6.6.70-test"), version_key("-6.6.70"));
    }

    #[test]
    fn staging_files_are_not_listed() {
        let (_dir, manager) = kernel_dir(&["vmlinux-a", ".vmlinux.tmp-1", ".tmpXyz"]);
        let kernels = manager.list_kernels().unwrap();
        assert_eq!(kernels.len(), 1);
        assert_eq!(kernels[0].name, "vmlinux-a");
    }

    #[test]
    fn release_is_read_from_the_kernel_banner() {
        let image = b"\x7fELF..Linux version %s (%s)\0..Linux version 6.8.0-137-generic (buildd@x)";
        assert_eq!(kernel_release(image), Some("6.8.0-137-generic"));
        assert_eq!(kernel_release(b"Linux version 6/../../etc x"), None);
        assert_eq!(kernel_release(b"Linux version "), None);
        assert_eq!(kernel_release(b"no banner"), None);
    }

    #[test]
    fn host_config_matches_the_kernel_release() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("proc")).unwrap();
        std::fs::create_dir_all(root.path().join("boot")).unwrap();
        std::fs::write(root.path().join("boot/config-6.8.0-1"), "OLD=y").unwrap();

        // An upgraded host still describes the previously extracted kernel.
        let config = |release| host_config(release, "6.8.0-2", root.path());
        assert_eq!(config("6.8.0-1").as_deref(), Some("OLD=y"));
        assert_eq!(config("6.8.0-2"), None);

        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        encoder.write_all(b"RUNNING=y").unwrap();
        let gz = encoder.finish().unwrap();
        std::fs::write(root.path().join("proc/config.gz"), gz).unwrap();
        assert_eq!(config("6.8.0-2").as_deref(), Some("RUNNING=y"));
        assert_eq!(config("6.8.0-1").as_deref(), Some("OLD=y"));
    }
}
