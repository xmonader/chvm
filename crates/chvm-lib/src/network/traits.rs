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
    /// Everything setup created for this VM. Persist it, and pass it to
    /// [`crate::network::teardown_owned`] to undo the setup.
    pub ownership: NetworkOwnership,
}

/// Configuration for tearing down networking without an ownership record.
pub struct TeardownConfig {
    pub vm_id: String,
    /// Address whose *untagged* rules (installed by a chvm that predates
    /// ownership tracking) should go too. Pass it only for a VM that was
    /// running until now; an idle VM's address may belong to another VM.
    pub ip_address: Option<String>,
    pub port_forwards: Vec<PortForward>,
}

/// Network backend trait.
// async_trait stamps `#[must_use]` on methods that already return a must-use
// boxed future; newer clippy's double_must_use flags the expansion.
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait NetworkBackend: Send + Sync {
    fn name(&self) -> &str;
    async fn setup(&self, config: &SetupConfig) -> anyhow::Result<NetworkResult>;
    /// Fallback for VMs that have no ownership record; prefer
    /// [`crate::network::teardown_owned`].
    async fn teardown(&self, config: &TeardownConfig) -> anyhow::Result<()>;
}
