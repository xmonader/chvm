use std::path::{Path, PathBuf};

use anyhow::Context;
use futures::StreamExt;
use oci_distribution::client::{ClientConfig, ClientProtocol};
use oci_distribution::manifest::{
    ImageIndexEntry, OciDescriptor, OciImageManifest, OciManifest, IMAGE_MANIFEST_LIST_MEDIA_TYPE,
    IMAGE_MANIFEST_MEDIA_TYPE, OCI_IMAGE_INDEX_MEDIA_TYPE, OCI_IMAGE_MEDIA_TYPE,
};
use oci_distribution::{Client, Reference};
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

use crate::oci::auth::RegistryCredentials;
use crate::oci::digest::{sha256_digest, verify_bytes, verify_file, Verifier, MAX_METADATA_BLOB};
use crate::oci::image_config::ImageConfig;
use crate::oci::limits::ImageLimits;
use crate::oci::registry::{sanitize_digest, validate_digest};

const MANIFEST_MEDIA_TYPES: &[&str] = &[
    IMAGE_MANIFEST_MEDIA_TYPE,
    IMAGE_MANIFEST_LIST_MEDIA_TYPE,
    OCI_IMAGE_MEDIA_TYPE,
    OCI_IMAGE_INDEX_MEDIA_TYPE,
];

/// Result of pulling an OCI image.
pub struct PullResult {
    pub reference: String,
    pub digest: String,
    pub config: Option<ImageConfig>,
    pub layer_paths: Vec<String>,
    pub cache_dir: PathBuf,
}

/// Pull an OCI image from a registry.
///
/// Everything is verified against its digest: the manifest against the digest
/// pinned in `image_ref` or listed in the image index, the config and layers
/// against the manifest.
pub async fn pull_image(
    image_ref: &str,
    images_dir: &Path,
    credentials: &RegistryCredentials,
) -> anyhow::Result<PullResult> {
    pull_image_via(ClientProtocol::Https, image_ref, images_dir, credentials).await
}

async fn pull_image_via(
    protocol: ClientProtocol,
    image_ref: &str,
    images_dir: &Path,
    credentials: &RegistryCredentials,
) -> anyhow::Result<PullResult> {
    let normalized = crate::oci::registry::normalize_reference(image_ref);
    info!(image = %normalized, "Pulling image");

    let reference: Reference = normalized
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid image reference: {e}"))?;

    let client = Client::new(ClientConfig {
        protocol,
        ..Default::default()
    });
    let (img_manifest, digest) = resolve_manifest(&client, &reference, credentials).await?;
    info!(digest = %digest, "Got manifest");

    let limits = ImageLimits::from_env();
    let mut total: u64 = 0;
    for layer in &img_manifest.layers {
        total = total.saturating_add(descriptor_size(layer)?);
    }
    anyhow::ensure!(
        total <= limits.max_bytes,
        "image layers are {total} bytes, more than the limit of {} (CHVM_MAX_IMAGE_BYTES)",
        limits.max_bytes
    );

    let config = pull_config(&client, &reference, &img_manifest.config).await?;

    let image_dir = images_dir.join(sanitize_digest(&digest));
    std::fs::create_dir_all(&image_dir)?;

    let mut layer_paths = Vec::new();
    for (i, layer) in img_manifest.layers.iter().enumerate() {
        let layer_path = layer_blob_path(&image_dir, i, &layer.digest)?;
        if reuse_blob(&layer_path, &layer.digest, descriptor_size(layer)?) {
            info!(layer = i, "Layer already cached");
        } else {
            info!(
                layer = i + 1,
                total = img_manifest.layers.len(),
                "Downloading layer"
            );
            pull_layer(&client, &reference, layer, &layer_path)
                .await
                .with_context(|| format!("failed to download layer {}", layer.digest))?;
        }
        layer_paths.push(layer_path.to_string_lossy().to_string());
    }

    Ok(PullResult {
        reference: normalized,
        digest,
        config,
        layer_paths,
        cache_dir: image_dir,
    })
}

