/// Registry used when a reference names none.
pub const DEFAULT_REGISTRY: &str = "docker.io";

/// Split a reference into its registry, if it names one, and the rest.
///
/// Follows Docker: the first component is a registry when it is `localhost`
/// or contains a `.` or `:`. Otherwise it is part of the repository name.
pub fn split_registry(reference: &str) -> (Option<&str>, &str) {
    match reference.split_once('/') {
        Some((first, rest)) if first == "localhost" || first.contains(['.', ':']) => {
            (Some(first), rest)
        }
        _ => (None, reference),
    }
}

/// Parse and normalize an OCI image reference.
///
/// Handles Docker Hub shorthand:
///   "alpine" -> "docker.io/library/alpine:latest"
///   "alpine:3.18" -> "docker.io/library/alpine:3.18"
///   "nginx" -> "docker.io/library/nginx:latest"
///   "myuser/myimage" -> "docker.io/myuser/myimage:latest"
///   "ghcr.io/user/repo:v1" -> "ghcr.io/user/repo:v1"
///   "localhost:5000/repo" -> "localhost:5000/repo:latest"
pub fn normalize_reference(reference: &str) -> String {
    let mut r = match split_registry(reference) {
        (Some(_), _) => reference.to_string(),
        (None, name) if name.contains('/') => format!("{DEFAULT_REGISTRY}/{name}"),
        (None, name) => format!("{DEFAULT_REGISTRY}/library/{name}"),
    };

    // Add :latest if no tag or digest. A colon before the last slash belongs
    // to the registry port.
    let name = r.rsplit('/').next().unwrap_or_default();
    if !name.contains(':') && !r.contains('@') {
        r.push_str(":latest");
    }

    r
}

/// Sanitize a digest string for use as a directory name.
pub fn sanitize_digest(digest: &str) -> String {
    digest.trim_start_matches("sha256:").replace(':', "-")
}

/// Validate that a registry-supplied digest is well-formed and uses an
/// algorithm chvm can verify (sha256 or sha512) before it is used to build a
/// filesystem path. Rejects path-traversal payloads such as
/// `sha256:../../etc/cron.d/x`.
pub fn validate_digest(digest: &str) -> anyhow::Result<()> {
    let (algo, hex) = digest
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("malformed digest (no algorithm): {digest}"))?;
    let hex_len = match algo {
        "sha256" => 64,
        "sha512" => 128,
        _ => anyhow::bail!("unsupported digest algorithm: {digest}"),
    };
    if hex.len() != hex_len || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        anyhow::bail!("invalid digest hex: {digest}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_simple() {
        assert_eq!(
            normalize_reference("alpine"),
            "docker.io/library/alpine:latest"
        );
    }

    #[test]
    fn test_normalize_with_tag() {
        assert_eq!(
            normalize_reference("alpine:3.18"),
            "docker.io/library/alpine:3.18"
        );
    }

    #[test]
    fn test_normalize_with_user() {
        assert_eq!(
            normalize_reference("myuser/myimage"),
            "docker.io/myuser/myimage:latest"
        );
    }

    #[test]
    fn test_normalize_full_ref() {
        assert_eq!(
            normalize_reference("ghcr.io/user/repo:v1"),
            "ghcr.io/user/repo:v1"
        );
    }

    #[test]
    fn test_validate_digest_accepts_valid() {
        assert!(validate_digest(&format!("sha256:{}", "a".repeat(64))).is_ok());
        assert!(validate_digest(&format!("sha512:{}", "0".repeat(128))).is_ok());
    }

    #[test]
    fn test_validate_digest_rejects_traversal() {
        assert!(validate_digest("sha256:../../../etc/cron.d/x").is_err());
        assert!(validate_digest("sha256:../evil").is_err());
        assert!(validate_digest("sha256:a/b").is_err());
        assert!(validate_digest("notadigest").is_err());
        assert!(validate_digest("sha256:").is_err());
        assert!(validate_digest("sha256:short").is_err());
    }

    #[test]
    fn test_validate_digest_rejects_unverifiable_algorithms() {
        assert!(validate_digest(&format!("md5:{}", "a".repeat(32))).is_err());
        assert!(validate_digest(&format!("sha384:{}", "a".repeat(96))).is_err());
        assert!(validate_digest(&format!("sha512:{}", "a".repeat(64))).is_err());
        assert!(validate_digest(&format!("sha256:{}", "A".repeat(64))).is_err());
    }

    #[test]
    fn test_normalize_registry_rule() {
        for (input, expected) in [
            ("localhost/name", "localhost/name:latest"),
            ("localhost/name:v1", "localhost/name:v1"),
            ("localhost:5000/x", "localhost:5000/x:latest"),
            ("localhost:5000/a/b:v1", "localhost:5000/a/b:v1"),
            ("127.0.0.1:5000/x", "127.0.0.1:5000/x:latest"),
            ("registry:5000/x", "registry:5000/x:latest"),
            ("ghcr.io/user/repo", "ghcr.io/user/repo:latest"),
            ("a/b/c", "docker.io/a/b/c:latest"),
            ("localhost", "docker.io/library/localhost:latest"),
        ] {
            assert_eq!(normalize_reference(input), expected);
        }
        let pinned = format!("localhost:5000/x@sha256:{}", "a".repeat(64));
        assert_eq!(normalize_reference(&pinned), pinned);
    }

    #[test]
    fn test_normalized_references_keep_their_registry_in_the_client() {
        for (input, registry, repository) in [
            ("alpine", "docker.io", "library/alpine"),
            ("localhost/name", "localhost", "name"),
            ("localhost:5000/x", "localhost:5000", "x"),
        ] {
            let parsed: oci_distribution::Reference = normalize_reference(input).parse().unwrap();
            assert_eq!(parsed.registry(), registry);
            assert_eq!(parsed.repository(), repository);
        }
    }
}
