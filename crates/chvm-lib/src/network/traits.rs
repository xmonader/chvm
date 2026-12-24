use std::path::PathBuf;

use crate::vm::state::{NetworkOwnership, PortForward};

/// Configuration for setting up networking.
pub struct SetupConfig {
    pub vm_id: String,
    pub mode: String,
    pub state_dir: PathBuf,
    pub mac_address: Option<String>,
    pub ip_address: Option<String>,
    pub gateway: Option<String>,
    pub port_forwards: Vec<PortForward>,
    pub mycelium_peers: Vec<String>,
    pub bridge: Option<String>,
}

/// Choices beyond the plain addressing in [`SetupConfig`].
#[derive(Debug, Clone)]
pub struct SetupOptions {
    /// Keep the VM from reaching other guests directly (published ports of
    /// other guests stay reachable through the host). Two VMs can talk to each
    /// other as soon as one of them is not isolated.
    pub isolated: bool,
}

impl Default for SetupOptions {
    fn default() -> Self {
        Self { isolated: true }
    }
}

/// Result of network setup.
#[derive(Debug, Clone)]
pub struct NetworkResult {
    pub tap_device: Option<String>,
    pub mac_address: Option<String>,
    pub ip_address: Option<String>,
    pub gateway: Option<String>,
    pub bridge: Option<String>,
    pub mycelium_enabled: bool,
    pub mycelium_peers: Vec<String>,
    /// The second NIC of `mycelium-host`.
    pub mycelium_link: Option<crate::network::mycelium_host::Link>,
    /// Everything setup created for this VM. Persist it, and pass it to
    /// [`crate::network::teardown_owned`] to undo the setup.
    pub ownership: NetworkOwnership,
}

/// Network backend trait.
// async_trait stamps `#[must_use]` on methods that already return a must-use
// boxed future; newer clippy's double_must_use flags the expansion.
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait NetworkBackend: Send + Sync {
    fn name(&self) -> &str;
    /// Set up networking with default options.
    async fn setup(&self, config: &SetupConfig) -> anyhow::Result<NetworkResult> {
        self.setup_with(config, &SetupOptions::default()).await
    }
    /// Set up networking. On error everything already done is rolled back.
    async fn setup_with(
        &self,
        config: &SetupConfig,
        options: &SetupOptions,
    ) -> anyhow::Result<NetworkResult>;
    /// Fallback for VMs that have no ownership record; prefer
    /// [`crate::network::teardown_owned`].
    async fn teardown(&self, vm_id: &str) -> anyhow::Result<()>;
}