/// Fetch the linux/amd64 image manifest for `reference` with its verified digest.
async fn resolve_manifest(
    client: &Client,
    reference: &Reference,
    credentials: &RegistryCredentials,
) -> anyhow::Result<(OciImageManifest, String)> {
    let (manifest, digest) =
        fetch_manifest(client, reference, credentials, reference.digest(), None).await?;
    let index = match manifest {
        OciManifest::Image(manifest) => return Ok((manifest, digest)),
        OciManifest::ImageIndex(index) => index,
    };

    let entry = index
        .manifests
        .iter()
        .find(|m| is_linux_amd64(m))
        .context("image has no linux/amd64 variant")?;
    let child = Reference::with_digest(
        reference.registry().to_string(),
        reference.repository().to_string(),
        entry.digest.clone(),
    );
    let size = u64::try_from(entry.size).context("negative manifest size")?;
    let (manifest, digest) =
        fetch_manifest(client, &child, credentials, Some(&entry.digest), Some(size)).await?;
    match manifest {
        OciManifest::Image(manifest) => Ok((manifest, digest)),
        OciManifest::ImageIndex(_) => anyhow::bail!("image index points to another image index"),
    }
}

fn is_linux_amd64(entry: &ImageIndexEntry) -> bool {
    entry
        .platform
        .as_ref()
        .is_some_and(|p| p.os == "linux" && p.architecture == "amd64")
}

/// Fetch a manifest and verify it against `expected`. Without an expected
/// digest (a tag) the digest of the received bytes is authoritative; the
/// registry's own claim only has to agree with it.
async fn fetch_manifest(
    client: &Client,
    reference: &Reference,
    credentials: &RegistryCredentials,
    expected: Option<&str>,
    size: Option<u64>,
) -> anyhow::Result<(OciManifest, String)> {
    if let Some(expected) = expected {
        validate_digest(expected)?;
    }
    let (body, claimed) = client
        .pull_manifest_raw(
            reference,
            &credentials.to_registry_auth(),
            MANIFEST_MEDIA_TYPES,
        )
        .await?;

    let digest = match expected {
        Some(expected) => {
            verify_bytes(&body, expected, size).context("manifest verification failed")?;
            expected.to_string()
        }
        None => {
            verify_bytes(&body, &claimed, size)
                .context("manifest does not match the digest the registry sent")?;
            sha256_digest(&body)
        }
    };

    let manifest: OciManifest = serde_json::from_slice(&body).context("invalid image manifest")?;
    let schema_version = match &manifest {
        OciManifest::Image(m) => m.schema_version,
        OciManifest::ImageIndex(m) => m.schema_version,
    };
    anyhow::ensure!(
        schema_version == 2,
        "unsupported manifest schema version {schema_version}"
    );
    Ok((manifest, digest))
}

fn descriptor_size(descriptor: &OciDescriptor) -> anyhow::Result<u64> {
    u64::try_from(descriptor.size)
        .with_context(|| format!("negative size for {}", descriptor.digest))
}

async fn pull_config(
    client: &Client,
    reference: &Reference,
    descriptor: &OciDescriptor,
) -> anyhow::Result<Option<ImageConfig>> {
    let size = descriptor_size(descriptor)?;
    anyhow::ensure!(
        size <= MAX_METADATA_BLOB,
        "image config of {size} bytes is too large"
    );
    let mut data = Vec::new();
    pull_verified(client, reference, descriptor, &mut data)
        .await
        .context("failed to download image config")?;
    let value: serde_json::Value = serde_json::from_slice(&data).context("invalid image config")?;
    Ok(ImageConfig::from_oci_config(&value))
}

/// Download to a temporary file and move it into place once verified, so the
/// final path never holds a partial or wrong blob.
async fn pull_layer(
    client: &Client,
    reference: &Reference,
    layer: &OciDescriptor,
    dest: &Path,
) -> anyhow::Result<()> {
    let tmp = temp_blob(dest)?;
    let mut file = tokio::fs::File::from_std(tmp.reopen()?);
    pull_verified(client, reference, layer, &mut file).await?;
    persist_blob(tmp, dest)
}

/// Stream a blob into `out`, stopping as soon as it exceeds its declared size.
async fn pull_verified(
    client: &Client,
    reference: &Reference,
    descriptor: &OciDescriptor,
    out: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> anyhow::Result<()> {
    let mut verifier = Verifier::new(&descriptor.digest, Some(descriptor_size(descriptor)?))?;
    let mut stream = client.pull_blob_stream(reference, descriptor).await?;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        verifier.update(&chunk)?;
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    verifier.finish()
}

/// Path of a cached layer. The name carries the digest, which
/// [`verify_layer_blob`] relies on.
pub(crate) fn layer_blob_path(
    image_dir: &Path,
    index: usize,
    digest: &str,
) -> anyhow::Result<PathBuf> {
    validate_digest(digest)?;
    Ok(image_dir.join(format!("layer-{index}-{}.tar.gz", sanitize_digest(digest))))
}

/// Check a cached layer against the digest in its file name.
pub(crate) fn verify_layer_blob(path: &Path) -> anyhow::Result<()> {
    let digest = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("layer-")?.strip_suffix(".tar.gz"))
        .and_then(|name| name.split_once('-'))
        .map(|(_, digest)| match digest.split_once('-') {
            Some((algorithm, hex)) => format!("{algorithm}:{hex}"),
            None => format!("sha256:{digest}"),
        })
        .with_context(|| format!("no digest in layer file name {}", path.display()))?;
    verify_file(path, &digest, None)
        .with_context(|| format!("cached layer {} is damaged", path.display()))
}

