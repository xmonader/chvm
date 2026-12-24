use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::Context;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::error::{ChvmError, Result};
use crate::oci::image_config::ImageConfig;
use crate::oci::layer;
use crate::oci::pull::{verify_layer_blob, PullResult};
use crate::oci::registry::sanitize_digest;
use crate::paths::Paths;
use crate::public::Publisher;
use crate::storage::image::{guest_bootstrap_key, try_inject_guest_bootstrap};
use crate::utils::{atomic_write, FileLock};

/// Bump to rebuild prepared rootfs trees. v3: injection became strict, so v2
/// trees may lack chvm-init or hold one from an untrusted location.
const PREPARED_ROOTFS_VERSION: &str = "v3";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheIndex {
    pub images: HashMap<String, CachedImage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedImage {
    pub digest: String,
    pub refs: Vec<String>,
    pub size: u64,
    pub created_at: DateTime<Utc>,
    pub last_used_at: DateTime<Utc>,
    pub layer_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rootfs_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<ImageConfig>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub labels: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub prepared_rootfs_paths: HashMap<String, String>,
}

pub struct ImageCache {
    cache_dir: PathBuf,
    index: CacheIndex,
    /// Gets a copy for the `chvm` group of whatever is written.
    publisher: Option<Publisher>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedImage {
    pub digest: String,
    pub removed_refs: Vec<String>,
    pub deleted_image: bool,
    pub remaining_refs: usize,
}

impl ImageCache {
    pub fn new(cache_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(cache_dir)?;
        let index_path = cache_dir.join("index.json");
        let index = if index_path.exists() {
            load_index(cache_dir)?
        } else {
            CacheIndex {
                images: HashMap::new(),
            }
        };
        Ok(Self {
            cache_dir: cache_dir.to_path_buf(),
            index,
            publisher: None,
        })
    }

    /// The images of a data directory, whose list the `chvm` group can see.
    pub fn open(paths: &Paths) -> Result<Self> {
        let mut cache = Self::new(&paths.images)?;
        cache.publisher = Some(Publisher::new(paths));
        Ok(cache)
    }

    /// Publish the list if an interrupted chvm did not, or anyway with `force`.
    pub(crate) fn publish_missed(&mut self, force: bool) -> Result<()> {
        let is_current = |publisher: &Publisher| !force && publisher.has_images(&self.list());
        if self.publisher.as_ref().is_none_or(is_current) {
            return Ok(());
        }
        let _lock = FileLock::exclusive(&self.index_path())?;
        self.reload_index()?;
        self.publish();
        Ok(())
    }

    fn publish(&self) {
        if let Some(publisher) = &self.publisher {
            publisher.publish_images(&self.list());
        }
    }

    fn index_path(&self) -> PathBuf {
        self.cache_dir.join("index.json")
    }

    fn reload_index(&mut self) -> Result<()> {
        let path = self.index_path();
        if !path.exists() {
            self.index = CacheIndex {
                images: HashMap::new(),
            };
            return Ok(());
        }
        self.index = load_index(&self.cache_dir)?;
        Ok(())
    }

    pub fn add(&mut self, result: &PullResult) -> Result<CachedImage> {
        let _lock = FileLock::exclusive(&self.index_path())?;
        self.reload_index()?;

        let digest = sanitize_digest(&result.digest);

        if let Some(existing) = self.index.images.get_mut(&digest) {
            existing.last_used_at = Utc::now();
            // The new pull was just verified.
            existing.layer_paths = result.layer_paths.clone();
            if let Some(config) = &result.config {
                existing.labels = config.labels.clone();
                existing.config = Some(config.clone());
            }
            if !existing.refs.contains(&result.reference) {
                existing.refs.push(result.reference.clone());
            }
            let cloned = existing.clone();
            self.save_index()?;
            return Ok(cloned);
        }

        let total_size: u64 = result
            .layer_paths
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();

        let cached = CachedImage {
            digest: result.digest.clone(),
            refs: vec![result.reference.clone()],
            size: total_size,
            created_at: Utc::now(),
            last_used_at: Utc::now(),
            layer_paths: result.layer_paths.clone(),
            rootfs_path: None,
            config: result.config.clone(),
            labels: result
                .config
                .as_ref()
                .map(|c| c.labels.clone())
                .unwrap_or_default(),
            prepared_rootfs_paths: HashMap::new(),
        };

        self.index.images.insert(digest, cached.clone());
        self.save_index()?;
        Ok(cached)
    }

    pub fn get(&self, reference: &str) -> Result<CachedImage> {
        // Try by digest
        let digest = sanitize_digest(reference);
        if let Some(img) = self.index.images.get(&digest) {
            return Ok(img.clone());
        }

        // Try by reference
        let normalized = crate::oci::registry::normalize_reference(reference);
        for img in self.index.images.values() {
            if img.refs.contains(&normalized) || img.refs.iter().any(|r| r == reference) {
                return Ok(img.clone());
            }
        }

        Err(ChvmError::ImageNotFound(reference.to_string()))
    }

    pub fn list(&self) -> Vec<&CachedImage> {
        let mut images: Vec<_> = self.index.images.values().collect();
        images.sort_by_key(|img| std::cmp::Reverse(img.last_used_at));
        images
    }

    pub fn remove_digest(&mut self, digest: &str) -> Result<RemovedImage> {
        let _lock = FileLock::exclusive(&self.index_path())?;
        self.reload_index()?;

        let digest_key = sanitize_digest(digest);
        if let Some(img) = self.index.images.remove(&digest_key) {
            self.save_index()?;
            self.delete_cached_image(&digest_key);
            return Ok(RemovedImage {
                digest: img.digest,
                removed_refs: img.refs,
                deleted_image: true,
                remaining_refs: 0,
            });
        }

        Err(ChvmError::ImageNotFound(digest.to_string()))
    }

    /// Remove a name of an image, and the image with its last one. A digest in
    /// any form [`ImageCache::get`] accepts removes the image with all names.
    pub fn remove_reference(&mut self, reference: &str) -> Result<RemovedImage> {
        match self.remove_digest(reference) {
            Err(ChvmError::ImageNotFound(_)) => {}
            result => return result,
        }

        let _lock = FileLock::exclusive(&self.index_path())?;
        self.reload_index()?;

        let Some((digest_key, stored_ref)) =
            self.index.images.iter().find_map(|(key, img)| {
                stored_ref_for_image(img, reference).map(|r| (key.clone(), r))
            })
        else {
            return Err(ChvmError::ImageNotFound(reference.to_string()));
        };

        let (digest, remaining_refs) = {
            let img = self
                .index
                .images
                .get_mut(&digest_key)
                .ok_or_else(|| ChvmError::ImageNotFound(reference.to_string()))?;
            img.refs.retain(|r| r != &stored_ref);
            (img.digest.clone(), img.refs.len())
        };

        let deleted_image = remaining_refs == 0;
        if deleted_image {
            self.index.images.remove(&digest_key);
        }
        self.save_index()?;
        if deleted_image {
            self.delete_cached_image(&digest_key);
        }

        Ok(RemovedImage {
            digest,
            removed_refs: vec![stored_ref],
            deleted_image,
            remaining_refs,
        })
    }

    /// Ensure rootfs is extracted, returning the path.
    ///
    /// The rootfs is built in a temporary directory and renamed into place, so
    /// a recorded rootfs is always a complete one.
    pub fn ensure_rootfs(&mut self, cached: &CachedImage) -> Result<String> {
        if let Some(rootfs) = existing_dir(cached.rootfs_path.as_ref()) {
            return Ok(rootfs);
        }

        let digest = sanitize_digest(&cached.digest);
        let digest_dir = self.image_dir(&digest)?;
        std::fs::create_dir_all(&digest_dir)?;
        let _extract_lock = FileLock::exclusive(&digest_dir.join("rootfs"))?;

        // Another process may have finished while this one waited.
        self.reload_index()?;
        let recorded = self.index.images.get(&digest);
        if let Some(rootfs) = existing_dir(recorded.and_then(|img| img.rootfs_path.as_ref())) {
            return Ok(rootfs);
        }

        let rootfs_dir = digest_dir.join("rootfs");
        info!(digest = %cached.digest, dest = %rootfs_dir.display(), "Extracting rootfs");

        build_dir(&rootfs_dir, |temp_dir| {
            for path in &cached.layer_paths {
                verify_layer_blob(Path::new(path))?;
            }
            layer::extract_layers(&cached.layer_paths, temp_dir)
        })
        .map_err(|e| ChvmError::OciError(format!("failed to extract layers: {e:#}")))?;

        let _lock = FileLock::exclusive(&self.index_path())?;
        self.reload_index()?;

        if let Some(img) = self.index.images.get_mut(&digest) {
            img.rootfs_path = Some(rootfs_dir.to_string_lossy().to_string());
            img.last_used_at = Utc::now();
        }
        self.save_index()?;

        Ok(rootfs_dir.to_string_lossy().to_string())
    }

    /// Ensure a prepared rootfs exists for a specific runtime variant.
    pub fn ensure_prepared_rootfs(
        &mut self,
        cached: &CachedImage,
        inject_mycelium: bool,
    ) -> Result<String> {
        let current_key = || {
            guest_bootstrap_key(inject_mycelium)
                .map_err(|e| ChvmError::OciError(format!("failed to prepare rootfs: {e:#}")))
        };
        let key = current_key()?;
        let variant = prepared_rootfs_variant(inject_mycelium, &key);
        self.ensure_prepared_rootfs_with(cached, &variant, |rootfs| {
            try_inject_guest_bootstrap(rootfs, inject_mycelium)?;
            anyhow::ensure!(
                current_key()? == key,
                "chvm guest binaries changed meanwhile; try again"
            );
            Ok(())
        })
    }

    fn ensure_prepared_rootfs_with(
        &mut self,
        cached: &CachedImage,
        variant: &str,
        inject: impl FnOnce(&Path) -> anyhow::Result<()>,
    ) -> Result<String> {
        if let Some(path) = existing_dir(cached.prepared_rootfs_paths.get(variant)) {
            return Ok(path);
        }

        let digest = sanitize_digest(&cached.digest);
        let rootfs = self.ensure_rootfs(cached)?;
        let digest_dir = self.image_dir(&digest)?;
        std::fs::create_dir_all(&digest_dir)?;
        let prepared_dir = digest_dir.join(variant);
        let _prepare_lock = FileLock::exclusive(&prepared_dir)?;

        // Only ever renamed into place, so if it exists it is complete.
        if !prepared_dir.exists() {
            build_dir(&prepared_dir, |temp_dir| {
                copy_dir_contents(Path::new(&rootfs), temp_dir).context("failed to copy rootfs")?;
                inject(temp_dir)
            })
            .map_err(|e| {
                ChvmError::OciError(format!("failed to prepare rootfs {variant}: {e:#}"))
            })?;
        }
        self.record_prepared_rootfs_path(&digest, variant, &prepared_dir)?;

        Ok(prepared_dir.to_string_lossy().to_string())
    }

    fn record_prepared_rootfs_path(
        &mut self,
        digest: &str,
        variant: &str,
        prepared_dir: &Path,
    ) -> Result<()> {
        let _lock = FileLock::exclusive(&self.index_path())?;
        self.reload_index()?;

        if let Some(img) = self.index.images.get_mut(digest) {
            img.prepared_rootfs_paths.insert(
                variant.to_string(),
                prepared_dir.to_string_lossy().to_string(),
            );
            img.last_used_at = Utc::now();
        }
        self.save_index()?;
        Ok(())
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    fn save_index(&self) -> Result<()> {
        let path = self.index_path();
        let data = serde_json::to_string_pretty(&self.index)?;
        atomic_write(&path, data.as_bytes())?;
        self.publish();
        Ok(())
    }

    /// Directory of the image stored under `digest_key`. Whatever a damaged or
    /// edited index has for a key, only a directory of this cache is ever
    /// written to or deleted.
    fn image_dir(&self, digest_key: &str) -> Result<PathBuf> {
        let mut components = Path::new(digest_key).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(name)), None) if name == digest_key => {
                Ok(self.cache_dir.join(name))
            }
            _ => Err(ChvmError::OciError(format!(
                "invalid digest {digest_key:?} in {}",
                self.index_path().display()
            ))),
        }
    }

    /// Delete the files of an image no longer in the index. The rootfs path on
    /// record is not used: in a copied data dir it names the original.
    fn delete_cached_image(&self, digest_key: &str) {
        let result =
            self.image_dir(digest_key)
                .and_then(|dir| match std::fs::remove_dir_all(dir) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
                    _ => Ok(()),
                });
        if let Err(e) = result {
            warn!(digest = %digest_key, error = %e, "Failed to delete the files of a removed image");
        }
    }
}

