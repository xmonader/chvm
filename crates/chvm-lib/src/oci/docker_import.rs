use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Context;
use tracing::info;

use crate::oci::digest::{copy_verified, pinned_digest, verify_bytes, MAX_METADATA_BLOB};
use crate::oci::image_config::ImageConfig;
use crate::oci::limits::{ImageLimits, Meter};
use crate::oci::pull::{layer_blob_path, persist_blob, reuse_blob, temp_blob, PullResult};
use crate::oci::registry::{sanitize_digest, validate_digest};

/// Container runtimes to check for local images, in priority order.
const RUNTIMES: &[&str] = &["docker", "podman"];

/// Find which local container runtime (docker/podman) has this image.
/// Returns the runtime command name if found.
pub fn find_local_runtime(image_ref: &str) -> Option<&'static str> {
    for runtime in RUNTIMES {
        let ok = Command::new(runtime)
            .args(["image", "inspect", image_ref])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Some(runtime);
        }
    }
    None
}

/// Import an OCI image from a local container runtime using `<runtime> save`.
///
/// Both `docker save` (since version 25) and `podman save` in its OCI format
/// produce an OCI layout tar with:
///   - index.json → manifest index
///   - blobs/sha256/<digest> → manifest, config, and layer blobs
///
/// We extract this to the chvm images directory and return a PullResult
/// compatible with the existing cache.
pub fn import_from_local(
    runtime: &str,
    image_ref: &str,
    images_dir: &Path,
) -> anyhow::Result<PullResult> {
    info!(image = %image_ref, runtime = %runtime, "Importing from local container runtime");

    // An image can be larger than memory, so it goes straight to disk.
    let layout = tempfile::tempdir_in(images_dir)?;
    let mut child = Command::new(runtime)
        .args(save_args(runtime))
        .arg(image_ref)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to run {runtime}"))?;
    let stdout = child.stdout.take().context("no stdout")?;
    let mut stderr_pipe = child.stderr.take().context("no stderr")?;
    // Read stderr on the side so that the child never blocks on it.
    let stderr = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut text);
        String::from_utf8_lossy(&text).trim().to_string()
    });

    let unpacked = safe_unpack(stdout, layout.path(), ImageLimits::from_env());
    if unpacked.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let stderr = stderr.join().unwrap_or_default();
    unpacked.with_context(|| format!("reading {runtime} save output failed ({stderr})"))?;
    anyhow::ensure!(status.success(), "{runtime} save failed: {stderr}");

    import_oci_layout(layout.path(), image_ref, images_dir)
}

/// podman's default format is the old one of docker, without an OCI index.
fn save_args(runtime: &str) -> &'static [&'static str] {
    match runtime {
        "podman" => &["save", "--format", "oci-archive"],
        _ => &["save"],
    }
}