/// Whether the blob at `path` can be used as is. A damaged one is discarded.
pub(crate) fn reuse_blob(path: &Path, digest: &str, size: u64) -> bool {
    if !path.exists() {
        return false;
    }
    match verify_file(path, digest, Some(size)) {
        Ok(()) => true,
        Err(e) => {
            warn!(path = %path.display(), error = %e, "Discarding damaged cached layer");
            false
        }
    }
}

/// A uniquely named temporary file next to `dest`, removed on drop.
pub(crate) fn temp_blob(dest: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new()
        .prefix(".layer-")
        .suffix(".tmp")
        .tempfile_in(dest.parent().unwrap_or(Path::new(".")))
}

pub(crate) fn persist_blob(tmp: tempfile::NamedTempFile, dest: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    tmp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o644))?;
    tmp.as_file().sync_all()?;
    tmp.persist(dest)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /// A registry on the loopback interface that serves whatever it is told,
    /// including content that does not match its digest.
    struct Registry {
        address: String,
        images: tempfile::TempDir,
    }

    /// Request path to (claimed digest, body).
    type Content = HashMap<String, (Option<String>, Vec<u8>)>;

    impl Registry {
        fn serve(content: Content) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap().to_string();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { return };
                    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                    let Some(Ok(request)) = lines.next() else {
                        continue;
                    };
                    for line in lines.by_ref() {
                        if line.map_or(true, |l| l.is_empty()) {
                            break;
                        }
                    }
                    let path = request.split(' ').nth(1).unwrap_or_default();
                    let empty = (None, Vec::new());
                    let (status, (digest, body)) = match content.get(path) {
                        Some(found) => ("200 OK", found),
                        None if path == "/v2/" => ("200 OK", &empty),
                        None => ("404 Not Found", &empty),
                    };
                    let digest = digest
                        .as_ref()
                        .map(|d| format!("Docker-Content-Digest: {d}\r\n"))
                        .unwrap_or_default();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\n{digest}Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(body);
                }
            });
            Self {
                address,
                images: tempfile::tempdir().unwrap(),
            }
        }

        async fn pull(&self, name: &str) -> anyhow::Result<PullResult> {
            pull_image_via(
                ClientProtocol::Http,
                &format!("{}/{name}", self.address),
                self.images.path(),
                &RegistryCredentials::Anonymous,
            )
            .await
        }
    }

    const LAYER: &[u8] = b"layer content";
    const CONFIG: &[u8] = br#"{"config":{"Env":["A=B"]}}"#;

    fn descriptor(data: &[u8]) -> serde_json::Value {
        serde_json::json!({
            "mediaType": "application/octet-stream",
            "digest": sha256_digest(data),
            "size": data.len(),
        })
    }

    fn manifest(layer: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": OCI_IMAGE_MEDIA_TYPE,
            "config": descriptor(CONFIG),
            "layers": [layer],
        }))
        .unwrap()
    }

    fn content(manifests: &[(&str, &[u8])]) -> Content {
        let mut content: Content = [CONFIG, LAYER]
            .map(|b| {
                (
                    format!("/v2/app/blobs/{}", sha256_digest(b)),
                    (None, b.to_vec()),
                )
            })
            .into();
        for (name, body) in manifests {
            content.insert(
                format!("/v2/app/manifests/{name}"),
                (Some(sha256_digest(body)), body.to_vec()),
            );
        }
        content
    }

    fn error(result: anyhow::Result<PullResult>) -> String {
        format!("{:#}", result.err().expect("pull must fail"))
    }

    #[tokio::test]
    async fn pulls_and_verifies_an_image_through_an_index() {
        let image = manifest(descriptor(LAYER));
        let digest = sha256_digest(&image);
        let mut entry = descriptor(&image);
        entry["platform"] = serde_json::json!({"os": "linux", "architecture": "amd64"});
        let index = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": OCI_IMAGE_INDEX_MEDIA_TYPE,
            "manifests": [entry],
        }))
        .unwrap();
        let registry = Registry::serve(content(&[("v1", &index), (&digest, &image)]));

        let result = registry.pull("app:v1").await.unwrap();
        assert_eq!(result.digest, digest);
        assert!(result.config.is_some());
        assert_eq!(std::fs::read(&result.layer_paths[0]).unwrap(), LAYER);
        verify_layer_blob(Path::new(&result.layer_paths[0])).unwrap();

        // A damaged cached layer is downloaded again.
        std::fs::write(&result.layer_paths[0], b"damaged").unwrap();
        assert!(verify_layer_blob(Path::new(&result.layer_paths[0])).is_err());
        let result = registry.pull("app:v1").await.unwrap();
        assert_eq!(std::fs::read(&result.layer_paths[0]).unwrap(), LAYER);
    }

    #[tokio::test]
    async fn enforces_a_pinned_digest() {
        let image = manifest(descriptor(LAYER));
        let digest = sha256_digest(&image);
        let other = sha256_digest(b"what the user asked for");
        let mut served = content(&[(&digest, &image)]);
        // The registry answers for the pinned digest with something else and
        // claims it is right.
        served.insert(
            format!("/v2/app/manifests/{other}"),
            (Some(other.clone()), image.clone()),
        );
        let registry = Registry::serve(served);

        let pulled = registry.pull(&format!("app@{digest}")).await.unwrap();
        assert_eq!(pulled.digest, digest);
        let err = error(registry.pull(&format!("app@{other}")).await);
        assert!(err.contains("digest mismatch"), "{err}");
    }

    #[tokio::test]
    async fn rejects_a_child_manifest_that_does_not_match_the_index() {
        let image = manifest(descriptor(LAYER));
        let mut entry = descriptor(b"another manifest");
        entry["size"] = image.len().into();
        entry["platform"] = serde_json::json!({"os": "linux", "architecture": "amd64"});
        let index = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "manifests": [entry.clone()],
        }))
        .unwrap();
        let child = entry["digest"].as_str().unwrap();
        let registry = Registry::serve(content(&[("v1", &index), (child, &image)]));
        let err = error(registry.pull("app:v1").await);
        assert!(err.contains("digest mismatch"), "{err}");
    }

    #[tokio::test]
    async fn rejects_a_manifest_that_contradicts_the_digest_header() {
        let image = manifest(descriptor(LAYER));
        let mut served = content(&[]);
        served.insert(
            "/v2/app/manifests/v1".into(),
            (Some(sha256_digest(b"other")), image),
        );
        let err = error(Registry::serve(served).pull("app:v1").await);
        assert!(err.contains("digest mismatch"), "{err}");
    }

    #[tokio::test]
    async fn rejects_config_and_layers_that_do_not_match() {
        for blob in [CONFIG, LAYER] {
            let image = manifest(descriptor(LAYER));
            let mut served = content(&[("v1", &image)]);
            let mut forged = blob.to_vec();
            forged[0] ^= 1;
            served.insert(
                format!("/v2/app/blobs/{}", sha256_digest(blob)),
                (None, forged),
            );
            let registry = Registry::serve(served);
            let err = error(registry.pull("app:v1").await);
            assert!(err.contains("digest mismatch"), "{err}");
            // Nothing partial stays in the cache.
            let files = std::fs::read_dir(registry.images.path())
                .unwrap()
                .flat_map(|dir| std::fs::read_dir(dir.unwrap().path()).unwrap())
                .count();
            assert_eq!(files, 0);
        }
    }

    #[tokio::test]
    async fn enforces_declared_sizes_and_the_image_limit() {
        let mut layer = descriptor(LAYER);
        layer["size"] = 5.into();
        let registry = Registry::serve(content(&[("v1", &manifest(layer.clone()))]));
        let err = error(registry.pull("app:v1").await);
        assert!(err.contains("declared size"), "{err}");

        layer["size"] = (1u64 << 60).into();
        let registry = Registry::serve(content(&[("v1", &manifest(layer))]));
        let err = error(registry.pull("app:v1").await);
        assert!(err.contains("CHVM_MAX_IMAGE_BYTES"), "{err}");
    }

    #[tokio::test]
    async fn rejects_digest_algorithms_it_cannot_verify() {
        let mut layer = descriptor(LAYER);
        layer["digest"] = format!("md5:{}", "a".repeat(32)).into();
        let registry = Registry::serve(content(&[("v1", &manifest(layer))]));
        let err = error(registry.pull("app:v1").await);
        assert!(err.contains("unsupported digest algorithm"), "{err}");
    }
}
