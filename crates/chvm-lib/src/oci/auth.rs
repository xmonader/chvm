use std::collections::HashMap;
use std::fmt;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use base64::Engine;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::oci::registry::{split_registry, DEFAULT_REGISTRY};
use crate::utils::invoking_user_home;

/// Credentials for authenticating with an OCI registry.
/// Either anonymous or basic auth (username + password together).
#[derive(Default, Clone)]
pub enum RegistryCredentials {
    #[default]
    Anonymous,
    Basic {
        username: String,
        password: String,
    },
}

/// Never prints the password.
impl fmt::Debug for RegistryCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Anonymous => f.write_str("Anonymous"),
            Self::Basic { username, .. } => f
                .debug_struct("Basic")
                .field("username", username)
                .field("password", &"<redacted>")
                .finish(),
        }
    }
}

impl RegistryCredentials {
    fn default() -> Self {
        Self::Anonymous
    }
}

impl RegistryCredentials {
    /// Create credentials from explicit username/password.
    pub fn basic(username: String, password: String) -> Self {
        Self::Basic { username, password }
    }

    /// Convert to `oci_distribution::secrets::RegistryAuth`.
    pub fn to_registry_auth(&self) -> oci_distribution::secrets::RegistryAuth {
        match self {
            RegistryCredentials::Anonymous => oci_distribution::secrets::RegistryAuth::Anonymous,
            RegistryCredentials::Basic { username, password } => {
                oci_distribution::secrets::RegistryAuth::Basic(username.clone(), password.clone())
            }
        }
    }

    /// Get username if basic auth.
    pub fn username(&self) -> Option<&str> {
        match self {
            RegistryCredentials::Anonymous => None,
            RegistryCredentials::Basic { username, .. } => Some(username),
        }
    }

    /// Get password if basic auth.
    pub fn password(&self) -> Option<&str> {
        match self {
            RegistryCredentials::Anonymous => None,
            RegistryCredentials::Basic { password, .. } => Some(password),
        }
    }
}

/// Resolve credentials for a registry from the Docker config.
///
/// Under sudo/doas the invoking user's config comes first, then root's. Falls
/// back to anonymous if no config has a matching entry.
pub fn resolve_credentials(registry: &str) -> RegistryCredentials {
    resolve_credentials_from(&docker_config_candidates(), registry)
}

fn resolve_credentials_from(candidates: &[PathBuf], registry: &str) -> RegistryCredentials {
    for path in candidates.iter().filter(|path| path.exists()) {
        debug!(path = %path.display(), "Found Docker config");
        match DockerConfig::load(path) {
            Ok(config) => {
                if let Some(creds) = config.get_auth(registry) {
                    debug!(registry = registry, "Found credentials in Docker config");
                    return creds;
                }
            }
            Err(e) => {
                warn!(path = %path.display(), error = %e, "Failed to parse Docker config");
            }
        }
    }

    debug!(
        registry = registry,
        "No credentials found, using anonymous access"
    );
    RegistryCredentials::default()
}

/// Places to look for a Docker config.json, in order. An existing
/// `$DOCKER_CONFIG/config.json` is the only one.
fn docker_config_candidates() -> Vec<PathBuf> {
    if let Some(dir) = std::env::var_os("DOCKER_CONFIG") {
        let path = Path::new(&dir).join("config.json");
        if path.exists() {
            return vec![path];
        }
    }

    let mut paths: Vec<PathBuf> = [invoking_user_home(), dirs::home_dir()]
        .into_iter()
        .flatten()
        .map(|home| home.join(".docker").join("config.json"))
        .collect();
    paths.dedup();
    paths
}