fn load_index(cache_dir: &Path) -> Result<CacheIndex> {
    let path = cache_dir.join("index.json");
    let data = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&data)?)
}

fn stored_ref_for_image(img: &CachedImage, reference: &str) -> Option<String> {
    if let Some(stored) = img.refs.iter().find(|r| *r == reference) {
        return Some(stored.clone());
    }

    let normalized = crate::oci::registry::normalize_reference(reference);
    img.refs.iter().find(|r| *r == &normalized).cloned()
}

/// `key` identifies the injected binaries, so that VMs get the ones of the
/// installed chvm. Trees with older ones may be in use and stay.
fn prepared_rootfs_variant(inject_mycelium: bool, key: &str) -> String {
    let flavor = if inject_mycelium { "mycelium" } else { "base" };
    format!("prepared-rootfs-{flavor}-{PREPARED_ROOTFS_VERSION}-{key}")
}

fn existing_dir(path: Option<&String>) -> Option<String> {
    path.filter(|path| Path::new(path).is_dir()).cloned()
}

/// Create `dest` atomically: `build` fills a temporary sibling, which is
/// flushed to disk and renamed. On failure nothing is left behind.
///
/// The caller holds the lock for `dest`, so leftovers belong to processes that
/// died, one of them perhaps before it could record `dest`, which is replaced.
fn build_dir(dest: &Path, build: impl FnOnce(&Path) -> anyhow::Result<()>) -> anyhow::Result<()> {
    let parent = dest.parent().context("destination has no parent")?;
    let name = dest.file_name().context("destination has no name")?;
    let prefix = format!(".{}.tmp-", name.to_string_lossy());
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            std::fs::remove_dir_all(entry.path())?;
        }
    }

    let temp_dir = parent.join(format!("{prefix}{}", std::process::id()));
    let result = (|| {
        std::fs::create_dir(&temp_dir)?;
        // This becomes "/" in the guest: readable for all, whatever the umask.
        std::fs::set_permissions(&temp_dir, std::fs::Permissions::from_mode(0o755))?;
        build(&temp_dir)?;
        sync_filesystem(&temp_dir)?;
        if dest.exists() {
            std::fs::remove_dir_all(dest)?;
        }
        std::fs::rename(&temp_dir, dest)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
    result
}

/// Flush the filesystem holding `dir`. Cheaper than fsync on every file of an
/// image, and it reports write errors such as a full disk.
fn sync_filesystem(dir: &Path) -> std::io::Result<()> {
    let dir = std::fs::File::open(dir)?;
    // SAFETY: the descriptor is open for the duration of the call.
    if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn copy_dir_contents(src: &Path, dest: &Path) -> std::io::Result<()> {
    let output = Command::new("cp")
        .arg("-a")
        .arg(format!("{}/.", src.display()))
        .arg(format!("{}/", dest.display()))
        .output()?;

    if output.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "cp failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oci::pull::PullResult;

    fn make_cached_image(cache_dir: &Path) -> CachedImage {
        let digest = "sha256:test";
        let rootfs = cache_dir.join(sanitize_digest(digest)).join("rootfs");
        std::fs::create_dir_all(rootfs.join("bin")).unwrap();
        std::fs::write(rootfs.join("bin/sh"), b"#!/bin/sh\n").unwrap();

        CachedImage {
            digest: digest.into(),
            refs: vec!["docker.io/library/test:latest".into()],
            size: 0,
            created_at: Utc::now(),
            last_used_at: Utc::now(),
            layer_paths: vec![],
            rootfs_path: Some(rootfs.to_string_lossy().to_string()),
            config: None,
            labels: HashMap::new(),
            prepared_rootfs_paths: HashMap::new(),
        }
    }

    #[test]
    fn ensure_prepared_rootfs_persists_variant_path() {
        let temp = tempfile::tempdir().unwrap();
        let mut cache = ImageCache::new(temp.path()).unwrap();
        let cached = make_cached_image(temp.path());
        let digest = sanitize_digest(&cached.digest);
        cache.index.images.insert(digest, cached.clone());
        cache.save_index().unwrap();

        let prepared = cache
            .ensure_prepared_rootfs_with(&cached, "variant", |rootfs| {
                Ok(std::fs::write(rootfs.join("chvm-init"), b"init")?)
            })
            .unwrap();
        assert!(Path::new(&prepared).join("chvm-init").exists());
        assert!(Path::new(&prepared).join("bin/sh").exists());

        let reloaded = cache
            .get(&cached.digest)
            .unwrap()
            .prepared_rootfs_paths
            .get("variant")
            .cloned();
        assert_eq!(reloaded.as_deref(), Some(prepared.as_str()));

        // Other injected content, another tree; the first may be in use.
        let other = cache
            .ensure_prepared_rootfs_with(&cached, "other", |_| Ok(()))
            .unwrap();
        assert_ne!(other, prepared);
        assert!(Path::new(&prepared).exists());
    }

    #[test]
    fn failed_injection_is_not_cached() {
        let temp = tempfile::tempdir().unwrap();
        let mut cache = ImageCache::new(temp.path()).unwrap();
        let cached = make_cached_image(temp.path());
        let digest = sanitize_digest(&cached.digest);
        cache.index.images.insert(digest.clone(), cached.clone());
        cache.save_index().unwrap();

        let err = cache
            .ensure_prepared_rootfs_with(&cached, "variant", |_| anyhow::bail!("no chvm-init"))
            .unwrap_err();
        assert!(err.to_string().contains("no chvm-init"));
        assert!(!temp.path().join(&digest).join("variant").exists());
        assert!(cache
            .get(&cached.digest)
            .unwrap()
            .prepared_rootfs_paths
            .is_empty());
        assert!(leftovers(&temp.path().join(digest)).is_empty());
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with('.'))
            .collect()
    }

    /// Add an image with one real layer holding a file `a`.
    fn add_layered_image(cache: &mut ImageCache) -> (CachedImage, PathBuf) {
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(2000);
        header.set_mode(0o644);
        tar.append_data(&mut header, "a", [b'x'; 2000].as_slice())
            .unwrap();
        let data = tar.into_inner().unwrap();

        let digest = format!("sha256:{}", "d".repeat(64));
        let image_dir = cache.cache_dir.join(sanitize_digest(&digest));
        std::fs::create_dir_all(&image_dir).unwrap();
        let layer_digest = crate::oci::digest::sha256_digest(&data);
        let layer = crate::oci::pull::layer_blob_path(&image_dir, 0, &layer_digest).unwrap();
        std::fs::write(&layer, data).unwrap();
        let cached = cache
            .add(&PullResult {
                reference: "docker.io/library/app:latest".into(),
                digest,
                config: None,
                layer_paths: vec![layer.to_string_lossy().into_owned()],
                cache_dir: image_dir,
            })
            .unwrap();
        (cached, layer)
    }

    #[test]
    fn ensure_rootfs_replaces_unrecorded_leftovers() {
        let temp = tempfile::tempdir().unwrap();
        let mut cache = ImageCache::new(temp.path()).unwrap();
        let (cached, layer) = add_layered_image(&mut cache);
        let image_dir = layer.parent().unwrap();
        // What an interrupted extraction leaves, before and after this version.
        std::fs::create_dir_all(image_dir.join("rootfs/partial")).unwrap();
        std::fs::create_dir_all(image_dir.join(".rootfs.tmp-1/partial")).unwrap();

        let rootfs = PathBuf::from(cache.ensure_rootfs(&cached).unwrap());
        assert!(rootfs.join("a").exists() && !rootfs.join("partial").exists());
        let mode = std::fs::metadata(&rootfs).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o755);
        assert!(leftovers(image_dir).is_empty());

        // A stale handle sees what is recorded instead of extracting again.
        std::fs::write(rootfs.join("marker"), b"").unwrap();
        cache.ensure_rootfs(&cached).unwrap();
        assert!(rootfs.join("marker").exists());
    }

    #[test]
    fn ensure_rootfs_does_not_record_a_failed_extraction() {
        let temp = tempfile::tempdir().unwrap();
        let mut cache = ImageCache::new(temp.path()).unwrap();
        let (cached, layer) = add_layered_image(&mut cache);
        let good = std::fs::read(&layer).unwrap();

        std::fs::write(&layer, &good[..1000]).unwrap();
        let err = cache.ensure_rootfs(&cached).unwrap_err().to_string();
        assert!(err.contains("is damaged"), "{err}");
        assert!(!layer.with_file_name("rootfs").exists());
        assert!(leftovers(layer.parent().unwrap()).is_empty());
        assert!(cache.get(&cached.digest).unwrap().rootfs_path.is_none());

        std::fs::write(&layer, &good).unwrap();
        cache.ensure_rootfs(&cached).unwrap();
        assert!(cache.get(&cached.digest).unwrap().rootfs_path.is_some());
    }

    #[test]
    fn concurrent_extractions_share_one_rootfs() {
        let temp = tempfile::tempdir().unwrap();
        let mut cache = ImageCache::new(temp.path()).unwrap();
        let (cached, _) = add_layered_image(&mut cache);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut cache = ImageCache::new(temp.path()).unwrap();
                    let rootfs = cache.ensure_rootfs(&cached).unwrap();
                    assert_eq!(
                        std::fs::metadata(Path::new(&rootfs).join("a"))
                            .unwrap()
                            .len(),
                        2000
                    );
                });
            }
        });
    }

    fn add_image(
        cache: &mut ImageCache,
        cache_dir: &Path,
        reference: &str,
        digest: &str,
    ) -> CachedImage {
        let digest_key = sanitize_digest(digest);
        let image_dir = cache_dir.join(&digest_key);
        std::fs::create_dir_all(&image_dir).unwrap();
        let layer_path = image_dir.join("layer.tar.gz");
        std::fs::write(&layer_path, b"layer").unwrap();

        cache
            .add(&PullResult {
                reference: reference.to_string(),
                digest: digest.to_string(),
                config: None,
                layer_paths: vec![layer_path.to_string_lossy().to_string()],
                cache_dir: image_dir,
            })
            .unwrap()
    }

    #[test]
    fn remove_reference_preserves_shared_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cache = ImageCache::new(tmp.path()).unwrap();
        let digest = "sha256:abc123";
        add_image(
            &mut cache,
            tmp.path(),
            "docker.io/library/ubuntu:24.04",
            digest,
        );
        add_image(
            &mut cache,
            tmp.path(),
            "docker.io/library/ubuntu:latest",
            digest,
        );

        let result = cache.remove_reference("ubuntu:24.04").unwrap();

        assert_eq!(result.digest, digest);
        assert_eq!(result.removed_refs, vec!["docker.io/library/ubuntu:24.04"]);
        assert!(!result.deleted_image);
        assert_eq!(result.remaining_refs, 1);

        let cached = cache.get("ubuntu:latest").unwrap();
        assert_eq!(cached.refs, vec!["docker.io/library/ubuntu:latest"]);
    }

    #[test]
    fn remove_reference_deletes_last_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cache = ImageCache::new(tmp.path()).unwrap();
        let digest = "sha256:def456";
        add_image(
            &mut cache,
            tmp.path(),
            "docker.io/library/alpine:latest",
            digest,
        );

        let result = cache.remove_reference("alpine:latest").unwrap();

        assert_eq!(result.digest, digest);
        assert!(result.deleted_image);
        assert_eq!(result.remaining_refs, 0);
        assert!(matches!(
            cache.get("alpine:latest"),
            Err(ChvmError::ImageNotFound(_))
        ));
    }

    #[test]
    fn remove_digest_deletes_all_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cache = ImageCache::new(tmp.path()).unwrap();
        let digest = "sha256:789abc";
        add_image(
            &mut cache,
            tmp.path(),
            "docker.io/library/debian:12",
            digest,
        );
        add_image(
            &mut cache,
            tmp.path(),
            "docker.io/library/debian:stable",
            digest,
        );

        let result = cache.remove_digest(digest).unwrap();

        assert_eq!(result.digest, digest);
        assert_eq!(result.removed_refs.len(), 2);
        assert!(result.deleted_image);
        assert_eq!(result.remaining_refs, 0);
        assert!(matches!(
            cache.get("debian:12"),
            Err(ChvmError::ImageNotFound(_))
        ));
    }

    #[test]
    fn removal_never_leaves_the_cache_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim");
        std::fs::create_dir_all(victim.join("rootfs")).unwrap();
        let cache_dir = tmp.path().join("images");
        let mut cache = ImageCache::new(&cache_dir).unwrap();

        // A data dir copied from elsewhere, and index files edited by hand.
        let absolute = victim.to_string_lossy().into_owned();
        for key in ["sha256:copied", "../victim", "", ".", "..", &absolute] {
            let mut image = make_cached_image(&cache_dir);
            image.digest = key.into();
            image.rootfs_path = Some(victim.to_string_lossy().into_owned());
            image.prepared_rootfs_paths.clear();
            cache
                .index
                .images
                .insert(sanitize_digest(key), image.clone());
            cache.save_index().unwrap();
            if key != "sha256:copied" {
                image.rootfs_path = None;
                assert!(cache.ensure_rootfs(&image).is_err(), "{key}");
            }
            cache.remove_digest(key).unwrap();
            assert!(victim.join("rootfs").exists(), "{key}");
            assert!(cache_dir.join("index.json").exists(), "{key}");
        }
    }

    #[test]
    fn images_can_be_removed_by_any_form_of_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cache = ImageCache::new(tmp.path()).unwrap();
        for (digest, given) in [
            ("sha256:abc123", "sha256:abc123"),
            ("sha256:abc123", "abc123"),
            ("sha512:def456", "sha512:def456"),
        ] {
            for tag in ["a", "b"] {
                let reference = format!("docker.io/library/app:{tag}");
                add_image(&mut cache, tmp.path(), &reference, digest);
            }
            let result = cache.remove_reference(given).unwrap();
            assert_eq!(result.digest, digest);
            assert_eq!(result.removed_refs.len(), 2);
            assert!(cache.list().is_empty(), "{given}");
        }
    }
}