/// Import the linux/amd64 image of an OCI layout directory into the chvm image
/// cache, verifying every blob against its digest.
fn import_oci_layout(
    layout: &Path,
    image_ref: &str,
    images_dir: &Path,
) -> anyhow::Result<PullResult> {
    let index: serde_json::Value = serde_json::from_slice(
        &read_limited(&layout.join("index.json")).context("no OCI index in saved image")?,
    )?;

    // The top-level descriptor points to an image index or an image manifest.
    let top = &index["manifests"][0];
    let top_digest = descriptor_digest(top).context("no manifests in index.json")?;
    let top_manifest = read_json_blob(layout, top)?;

    let (manifest_digest, manifest) = if top_manifest.get("layers").is_some() {
        (top_digest, top_manifest)
    } else {
        // Image index — find linux/amd64
        let entry = top_manifest["manifests"]
            .as_array()
            .context("invalid manifest index")?
            .iter()
            .find(|m| {
                let p = &m["platform"];
                p["os"].as_str() == Some("linux") && p["architecture"].as_str() == Some("amd64")
            })
            .context("no linux/amd64 manifest found")?;
        (descriptor_digest(entry)?, read_json_blob(layout, entry)?)
    };

    if let Some(pinned) = pinned_digest(image_ref) {
        anyhow::ensure!(
            pinned == top_digest || pinned == manifest_digest,
            "local image has digest {top_digest}, not the pinned {pinned}"
        );
    }

    let config = ImageConfig::from_oci_config(&read_json_blob(layout, &manifest["config"])?);

    let image_dir = images_dir.join(sanitize_digest(manifest_digest));
    std::fs::create_dir_all(&image_dir)?;

    // Copy layer blobs to the cache directory
    let layers = manifest["layers"]
        .as_array()
        .context("manifest has no layers")?;

    let mut layer_paths = Vec::new();
    for (i, layer) in layers.iter().enumerate() {
        let digest = descriptor_digest(layer)?;
        let size = descriptor_size(layer)?;
        let dest = layer_blob_path(&image_dir, i, digest)?;

        if !reuse_blob(&dest, digest, size) {
            let mut src = File::open(blob_path(layout, digest)?)
                .with_context(|| format!("layer {digest} is missing"))?;
            let mut tmp = temp_blob(&dest)?;
            copy_verified(&mut src, &mut tmp, digest, Some(size))?;
            persist_blob(tmp, &dest)?;
            info!(layer = i, "Copied layer");
        }

        layer_paths.push(dest.to_string_lossy().to_string());
    }

    info!(image = %image_ref, digest = %manifest_digest, "Local import complete");

    Ok(PullResult {
        reference: image_ref.to_string(),
        digest: manifest_digest.to_string(),
        config,
        layer_paths,
        cache_dir: image_dir,
    })
}

fn descriptor_digest(descriptor: &serde_json::Value) -> anyhow::Result<&str> {
    let digest = descriptor["digest"]
        .as_str()
        .context("descriptor has no digest")?;
    validate_digest(digest)?;
    Ok(digest)
}

fn descriptor_size(descriptor: &serde_json::Value) -> anyhow::Result<u64> {
    descriptor["size"]
        .as_u64()
        .context("descriptor has no valid size")
}

/// Read and verify a JSON blob from the OCI layout.
fn read_json_blob(
    layout: &Path,
    descriptor: &serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let digest = descriptor_digest(descriptor)?;
    let data = read_limited(&blob_path(layout, digest)?)
        .with_context(|| format!("failed to read blob {digest}"))?;
    verify_bytes(&data, digest, Some(descriptor_size(descriptor)?))?;
    Ok(serde_json::from_slice(&data)?)
}

/// Read a manifest-sized file.
fn read_limited(path: &Path) -> anyhow::Result<Vec<u8>> {
    let mut data = Vec::new();
    File::open(path)?
        .take(MAX_METADATA_BLOB + 1)
        .read_to_end(&mut data)?;
    anyhow::ensure!(
        data.len() as u64 <= MAX_METADATA_BLOB,
        "{} is too large",
        path.display()
    );
    Ok(data)
}

/// Get the filesystem path for a blob given its digest ("sha256:abc123...").
fn blob_path(layout: &Path, digest: &str) -> anyhow::Result<PathBuf> {
    validate_digest(digest)?;
    let (algorithm, hex) = digest.split_once(':').context("malformed digest")?;
    Ok(layout.join("blobs").join(algorithm).join(hex))
}

/// Validate that a tar entry path is safe (no path traversal).
fn sanitize_archive_path(path: &Path) -> Option<PathBuf> {
    let mut sanitized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => sanitized.push(part),
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => return None,
        }
    }
    Some(sanitized)
}