/// Parsed Docker config.json. Settings chvm does not know, such as
/// `credsStore` and `credHelpers`, are kept as they are.
#[derive(Default, Serialize, Deserialize)]
pub struct DockerConfig {
    #[serde(default)]
    pub auths: HashMap<String, AuthEntry>,
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct AuthEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<String>,
    /// Fields chvm does not use, such as `identitytoken`.
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

/// Prints setting names only: values may hold tokens.
impl fmt::Debug for DockerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DockerConfig")
            .field("auths", &self.auths)
            .field("other", &self.other.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Prints field names only: every value is a secret.
impl fmt::Debug for AuthEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthEntry")
            .field("auth", &self.auth.as_ref().map(|_| "<redacted>"))
            .field("other", &self.other.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl DockerConfig {
    /// Load and parse a Docker config.json file.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let data = std::fs::read_to_string(path)?;
        let config: DockerConfig = serde_json::from_str(&data)?;
        Ok(config)
    }

    /// Save the Docker config.json file, readable by its owner only.
    ///
    /// Credentials are stored base64-encoded (not encrypted), so the file is
    /// never visible with wider permissions, not even while it is written.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        // Keep a symlinked config (dotfiles) a symlink.
        let path = &std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let dir = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("invalid path {}", path.display()))?;

        // Under sudo/doas the file may live in the invoking user's home. Keep
        // it theirs, or their own docker could no longer read it.
        let owner = [path.as_path()]
            .into_iter()
            .chain(dir.ancestors())
            .find_map(|p| std::fs::metadata(p).ok());
        let own = |fd: std::os::fd::RawFd| -> anyhow::Result<()> {
            if let Some(owner) = owner.as_ref().filter(|_| crate::permissions::is_root()) {
                nix::unistd::fchown(
                    fd,
                    Some(nix::unistd::Uid::from_raw(owner.uid())),
                    Some(nix::unistd::Gid::from_raw(owner.gid())),
                )?;
            }
            Ok(())
        };
        if !dir.exists() {
            std::fs::create_dir_all(dir)?;
            own(std::fs::File::open(dir)?.as_raw_fd())?;
        }

        // Temporary files are created with mode 0600.
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(serde_json::to_string_pretty(self)?.as_bytes())?;
        own(file.as_file().as_raw_fd())?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }

    /// Get credentials from the auths section for a registry. Tries the exact
    /// key first, then other spellings of the same registry.
    pub fn get_auth(&self, registry: &str) -> Option<RegistryCredentials> {
        for key in self.keys_for(registry) {
            match entry_to_credentials(&self.auths[key]) {
                Ok(creds) => return Some(creds),
                Err(e) => {
                    warn!(registry = %key, error = %e, "Failed to parse credentials");
                }
            }
        }
        None
    }

    /// Keys in the auths section that mean `registry`, the exact one first.
    fn keys_for(&self, registry: &str) -> Vec<&String> {
        let wanted = canonical_registry(registry);
        let mut keys: Vec<_> = self
            .auths
            .keys()
            .filter(|key| canonical_registry(key) == wanted)
            .collect();
        keys.sort_by_key(|key| (*key != registry, *key));
        keys
    }

    /// Set credentials in the auths section for a registry.
    pub fn set_auth(&mut self, registry: &str, username: &str, password: &str) {
        let token =
            base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", username, password));
        let entry = self.auths.entry(registry.to_string()).or_default();
        entry.auth = Some(token);
        // These belong to the login being replaced and would win over it.
        for stale in ["identitytoken", "registrytoken", "username", "password"] {
            entry.other.remove(stale);
        }
    }

    /// Remove credentials for a registry from the auths section, under every
    /// key that [`DockerConfig::get_auth`] would find them.
    pub fn remove_auth(&mut self, registry: &str) -> bool {
        let keys: Vec<String> = self.keys_for(registry).into_iter().cloned().collect();
        for key in &keys {
            self.auths.remove(key);
        }
        !keys.is_empty()
    }
}

/// Reduce the spellings of a registry in Docker configs to one: with or
/// without scheme and API version, and the several names of Docker Hub.
/// Other paths stay, since they limit credentials to a namespace.
fn canonical_registry(key: &str) -> &str {
    let host = key
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let host = host
        .strip_suffix("/v1")
        .or_else(|| host.strip_suffix("/v2"))
        .unwrap_or(host);
    match host {
        "index.docker.io" | "registry-1.docker.io" => DEFAULT_REGISTRY,
        host => host,
    }
}

/// Decode a base64 "auth" field (format: "username:password") into RegistryCredentials.
fn entry_to_credentials(entry: &AuthEntry) -> Result<RegistryCredentials, anyhow::Error> {
    let auth = entry
        .auth
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("No auth field found"))?;

    let decoded = base64::engine::general_purpose::STANDARD
        .decode(auth)
        .map_err(|e| anyhow::anyhow!("Invalid base64 encoding: {}", e))?;

    let decoded_str = String::from_utf8(decoded)
        .map_err(|e| anyhow::anyhow!("Invalid UTF-8 in decoded auth: {}", e))?;

    let (user, pass) = decoded_str
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("Auth field missing ':' separator"))?;

    if user.is_empty() || pass.is_empty() {
        return Err(anyhow::anyhow!("Username or password cannot be empty"));
    }

    Ok(RegistryCredentials::basic(
        user.to_string(),
        pass.to_string(),
    ))
}

/// Extract the registry hostname from an image reference.
/// e.g., "docker.io/library/alpine:latest" -> "docker.io"
/// e.g., "ghcr.io/user/repo:v1" -> "ghcr.io"
/// e.g., "alpine:latest" -> "docker.io"
/// e.g., "localhost/name" -> "localhost"
pub fn registry_from_image_ref(image_ref: &str) -> String {
    split_registry(image_ref)
        .0
        .unwrap_or(DEFAULT_REGISTRY)
        .to_string()
}