/// Unpack a tar stream with path traversal protection.
/// Rejects unsafe paths and link entries that could redirect later blob reads.
fn safe_unpack(tar: impl Read, dest_dir: &Path, limits: ImageLimits) -> anyhow::Result<()> {
    let meter = Meter::new(limits);
    let mut archive = tar::Archive::new(meter.reader(tar));
    archive.set_preserve_permissions(false);

    let mut entries = archive.entries()?;
    while let Some(entry) = meter.metadata(|| entries.next()) {
        let mut entry = entry?;
        meter.count_entry(entry.size())?;
        let path = entry.path()?.to_path_buf();

        let Some(_safe_path) = sanitize_archive_path(&path) else {
            anyhow::bail!("unsafe tar entry path: {}", path.display());
        };

        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            anyhow::bail!("refusing link entry in OCI layout tar: {}", path.display());
        }

        if !entry.unpack_in(dest_dir)? {
            anyhow::bail!("tar entry escaped destination: {}", path.display());
        }
        std::io::copy(&mut entry, &mut std::io::sink())?;
    }
    // Read the padding after the archive, or the writer gets a broken pipe.
    std::io::copy(&mut archive.into_inner(), &mut std::io::sink())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn podman_is_asked_for_the_oci_format() {
        assert_eq!(save_args("docker"), ["save"]);
        assert!(save_args("podman").ends_with(&["--format", "oci-archive"]));
    }
    use crate::oci::digest::sha256_digest;

    const LAYER: &[u8] = b"layer content";

    struct Layout {
        blobs: Vec<(String, Vec<u8>)>,
        index: serde_json::Value,
        digest: String,
    }

    fn layout() -> Layout {
        let descriptor =
            |data: &[u8]| serde_json::json!({"digest": sha256_digest(data), "size": data.len()});
        let config = br#"{"config":{}}"#.to_vec();
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "config": descriptor(&config),
            "layers": [descriptor(LAYER)],
        }))
        .unwrap();
        Layout {
            index: serde_json::json!({"manifests": [descriptor(&manifest)]}),
            digest: sha256_digest(&manifest),
            blobs: [config, manifest, LAYER.to_vec()]
                .map(|data| (sha256_digest(&data), data))
                .into(),
        }
    }

    impl Layout {
        fn tar(&self) -> Vec<u8> {
            let mut tar = tar::Builder::new(Vec::new());
            let mut add = |path: &str, data: &[u8]| {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                tar.append_data(&mut header, path, data).unwrap();
            };
            add("index.json", self.index.to_string().as_bytes());
            for (digest, data) in &self.blobs {
                add(&format!("blobs/{}", digest.replace(':', "/")), data);
            }
            tar.into_inner().unwrap()
        }

        fn import(&self, image_ref: &str) -> anyhow::Result<()> {
            let images = tempfile::tempdir()?;
            let layout = tempfile::tempdir()?;
            safe_unpack(self.tar().as_slice(), layout.path(), ImageLimits::default())?;
            let result = import_oci_layout(layout.path(), image_ref, images.path())?;
            assert_eq!(result.digest, self.digest);
            assert_eq!(std::fs::read(&result.layer_paths[0])?, LAYER);
            Ok(())
        }
    }

    #[test]
    fn imports_a_valid_layout() {
        layout().import("app:v1").unwrap();
    }

    #[test]
    fn enforces_a_pinned_digest() {
        let layout = layout();
        layout.import(&format!("app@{}", layout.digest)).unwrap();
        let other = sha256_digest(b"other");
        let err = layout.import(&format!("app@{other}")).unwrap_err();
        assert!(err.to_string().contains("not the pinned"));
    }

    #[test]
    fn rejects_blobs_that_do_not_match_their_digest() {
        for i in 0..3 {
            let mut layout = layout();
            layout.blobs[i].1[0] ^= 1;
            let err = layout.import("app:v1").unwrap_err();
            assert!(format!("{err:#}").contains("digest mismatch"), "blob {i}");
        }
    }

    #[test]
    fn rejects_digests_that_are_paths() {
        let mut layout = layout();
        layout.index["manifests"][0]["digest"] = "sha256:../../../etc/passwd".into();
        assert!(layout.import("app:v1").is_err());
    }

    #[test]
    fn unpacking_is_limited() {
        let dest = tempfile::tempdir().unwrap();
        let limits = ImageLimits {
            max_bytes: 2000,
            max_entries: 100,
        };
        assert!(safe_unpack(layout().tar().as_slice(), dest.path(), limits).is_err());
    }
}