/// Docker config.json to read and update: the first one that exists, or the
/// default path in the (invoking) user's home.
pub fn docker_config_path() -> Option<PathBuf> {
    let candidates = docker_config_candidates();
    candidates
        .iter()
        .find(|path| path.exists())
        .or(candidates.first())
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_to_registry_auth_anonymous() {
        let creds = RegistryCredentials::default();
        let auth = creds.to_registry_auth();
        assert!(matches!(
            auth,
            oci_distribution::secrets::RegistryAuth::Anonymous
        ));
    }

    #[test]
    fn test_to_registry_auth_basic() {
        let creds = RegistryCredentials::basic("user".into(), "pass".into());
        let auth = creds.to_registry_auth();
        assert!(matches!(
            auth,
            oci_distribution::secrets::RegistryAuth::Basic(_, _)
        ));
    }

    #[test]
    fn test_registry_from_image_ref() {
        assert_eq!(registry_from_image_ref("alpine:latest"), "docker.io");
        assert_eq!(
            registry_from_image_ref("library/alpine:latest"),
            "docker.io"
        );
        assert_eq!(
            registry_from_image_ref("docker.io/library/alpine:latest"),
            "docker.io"
        );
        assert_eq!(registry_from_image_ref("ghcr.io/user/repo:v1"), "ghcr.io");
        assert_eq!(
            registry_from_image_ref("myregistry.com:5000/repo"),
            "myregistry.com:5000"
        );
        assert_eq!(registry_from_image_ref("localhost/name"), "localhost");
    }

    #[test]
    fn test_docker_config_get_auth() {
        let mut config = DockerConfig::default();
        config.set_auth("docker.io", "testuser", "testpass");

        let creds = config.get_auth("docker.io").unwrap();
        assert_eq!(creds.username().unwrap(), "testuser");
        assert_eq!(creds.password().unwrap(), "testpass");
    }

    #[test]
    fn test_docker_config_get_auth_with_https_prefix() {
        let mut config = DockerConfig::default();
        config.auths.insert(
            "https://index.docker.io/v1/".to_string(),
            AuthEntry {
                auth: Some(base64::engine::general_purpose::STANDARD.encode("myuser:mypass")),
                ..Default::default()
            },
        );

        let creds = config.get_auth("index.docker.io").unwrap();
        assert_eq!(creds.username().unwrap(), "myuser");
        assert_eq!(creds.password().unwrap(), "mypass");
    }

    #[test]
    fn test_docker_config_remove_auth() {
        let mut config = DockerConfig::default();
        config.set_auth("docker.io", "testuser", "testpass");
        assert!(config.get_auth("docker.io").is_some());

        assert!(config.remove_auth("docker.io"));
        assert!(config.get_auth("docker.io").is_none());
        assert!(!config.remove_auth("docker.io"));
    }

    #[test]
    fn test_docker_config_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let mut config = DockerConfig::default();
        config.set_auth("docker.io", "user1", "pass1");
        config.set_auth("ghcr.io", "user2", "pass2");

        config.save(&path).unwrap();
        let loaded = DockerConfig::load(&path).unwrap();

        assert!(loaded.get_auth("docker.io").is_some());
        assert!(loaded.get_auth("ghcr.io").is_some());
    }

    #[test]
    fn test_resolve_credentials_falls_back_to_anonymous() {
        // With no Docker config available, should fall back to anonymous
        let resolved = resolve_credentials("nonexistent.registry.io");
        assert!(resolved.username().is_none());
        assert!(resolved.password().is_none());
    }

    #[test]
    fn saving_keeps_settings_chvm_does_not_know() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut original = serde_json::json!({
            "auths": {
                "ghcr.io": {"identitytoken": "secret"},
                "store.example": {},
                "docker.io": {"auth": "b2xkOm9sZA==", "identitytoken": "old"},
            },
            "credHelpers": {"gcr.io": "gcloud"},
            "credsStore": "pass",
            "HttpHeaders": {"X": "y"},
        });
        std::fs::write(&path, original.to_string()).unwrap();

        let mut config = DockerConfig::load(&path).unwrap();
        config.set_auth("docker.io", "user", "pass");
        config.save(&path).unwrap();

        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        // A new login replaces the old token of that registry only.
        original["auths"]["docker.io"] = serde_json::json!({"auth": "dXNlcjpwYXNz"});
        assert_eq!(saved, original);
    }

    #[test]
    fn saved_config_is_private_and_a_symlink_stays() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles.json");
        let link = dir.path().join("config.json");
        std::fs::write(&real, "{}").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut config = DockerConfig::load(&link).unwrap();
        config.set_auth("ghcr.io", "user", "pass");
        config.save(&link).unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::metadata(&real).unwrap().mode() & 0o777, 0o600);
        assert!(DockerConfig::load(&real)
            .unwrap()
            .get_auth("ghcr.io")
            .is_some());

        let nested = dir.path().join("new/.docker/config.json");
        config.save(&nested).unwrap();
        assert_eq!(std::fs::metadata(&nested).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn docker_hub_has_several_names() {
        for key in [
            "https://index.docker.io/v1/",
            "index.docker.io",
            "registry-1.docker.io",
            "https://registry-1.docker.io/v2/",
            "docker.io",
        ] {
            let mut config = DockerConfig::default();
            config.set_auth(key, "user", "pass");
            assert!(config.get_auth("docker.io").is_some(), "{key}");
            assert!(config.get_auth("ghcr.io").is_none(), "{key}");
            assert!(config.remove_auth("docker.io"), "{key}");
            assert!(config.get_auth("docker.io").is_none(), "{key}");
        }
    }

    #[test]
    fn exact_key_wins_and_namespaced_keys_do_not_match() {
        let mut config = DockerConfig::default();
        config.set_auth("https://index.docker.io/v1/", "docker", "x");
        config.set_auth("docker.io", "chvm", "x");
        config.set_auth("quay.io/team", "team", "x");
        let creds = config.get_auth("docker.io").unwrap();
        assert_eq!(creds.username(), Some("chvm"));
        assert!(config.get_auth("quay.io").is_none());
    }

    #[test]
    fn later_configs_are_used_when_the_first_has_no_match() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ["missing", "broken", "user", "root"].map(|n| dir.path().join(n));
        std::fs::write(&paths[1], "not json").unwrap();
        for (path, registry) in [(&paths[2], "ghcr.io"), (&paths[3], "quay.io")] {
            let mut config = DockerConfig::default();
            config.set_auth(registry, path.file_name().unwrap().to_str().unwrap(), "x");
            config.save(path).unwrap();
        }
        let user = |registry| {
            resolve_credentials_from(&paths, registry)
                .username()
                .map(str::to_string)
        };
        assert_eq!(user("ghcr.io").as_deref(), Some("user"));
        assert_eq!(user("quay.io").as_deref(), Some("root"));
        assert_eq!(user("docker.io"), None);
    }

    #[test]
    fn debug_output_has_no_secrets() {
        let creds = RegistryCredentials::basic("user".into(), "hunter2".into());
        let text = format!("{creds:?}");
        assert!(text.contains("user") && !text.contains("hunter2"));

        let config: DockerConfig = serde_json::from_value(serde_json::json!({
            "auths": {"r": {"auth": "c2VjcmV0", "identitytoken": "tok3n"}},
            "HttpHeaders": {"Authorization": "tok3n"},
        }))
        .unwrap();
        let text = format!("{config:?}");
        assert!(!text.contains("c2VjcmV0") && !text.contains("tok3n"));
    }
}
