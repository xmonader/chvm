use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use nix::sys::signal::Signal;
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::disk::{check_attachments, DiskConfig};
use crate::kernel::KernelManager;

use crate::console::exit_code;
use crate::error::{ChvmError, Result};
use crate::hypervisor;
use crate::hypervisor::process::{find_vmms, is_vmm};
use crate::hypervisor::usage::Usage;
use crate::network::mycelium::resolve_default_peers;
use crate::network::mycelium_host::{self, Expose, MyceliumHostNetwork};
use crate::network::{self, NetworkBackend, SetupConfig, SetupOptions};
use crate::oci;
use crate::paths::Paths;
use crate::storage::{self, PrepareConfig, StorageBackend, StorageResult};
use crate::vm::builder::{generate_vsock_cid, VmBuilder};
use crate::vm::cleanup::{self, WritableLayer};
use crate::vm::command;
use crate::vm::fsm;
use crate::vm::lan::{dhcp_param, LanOptions};
use crate::vm::state::*;
mod disks;

pub use crate::vm::store::StateStore;

/// How long the hypervisor may take to have the VM running.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// Stopping and removing wait for a start that is still in progress.
const STOP_LOCK_TIMEOUT: Duration = Duration::from_secs(90);
/// How long `stop` lets the guest shut down by default.
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(20);
/// The guest is told to be done within the time given to `stop`. This is how
/// much longer it may take, on a busy host or with much data to sync, before it
/// is forced.
const STOP_MARGIN: Duration = Duration::from_secs(2);
/// How long the guest may take to acknowledge a shutdown request.
const GUEST_ACK_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the VMM may take to exit after it has agreed to, or on SIGTERM.
const VMM_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const TERM_TIMEOUT: Duration = Duration::from_secs(3);
/// As long as any address given to a VM.
const LONGEST_ADDRESS: &str = "192.168.200.254/24";
/// How long a killed process may take to disappear.
const KILL_TIMEOUT: Duration = Duration::from_secs(5);

/// Options for creating a VM.
pub struct CreateOptions {
    pub name: Option<String>,
    pub image_ref: Option<String>,
    pub rootfs_path: Option<String>,
    pub vcpu: Option<u32>,
    pub memory_mb: Option<u32>,
    pub storage_backend: Option<String>,
    pub block_disk_size_bytes: Option<u64>,
    pub writable_quota_bytes: Option<u64>,
    pub network_mode: Option<NetworkMode>,
    pub port_forwards: Vec<PortForward>,
    pub env: Vec<String>,
    pub cmd: Vec<String>,
    /// `user[:group]` to run the command as instead of the image's user.
    pub user: Option<String>,
    /// Directory to run the command in instead of the image's.
    pub working_dir: Option<String>,
    pub stdio: StdioOptions,
    pub mounts: Vec<MountConfig>,
    pub kernel_path: Option<String>,
    pub detach: bool,
    pub remove_after: bool,
    pub mycelium_peers: Vec<String>,
    pub lan: LanOptions,
    /// What of a `mycelium-host` VM the overlay may connect to.
    pub mycelium_expose: Vec<Expose>,
    pub credentials: Option<oci::RegistryCredentials>,
    /// Data disks, which must exist.
    pub disks: Vec<DiskConfig>,
}

pub struct ExecOptions {
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub working_dir: Option<String>,
    pub stdio: StdioOptions,
}

/// The chvm that runs a VM in the foreground and is about to connect to it, see
/// [`crate::vsock::proxy::provide_input`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Client {
    /// Rows and columns of its terminal.
    pub size: Option<(u16, u16)>,
}

/// VmManager orchestrates VM lifecycle operations.
pub struct VmManager {
    pub config: Config,
    pub paths: Paths,
    pub state_store: StateStore,
    pub image_cache: oci::ImageCache,
}

impl VmManager {
    pub fn new(config: Config, paths: Paths) -> Result<Self> {
        let state_store = StateStore::open(&paths)?;
        let image_cache = oci::ImageCache::open(&paths)?;

        let mut manager = Self {
            config,
            paths,
            state_store,
            image_cache,
        };
        // Every CLI invocation constructs a manager before dispatching, so
        // this is the chokepoint where a stale on-disk state self-heals:
        // crashed VMMs are driven to Failed (or Stopped when the user had
        // asked for a stop), with leftover resources cleaned up.
        manager.reconcile_at_startup();
        // An earlier chvm may have been interrupted before it could.
        let published = (manager.state_store.publish_missed(false))
            .and_then(|()| manager.image_cache.publish_missed(false));
        if let Err(e) = published {
            warn!(error = %e, "Failed to update what the chvm group sees");
        }
        Ok(manager)
    }

    /// Best-effort startup reconcile, runnable from the synchronous `new`.
    /// Uses the ambient multi-thread runtime when there is one (the CLI), and
    /// a throwaway current-thread runtime in plain sync contexts (library
    /// use, unit tests). Inside an ambient *current-thread* runtime blocking
    /// is impossible, so the sweep is skipped there and left to the next
    /// explicit `refresh_status`/`reconcile` call.
    fn reconcile_at_startup(&mut self) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                if let Err(e) = tokio::task::block_in_place(|| handle.block_on(self.reconcile())) {
                    warn!(error = %e, "Startup reconcile failed");
                }
            }
            Ok(_) => {
                debug!("current-thread runtime: skipping blocking startup reconcile");
            }
            Err(_) => match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => {
                    if let Err(e) = rt.block_on(self.reconcile()) {
                        warn!(error = %e, "Startup reconcile failed");
                    }
                }
                Err(e) => warn!(error = %e, "Failed to build runtime for startup reconcile"),
            },
        }
    }

    /// Drive one VM state through a validated FSM edge.
    ///
    /// This is the single chokepoint for status changes: the edge is checked
    /// against `fsm::transition_allowed`; on success the change is recorded in
    /// the transition ring (with `status_since` stamped) and applied to
    /// `state` (the caller persists). On a rejected edge an error is logged
    /// and the state is left untouched.
    ///
    /// Returns true when the transition was applied.
    fn transition(&mut self, state: &mut RuntimeState, to: VmState, reason: &str) -> bool {
        let from = state.status;
        if !fsm::transition_allowed(from, to) {
            error!(
                vm_id = %state.id,
                from = %from,
                to = %to,
                reason = %reason,
                "Refusing invalid VM state transition"
            );
            return false;
        }
        state.record_transition(to, reason);
        true
    }

    /// Liveness sweep over all VMs: any VM recorded as Running whose VMM
    /// process is gone is driven through a valid FSM edge to Stopped (the
    /// user had requested a stop) or Failed (unexpected exit), with its
    /// network/storage/socket artifacts cleaned up first. Idempotent and
    /// cheap when nothing is wrong. Returns the number of VMs repaired.
    ///
    /// The loaded states only nominate candidates: they may be long outdated.
    async fn sweep_dead_vms(&mut self) -> Result<usize> {
        let candidates: Vec<String> = self
            .state_store
            .list()
            .into_iter()
            .filter(|state| needs_reaping(state) || state.start_in_progress)
            .map(|state| state.id.clone())
            .collect();

        let mut repaired = 0;
        for id in candidates {
            match self.reap(&id).await {
                Ok(true) => repaired += 1,
                Ok(false) => {}
                Err(e) => warn!(vm_id = %id, error = %e, "Failed to repair dead VM"),
            }
        }
        Ok(repaired)
    }

    /// Repair one VM whose VMM looked dead, deciding on what is on disk now.
    /// Does nothing if a lifecycle operation is in progress on it.
    async fn reap(&mut self, vm_id: &str) -> Result<bool> {
        let Some(_op) = network::gc::try_vm_op_lock(&self.paths.vms, vm_id)? else {
            debug!(vm_id = %vm_id, "VM is busy, leaving it to the operation in progress");
            return Ok(false);
        };
        let Some(mut state) = self.state_store.reload_vm(vm_id)? else {
            // Removed meanwhile, and locking it has made the file again.
            self.state_store.remove_lock_files(vm_id);
            return Ok(false);
        };
        if state.start_in_progress {
            // We have the lock, so whoever was starting it is gone.
            info!(vm_id = %vm_id, "Cleaning up after an interrupted start");
            let vm_dir = self.paths.vm_dir(vm_id);
            let interrupted = ChvmError::Other("interrupted".into());
            self.fail_start(&mut state, &vm_dir, &interrupted).await;
            return Ok(true);
        }
        if !needs_reaping(&state) {
            return Ok(false);
        }

        info!(vm_id = %vm_id, "Detected dead VM process, cleaning up resources");
        self.record_exit(&mut state, WritableLayer::Kept).await?;
        Ok(true)
    }

    /// Clean up after a VM whose VMM is gone and persist how it ended. The
    /// caller holds the op lock and has just loaded `state`.
    async fn record_exit(&mut self, state: &mut RuntimeState, layer: WritableLayer) -> Result<()> {
        if let Err(e) = self.teardown_network(state).await {
            warn!(vm_id = %state.id, error = %e, "Failed to teardown network for dead VM");
        }
        self.cleanup_storage(state, layer);
        self.cleanup_runtime_artifacts(&self.paths.vm_dir(&state.id));
        apply_exit(state);
        self.state_store.save(state)
    }

    /// Bring one VM up to date, reaping it if its VMM is gone. `None` means it
    /// has been removed. Other VMs are not touched.
    pub async fn refresh_vm(&mut self, vm_id: &str) -> Result<Option<RuntimeState>> {
        let Some(state) = self.state_store.reload_vm(vm_id)? else {
            return Ok(None);
        };
        if needs_reaping(&state) && self.reap(vm_id).await? {
            return self.state_store.reload_vm(vm_id);
        }
        Ok(Some(state))
    }

    /// Startup reconciliation: liveness sweep plus artifact cleanup, so any
    /// chvm invocation repairs state left inconsistent by a crash. Also runs
    /// on `VmManager::new`; exposed for explicit use and tests.
    pub async fn reconcile(&mut self) -> Result<usize> {
        self.sweep_dead_vms().await
    }

    /// Pull an OCI image into the cache.
    pub async fn pull(
        &mut self,
        image_ref: &str,
        credentials: &oci::RegistryCredentials,
    ) -> Result<oci::CachedImage> {
        info!(image = image_ref, "Pulling image");

        // Try registry pull first
        match oci::pull::pull_image(image_ref, &self.paths.images, credentials).await {
            Ok(result) => {
                let cached = self.image_cache.add(&result)?;
                Ok(cached)
            }
            Err(registry_err) => {
                // Images built locally are not in any registry.
                let runtime = Some(&registry_err)
                    .filter(|e| is_not_available(e))
                    .and_then(|_| oci::docker_import::find_local_runtime(image_ref));
                let Some(runtime) = runtime else {
                    return Err(ChvmError::OciError(format!("{registry_err:#}")));
                };
                info!(
                    image = image_ref,
                    runtime = runtime,
                    "Not available from the registry, importing from local {runtime}"
                );
                let result = oci::docker_import::import_from_local(
                    runtime,
                    image_ref,
                    &self.paths.images,
                )
                .map_err(|e| ChvmError::OciError(format!("{runtime} import failed: {e:#}")))?;
                self.image_cache.add(&result)
            }
        }
    }

    /// Create a new VM.
    pub async fn create(&mut self, opts: CreateOptions) -> Result<RuntimeState> {
        if opts.image_ref.is_none() && opts.rootfs_path.is_none() {
            return Err(ChvmError::Other(
                "either image_ref or rootfs_path must be specified".into(),
            ));
        }

        network::validate_port_forwards(&opts.port_forwards)?;
        self.check_publish(&opts)?;
        self.check_disks_exist(&opts.disks)?;

        let mut vm_id = self.unused_vm_id();
        let mut name = opts.name.clone().unwrap_or_else(|| vm_id.clone());
        validate_name(&name)?;

        // Early best-effort check for a friendlier error before the (slow) pull.
        self.state_store.ensure_distinct(&vm_id, &name)?;

        let credentials = opts.credentials.as_ref().cloned().unwrap_or_default();
        let (rootfs_path, image_ref, image_digest, image_config) =
            self.resolve_image_or_rootfs(&opts, &credentials).await?;

        let build_config = |manager: &Self, vm_id: &str, name: &str| {
            let (rootfs, image_config) = (rootfs_path.clone(), image_config.clone());
            let vm_dir = manager.paths.vm_dir(vm_id);
            manager.build_vm_config(vm_id, name, &opts, rootfs, image_config, &vm_dir)
        };
        let mut vm_config = build_config(self, &vm_id, &name)?;

        // Serialize the authoritative name/ID uniqueness check with the save so
        // two concurrent `create --name X` can't both succeed.
        let _global = self.state_store.global_lock()?;
        self.state_store.reload()?;
        self.state_store.ensure_all_readable()?;
        // A VM created meanwhile may have a name that would select this ID.
        if self.state_store.is_id_taken(&vm_id) {
            vm_id = self.unused_vm_id();
            name = opts.name.clone().unwrap_or_else(|| vm_id.clone());
            vm_config = build_config(self, &vm_id, &name)?;
        }
        self.state_store.ensure_distinct(&vm_id, &name)?;
        // One may have been removed meanwhile.
        self.check_disks_exist(&opts.disks)?;

        if let Some(digest) = &image_digest {
            self.image_cache = oci::ImageCache::open(&self.paths)?;
            if self.image_cache.get(digest).is_err() {
                return Err(ChvmError::ImageNotFound(format!(
                    "{image_ref} (it was removed while the VM was being created)"
                )));
            }
        }

        let state = RuntimeState {
            id: vm_id,
            name,
            image_ref,
            image_digest,
            vm_config,
            status: VmState::Created,
            schema_version: CURRENT_SCHEMA_VERSION,
            stop_requested: false,
            status_since: None,
            transitions: Vec::new(),
            vmm_pid: 0,
            exit_code: None,
            start_in_progress: false,
            network_state: None,
            storage_state: None,
            network_ownership: None,
            created_at: Utc::now(),
            started_at: None,
            stopped_at: None,
        };

        self.state_store.create(&state)?;
        info!(vm_id = %state.id, "VM created");
        Ok(state)
    }

    /// Refuse published ports for a VM without a network, where they would do
    /// nothing, and network options that do not fit. `create` does this too;
    /// calling it first spares a message about pulling the image.
    pub fn check_publish(&self, opts: &CreateOptions) -> Result<()> {
        let mode = self.network_mode(opts);
        if let Some(lan) = opts.lan.resolve(mode, &self.config)? {
            if !opts.port_forwards.is_empty() {
                return Err(ChvmError::Usage(
                    "-p/--publish cannot be used with --network lan: the VM has an address \
                     of its own, where all its ports are reachable"
                        .into(),
                ));
            }
            network::lan::check_bridge(&lan.bridge, &self.config.default_bridge)
                .map_err(|e| ChvmError::NetworkError(format!("{e:#}")))?;
        }
        if opts.port_forwards.is_empty() || mode != NetworkMode::None {
            return Ok(());
        }
        Err(ChvmError::Usage(match opts.network_mode {
            Some(_) => "-p/--publish cannot be used with --network none: \
                        a VM without a network has no port to forward to"
                .into(),
            None => format!(
                "-p/--publish needs a network, but default_network_mode in {} is \"none\": \
                 add --network tap, or leave out -p",
                self.paths.config_file.display()
            ),
        }))
    }

    /// The network mode asked for, or else the configured one.
    fn network_mode(&self, opts: &CreateOptions) -> NetworkMode {
        opts.network_mode
            .unwrap_or_else(|| self.config.default_network_mode.parse().unwrap_or_default())
    }

    /// The program that a VM which has never been started is to run, if it does
    /// not exist in its image. With volumes this is unknown: it may be in one.
    pub fn missing_program<'a>(&self, state: &'a RuntimeState) -> Option<&'a str> {
        let config = &state.vm_config;
        let known = state.status == VmState::Created && config.mounts.is_empty();
        let program = config.init.cmd.first().filter(|_| known)?;
        // Until the first start, this is the root filesystem of the image.
        command::is_missing(Path::new(&config.rootfs.source), &config.init)
            .then_some(program.as_str())
    }

    /// An ID that `ensure_distinct` accepts, unless names leave hardly any.
    fn unused_vm_id(&self) -> String {
        let random = || uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        (0..100)
            .map(|_| random())
            .find(|id| !self.state_store.is_id_taken(id))
            .unwrap_or_else(random)
    }

    /// Start a created VM.
    pub async fn start(&mut self, id_or_name: &str) -> Result<()> {
        self.start_for(id_or_name, None).await
    }

    /// Start a created VM, which is told of the client that will connect.
    pub async fn start_for(&mut self, id_or_name: &str, client: Option<Client>) -> Result<()> {
        let vm_id = self.state_store.resolve(id_or_name)?.id.clone();
        // Hold the per-VM lock for the whole start so a concurrent start can't
        // double-launch the hypervisor; re-read status from disk under the lock.
        let _op = self.state_store.op_lock(&vm_id)?;
        let mut state = self.state_store.resolve_clone(&vm_id)?;

        if state.status == VmState::Running {
            if vmm_alive(&state) {
                return Err(ChvmError::VmAlreadyRunning);
            }
            self.record_exit(&mut state, WritableLayer::Kept).await?;
        }

        info!(vm_id = %state.id, "Starting VM");
        // Whatever becomes of this start, it is no longer the last run's.
        state.exit_code = None;

        let vm_dir = self.paths.vm_dir(&state.id);
        if let Err(e) = self.launch(&mut state, &vm_dir, client).await {
            self.fail_start(&mut state, &vm_dir, &e).await;
            return Err(e);
        }

        info!(vm_id = %state.id, pid = state.vmm_pid, "VM started");
        Ok(())
    }

    /// Prepare storage and network, launch the hypervisor and persist the VM as
    /// running. On error the caller releases whatever `state` says was taken.
    async fn launch(
        &mut self,
        state: &mut RuntimeState,
        vm_dir: &Path,
        client: Option<Client>,
    ) -> Result<()> {
        check_volumes(&state.vm_config.mounts)?;
        // The default kernel may be another one by now.
        check_memory(&state.vm_config)?;
        self.release_leftovers(state, WritableLayer::Kept).await?;
        let ch_bin =
            hypervisor::process::resolve_ch_binary(self.config.cloud_hypervisor_bin.as_deref())?;

        // From here on resources exist that only this process knows of. If it
        // dies, the marker tells the next one to look for them.
        self.mark_starting(state)?;

        // Rebuild the runtime kernel cmdline from the pristine base so repeated
        // start/stop cycles don't accumulate stale/duplicate chvm.* parameters.
        strip_runtime_cmdline_params(&mut state.vm_config.kernel.cmdline);
        let stdio = stdio_param(state.vm_config.init.stdio, client);
        state.vm_config.kernel.cmdline.push_str(&stdio);

        // Prepare storage
        let storage_result = self.prepare_storage(state, vm_dir).await?;
        state.storage_state = Some(StorageState {
            virtiofs_socket: storage_result.socket_path.clone(),
            virtiofs_pid: storage_result.virtiofs_pid,
            block_device: storage_result.block_device.clone(),
            block_format: storage_result.block_format.clone(),
            overlay_dir: storage_result.overlay_dir.clone(),
            overlay_backing_dir: storage_result.overlay_backing_dir.clone(),
        });

        // Update rootfs source to point to prepared storage
        if let Some(ref block) = storage_result.block_device {
            state.vm_config.rootfs.source = block.clone();
            state.vm_config.rootfs.block_format = storage_result.block_format.clone();
        } else if let Some(ref sock) = storage_result.socket_path {
            state.vm_config.rootfs.source = sock.clone();
            state.vm_config.rootfs.block_format = None;
        }

        // A VM the user asked to be networked must not silently boot without.
        self.setup_network(state, vm_dir).await?;

        self.prepare_volumes(state, vm_dir).await?;
        self.attach_disks(state)?;
        hypervisor::cmdline::check_length(&state.vm_config.kernel.cmdline)?;

        self.boot(state, vm_dir, &ch_bin).await
    }

    /// Launch the hypervisor for a fully prepared VM and see it running.
    async fn boot(&mut self, state: &mut RuntimeState, vm_dir: &Path, ch_bin: &str) -> Result<()> {
        let mut vmm = {
            let network = &state.vm_config.network;
            let ports = match network.mode {
                NetworkMode::None => Default::default(),
                _ => network::hold_ports(&network.port_forwards),
            };
            hypervisor::process::spawn(&state.vm_config, vm_dir, ch_bin, ports)?
        };
        state.vmm_pid = vmm.pid();
        if let Err(e) = self.state_store.save(state) {
            vmm.kill().await;
            return Err(e);
        }
        vmm.wait_until_running(START_TIMEOUT)
            .await
            .map_err(|e| hint_at_memory(e, state.vm_config.memory_mb))?;

        state.start_in_progress = false;
        // A completed start cancels any stop request recorded by an earlier
        // stop that never finished (e.g. chvm crashed mid-stop).
        state.stop_requested = false;
        self.transition(state, VmState::Running, "started");
        state.started_at = Some(Utc::now());
        self.state_store.save(state)
    }

    /// Get rid of everything an earlier run may have left, whatever the
    /// recorded status: a VMM nobody knows of, mounts, virtiofsd processes,
    /// sockets and network. Fails if something could not be removed that would
    /// harm the next run.
    async fn release_leftovers(
        &mut self,
        state: &mut RuntimeState,
        layer: WritableLayer,
    ) -> Result<()> {
        self.kill_stray_vmm(state).await?;
        self.cleanup_storage(state, layer);
        self.cleanup_runtime_artifacts(&self.paths.vm_dir(&state.id));
        self.teardown_network(state).await?;
        state.start_in_progress = false;
        state.vmm_pid = 0;
        Ok(())
    }

    /// Kill a VMM that is running for a VM that should have none. The caller
    /// holds the op lock, so it cannot be one that is just being started.
    async fn kill_stray_vmm(&self, state: &RuntimeState) -> Result<()> {
        let Some(socket) = state.vm_config.api_socket_path() else {
            return Ok(());
        };
        for pid in find_vmms(&socket) {
            warn!(vm_id = %state.id, pid = %pid, "Killing a leftover cloud-hypervisor of this VM");
            signal_vmm(pid.as_raw(), &socket, Signal::SIGKILL);
            if !wait_until_gone(pid.as_raw(), &socket, KILL_TIMEOUT).await {
                return Err(ChvmError::ProcessError(format!(
                    "cloud-hypervisor of VM {} is still running and cannot be killed (pid {pid})",
                    state.id
                )));
            }
        }
        Ok(())
    }

    /// Undo a start that failed at any point and persist the outcome.
    async fn fail_start(&mut self, state: &mut RuntimeState, vm_dir: &Path, error: &ChvmError) {
        if let Err(e) = self.kill_stray_vmm(state).await {
            // It still uses everything. The marker makes the next chvm retry.
            warn!(vm_id = %state.id, error = %e, "Cannot clean up after start failure");
            state.start_in_progress = true;
        } else {
            self.release_failed_start(state, vm_dir).await;
        }

        // A VM already marked Failed stays so (there is no self-transition).
        if state.status != VmState::Failed {
            let error = error.to_string();
            let reason = format!("start failed: {}", error.lines().next().unwrap_or_default());
            self.transition(state, VmState::Failed, &reason);
        }
        state.stopped_at = Some(Utc::now());
        if let Err(e) = self.state_store.save(state) {
            warn!(vm_id = %state.id, error = %e, "Failed to persist the failed start");
        }
    }

    async fn release_failed_start(&mut self, state: &mut RuntimeState, vm_dir: &Path) {
        // Network setup rolls back what it has not recorded.
        state.start_in_progress = false;
        if let Err(e) = self.teardown_network(state).await {
            warn!(vm_id = %state.id, error = %e, "Failed to teardown network after start failure");
        }
        self.cleanup_storage(state, WritableLayer::Kept);
        self.cleanup_runtime_artifacts(vm_dir);

        state.vmm_pid = 0;
    }

    /// Stop a running VM. The guest gets `timeout` to end its workload and
    /// power off before it is forced to; with zero it is not even asked.
    pub async fn stop(&mut self, id_or_name: &str, timeout: Duration) -> Result<()> {
        let vm_id = self.state_store.resolve(id_or_name)?.id.clone();
        let _op = self.state_store.op_lock_within(&vm_id, STOP_LOCK_TIMEOUT)?;
        let mut state = self.state_store.resolve_clone(&vm_id)?;

        if needs_reaping(&state) {
            self.record_exit(&mut state, WritableLayer::Kept).await?;
        }
        if state.status != VmState::Running {
            return Err(ChvmError::VmNotRunning);
        }

        self.stop_running(&mut state, timeout, WritableLayer::Kept)
            .await
    }

    /// Stop the hypervisor and tear down resources for an already-resolved,
    /// Running VM. Assumes the caller holds the per-VM op lock.
    async fn stop_running(
        &mut self,
        state: &mut RuntimeState,
        timeout: Duration,
        layer: WritableLayer,
    ) -> Result<()> {
        info!(vm_id = %state.id, "Stopping VM");

        // Record the user's intent before touching the process: if this chvm
        // dies before the stop completes, the next invocation's reconcile
        // sees a dead pid with stop_requested set and lands the VM in
        // Stopped instead of Failed.
        state.stop_requested = true;
        self.state_store.save(state)?;

        if !terminate_vmm(state, timeout).await? {
            // It still uses the network and storage. The next start or removal
            // of the VM tries again.
            self.transition(state, VmState::Failed, "vmm did not exit after SIGKILL");
            state.stopped_at = Some(Utc::now());
            self.state_store.save(state)?;
            return Err(ChvmError::ProcessError(format!(
                "VM {} did not exit after SIGKILL (pid {})",
                state.id, state.vmm_pid
            )));
        }

        self.record_exit(state, layer).await?;
        info!(vm_id = %state.id, "VM stopped");
        Ok(())
    }

    /// Remove a VM.
    pub async fn remove(&mut self, id_or_name: &str, force: bool) -> Result<()> {
        let vm_id = self.state_store.resolve(id_or_name)?.id.clone();
        let _op = self.state_store.op_lock_within(&vm_id, STOP_LOCK_TIMEOUT)?;
        let mut state = self.state_store.resolve_clone(&vm_id)?;

        if state.status == VmState::Running {
            if !vmm_alive(&state) {
                self.record_exit(&mut state, WritableLayer::Discarded)
                    .await?;
            } else if force {
                self.stop_running(&mut state, Duration::ZERO, WritableLayer::Discarded)
                    .await?;
            } else {
                return Err(ChvmError::Other(
                    "VM is running, use --force to remove".into(),
                ));
            }
        }

        // The state is the only record of what is still to be removed, so it
        // must outlive a failure.
        let released = self
            .release_leftovers(&mut state, WritableLayer::Discarded)
            .await;
        if let Err(e) = released {
            self.state_store.save(&state)?;
            return Err(ChvmError::Other(format!(
                "VM {} was not removed: {e}",
                state.id
            )));
        }

        info!(vm_id = %state.id, "Removing VM");
        self.state_store.delete(&state.id)?;
        info!(vm_id = %state.id, "VM removed");
        Ok(())
    }

    /// List all VMs.
    pub fn list(&self) -> Vec<&RuntimeState> {
        self.state_store.list()
    }

    /// Get a specific VM by ID or name.
    pub fn get(&mut self, id_or_name: &str) -> Result<RuntimeState> {
        self.state_store.resolve_clone(id_or_name)
    }

    /// Transition history (oldest first, capped at 32 entries) recorded for
    /// a VM, for display by the CLI.
    pub fn vm_events(&self, id_or_name: &str) -> Result<Vec<TransitionRecord>> {
        Ok(self.state_store.resolve(id_or_name)?.transitions.clone())
    }

    /// Execute a command in a running VM via vsock.
    pub async fn exec(&self, id_or_name: &str, opts: ExecOptions) -> Result<i32> {
        let vsock_path = self.running_vsock(id_or_name)?;
        crate::vsock::proxy::exec_command(&vsock_path, &opts).await
    }

    /// Attach an interactive shell to a running VM via vsock.
    pub async fn attach(&self, id_or_name: &str) -> Result<i32> {
        let vsock_path = self.running_vsock(id_or_name)?;
        crate::vsock::proxy::interactive_shell(&vsock_path).await
    }

    fn running_vsock(&self, id_or_name: &str) -> Result<String> {
        let state = self.state_store.resolve(id_or_name)?;
        if state.status != VmState::Running {
            return Err(ChvmError::VmNotRunning);
        }
        (state.vm_config.vsock_socket_path())
            .ok_or_else(|| ChvmError::VsockError("no state dir".into()))
    }

    /// Whether the VM is running or being started, so that its log may grow.
    /// Leaves it to others to record that it has ended.
    pub fn is_active(&mut self, vm_id: &str) -> bool {
        matches!(self.state_store.reload_vm(vm_id), Ok(Some(state))
            if state.start_in_progress || (state.status == VmState::Running && vmm_alive(&state)))
    }

    /// What a running VM uses, and its runtime counters (network, block, etc.).
    pub async fn stats(
        &mut self,
        id_or_name: &str,
    ) -> Result<(RuntimeState, Usage, serde_json::Value)> {
        self.refresh_status().await?;

        let state = self.state_store.resolve_clone(id_or_name)?;
        if state.status != VmState::Running {
            return Err(ChvmError::VmNotRunning);
        }

        let socket_path = state
            .vm_config
            .api_socket_path()
            .ok_or_else(|| ChvmError::ApiError("no state dir for API socket".into()))?;

        let counters = match crate::hypervisor::api::vm_counters(&socket_path).await {
            Ok(counters) => counters,
            Err(_) if !is_vmm(state.vmm_pid, &socket_path) => {
                self.refresh_status().await?;
                return Err(ChvmError::VmNotRunning);
            }
            Err(err) => return Err(err),
        };
        // The VM may end while it is measured.
        let usage = hypervisor::usage::measure(state.vmm_pid)
            .await
            .map_err(|e| match is_vmm(state.vmm_pid, &socket_path) {
                true => e,
                false => ChvmError::VmNotRunning,
            })?;
        Ok((state, usage, counters))
    }

    /// Refresh VM statuses by checking process liveness.
    /// When a VM's process is found dead, cleans up network and storage
    /// resources, then drives the state to Stopped (stop was requested) or
    /// Failed (unexpected exit) through the FSM.
    pub async fn refresh_status(&mut self) -> Result<()> {
        self.sweep_dead_vms().await?;
        Ok(())
    }

    /// Check mycelium health for a running VM by probing the guest.
    /// Uses a single-attempt probe (no retry loop) for fast results.
    /// Returns the health status and updates persisted state.
    pub async fn check_mycelium_health(&mut self, id_or_name: &str) -> Result<MyceliumHealth> {
        let state = self.state_store.resolve_clone(id_or_name)?;

        if state.status != VmState::Running {
            return Ok(MyceliumHealth::Unknown);
        }

        let mycelium_enabled = state
            .network_state
            .as_ref()
            .is_some_and(|ns| ns.mycelium_enabled);
        if !mycelium_enabled {
            return Ok(MyceliumHealth::Unknown);
        }

        let vsock_path = match state.vm_config.vsock_socket_path() {
            Some(p) => p,
            None => return Ok(MyceliumHealth::Unknown),
        };

        // Single-attempt probe with timeout
        let health_timeout = Duration::from_secs(5);

        if let Some(link) = &state.vm_config.network.mycelium_host.link {
            let health =
                tokio::time::timeout(health_timeout, self.check_mycelium_link(&vsock_path, link))
                    .await
                    .unwrap_or(MyceliumHealth::Unknown);
            if let Err(e) = self.record_mycelium_health(&state, None, health) {
                warn!(vm_id = %state.id, error = %e, "Failed to persist mycelium health update");
            }
            return Ok(health);
        }

        let probed_ip = self
            .probe_mycelium_ip_with_timeout(&vsock_path, health_timeout)
            .await;

        let health = if probed_ip.is_some() {
            MyceliumHealth::Healthy
        } else {
            tokio::time::timeout(
                health_timeout,
                self.check_mycelium_process(&vsock_path, &state.id),
            )
            .await
            .unwrap_or(MyceliumHealth::Unknown)
        };

        if let Err(e) = self.record_mycelium_health(&state, probed_ip, health) {
            warn!(vm_id = %state.id, error = %e, "Failed to persist mycelium health update");
        }

        Ok(health)
    }

    /// Health of a `mycelium-host` VM: the host's node still owns the VM's
    /// address, and the guest has it.
    async fn check_mycelium_link(
        &self,
        vsock_path: &str,
        link: &mycelium_host::Link,
    ) -> MyceliumHealth {
        match mycelium_host::check_host(self.config.mycelium_interface.as_deref()) {
            Ok(node) if node.owns(link.address) => {}
            Ok(node) => {
                warn!(
                    address = %link.address,
                    prefix = %node.prefix(),
                    "The host's mycelium node has another prefix now; restart the VM"
                );
                return MyceliumHealth::Unhealthy;
            }
            Err(e) => {
                warn!("{e}");
                return MyceliumHealth::Unhealthy;
            }
        }
        let opts = ExecOptions {
            cmd: vec!["cat".into(), "/proc/net/if_inet6".into()],
            env: vec![],
            working_dir: None,
            stdio: StdioOptions::default(),
        };
        match crate::vsock::proxy::exec_capture(vsock_path, &opts).await {
            Ok((0, output)) if mycelium_host::has_address(&output, link.address) => {
                MyceliumHealth::Healthy
            }
            Ok((0, _)) => MyceliumHealth::Unhealthy,
            // The image may have no `cat`.
            _ => MyceliumHealth::Unknown,
        }
    }

    /// Persist a probe result. The probe took seconds, in which the VM may have
    /// been stopped, restarted or removed: only the mycelium fields of the run
    /// that was probed are updated.
    fn record_mycelium_health(
        &mut self,
        probed: &RuntimeState,
        ip: Option<String>,
        health: MyceliumHealth,
    ) -> Result<()> {
        let _op = self.state_store.op_lock(&probed.id)?;
        let Some(mut state) = self.state_store.reload_vm(&probed.id)? else {
            return Ok(());
        };
        if state.status != VmState::Running || state.vmm_pid != probed.vmm_pid {
            debug!(vm_id = %state.id, "VM changed during the health probe, discarding the result");
            return Ok(());
        }
        let Some(ref mut ns) = state.network_state else {
            return Ok(());
        };
        if ip.is_some() && ns.mycelium_ip != ip {
            info!(vm_id = %probed.id, mycelium_ip = ?ip, "Mycelium IP updated");
            ns.mycelium_ip = ip;
        }
        ns.mycelium_health = Some(health);
        self.state_store.save(&state)
    }

    /// Remove all VMs that have ended, whether cleanly or not.
    pub async fn prune(&mut self) -> Result<Vec<String>> {
        let stopped: Vec<String> = self
            .state_store
            .list()
            .iter()
            .filter(|s| s.status.has_ended())
            .map(|s| s.id.clone())
            .collect();

        let mut pruned = Vec::new();
        for id in stopped {
            if let Err(e) = self.remove(&id, false).await {
                warn!(vm_id = %id, error = %e, "Failed to prune VM");
            } else {
                pruned.push(id);
            }
        }
        Ok(pruned)
    }

    pub fn remove_image(&mut self, image: &str) -> Result<oci::RemovedImage> {
        // No VM may be created from the image between the check and the removal.
        let _global = self.state_store.global_lock()?;
        self.state_store.reload()?;
        self.state_store.ensure_all_readable()?;
        self.image_cache = oci::ImageCache::open(&self.paths)?;
        let cached = self.image_cache.get(image)?;
        let dependents: Vec<String> = self
            .state_store
            .list()
            .iter()
            .filter(|state| state.image_digest.as_deref() == Some(cached.digest.as_str()))
            .map(|state| format!("{} ({})", state.name, state.id))
            .collect();

        if !dependents.is_empty() {
            return Err(ChvmError::ImageInUse(format!(
                "{} referenced by {}",
                cached.digest,
                dependents.join(", ")
            )));
        }

        if image.starts_with("sha256:") {
            self.image_cache.remove_digest(image)
        } else {
            self.image_cache.remove_reference(image)
        }
    }

    // -- Private helpers --

    /// Resolve image or local rootfs, returning (rootfs_path, image_ref, digest, config).
    async fn resolve_image_or_rootfs(
        &mut self,
        opts: &CreateOptions,
        credentials: &oci::RegistryCredentials,
    ) -> Result<(String, String, Option<String>, Option<oci::ImageConfig>)> {
        if let Some(ref rootfs) = opts.rootfs_path {
            let abs = std::fs::canonicalize(rootfs)?;
            validate_rootfs(&abs)?;
            Ok((
                abs.to_string_lossy().to_string(),
                format!("local:{}", abs.display()),
                None,
                None,
            ))
        } else {
            let ref_str = opts.image_ref.as_deref().ok_or_else(|| {
                ChvmError::Other("image_ref is required when rootfs_path is not set".into())
            })?;
            let cached = match self.image_cache.get(ref_str) {
                Ok(cached) => cached,
                Err(_) => {
                    info!(image = ref_str, "Image not in cache, pulling...");
                    self.pull(ref_str, credentials).await?
                }
            };
            let rootfs = self.image_cache.ensure_rootfs(&cached)?;
            Ok((
                rootfs,
                ref_str.to_string(),
                Some(cached.digest.clone()),
                cached.config.clone(),
            ))
        }
    }

    /// Build the VmConfig from create options using VmBuilder.
    fn build_vm_config(
        &self,
        vm_id: &str,
        name: &str,
        opts: &CreateOptions,
        rootfs_path: String,
        image_config: Option<oci::ImageConfig>,
        vm_dir: &Path,
    ) -> Result<VmConfig> {
        let net_mode = self.network_mode(opts);
        if net_mode != NetworkMode::Mycelium && !opts.mycelium_peers.is_empty() {
            return Err(ChvmError::ConfigError(format!(
                "--mycelium-peers needs --network mycelium, but the network mode is {net_mode}"
            )));
        }
        if net_mode != NetworkMode::MyceliumHost && !opts.mycelium_expose.is_empty() {
            return Err(ChvmError::ConfigError(format!(
                "--mycelium-expose needs --network mycelium-host, but the network mode is {net_mode}"
            )));
        }
        if opts.vcpu == Some(0) || opts.memory_mb == Some(0) {
            return Err(ChvmError::ConfigError(
                "a VM needs at least one vCPU and 1 MB of memory".into(),
            ));
        }
        let kernel = opts
            .kernel_path
            .as_ref()
            .or(self.config.kernel_path.as_ref());
        let kernel_path =
            self.resolve_kernel_path(kernel.map(String::as_str), &net_mode.to_string())?;
        let storage_backend =
            self.select_storage_backend(opts.storage_backend.as_deref(), &kernel_path)?;
        validate_storage_options(&storage_backend, opts)?;
        let storage_type = match storage_backend.as_str() {
            "virtiofs" => RootfsType::VirtioFs,
            "block" => RootfsType::VirtioBlock,
            other => {
                return Err(ChvmError::ConfigError(format!(
                    "invalid storage backend: {other}"
                )));
            }
        };

        let mut builder = VmBuilder::new(vm_id.to_string(), name.to_string())
            .rootfs(rootfs_path, storage_type)
            .vsock_cid(generate_vsock_cid(vm_id))
            .state_dir(vm_dir.to_string_lossy().to_string())
            .log_path(vm_dir.join("console.log").to_string_lossy().to_string())
            .kernel_path(kernel_path)
            .cmd(opts.cmd.clone())
            .env(opts.env.clone())
            .stdio(opts.stdio)
            .port_forwards(opts.port_forwards.clone())
            .lan(opts.lan.resolve(net_mode, &self.config)?)
            .mounts(resolve_volumes(&opts.mounts)?)
            .mycelium_expose(opts.mycelium_expose.clone())
            .mycelium_peers({
                if net_mode == NetworkMode::Mycelium && opts.mycelium_peers.is_empty() {
                    resolve_default_peers(&self.config.default_mycelium_peers)
                } else {
                    opts.mycelium_peers.clone()
                }
            });

        check_attachments(&opts.disks, &opts.mounts)?;
        builder = builder.disks(opts.disks.clone());

        if let Some(ic) = image_config {
            builder = builder.image_config(ic);
        }
        if let Some(vcpu) = opts.vcpu {
            builder = builder.vcpu(vcpu);
        }
        if let Some(mem) = opts.memory_mb {
            builder = builder.memory_mb(mem);
        }
        if let Some(net) = opts.network_mode {
            builder = builder.network_mode(net);
        }
        if let Some(size) = opts.block_disk_size_bytes {
            builder = builder.block_disk_size_bytes(size);
        }
        if let Some(size) = opts.writable_quota_bytes {
            builder = builder.writable_quota_bytes(size);
        }
        if let Some(user) = &opts.user {
            builder = builder.user(user.clone());
        }
        if let Some(dir) = &opts.working_dir {
            if !dir.starts_with('/') {
                return Err(ChvmError::ConfigError(format!(
                    "invalid working directory {dir:?}: must be an absolute path"
                )));
            }
            builder = builder.working_dir(dir.clone());
        }
        builder = builder.storage_backend(storage_backend);

        let vm_config = builder.build(&self.config);
        if let Some(user) = &vm_config.init.user {
            validate_user(user)?;
        }
        check_vcpus(vm_config.vcpu, online_cpus())?;
        check_memory(&vm_config)?;
        hypervisor::cmdline::check_length(&expected_cmdline(&vm_config))?;
        Ok(vm_config)
    }

    fn resolve_kernel_path(&self, preferred: Option<&str>, network_mode: &str) -> Result<String> {
        if let Some(path) = preferred {
            // Absolute, as the VM may be started from another directory.
            let kernel = crate::kernel::validate_bootable_kernel(Path::new(path))?;
            return Ok(kernel.to_string_lossy().into_owned());
        }

        // Use kernel manager to select
        let kernel_mgr = crate::kernel::KernelManager::new(&self.paths.kernels);
        kernel_mgr.select_kernel(network_mode)
    }

    async fn prepare_storage(
        &mut self,
        state: &RuntimeState,
        vm_dir: &Path,
    ) -> Result<StorageResult> {
        let backend: Box<dyn StorageBackend> = match state.vm_config.rootfs.rootfs_type {
            RootfsType::VirtioBlock => Box::new(storage::block::BlockStorage),
            RootfsType::VirtioFs => Box::new(storage::virtiofs::VirtioFsBackend::new(
                self.config.virtiofsd_bin.clone(),
            )),
        };
        let inject_mycelium = state.vm_config.network.mode == NetworkMode::Mycelium;
        let (rootfs_path, inject_runtime_binaries) =
            self.resolve_storage_rootfs_source(state, inject_mycelium)?;

        let config = PrepareConfig {
            vm_id: state.id.clone(),
            rootfs_path,
            state_dir: vm_dir.to_path_buf(),
            read_only: state.vm_config.rootfs.read_only,
            tag: "rootfs".into(),
            inject_mycelium,
            inject_runtime_binaries,
            block_disk_size_bytes: state.vm_config.rootfs.block_disk_size_bytes,
            writable_quota_bytes: state.vm_config.rootfs.writable_quota_bytes,
        };

        backend
            .prepare(&config)
            .await
            .map_err(|e| ChvmError::StorageError(format!("{e:#}")))
    }

    fn select_storage_backend(&self, requested: Option<&str>, kernel_path: &str) -> Result<String> {
        let backend = choose_storage_backend(
            requested,
            &self.config.default_storage_backend,
            self.can_use_virtiofs(Path::new(kernel_path)),
        )?;

        if requested.is_none()
            && self.config.default_storage_backend == "virtiofs"
            && backend == "block"
        {
            // Normal with the kernel that `chvm setup` extracts from the host, so
            // no reason to write to stderr on every run. `chvm doctor` tells.
            info!(
                kernel = kernel_path,
                "Default virtiofs storage unavailable on this host, falling back to block"
            );
        }

        Ok(backend)
    }

    fn can_use_virtiofs(&self, kernel_path: &Path) -> bool {
        if storage::virtiofs::find_virtiofsd_path(self.config.virtiofsd_bin.as_deref()).is_err() {
            return false;
        }

        let kernel_mgr = KernelManager::new(&self.paths.kernels);
        kernel_mgr.kernel_supports_virtiofs_root(kernel_path)
    }

    fn resolve_storage_rootfs_source(
        &mut self,
        state: &RuntimeState,
        inject_mycelium: bool,
    ) -> Result<(String, bool)> {
        if let Some(ref digest) = state.image_digest {
            let cached = self.image_cache.get(digest)?;
            return match state.vm_config.rootfs.rootfs_type {
                RootfsType::VirtioFs => Ok((
                    self.image_cache
                        .ensure_prepared_rootfs(&cached, inject_mycelium)?,
                    false,
                )),
                RootfsType::VirtioBlock => Ok((self.image_cache.ensure_rootfs(&cached)?, true)),
            };
        }

        if let Some(local_rootfs) = state.image_ref.strip_prefix("local:") {
            return Ok((local_rootfs.to_string(), true));
        }

        Ok((state.vm_config.rootfs.source.clone(), true))
    }

    async fn setup_network(&mut self, state: &mut RuntimeState, vm_dir: &Path) -> Result<()> {
        if state.vm_config.network.mode == NetworkMode::None {
            return Ok(());
        }
        let _network_lock = self.state_store.network_lock()?;
        self.state_store.reload()?;
        self.state_store.ensure_all_readable()?;
        self.check_port_conflicts(state)?;

        let backend: Box<dyn NetworkBackend> = match state.vm_config.network.mode {
            NetworkMode::Tap => Box::new(network::tap::TapNetwork),
            NetworkMode::Mycelium => Box::new(network::mycelium::MyceliumNetwork),
            NetworkMode::Lan => Box::new(self.lan_network(state)?),
            NetworkMode::MyceliumHost => Box::new(MyceliumHostNetwork {
                interface: self.config.mycelium_interface.clone(),
                expose: state.vm_config.network.mycelium_host.expose.clone(),
            }),
            NetworkMode::None => return Ok(()),
        };

        let allocated_ip = match state.vm_config.network.mode {
            NetworkMode::Tap | NetworkMode::Mycelium | NetworkMode::MyceliumHost => {
                Some(self.allocate_bridge_ip(state)?)
            }
            // The LAN assigns it.
            NetworkMode::Lan | NetworkMode::None => None,
        };
        let allocated_gateway = allocated_ip
            .as_ref()
            .map(|_| network::bridge::GATEWAY.to_string());

        let config = SetupConfig {
            vm_id: state.id.clone(),
            mode: state.vm_config.network.mode.to_string(),
            state_dir: vm_dir.to_path_buf(),
            mac_address: state.vm_config.network.mac_address.clone(),
            ip_address: allocated_ip,
            gateway: allocated_gateway,
            port_forwards: state.vm_config.network.port_forwards.clone(),
            mycelium_peers: state.vm_config.network.mycelium_peers.clone(),
            bridge: Some(self.config.default_bridge.clone()),
        };

        let result = backend
            .setup_with(&config, &SetupOptions::default())
            .await
            .map_err(|e| ChvmError::NetworkError(format!("{e:#}")))?;
        state.network_ownership = Some(result.ownership.clone());

        state.network_state = Some(NetworkState {
            tap_device: result.tap_device.clone(),
            bridge: result.bridge.clone(),
            mac_address: result.mac_address.clone(),
            ip_address: result.ip_address.clone(),
            gateway: result.gateway.clone(),
            mycelium_enabled: result.mycelium_enabled,
            mycelium_peers: result.mycelium_peers.clone(),
            // Known at once for `mycelium-host`, asked of the guest otherwise.
            mycelium_ip: (result.mycelium_link.as_ref()).map(|link| link.address.to_string()),
            mycelium_health: None,
        });

        state.vm_config.network.tap_device = result.tap_device;
        state.vm_config.network.ip_address = result.ip_address.clone();
        state.vm_config.network.gateway = result.gateway.clone();

        let peers = Some(result.mycelium_peers.as_slice()).filter(|_| result.mycelium_enabled);
        let mut params = network_params(
            result.ip_address.as_deref(),
            result.gateway.as_deref(),
            peers.unwrap_or_default(),
        );
        params += &dhcp_param(state.vm_config.network.lan.as_ref(), &state.name);
        state.vm_config.kernel.cmdline.push_str(&params);
        if let Some(link) = &result.mycelium_link {
            state
                .vm_config
                .kernel
                .cmdline
                .push_str(&link.cmdline_param());
        }
        state.vm_config.network.mycelium_host.link = result.mycelium_link;

        // Persist the ownership record and the reserved IP before releasing the allocation lock so concurrent
        // starts cannot pick the same address.
        self.state_store.save(state)?;

        Ok(())
    }

    async fn check_mycelium_process(&self, vsock_path: &str, vm_id: &str) -> MyceliumHealth {
        let ps_opts = ExecOptions {
            cmd: vec![
                "sh".into(),
                "-c".into(),
                "ps aux 2>/dev/null | grep '[m]ycelium' || ps 2>/dev/null | grep '[m]ycelium'"
                    .into(),
            ],
            env: vec![],
            working_dir: None,
            stdio: StdioOptions::default(),
        };

        let process_alive = matches!(
            crate::vsock::proxy::exec_capture(vsock_path, &ps_opts).await,
            Ok((0, _))
        );

        if process_alive {
            MyceliumHealth::Healthy
        } else {
            warn!(vm_id = %vm_id, "Mycelium process not running in guest");
            MyceliumHealth::Unhealthy
        }
    }

    /// Probe the guest for its mycelium IPv6 address via vsock.
    /// Tries `ip` command first, falls back to reading /proc/net/if_inet6
    /// for images that don't have iproute2 installed (e.g. nginx, redis).
    async fn probe_mycelium_ip(&self, vsock_path: &str) -> Option<String> {
        // Method 1: try `ip` command
        let ip_opts = ExecOptions {
            cmd: vec![
                "ip".into(),
                "-6".into(),
                "-o".into(),
                "addr".into(),
                "show".into(),
                "dev".into(),
                "mycelium".into(),
                "scope".into(),
                "global".into(),
            ],
            env: vec![],
            working_dir: None,
            stdio: StdioOptions::default(),
        };

        if let Ok((0, output)) = crate::vsock::proxy::exec_capture(vsock_path, &ip_opts).await {
            if let Some(ip) = parse_ip_command_output(&output) {
                return Some(ip);
            }
        }

        // Method 2: fall back to /proc/net/if_inet6 (works without iproute2)
        let proc_opts = ExecOptions {
            cmd: vec!["cat".into(), "/proc/net/if_inet6".into()],
            env: vec![],
            working_dir: None,
            stdio: StdioOptions::default(),
        };

        if let Ok((0, output)) = crate::vsock::proxy::exec_capture(vsock_path, &proc_opts).await {
            if let Some(ip) = parse_if_inet6_output(&output, "mycelium") {
                return Some(ip);
            }
        }

        None
    }

    async fn probe_mycelium_ip_with_timeout(
        &self,
        vsock_path: &str,
        timeout: Duration,
    ) -> Option<String> {
        tokio::time::timeout(timeout, self.probe_mycelium_ip(vsock_path))
            .await
            .ok()
            .flatten()
    }

    /// Remove the VM's host network resources and the address from its state.
    /// The caller persists `state`, which afterwards describes exactly what
    /// could not be removed.
    async fn teardown_network(&self, state: &mut RuntimeState) -> Result<()> {
        if let Some(ownership) = &state.network_ownership {
            let outcome = network::teardown_owned(&state.id, ownership);
            state.network_ownership = outcome.remaining.clone();
            forget_address(state);
            return outcome
                .into_result()
                .map_err(|e| ChvmError::NetworkError(format!("{e:#}")));
        }

        // Without a record there is something to remove only if chvm was killed
        // before it could write one.
        if !state.start_in_progress {
            return Ok(());
        }
        let backend: Box<dyn NetworkBackend> = match state.vm_config.network.mode {
            NetworkMode::Tap => Box::new(network::tap::TapNetwork),
            NetworkMode::Mycelium => Box::new(network::mycelium::MyceliumNetwork),
            NetworkMode::Lan => Box::new(self.lan_network(state)?),
            NetworkMode::MyceliumHost => Box::<MyceliumHostNetwork>::default(),
            NetworkMode::None => return Ok(()),
        };
        backend
            .teardown(&state.id)
            .await
            .map_err(|e| ChvmError::NetworkError(format!("{e:#}")))?;
        forget_address(state);
        Ok(())
    }

    fn lan_network(&self, state: &RuntimeState) -> Result<network::lan::LanNetwork> {
        let lan = state.vm_config.network.lan.clone().ok_or_else(|| {
            ChvmError::NetworkError("the VM has no bridge on record: create it anew".into())
        })?;
        Ok(network::lan::LanNetwork {
            lan,
            chvm_bridge: self.config.default_bridge.clone(),
        })
    }

    /// Share the VM's volumes with it, each through a virtiofsd of its own.
    async fn prepare_volumes(&self, state: &mut RuntimeState, vm_dir: &Path) -> Result<()> {
        let mut records = Vec::new();
        for (i, mount) in state.vm_config.mounts.iter_mut().enumerate() {
            let tag = volume_tag(i);
            let volume = storage::virtiofs::prepare_volume(
                Path::new(&mount.source),
                mount.read_only,
                &cleanup::volume_socket(vm_dir, i),
                self.config.virtiofsd_bin.as_deref(),
            )
            .await
            .map_err(|e| ChvmError::StorageError(format!("volume {}: {e:#}", mount.source)))?;

            mount.socket = Some(volume.socket_path.to_string_lossy().into_owned());
            mount.tag = Some(tag.clone());
            records.push((tag, mount.target.clone()));
        }
        for param in hypervisor::cmdline::mount_params(&records) {
            state.vm_config.kernel.cmdline.push(' ');
            state.vm_config.kernel.cmdline.push_str(&param);
        }
        Ok(())
    }

    fn cleanup_storage(&self, state: &mut RuntimeState, layer: WritableLayer) {
        cleanup::release_storage(&self.paths.vm_dir(&state.id), layer);
        state.storage_state = None;
        for mount in &mut state.vm_config.mounts {
            mount.socket = None;
        }
        for disk in &mut state.vm_config.disks {
            disk.path = None;
        }
    }

    fn cleanup_runtime_artifacts(&self, vm_dir: &Path) {
        for socket_name in ["api.sock", "vsock.sock"] {
            let socket_path = vm_dir.join(socket_name);
            if let Err(e) = std::fs::remove_file(&socket_path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!(path = %socket_path.display(), error = %e, "Failed to remove stale socket");
                }
            }
        }
    }

    fn allocate_bridge_ip(&self, state: &RuntimeState) -> Result<String> {
        let used_octets = self.used_bridge_octets(&state.id);
        let preferred_octet = state
            .vm_config
            .network
            .ip_address
            .as_deref()
            .and_then(parse_bridge_ip_octet);

        if let Some(octet) = preferred_octet {
            if !used_octets.contains(&octet) {
                return Ok(format!(
                    "{}.{}{}",
                    network::bridge::SUBNET_PREFIX,
                    octet,
                    "/24"
                ));
            }
        }

        for octet in 2u16..255 {
            if !used_octets.contains(&octet) {
                return Ok(format!(
                    "{}.{}{}",
                    network::bridge::SUBNET_PREFIX,
                    octet,
                    "/24"
                ));
            }
        }

        Err(ChvmError::NetworkError(
            "bridge subnet exhausted: no free IPv4 addresses available".into(),
        ))
    }

    fn used_bridge_octets(&self, exclude_vm_id: &str) -> std::collections::HashSet<u16> {
        self.state_store
            .list()
            .into_iter()
            .filter(|state| state.id != exclude_vm_id)
            .filter_map(reserved_octet)
            .chain(std::iter::once(1))
            .collect()
    }

    /// Refuse host ports another VM publishes or another program listens on. The caller holds the network
    /// allocation lock and has reloaded all states.
    fn check_port_conflicts(&self, state: &RuntimeState) -> Result<()> {
        let others = self
            .state_store
            .list()
            .into_iter()
            .filter(|s| s.id != state.id)
            .filter(|s| s.status == VmState::Running || s.network_ownership.is_some())
            .map(|s| (s.name.as_str(), &s.vm_config.network.port_forwards[..]));
        let conflicts =
            network::find_port_conflicts(&state.vm_config.network.port_forwards, others);
        let mut list: Vec<String> = conflicts.iter().map(ToString::to_string).collect();
        // A running VM holds its ports itself.
        if list.is_empty() {
            let in_use = network::find_ports_in_use(&state.vm_config.network.port_forwards)?;
            list.extend(in_use.iter().map(ToString::to_string));
        }
        if list.is_empty() {
            return Ok(());
        }
        Err(ChvmError::NetworkError(list.join("; ")))
    }
}

/// A VM is alive only if its PID still maps to a cloud-hypervisor whose cmdline
/// carries this VM's unique api-socket path; the PID may have been reused.
fn vmm_alive(state: &RuntimeState) -> bool {
    state
        .vm_config
        .api_socket_path()
        .is_some_and(|socket| is_vmm(state.vmm_pid, &socket))
}

/// Recorded as running, but it is not.
fn needs_reaping(state: &RuntimeState) -> bool {
    state.status == VmState::Running && !vmm_alive(state)
}

/// How a VM whose VMM is gone ended: its status and the reason for it.
/// `exit_code` is what the guest reported before it powered off.
pub(crate) fn exit_outcome(
    stop_requested: bool,
    vmm_pid: i32,
    exit_code: Option<i32>,
) -> (VmState, String) {
    match exit_code {
        _ if stop_requested => (VmState::Stopped, "stopped by request".into()),
        Some(code) => (VmState::Stopped, format!("exited with code {code}")),
        None => (
            VmState::Failed,
            format!("vmm process exited unexpectedly (pid {vmm_pid})"),
        ),
    }
}

/// Apply the status of a VM whose VMM is gone to `state`, in memory only.
fn apply_exit(state: &mut RuntimeState) {
    let log = state.vm_config.log_path.as_deref();
    state.exit_code = log.and_then(|log| exit_code::read(Path::new(log)));
    let (to, reason) = exit_outcome(state.stop_requested, state.vmm_pid, state.exit_code);
    if fsm::transition_allowed(state.status, to) {
        state.record_transition(to, &reason);
    }
    state.stopped_at = Some(Utc::now());
    if let Some(ref mut ns) = state.network_state {
        ns.mycelium_health = None;
    }
}

/// Drop the address from the state of a VM that no longer uses it, so that
/// nothing acts on it once it belongs to another VM.
fn forget_address(state: &mut RuntimeState) {
    state.network_state = None;
    state.vm_config.network.tap_device = None;
    state.vm_config.network.ip_address = None;
    state.vm_config.network.gateway = None;
    state.vm_config.network.mycelium_host.link = None;
}

/// The address a VM holds, whatever its status: a stopped VM that is just being
/// started has one, and so has one whose rules could not be removed.
fn reserved_octet(state: &RuntimeState) -> Option<u16> {
    // An address on another network takes none of the bridge's.
    if state.vm_config.network.mode == NetworkMode::Lan {
        return None;
    }
    state
        .network_ownership
        .as_ref()
        .and_then(|own| own.ip_address.as_deref())
        .or(state
            .network_state
            .as_ref()
            .and_then(|ns| ns.ip_address.as_deref()))
        .and_then(parse_bridge_ip_octet)
}

fn parse_bridge_ip_octet(ip: &str) -> Option<u16> {
    let addr = ip.split('/').next()?;
    if !addr.starts_with(&format!("{}.", network::bridge::SUBNET_PREFIX)) {
        return None;
    }
    addr.rsplit('.').next()?.parse().ok()
}

fn choose_storage_backend(
    requested_backend: Option<&str>,
    default_backend: &str,
    virtiofs_available: bool,
) -> Result<String> {
    match requested_backend {
        Some("block") => Ok("block".into()),
        Some("virtiofs") if virtiofs_available => Ok("virtiofs".into()),
        Some("virtiofs") => Err(ChvmError::ConfigError(
            "virtiofs storage requested but unavailable for the selected kernel/host".into(),
        )),
        Some(other) => Err(ChvmError::ConfigError(format!(
            "invalid storage backend: {other}"
        ))),
        None => match default_backend {
            "block" => Ok("block".into()),
            "virtiofs" if virtiofs_available => Ok("virtiofs".into()),
            "virtiofs" => Ok("block".into()),
            "auto" if virtiofs_available => Ok("virtiofs".into()),
            "auto" => Ok("block".into()),
            other => Err(ChvmError::ConfigError(format!(
                "invalid storage backend: {other}"
            ))),
        },
    }
}

fn validate_storage_options(storage_backend: &str, opts: &CreateOptions) -> Result<()> {
    match storage_backend {
        "block" if opts.writable_quota_bytes.is_some() => Err(ChvmError::ConfigError(
            "--storage-quota can only be used with the virtiofs storage backend".into(),
        )),
        "virtiofs" if opts.block_disk_size_bytes.is_some() => Err(ChvmError::ConfigError(
            "--disk-size can only be used with the block storage backend".into(),
        )),
        "block" | "virtiofs" => Ok(()),
        other => Err(ChvmError::ConfigError(format!(
            "invalid storage backend: {other}"
        ))),
    }
}

/// More vCPUs than CPUs can never run at the same time. The guest would only
/// get slower, with vCPUs that wait for others which are not running.
fn check_vcpus(vcpu: u32, host_cpus: u32) -> Result<()> {
    if vcpu > host_cpus {
        return Err(ChvmError::ConfigError(format!(
            "{vcpu} vCPUs are more than this host has CPUs ({host_cpus})"
        )));
    }
    Ok(())
}

/// The CPUs of the host, whether this process may use them or not.
fn online_cpus() -> u32 {
    // SAFETY: sysconf(3) has no preconditions.
    let cpus = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    u32::try_from(cpus)
        .ok()
        .filter(|n| *n > 0)
        .unwrap_or(u32::MAX)
}

/// Refuse less memory than the kernel needs to be loaded.
fn check_memory(config: &VmConfig) -> Result<()> {
    let kernel = Path::new(&config.kernel.path);
    match crate::kernel::required_memory_mb(kernel) {
        Some(required) if u64::from(config.memory_mb) < required => {
            Err(ChvmError::ConfigError(format!(
                "{} MB of memory is not enough: the kernel {} needs at least {required} MB, \
                 and the workload more",
                config.memory_mb,
                kernel.display()
            )))
        }
        _ => Ok(()),
    }
}

/// The hypervisor calls a kernel that does not fit into memory invalid.
fn hint_at_memory(error: ChvmError, memory_mb: u32) -> ChvmError {
    const PLENTY_MB: u32 = 256;
    match error {
        ChvmError::ProcessError(message)
            if memory_mb < PLENTY_MB && message.contains("Kernel Loader") =>
        {
            ChvmError::ProcessError(format!(
                "{message}\nThe VM may have too little memory for its kernel: \
                 it has {memory_mb} MB, try --memory {PLENTY_MB}"
            ))
        }
        error => error,
    }
}

/// The state file may have been edited since the VM was created.
fn check_volumes(mounts: &[MountConfig]) -> Result<()> {
    for mount in mounts {
        mount.validate_target().map_err(ChvmError::ConfigError)?;
    }
    Ok(())
}

/// Check the volumes of a new VM and make their sources independent of the
/// current directory.
fn resolve_volumes(mounts: &[MountConfig]) -> Result<Vec<MountConfig>> {
    check_volumes(mounts)?;
    mounts
        .iter()
        .map(|mount| {
            let source = storage::virtiofs::validate_volume_source(Path::new(&mount.source))
                .map_err(|e| ChvmError::ConfigError(format!("{e:#}")))?;
            let source = source.into_os_string().into_string().map_err(|path| {
                ChvmError::ConfigError(format!("volume source {path:?} is not valid UTF-8"))
            })?;
            Ok(MountConfig {
                source,
                ..mount.clone()
            })
        })
        .collect()
}

fn validate_rootfs(path: &Path) -> Result<()> {
    if !path.is_dir() {
        return Err(ChvmError::InvalidRootfs(format!(
            "not a directory: {}",
            path.display()
        )));
    }
    let essential = ["bin", "usr", "lib", "etc"];
    let found = essential.iter().any(|d| path.join(d).exists());
    if !found {
        return Err(ChvmError::InvalidRootfs(
            "directory does not appear to be a valid rootfs (missing bin, usr, lib, or etc)".into(),
        ));
    }

    if let Some((candidate, machine)) = detect_rootfs_elf_machine(path)? {
        const EM_X86_64: u16 = 62;
        if machine != EM_X86_64 {
            return Err(ChvmError::InvalidRootfs(format!(
                "rootfs executable {} targets unsupported ELF machine {} (expected x86_64)",
                candidate, machine
            )));
        }
    }

    Ok(())
}

fn detect_rootfs_elf_machine(path: &Path) -> Result<Option<(String, u16)>> {
    let candidates = ["bin/sh", "bin/bash", "bin/busybox", "bin/ls", "usr/bin/env"];

    for candidate in candidates {
        let Some(resolved) = resolve_rootfs_executable(path, candidate)? else {
            continue;
        };
        let Some(machine) = read_elf_machine(&resolved)? else {
            continue;
        };
        return Ok(Some((candidate.to_string(), machine)));
    }

    Ok(None)
}

fn resolve_rootfs_executable(rootfs: &Path, relative_path: &str) -> Result<Option<PathBuf>> {
    let mut current = rootfs.join(relative_path);
    if std::fs::symlink_metadata(&current).is_err() {
        return Ok(None);
    }

    for _ in 0..8 {
        let metadata = std::fs::symlink_metadata(&current)?;
        if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(&current)?;
            current = if target.is_absolute() {
                rootfs.join(target.strip_prefix("/").unwrap_or(&target))
            } else {
                current
                    .parent()
                    .unwrap_or(rootfs)
                    .join(target)
                    .components()
                    .collect()
            };
            continue;
        }

        if metadata.is_file() {
            return Ok(Some(current));
        }
        return Ok(None);
    }

    Err(ChvmError::InvalidRootfs(format!(
        "too many symlink levels while resolving {}",
        relative_path
    )))
}

fn read_elf_machine(path: &Path) -> Result<Option<u16>> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < 20 || &bytes[..4] != b"\x7fELF" {
        return Ok(None);
    }

    let machine = match bytes[5] {
        1 => u16::from_le_bytes([bytes[18], bytes[19]]),
        2 => u16::from_be_bytes([bytes[18], bytes[19]]),
        _ => {
            return Err(ChvmError::InvalidRootfs(format!(
                "unsupported ELF endianness in {}",
                path.display()
            )))
        }
    };

    Ok(Some(machine))
}

/// Parse `ip -6 -o addr show` output for a non-link-local IPv6 address.
fn parse_ip_command_output(output: &str) -> Option<String> {
    for line in output.lines() {
        let Some((_, rest)) = line.split_once("inet6 ") else {
            continue;
        };
        let Some((ip_raw, _)) = rest.split_once('/') else {
            continue;
        };
        let ip = ip_raw.trim();
        if !ip.starts_with("fe80") {
            return Some(ip.to_string());
        }
    }
    None
}

/// Parse `/proc/net/if_inet6` output for a non-link-local IPv6 on the given interface.
fn parse_if_inet6_output(output: &str, iface: &str) -> Option<String> {
    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 6 || parts[5] != iface {
            continue;
        }
        let hex_addr = parts[0];
        if hex_addr.len() != 32 {
            continue;
        }
        let groups: [u16; 8] = std::array::from_fn(|i| {
            u16::from_str_radix(&hex_addr[i * 4..i * 4 + 4], 16).unwrap_or(0)
        });
        let ip = std::net::Ipv6Addr::from(groups).to_string();
        if !ip.starts_with("fe80") {
            return Some(ip);
        }
    }
    None
}

/// Signal a VM's hypervisor, but only if `pid` is still that exact VM's
/// cloud-hypervisor (identified by its api-socket), never a recycled PID.
fn signal_vmm(pid: i32, api_socket: &str, signal: Signal) {
    if is_vmm(pid, api_socket) {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal);
    }
}

fn volume_tag(index: usize) -> String {
    format!("mount{index}")
}

/// Whether a pull failed because the registry does not have the image or does
/// not let us have it; registries often do not tell which. After anything else,
/// in particular a failed verification, using a local image of the same name
/// would hide that something is wrong.
fn is_not_available(error: &anyhow::Error) -> bool {
    use oci_distribution::errors::{OciDistributionError as E, OciErrorCode as Code};
    let is_absent = |code: &Code| {
        matches!(
            code,
            Code::Unauthorized | Code::Denied | Code::ManifestUnknown | Code::NameUnknown
        )
    };
    match error.chain().find_map(|cause| cause.downcast_ref::<E>()) {
        Some(E::RegistryError { envelope, .. }) => {
            envelope.errors.iter().any(|e| is_absent(&e.code))
        }
        Some(E::ServerError { code, .. }) => matches!(code, 401 | 403 | 404),
        Some(
            E::AuthenticationFailure(_)
            | E::UnauthorizedError { .. }
            | E::ImageManifestNotFoundError(_),
        ) => true,
        _ => false,
    }
}

/// Kernel parameters for the guest's network, each with a space before it.
fn network_params(ip: Option<&str>, gateway: Option<&str>, peers: &[String]) -> String {
    let dns = crate::utils::discover_host_dns_servers();
    [
        ("ip", ip.unwrap_or_default()),
        ("gw", gateway.unwrap_or_default()),
        ("dns", &dns.join(",")),
        ("mycelium_peer", &peers.join(",")),
    ]
    .iter()
    .filter(|(_, value)| !value.is_empty())
    .map(|(name, value)| format!(" chvm.{name}={value}"))
    .collect()
}

/// Kernel parameter for the workload's standard streams, with a space before it;
/// empty if there is nothing special about them.
fn stdio_param(stdio: StdioOptions, client: Option<Client>) -> String {
    let size = client.and_then(|client| client.size);
    let words: Vec<String> = [
        stdio.stdin.then(|| "stdin".into()),
        stdio.tty.then(|| "tty".into()),
        (stdio.stdin && client.is_some()).then(|| "client".into()),
        size.filter(|_| stdio.tty)
            .map(|(rows, cols)| format!("{rows}x{cols}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if words.is_empty() {
        return String::new();
    }
    format!(" chvm.io={}", words.join(","))
}

/// The kernel command line `config` will about have once started, for refusing
/// at creation what could never start.
fn expected_cmdline(config: &VmConfig) -> String {
    let mut cmdline = config.kernel.cmdline.clone();
    let size = Some((u16::MAX, u16::MAX));
    cmdline.push_str(&stdio_param(config.init.stdio, Some(Client { size })));
    let mode = config.network.mode;
    if let Some(lan) = &config.network.lan {
        cmdline.push_str(&network_params(
            lan.address.as_deref(),
            lan.gateway.as_deref(),
            &[],
        ));
        cmdline.push_str(&dhcp_param(Some(lan), &config.name));
    } else if mode != NetworkMode::None {
        let peers = Some(config.network.mycelium_peers.as_slice())
            .filter(|_| mode == NetworkMode::Mycelium);
        cmdline.push_str(&network_params(
            Some(LONGEST_ADDRESS),
            Some(network::bridge::GATEWAY),
            peers.unwrap_or_default(),
        ));
        if mode == NetworkMode::MyceliumHost {
            cmdline.push_str(&mycelium_host::Link::longest_cmdline_param());
        }
    }
    let mounts: Vec<_> = (config.mounts.iter().enumerate())
        .map(|(i, mount)| (volume_tag(i), mount.target.clone()))
        .collect();
    for param in hypervisor::cmdline::mount_params(&mounts) {
        cmdline.push(' ');
        cmdline.push_str(&param);
    }
    cmdline.push_str(&disks::cmdline_param(&config.disks));
    cmdline
}

fn validate_name(name: &str) -> Result<()> {
    let is_valid = name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if is_valid {
        return Ok(());
    }
    Err(ChvmError::ConfigError(format!(
        "invalid name {name:?}: use up to 63 letters, digits, '_', '.' and '-', \
         starting with a letter or digit"
    )))
}

/// A user goes into the kernel command line as it is.
fn validate_user(user: &str) -> Result<()> {
    let is_valid = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_graphic() && !matches!(c, '"' | ':'))
    };
    let (name, group) = user.split_once(':').unwrap_or((user, "0"));
    if is_valid(name) && is_valid(group) {
        return Ok(());
    }
    Err(ChvmError::ConfigError(format!(
        "invalid user {user:?}: expected user[:group]"
    )))
}

/// Remove runtime-injected `chvm.*` kernel parameters from a cmdline so that
/// repeated start/stop cycles rebuild them fresh instead of accumulating stale,
/// duplicated entries (e.g. an old `chvm.ip=` that now belongs to another VM).
fn strip_runtime_cmdline_params(cmdline: &mut String) {
    const RUNTIME_PREFIXES: [&str; 8] = [
        "chvm.io=",
        "chvm.ip=",
        "chvm.dhcp=",
        "chvm.gw=",
        "chvm.dns=",
        "chvm.mycelium_peer=",
        "chvm.mounts_b64=",
        mycelium_host::CMDLINE_PARAM,
    ];
    let kept: Vec<&str> = cmdline
        .split_whitespace()
        .filter(|tok| !RUNTIME_PREFIXES.iter().any(|p| tok.starts_with(p)))
        .collect();
    *cmdline = kept.join(" ");
}

/// Poll until the VM's process is gone, up to `timeout`. Returns true if it
/// exited within the window, false if it is still alive.
async fn wait_until_gone(pid: i32, api_socket: &str, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !is_vmm(pid, api_socket) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// End a VM's hypervisor, ever less gently. Returns whether it is gone.
async fn terminate_vmm(state: &RuntimeState, timeout: Duration) -> Result<bool> {
    let (Some(api_socket), Some(vsock)) = (
        state.vm_config.api_socket_path(),
        state.vm_config.vsock_socket_path(),
    ) else {
        return Err(ChvmError::ProcessError(
            "running VM has no API socket path".into(),
        ));
    };
    let pid = state.vmm_pid;
    let gone_within = |timeout| wait_until_gone(pid, &api_socket, timeout);

    // The workload gets SIGTERM and the filesystems are synced.
    if !timeout.is_zero() {
        let ack_timeout = timeout.min(GUEST_ACK_TIMEOUT);
        match crate::vsock::request_guest_shutdown(Path::new(&vsock), timeout, ack_timeout).await {
            Ok(()) if gone_within(timeout + STOP_MARGIN).await => return Ok(true),
            Ok(()) => warn!(vm_id = %state.id, "Guest did not power off in time, forcing it"),
            Err(e) => warn!(vm_id = %state.id, error = %e, "Cannot stop the guest gracefully"),
        }
    }

    // From here on it is a power cut, but the VMM still closes its disk images.
    match hypervisor::api::vmm_shutdown(&api_socket).await {
        Ok(()) if gone_within(VMM_EXIT_TIMEOUT).await => return Ok(true),
        Ok(()) => warn!(vm_id = %state.id, "VMM did not exit on request, terminating it"),
        Err(e) if is_vmm(pid, &api_socket) => {
            warn!(vm_id = %state.id, error = %e, "VMM shutdown request failed, terminating it")
        }
        Err(_) => return Ok(true),
    }
    signal_vmm(pid, &api_socket, Signal::SIGTERM);
    if gone_within(TERM_TIMEOUT).await {
        return Ok(true);
    }
    signal_vmm(pid, &api_socket, Signal::SIGKILL);
    Ok(gone_within(KILL_TIMEOUT).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::oci::pull::PullResult;
    use crate::paths::Paths;

    #[test]
    fn stdio_is_described_to_the_guest() {
        let stdio = |stdin, tty| StdioOptions { stdin, tty };
        let size = Some((24, 80));
        let client = Some(Client { size });
        for (stdio, client, expected) in [
            (stdio(false, false), client, ""),
            (stdio(true, false), client, " chvm.io=stdin,client"),
            (stdio(true, true), client, " chvm.io=stdin,tty,client,24x80"),
            (stdio(true, true), None, " chvm.io=stdin,tty"),
            (stdio(false, true), Some(Client::default()), " chvm.io=tty"),
        ] {
            assert_eq!(stdio_param(stdio, client), expected);
        }
    }

    #[test]
    fn strip_runtime_cmdline_params_removes_injected_and_is_idempotent() {
        let base = "console=ttyS0 root=/dev/vda rw chvm.cmd=abc";
        let mut cmdline = format!(
            "{base} chvm.ip=192.168.200.5/24 chvm.gw=192.168.200.1 chvm.dns=1.1.1.1 chvm.mounts_b64=bW91bnQwPS9kYXRh chvm.mycelium_peer=tcp://x chvm.io=tty chvm.dhcp=web"
        );
        strip_runtime_cmdline_params(&mut cmdline);
        assert_eq!(cmdline, base);
        // Re-stripping a clean cmdline is a no-op (no unbounded growth).
        let once = cmdline.clone();
        strip_runtime_cmdline_params(&mut cmdline);
        assert_eq!(cmdline, once);
    }

    fn make_state(id: &str, name: &str) -> RuntimeState {
        RuntimeState {
            id: id.to_string(),
            name: name.to_string(),
            image_ref: "test:latest".to_string(),
            image_digest: None,
            vm_config: VmConfig {
                id: id.to_string(),
                name: name.to_string(),
                vcpu: 1,
                memory_mb: 512,
                kernel: KernelConfig {
                    path: "/kernel".to_string(),
                    cmdline: "console=ttyS0".to_string(),
                    initrd_path: None,
                },
                rootfs: RootfsConfig {
                    source: "/rootfs".to_string(),
                    rootfs_type: RootfsType::VirtioBlock,
                    read_only: false,
                    block_disk_size_bytes: None,
                    writable_quota_bytes: None,
                    block_format: None,
                },
                network: NetworkConfig {
                    mode: NetworkMode::None,
                    tap_device: None,
                    mac_address: None,
                    ip_address: None,
                    gateway: None,
                    port_forwards: vec![],
                    mycelium_peers: vec![],
                    mycelium_key: None,
                    lan: None,
                    mycelium_host: Default::default(),
                },
                init: InitConfig {
                    cmd: vec!["/bin/sh".to_string()],
                    env: vec![],
                    working_dir: None,
                    user: None,
                    stdio: StdioOptions::default(),
                },
                mounts: vec![],
                disks: vec![],
                log_path: None,
                vsock_cid: 3,
                state_dir: None,
            },
            status: VmState::Created,
            schema_version: CURRENT_SCHEMA_VERSION,
            stop_requested: false,
            status_since: None,
            transitions: vec![],
            vmm_pid: 0,
            exit_code: None,
            start_in_progress: false,
            network_state: None,
            storage_state: None,
            network_ownership: None,
            created_at: Utc::now(),
            started_at: None,
            stopped_at: None,
        }
    }

    fn setup_store_with_states(states: &[(&str, &str)]) -> (tempfile::TempDir, StateStore) {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(tmp.path()).unwrap();
        for (id, name) in states {
            let state = make_state(id, name);
            store.create(&state).unwrap();
        }
        (tmp, store)
    }

    #[test]
    fn resolve_exact_id() {
        let (_tmp, store) = setup_store_with_states(&[("a1b2c3d4e5f6", "myvm")]);
        let state = store.resolve("a1b2c3d4e5f6").unwrap();
        assert_eq!(state.id, "a1b2c3d4e5f6");
    }

    #[test]
    fn resolve_exact_name() {
        let (_tmp, store) = setup_store_with_states(&[("a1b2c3d4e5f6", "myvm")]);
        let state = store.resolve("myvm").unwrap();
        assert_eq!(state.id, "a1b2c3d4e5f6");
    }

    #[test]
    fn resolve_id_prefix_unique() {
        let (_tmp, store) =
            setup_store_with_states(&[("a1b2c3d4e5f6", "vm1"), ("ffffff000000", "vm2")]);
        let state = store.resolve("a1b").unwrap();
        assert_eq!(state.id, "a1b2c3d4e5f6");
    }

    #[test]
    fn resolve_id_prefix_ambiguous() {
        let (_tmp, store) =
            setup_store_with_states(&[("a1b2c3d4e5f6", "vm1"), ("a1b2ffffff00", "vm2")]);
        let result = store.resolve("a1b2");
        assert!(matches!(result, Err(ChvmError::VmAmbiguous(_, _))));
    }

    #[test]
    fn resolve_not_found() {
        let (_tmp, store) = setup_store_with_states(&[("a1b2c3d4e5f6", "myvm")]);
        let result = store.resolve("zzz");
        assert!(matches!(result, Err(ChvmError::VmNotFound(_))));
    }

    #[test]
    fn resolve_name_takes_priority_over_prefix() {
        // VM1 has ID starting with "a1b", VM2 is named "a1b"
        let (_tmp, store) =
            setup_store_with_states(&[("a1b2c3d4e5f6", "vm1"), ("ffffff000000", "a1b")]);
        // "a1b" should resolve to VM2 (exact name match) not VM1 (prefix match)
        let state = store.resolve("a1b").unwrap();
        assert_eq!(state.id, "ffffff000000");
    }

    #[test]
    fn parse_bridge_ip_octet_extracts_last_octet() {
        assert_eq!(parse_bridge_ip_octet("192.168.200.42/24"), Some(42));
        assert_eq!(parse_bridge_ip_octet("10.0.0.2/24"), None);
    }

    #[test]
    fn allocate_bridge_ip_uses_existing_state_assignments() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();

        let config = Config::default();
        let mut manager = VmManager::new(config, paths).unwrap();

        let mut running = make_state("running-vm", "running");
        running.status = VmState::Running;
        running.network_state = Some(NetworkState {
            tap_device: Some("tap-running".into()),
            bridge: Some("chvm0".into()),
            mac_address: None,
            ip_address: Some("192.168.200.2/24".into()),
            gateway: Some("192.168.200.1".into()),
            mycelium_enabled: false,
            mycelium_peers: vec![],
            mycelium_ip: None,
            mycelium_health: None,
        });
        running.vm_config.network.mode = NetworkMode::Tap;
        running.vm_config.network.ip_address = Some("192.168.200.2/24".into());
        running.vm_config.network.gateway = Some("192.168.200.1".into());
        manager.state_store.create(&running).unwrap();

        let mut candidate = make_state("candidate-vm", "candidate");
        candidate.vm_config.network.mode = NetworkMode::Tap;

        assert_eq!(
            manager.allocate_bridge_ip(&candidate).unwrap(),
            "192.168.200.3/24"
        );
    }

    #[test]
    fn allocate_bridge_ip_reuses_existing_ip_for_same_vm_if_still_free() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();

        let config = Config::default();
        let manager = VmManager::new(config, paths).unwrap();

        let mut candidate = make_state("candidate-vm", "candidate");
        candidate.vm_config.network.mode = NetworkMode::Tap;
        candidate.vm_config.network.ip_address = Some("192.168.200.42/24".into());

        assert_eq!(
            manager.allocate_bridge_ip(&candidate).unwrap(),
            "192.168.200.42/24"
        );
    }

    #[test]
    fn cleanup_runtime_artifacts_removes_stale_sockets() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        let manager = VmManager::new(Config::default(), paths).unwrap();
        let vm_dir = tmp.path().join("vm");
        std::fs::create_dir_all(&vm_dir).unwrap();
        std::fs::write(vm_dir.join("api.sock"), b"stale").unwrap();
        std::fs::write(vm_dir.join("vsock.sock"), b"stale").unwrap();

        manager.cleanup_runtime_artifacts(&vm_dir);

        assert!(!vm_dir.join("api.sock").exists());
        assert!(!vm_dir.join("vsock.sock").exists());
    }

    #[test]
    fn build_vm_config_uses_default_mycelium_peers_for_configured_network_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        // Point virtiofsd at an existing dummy so the virtiofs backend is
        // deterministically "available" regardless of what's installed on the
        // test runner (CI has no virtiofsd).
        let virtiofsd = tmp.path().join("virtiofsd");
        std::fs::write(&virtiofsd, b"dummy").unwrap();
        let config = Config {
            virtiofsd_bin: Some(virtiofsd.to_string_lossy().to_string()),
            default_network_mode: "mycelium".into(),
            ..Config::default()
        };
        let manager = VmManager::new(config, paths).unwrap();
        let vm_dir = tmp.path().join("vm");
        let kernel_path = tmp.path().join("vmlinux-chvm-test");
        std::fs::create_dir_all(&vm_dir).unwrap();
        write_elf(&kernel_path, 62);

        let opts = CreateOptions {
            name: Some("vm".into()),
            image_ref: Some("alpine:latest".into()),
            rootfs_path: None,
            vcpu: None,
            memory_mb: None,
            storage_backend: None,
            block_disk_size_bytes: None,
            writable_quota_bytes: None,
            network_mode: None,
            port_forwards: vec![],
            env: vec![],
            cmd: vec![],
            user: None,
            working_dir: None,
            stdio: StdioOptions::default(),
            mounts: vec![],
            disks: vec![],
            kernel_path: Some(kernel_path.to_string_lossy().to_string()),
            detach: false,
            remove_after: false,
            mycelium_peers: vec![],
            lan: Default::default(),
            mycelium_expose: vec![],
            credentials: None,
        };

        let vm_config = manager
            .build_vm_config("a1b2c3d4e5f6", "vm", &opts, "/rootfs".into(), None, &vm_dir)
            .unwrap();

        assert_eq!(vm_config.network.mode, NetworkMode::Mycelium);
        assert_eq!(
            vm_config.network.mycelium_peers,
            resolve_default_peers(&manager.config.default_mycelium_peers)
        );
        assert_eq!(vm_config.rootfs.rootfs_type, RootfsType::VirtioFs);
    }

    #[test]
    fn choose_storage_backend_falls_back_to_block_when_virtiofs_unavailable() {
        let backend = choose_storage_backend(None, "virtiofs", false).unwrap();
        assert_eq!(backend, "block");
    }

    #[test]
    fn choose_storage_backend_preserves_explicit_virtiofs_request() {
        let backend = choose_storage_backend(Some("virtiofs"), "virtiofs", true).unwrap();
        assert_eq!(backend, "virtiofs");
    }

    #[test]
    fn choose_storage_backend_rejects_explicit_virtiofs_request_when_unavailable() {
        let err = choose_storage_backend(Some("virtiofs"), "virtiofs", false).unwrap_err();
        assert!(err
            .to_string()
            .contains("virtiofs storage requested but unavailable"));
    }

    #[test]
    fn build_vm_config_rejects_storage_quota_for_block_backend() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        let manager = VmManager::new(Config::default(), paths).unwrap();
        let vm_dir = tmp.path().join("vm");
        let kernel_path = tmp.path().join("vmlinux-chvm-test");
        std::fs::create_dir_all(&vm_dir).unwrap();
        write_elf(&kernel_path, 62);

        let opts = CreateOptions {
            name: Some("vm".into()),
            image_ref: Some("alpine:latest".into()),
            rootfs_path: None,
            vcpu: None,
            memory_mb: None,
            storage_backend: Some("block".into()),
            block_disk_size_bytes: None,
            writable_quota_bytes: Some(1024 * 1024),
            network_mode: None,
            port_forwards: vec![],
            env: vec![],
            cmd: vec![],
            user: None,
            working_dir: None,
            stdio: StdioOptions::default(),
            mounts: vec![],
            disks: vec![],
            kernel_path: Some(kernel_path.to_string_lossy().to_string()),
            detach: false,
            remove_after: false,
            mycelium_peers: vec![],
            lan: Default::default(),
            mycelium_expose: vec![],
            credentials: None,
        };

        let err = manager
            .build_vm_config("a1b2c3d4e5f6", "vm", &opts, "/rootfs".into(), None, &vm_dir)
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("--storage-quota can only be used with the virtiofs storage backend"));
    }

    #[test]
    fn build_vm_config_rejects_disk_size_for_virtiofs_backend() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        // Force virtiofs availability so the backend resolves to virtiofs even
        // where virtiofsd isn't installed (CI).
        let virtiofsd = tmp.path().join("virtiofsd");
        std::fs::write(&virtiofsd, b"dummy").unwrap();
        let config = Config {
            virtiofsd_bin: Some(virtiofsd.to_string_lossy().to_string()),
            ..Config::default()
        };
        let manager = VmManager::new(config, paths).unwrap();
        let vm_dir = tmp.path().join("vm");
        let kernel_path = tmp.path().join("vmlinux-chvm-test");
        std::fs::create_dir_all(&vm_dir).unwrap();
        write_elf(&kernel_path, 62);

        let opts = CreateOptions {
            name: Some("vm".into()),
            image_ref: Some("alpine:latest".into()),
            rootfs_path: None,
            vcpu: None,
            memory_mb: None,
            storage_backend: Some("virtiofs".into()),
            block_disk_size_bytes: Some(1024 * 1024),
            writable_quota_bytes: None,
            network_mode: None,
            port_forwards: vec![],
            env: vec![],
            cmd: vec![],
            user: None,
            working_dir: None,
            stdio: StdioOptions::default(),
            mounts: vec![],
            disks: vec![],
            kernel_path: Some(kernel_path.to_string_lossy().to_string()),
            detach: false,
            remove_after: false,
            mycelium_peers: vec![],
            lan: Default::default(),
            mycelium_expose: vec![],
            credentials: None,
        };

        let err = manager
            .build_vm_config("a1b2c3d4e5f6", "vm", &opts, "/rootfs".into(), None, &vm_dir)
            .unwrap_err();
        assert!(err
            .to_string()
            .contains("--disk-size can only be used with the block storage backend"));
    }

    #[test]
    fn resolve_storage_rootfs_source_uses_local_rootfs_metadata_for_virtiofs_restart() {
        let temp = tempfile::tempdir().unwrap();
        let paths = Paths::new(temp.path().join("chvm"));
        let mut manager = VmManager::new(Config::default(), paths).unwrap();
        let rootfs = temp.path().join("rootfs");
        std::fs::create_dir_all(&rootfs).unwrap();

        let mut state = make_state("a1b2c3d4e5f6", "vm");
        state.image_ref = format!("local:{}", rootfs.display());
        state.vm_config.rootfs.rootfs_type = RootfsType::VirtioFs;
        state.vm_config.rootfs.source = temp
            .path()
            .join("vm")
            .join("storage")
            .join("virtiofsd.sock")
            .to_string_lossy()
            .to_string();

        let (resolved, inject_runtime_binaries) = manager
            .resolve_storage_rootfs_source(&state, false)
            .unwrap();

        assert_eq!(resolved, rootfs.to_string_lossy());
        assert!(inject_runtime_binaries);
    }

    fn write_elf(path: &Path, machine: u16) {
        let mut bytes = vec![0u8; 64];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        bytes[5] = 1;
        bytes[18..20].copy_from_slice(&machine.to_le_bytes());
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn validate_rootfs_accepts_x86_64_elf() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("bin")).unwrap();
        std::fs::create_dir_all(tmp.path().join("etc")).unwrap();
        write_elf(&tmp.path().join("bin/busybox"), 62);
        std::os::unix::fs::symlink("/bin/busybox", tmp.path().join("bin/sh")).unwrap();

        assert!(validate_rootfs(tmp.path()).is_ok());
    }

    #[test]
    fn validate_rootfs_rejects_non_x86_64_elf() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("bin")).unwrap();
        std::fs::create_dir_all(tmp.path().join("etc")).unwrap();
        write_elf(&tmp.path().join("bin/ls"), 183);

        let err = validate_rootfs(tmp.path()).unwrap_err().to_string();
        assert!(err.contains("unsupported ELF machine"));
    }

    /// Put an image with an extracted rootfs into the cache.
    fn add_image(manager: &mut VmManager) -> &'static str {
        let digest = "sha256:123456";
        let image_dir = manager
            .paths
            .images
            .join(crate::oci::registry::sanitize_digest(digest));
        std::fs::create_dir_all(&image_dir).unwrap();
        let layer_path = image_dir.join("layer.tar.gz");
        std::fs::write(&layer_path, b"layer").unwrap();
        manager
            .image_cache
            .add(&PullResult {
                reference: "docker.io/library/ubuntu:24.04".to_string(),
                digest: digest.to_string(),
                config: None,
                layer_paths: vec![layer_path.to_string_lossy().to_string()],
                cache_dir: image_dir,
            })
            .unwrap();
        digest
    }

    #[test]
    fn remove_image_sees_vms_created_by_other_processes() {
        let (_tmp, mut manager, _) = creatable();
        let digest = add_image(&mut manager);
        let mut other = VmManager::new(Config::default(), manager.paths.clone()).unwrap();
        let mut state = make_state("vm123", "web");
        state.image_digest = Some(digest.to_string());
        other.state_store.create(&state).unwrap();

        let result = manager.remove_image("ubuntu:24.04");
        assert!(matches!(result, Err(ChvmError::ImageInUse(_))));

        // Nor is anything removed while it is unknown what a VM uses.
        let state_file = manager.paths.vm_dir("vm123").join("state.json");
        std::fs::write(state_file, b"{").unwrap();
        assert!(manager.remove_image("ubuntu:24.04").is_err());
        assert!(manager.image_cache.get(digest).is_ok());
    }

    #[tokio::test]
    async fn create_notices_an_image_removed_meanwhile() {
        let (tmp, mut manager, mut opts) = creatable();
        let digest = add_image(&mut manager);
        // What this process has loaded says that the rootfs is ready.
        let index = manager.paths.images.join("index.json");
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
        for image in json["images"].as_object_mut().unwrap().values_mut() {
            image["rootfs_path"] = tmp.path().join("rootfs").to_string_lossy().into();
        }
        std::fs::write(&index, json.to_string()).unwrap();
        let mut stale = VmManager::new(Config::default(), manager.paths.clone()).unwrap();
        manager.remove_image(digest).unwrap();
        std::fs::create_dir_all(tmp.path().join("rootfs/bin")).unwrap();

        opts.rootfs_path = None;
        opts.image_ref = Some("ubuntu:24.04".into());
        let result = stale.create(opts).await;
        assert!(matches!(result, Err(ChvmError::ImageNotFound(_))));
        assert!(stale.list().is_empty());
    }

    // FSM transition helper tests

    /// A pid that is guaranteed dead: spawned and reaped here, so its
    /// /proc entry is gone. PID-reuse-safe anyway — `process_is_vm` also
    /// requires the unique api-socket path in the cmdline.
    fn dead_pid() -> i32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        pid
    }

    fn dead_running_state(tmp: &tempfile::TempDir, id: &str, name: &str) -> RuntimeState {
        let mut state = make_state(id, name);
        state.status = VmState::Running;
        state.vmm_pid = dead_pid();
        state.vm_config.state_dir = Some(
            tmp.path()
                .join("chvm/vms")
                .join(id)
                .to_string_lossy()
                .to_string(),
        );
        state
    }

    #[test]
    fn transition_applies_valid_edge_and_records_ring() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        let mut manager = VmManager::new(Config::default(), paths).unwrap();

        let mut state = make_state("vm1", "vm1");
        assert!(manager.transition(&mut state, VmState::Running, "started"));

        assert_eq!(state.status, VmState::Running);
        assert_eq!(state.transitions.len(), 1);
        let rec = &state.transitions[0];
        assert_eq!(rec.from, VmState::Created);
        assert_eq!(rec.to, VmState::Running);
        assert_eq!(rec.reason, "started");
        assert!(state.status_since.is_some());
    }

    #[test]
    fn transition_rejects_invalid_edge_without_touching_state() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        let mut manager = VmManager::new(Config::default(), paths).unwrap();

        let mut state = make_state("vm1", "vm1");
        state.status = VmState::Stopped;
        assert!(!manager.transition(&mut state, VmState::Created, "nope"));

        assert_eq!(state.status, VmState::Stopped);
        assert!(state.transitions.is_empty());
        assert!(state.status_since.is_none());
    }

    #[test]
    fn update_status_applies_valid_edge_and_persists_history() {
        let (_tmp, mut store) = setup_store_with_states(&[("a1b2c3d4e5f6", "myvm")]);
        store
            .update_status("a1b2c3d4e5f6", VmState::Running)
            .unwrap();

        let reloaded = store.load_state("a1b2c3d4e5f6").unwrap();
        assert_eq!(reloaded.status, VmState::Running);
        assert_eq!(reloaded.transitions.len(), 1);
        assert_eq!(reloaded.transitions[0].from, VmState::Created);
        assert_eq!(reloaded.transitions[0].to, VmState::Running);
    }

    #[test]
    fn update_status_rejects_invalid_edge() {
        let (_tmp, mut store) = setup_store_with_states(&[("a1b2c3d4e5f6", "myvm")]);
        // Created -> Stopped is not a legal edge (Created -> Failed is, via
        // the launch-failure path).
        let result = store.update_status("a1b2c3d4e5f6", VmState::Stopped);
        assert!(matches!(result, Err(ChvmError::Other(_))));
        assert_eq!(store.get("a1b2c3d4e5f6").unwrap().status, VmState::Created);
    }

    #[tokio::test]
    async fn reconcile_marks_crashed_vm_failed_with_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let mut manager = VmManager::new(Config::default(), paths).unwrap();

        let crashed = dead_running_state(&tmp, "crashed-vm", "crashed");
        let pid = crashed.vmm_pid;
        manager.state_store.create(&crashed).unwrap();

        let repaired = manager.reconcile().await.unwrap();
        assert_eq!(repaired, 1);

        let state = manager.state_store.get("crashed-vm").unwrap();
        assert_eq!(state.status, VmState::Failed);
        assert!(state.stopped_at.is_some());
        assert!(state.status_since.is_some());
        assert_eq!(state.transitions.len(), 1);
        let rec = &state.transitions[0];
        assert_eq!(rec.from, VmState::Running);
        assert_eq!(rec.to, VmState::Failed);
        assert_eq!(
            rec.reason,
            format!("vmm process exited unexpectedly (pid {pid})")
        );
    }

    #[tokio::test]
    async fn reconcile_marks_stop_requested_vm_stopped_with_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let mut manager = VmManager::new(Config::default(), paths).unwrap();

        let mut stopping = dead_running_state(&tmp, "stopping-vm", "stopping");
        stopping.stop_requested = true;
        manager.state_store.create(&stopping).unwrap();

        let repaired = manager.reconcile().await.unwrap();
        assert_eq!(repaired, 1);

        let state = manager.state_store.get("stopping-vm").unwrap();
        assert_eq!(state.status, VmState::Stopped);
        assert_eq!(state.transitions.len(), 1);
        let rec = &state.transitions[0];
        assert_eq!(rec.from, VmState::Running);
        assert_eq!(rec.to, VmState::Stopped);
        assert_eq!(rec.reason, "stopped by request");
    }

    #[tokio::test]
    async fn reconcile_leaves_live_and_terminal_vms_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let mut manager = VmManager::new(Config::default(), paths).unwrap();

        // Terminal states are skipped even when the recorded pid is dead.
        let mut stopped = make_state("stopped-vm", "stopped-vm");
        stopped.status = VmState::Stopped;
        let mut failed = make_state("failed-vm", "failed-vm");
        failed.status = VmState::Failed;
        failed.vmm_pid = dead_pid();
        failed.vm_config.state_dir = Some(
            tmp.path()
                .join("chvm/vms/failed-vm")
                .to_string_lossy()
                .to_string(),
        );
        manager.state_store.create(&stopped).unwrap();
        manager.state_store.create(&failed).unwrap();

        let repaired = manager.reconcile().await.unwrap();
        assert_eq!(repaired, 0);
        assert_eq!(
            manager.state_store.get("stopped-vm").unwrap().status,
            VmState::Stopped
        );
        assert_eq!(
            manager.state_store.get("failed-vm").unwrap().status,
            VmState::Failed
        );
    }

    #[tokio::test]
    async fn reconcile_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let mut manager = VmManager::new(Config::default(), paths).unwrap();

        let crashed = dead_running_state(&tmp, "crashed-vm", "crashed");
        manager.state_store.create(&crashed).unwrap();

        assert_eq!(manager.reconcile().await.unwrap(), 1);
        assert_eq!(manager.reconcile().await.unwrap(), 0);

        let state = manager.state_store.get("crashed-vm").unwrap();
        assert_eq!(state.status, VmState::Failed);
        assert_eq!(state.transitions.len(), 1, "no duplicate repair records");
    }

    #[test]
    fn manager_construction_reconciles_preexisting_crashed_vm() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();

        let crashed = dead_running_state(&tmp, "crashed-vm", "crashed");
        {
            let mut store = StateStore::new(&paths.vms).unwrap();
            store.create(&crashed).unwrap();
        }

        // No ambient runtime here (plain #[test]), so new() drives the
        // reconcile on a throwaway runtime.
        let manager = VmManager::new(Config::default(), paths).unwrap();
        let state = manager.state_store.get("crashed-vm").unwrap();
        assert_eq!(state.status, VmState::Failed);
        assert_eq!(state.transitions.len(), 1);
        assert!(state.transitions[0]
            .reason
            .contains("vmm process exited unexpectedly"));
    }

    /// Looks like the VMM of the VM in `vm_dir`.
    pub(super) fn sleeping_vmm(vm_dir: &Path) -> std::process::Child {
        let socket = vm_dir.join("api.sock");
        // The arguments after `-c` are $0 and up, so sh ignores them.
        let child = std::process::Command::new("sh")
            .args(["-c", "while :; do sleep 0.1; done", "vmm", "--api-socket"])
            .arg(&socket)
            .spawn()
            .unwrap();
        // Until exec, the child still has our own arguments.
        while !is_vmm(child.id() as i32, &socket.to_string_lossy()) {
            std::thread::sleep(Duration::from_millis(5));
        }
        child
    }

    #[tokio::test]
    async fn sweep_with_an_outdated_snapshot_spares_a_restarted_vm() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let mut manager = VmManager::new(Config::default(), paths.clone()).unwrap();
        let old = dead_running_state(&tmp, "vm-b", "b");
        manager.state_store.create(&old).unwrap();

        // Another process has stopped and started it since.
        let vm_dir = paths.vm_dir("vm-b");
        let mut vmm = sleeping_vmm(&vm_dir);
        std::fs::write(vm_dir.join("api.sock"), b"").unwrap();
        let mut restarted = old.clone();
        restarted.vmm_pid = vmm.id() as i32;
        StateStore::new(&paths.vms)
            .unwrap()
            .save(&restarted)
            .unwrap();

        let repaired = manager.reconcile().await;
        let on_disk = manager.state_store.load_state("vm-b").unwrap();
        vmm.kill().unwrap();
        vmm.wait().unwrap();
        assert_eq!(repaired.unwrap(), 0);
        assert_eq!(on_disk.status, VmState::Running);
        assert_eq!(on_disk.vmm_pid, restarted.vmm_pid);
        assert!(vm_dir.join("api.sock").exists());
    }

    #[tokio::test]
    async fn sweep_skips_a_vm_with_an_operation_in_progress() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let mut manager = VmManager::new(Config::default(), paths.clone()).unwrap();
        let state = dead_running_state(&tmp, "vm-b", "b");
        manager.state_store.create(&state).unwrap();

        let op = manager.state_store.op_lock("vm-b").unwrap();
        assert_eq!(manager.reconcile().await.unwrap(), 0);
        drop(op);
        assert_eq!(manager.reconcile().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn sweep_does_not_recreate_a_removed_vm() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let mut manager = VmManager::new(Config::default(), paths.clone()).unwrap();
        let state = dead_running_state(&tmp, "vm-b", "b");
        manager.state_store.create(&state).unwrap();
        StateStore::new(&paths.vms).unwrap().delete("vm-b").unwrap();

        assert_eq!(manager.reconcile().await.unwrap(), 0);
        assert!(!paths.vm_dir("vm-b").exists());
        assert!(manager.list().is_empty());
        assert!(manager.refresh_vm("vm-b").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn refresh_vm_leaves_other_vms_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let mut manager = VmManager::new(Config::default(), paths.clone()).unwrap();
        for id in ["vm-a", "vm-b"] {
            let state = dead_running_state(&tmp, id, id);
            manager.state_store.create(&state).unwrap();
        }

        let state = manager.refresh_vm("vm-a").await.unwrap().unwrap();
        assert_eq!(state.status, VmState::Failed);
        let other = manager.state_store.load_state("vm-b").unwrap();
        assert_eq!(other.status, VmState::Running);
    }

    #[test]
    fn health_probe_updates_only_the_run_it_probed() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let mut manager = VmManager::new(Config::default(), paths.clone()).unwrap();
        let mut probed = dead_running_state(&tmp, "vm-b", "b");
        probed.network_state = Some(NetworkState {
            tap_device: None,
            bridge: None,
            mac_address: None,
            ip_address: None,
            gateway: None,
            mycelium_enabled: true,
            mycelium_peers: vec![],
            mycelium_ip: None,
            mycelium_health: None,
        });
        let healthy = MyceliumHealth::Healthy;
        let ip = || Some("400::1".to_string());
        let health = |state: &RuntimeState| state.network_state.as_ref().unwrap().mycelium_health;

        // Unchanged run: other fields written meanwhile survive.
        let mut current = probed.clone();
        current.name = "renamed".into();
        manager.state_store.create(&current).unwrap();
        manager
            .record_mycelium_health(&probed, ip(), healthy)
            .unwrap();
        let state = manager.state_store.load_state("vm-b").unwrap();
        assert_eq!(health(&state), Some(healthy));
        assert_eq!(state.name, "renamed");

        // Stopped, or restarted with another pid.
        for (status, pid) in [
            (VmState::Stopped, probed.vmm_pid),
            (VmState::Running, probed.vmm_pid + 1),
        ] {
            let mut current = probed.clone();
            current.status = status;
            current.vmm_pid = pid;
            manager.state_store.save(&current).unwrap();
            manager
                .record_mycelium_health(&probed, ip(), healthy)
                .unwrap();
            let state = manager.state_store.load_state("vm-b").unwrap();
            assert_eq!((state.status, health(&state)), (status, None));
        }

        manager.state_store.delete("vm-b").unwrap();
        manager
            .record_mycelium_health(&probed, ip(), healthy)
            .unwrap();
        assert!(!paths.vm_dir("vm-b").exists());
    }

    /// Names of one hex digit collide with every 16th random ID.
    #[tokio::test]
    async fn names_taken_during_a_creation_do_not_make_it_fail() {
        let tmp = tempfile::tempdir().unwrap();
        let (kernel, rootfs) = (tmp.path().join("vmlinux"), tmp.path().join("rootfs"));
        write_elf(&kernel, 62);
        std::fs::create_dir_all(rootfs.join("bin")).unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        let mut other = VmManager::new(Config::default(), paths.clone()).unwrap();
        // Neither manager knows yet what the other one creates.
        let mut managers: Vec<_> = (0..20)
            .map(|_| VmManager::new(Config::default(), paths.clone()).unwrap())
            .collect();
        for (i, name) in ('0'..='7').enumerate() {
            let state = make_state(&format!("ffffffffff{i:02}"), &name.to_string());
            other.state_store.create(&state).unwrap();
        }
        for (i, manager) in managers.iter_mut().enumerate() {
            let mut opts = create_options(&kernel, &rootfs);
            opts.name = (i % 2 == 0).then(|| format!("vm{i}"));
            let state = manager.create(opts).await.unwrap();
            assert!(state.id.as_bytes()[0] > b'7', "{}", state.id);
            assert!(state.vm_config.log_path.unwrap().contains(&state.id));
        }
    }

    fn create_options(kernel: &Path, rootfs: &Path) -> CreateOptions {
        CreateOptions {
            name: Some("vm".into()),
            image_ref: None,
            rootfs_path: Some(rootfs.to_string_lossy().into()),
            vcpu: None,
            memory_mb: None,
            storage_backend: Some("block".into()),
            block_disk_size_bytes: None,
            writable_quota_bytes: None,
            network_mode: Some(NetworkMode::None),
            port_forwards: vec![],
            env: vec![],
            cmd: vec![],
            user: None,
            working_dir: None,
            stdio: StdioOptions::default(),
            mounts: vec![],
            disks: vec![],
            kernel_path: Some(kernel.to_string_lossy().into()),
            detach: false,
            remove_after: false,
            mycelium_peers: vec![],
            lan: Default::default(),
            mycelium_expose: vec![],
            credentials: None,
        }
    }

    /// A manager with the options for a VM that can be created in it.
    pub(super) fn creatable() -> (tempfile::TempDir, VmManager, CreateOptions) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let (kernel, rootfs) = (tmp.path().join("vmlinux"), tmp.path().join("rootfs"));
        write_elf(&kernel, 62);
        std::fs::create_dir_all(rootfs.join("bin")).unwrap();
        let manager = VmManager::new(Config::default(), paths).unwrap();
        let opts = create_options(&kernel, &rootfs);
        (tmp, manager, opts)
    }

    fn vm_dirs(manager: &VmManager) -> usize {
        std::fs::read_dir(&manager.paths.vms)
            .unwrap()
            .filter(|e| {
                !e.as_ref()
                    .unwrap()
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b".")
            })
            .count()
    }

    #[tokio::test]
    async fn a_failed_create_leaves_no_vm_directory() {
        let (_tmp, mut manager, mut opts) = creatable();
        opts.writable_quota_bytes = Some(1024 * 1024); // not with block
        manager.create(opts).await.unwrap_err();
        assert_eq!(vm_dirs(&manager), 0);
    }

    #[tokio::test]
    async fn an_unreadable_vm_blocks_create_address_allocation_and_rmi() {
        let (_tmp, mut manager, opts) = creatable();
        let broken = manager.paths.vm_dir("broken");
        std::fs::create_dir(&broken).unwrap();
        std::fs::write(broken.join("state.json"), b"{").unwrap();
        manager.state_store.reload().unwrap();

        let expect = |e: ChvmError| assert!(e.to_string().contains("VM broken"), "{e}");
        expect(manager.create(opts).await.unwrap_err());
        expect(manager.remove_image("alpine").unwrap_err());
        let mut state = make_state("vm1", "vm1");
        state.vm_config.network.mode = NetworkMode::Tap;
        let vm_dir = manager.paths.vm_dir("vm1");
        expect(
            manager
                .setup_network(&mut state, &vm_dir)
                .await
                .unwrap_err(),
        );
    }

    #[tokio::test]
    async fn the_stop_request_is_on_disk_before_the_vmm_is_told() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let mut manager = VmManager::new(Config::default(), paths.clone()).unwrap();
        let vm_dir = paths.vm_dir("vm-b");
        let mut vmm = sleeping_vmm(&vm_dir);
        let mut state = dead_running_state(&tmp, "vm-b", "b");
        state.vmm_pid = vmm.id() as i32;
        manager.state_store.create(&state).unwrap();

        let api = tokio::net::UnixListener::bind(vm_dir.join("api.sock")).unwrap();
        let store = StateStore::new(&paths.vms).unwrap();
        let seen = tokio::spawn(async move {
            api.accept().await.unwrap();
            store.load_state("vm-b").unwrap().stop_requested
        });
        let reaper = std::thread::spawn(move || vmm.wait());

        manager.stop("b", Duration::ZERO).await.unwrap();
        assert!(seen.await.unwrap());
        reaper.join().unwrap().unwrap();
    }

    /// A record `teardown_owned` refuses without touching the host, because the
    /// device is not named after the VM.
    fn stuck_ownership(ip: &str) -> NetworkOwnership {
        NetworkOwnership {
            tap_device: Some("tap-other".into()),
            ip_address: Some(ip.into()),
            ..Default::default()
        }
    }

    #[test]
    fn a_vm_being_restarted_holds_its_address() {
        let (_tmp, mut manager, _) = creatable();
        let mut candidate = make_state("candidate", "candidate");
        candidate.vm_config.network.mode = NetworkMode::Tap;
        for (id, status, octet) in [
            ("vm-a", VmState::Stopped, 2),
            ("vm-b", VmState::Failed, 3),
            ("vm-c", VmState::Running, 4),
        ] {
            let mut state = make_state(id, id);
            state.status = status;
            state.network_ownership = Some(stuck_ownership(&format!("192.168.200.{octet}/24")));
            manager.state_store.create(&state).unwrap();
        }
        assert_eq!(
            manager.allocate_bridge_ip(&candidate).unwrap(),
            "192.168.200.5/24"
        );
    }

    #[test]
    fn a_published_port_that_is_taken_is_refused() {
        // A port that nothing on this host uses.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (_tmp, mut manager, _) = creatable();
        let mut web = make_state("vm-a", "web");
        web.vm_config.network.port_forwards = vec![format!("{port}:80").parse().unwrap()];
        manager.state_store.create(&web).unwrap();
        let mut other = make_state("vm-b", "other");
        other.vm_config.network.port_forwards = vec![format!("{port}:8000").parse().unwrap()];

        let err = manager.check_port_conflicts(&other).unwrap_err();
        assert!(err.to_string().contains("by a program"), "{err}");
        drop(listener);
        manager.check_port_conflicts(&other).unwrap();
        web.status = VmState::Running;
        manager.state_store.save(&web).unwrap();
        let err = manager.check_port_conflicts(&other).unwrap_err();
        assert!(err.to_string().contains("published by VM web"), "{err}");
        manager.check_port_conflicts(&web).unwrap();
    }

    #[test]
    fn lan_vms_are_told_how_to_get_their_address() {
        let config = |address: Option<&str>| {
            let mut state = make_state("0123456789ab", "web");
            state.vm_config.network.mode = NetworkMode::Lan;
            state.vm_config.network.lan = Some(LanConfig {
                bridge: "br0".into(),
                address: address.map(Into::into),
                gateway: None,
            });
            expected_cmdline(&state.vm_config)
        };
        let dhcp = config(None);
        assert!(dhcp.contains(" chvm.dhcp=web"), "{dhcp}");
        assert!(
            !dhcp.contains("chvm.ip=") && !dhcp.contains("chvm.gw="),
            "{dhcp}"
        );
        let fixed = config(Some("10.0.0.5/24"));
        assert!(fixed.contains(" chvm.ip=10.0.0.5/24"), "{fixed}");
        assert!(!fixed.contains("chvm.dhcp="), "{fixed}");
        assert!(!fixed.contains("chvm.gw="), "{fixed}");

        // Other modes are told nothing new.
        let mut tap = make_state("0123456789ab", "web");
        tap.vm_config.network.mode = NetworkMode::Tap;
        assert!(!expected_cmdline(&tap.vm_config).contains("chvm.dhcp="));
    }

    #[tokio::test]
    async fn create_rejects_invalid_port_forwards() {
        let (_tmp, mut manager, mut opts) = creatable();
        opts.port_forwards = vec!["80:80".parse().unwrap(), "80:81".parse().unwrap()];
        let err = manager.create(opts).await.unwrap_err();
        assert!(err.to_string().contains("published twice"), "{err}");
    }

    #[tokio::test]
    async fn create_refuses_published_ports_without_a_network() {
        let (_tmp, mut manager, mut opts) = creatable();
        opts.port_forwards = vec!["8080:80".parse().unwrap()];

        // The flag wins over the config.
        manager.config.default_network_mode = "none".into();
        opts.network_mode = Some(NetworkMode::Tap);
        manager.check_publish(&opts).unwrap();

        opts.network_mode = Some(NetworkMode::None);
        let err = manager.check_publish(&opts).unwrap_err().to_string();
        assert!(err.contains("--network none"), "{err}");

        // From the config, which the message has to name.
        opts.network_mode = None;
        let err = manager.create(opts).await.unwrap_err();
        assert!(matches!(err, ChvmError::Usage(_)), "{err}");
        let err = err.to_string();
        assert!(err.contains("default_network_mode"), "{err}");
        assert!(err.contains("config.json"), "{err}");
        assert_eq!(vm_dirs(&manager), 0);
    }

    #[tokio::test]
    async fn create_refuses_lan_options_that_do_not_fit() {
        let (_tmp, mut manager, mut opts) = creatable();
        opts.lan.bridge = Some("br0".into());
        opts.network_mode = Some(NetworkMode::Tap);
        let err = manager.check_publish(&opts).unwrap_err().to_string();
        assert!(err.contains("--bridge needs --network lan"), "{err}");

        opts.network_mode = Some(NetworkMode::Lan);
        opts.port_forwards = vec!["8080:80".parse().unwrap()];
        let err = manager.create(opts).await.unwrap_err();
        assert!(matches!(err, ChvmError::Usage(_)), "{err}");
        assert!(err.to_string().contains("--network lan"), "{err}");
        assert_eq!(vm_dirs(&manager), 0);
    }

    #[tokio::test]
    async fn remove_keeps_a_vm_whose_network_is_still_there() {
        let (_tmp, mut manager, _) = creatable();
        let mut state = make_state("vm-a", "a");
        state.status = VmState::Stopped;
        state.network_ownership = Some(stuck_ownership("192.168.200.2/24"));
        manager.state_store.create(&state).unwrap();

        let err = manager.remove("a", true).await.unwrap_err();
        assert!(err.to_string().contains("was not removed"), "{err}");
        let state = manager.state_store.load_state("vm-a").unwrap();
        assert_eq!(
            state.network_ownership.unwrap().tap_device.as_deref(),
            Some("tap-other")
        );
    }

    #[tokio::test]
    async fn every_failed_start_is_recorded() {
        let (_tmp, mut manager, opts) = creatable();
        let created = manager.create(opts).await.unwrap();

        // The network of an earlier run cannot be removed.
        let mut state = created.clone();
        state.status = VmState::Stopped;
        state.exit_code = Some(3);
        state.network_ownership = Some(stuck_ownership("192.168.200.2/24"));
        manager.state_store.save(&state).unwrap();
        manager.start("vm").await.unwrap_err();
        let failed = manager.state_store.load_state(&created.id).unwrap();
        assert_eq!(failed.status, VmState::Failed);
        assert_eq!(failed.exit_code, None);
        assert!(failed.network_ownership.is_some());
        let reason = &failed.transitions.last().unwrap().reason;
        assert!(reason.contains("not this VM's TAP device"), "{reason}");

        // Storage: the root filesystem has vanished.
        let mut state = created.clone();
        state.image_ref = "local:/nonexistent".into();
        manager.state_store.save(&state).unwrap();
        manager.start("vm").await.unwrap_err();
        let failed = manager.state_store.load_state(&created.id).unwrap();
        assert_eq!(failed.status, VmState::Failed);
        assert!(failed.storage_state.is_none());
    }

    /// Stands in for virtiofsd: creates its socket and stays until killed.
    fn fake_virtiofsd(dir: &Path) -> String {
        crate::utils::test_script(
            &dir.join("fake-virtiofsd"),
            ": > \"${1#--socket-path=}\"\nwhile :; do sleep 0.1; done",
        )
    }

    #[tokio::test]
    async fn volumes_keep_their_source_and_are_released() {
        let (tmp, mut manager, mut opts) = creatable();
        manager.config.virtiofsd_bin = Some(fake_virtiofsd(tmp.path()));
        let data = tmp.path().canonicalize().unwrap().join("data");
        std::fs::create_dir(&data).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&data, &link).unwrap();
        opts.mounts = vec![format!("{}:/my data", link.display()).parse().unwrap()];
        let mut state = manager.create(opts).await.unwrap();
        assert_eq!(state.vm_config.mounts[0].source, data.to_string_lossy());

        let vm_dir = manager.paths.vm_dir(&state.id);
        manager.prepare_volumes(&mut state, &vm_dir).await.unwrap();
        let mount = &state.vm_config.mounts[0];
        assert_eq!(mount.source, data.to_string_lossy());
        let socket = mount.socket.clone().unwrap();
        assert_eq!(socket, cleanup::volume_socket(&vm_dir, 0).to_string_lossy());
        assert!(state.vm_config.kernel.cmdline.contains("chvm.mounts_b64="));
        // The socket is of this run only.
        assert!(!serde_json::to_string(&state)
            .unwrap()
            .contains("virtiofsd.sock"));

        let argument = format!("--socket-path={socket}");
        let running =
            || crate::utils::processes_where(|args| args.contains(&argument.as_bytes())).len();
        assert_eq!(running(), 1);
        manager.cleanup_storage(&mut state, WritableLayer::Kept);
        for _ in 0..100 {
            if running() == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(running(), 0);
        assert!(state.vm_config.mounts[0].socket.is_none());
    }

    #[tokio::test]
    async fn create_rejects_a_missing_volume_source() {
        let (_tmp, mut manager, mut opts) = creatable();
        opts.mounts = vec!["/nonexistent:/data".parse().unwrap()];
        manager.create(opts).await.unwrap_err();
        assert!(manager.list().is_empty());
    }

    /// A VM that is prepared for `boot`, which the test calls with a script.
    async fn bootable() -> (tempfile::TempDir, VmManager, RuntimeState, PathBuf) {
        let (tmp, mut manager, opts) = creatable();
        let mut state = manager.create(opts).await.unwrap();
        state.start_in_progress = true;
        let vm_dir = manager.paths.vm_dir(&state.id);
        (tmp, manager, state, vm_dir)
    }

    #[tokio::test]
    async fn the_vmm_pid_is_on_disk_before_the_vm_runs() {
        let (tmp, mut manager, mut state, vm_dir) = bootable().await;
        // Ends only once the test has seen the state it is waiting for.
        let bin = crate::utils::test_script(
            &tmp.path().join("vmm"),
            &format!(
                "while [ ! -e '{}/seen' ]; do sleep 0.05; done",
                vm_dir.display()
            ),
        );
        let store = StateStore::new(&manager.paths.vms).unwrap();
        let (id, dir) = (state.id.clone(), vm_dir.clone());
        let observer = tokio::spawn(async move {
            loop {
                let on_disk = store.load_state(&id).unwrap();
                if on_disk.vmm_pid != 0 {
                    std::fs::write(dir.join("seen"), b"").unwrap();
                    return on_disk;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });

        manager.boot(&mut state, &vm_dir, &bin).await.unwrap_err();
        let on_disk = observer.await.unwrap();
        assert!(on_disk.start_in_progress);
        assert_eq!(on_disk.status, VmState::Created);
        assert_eq!(on_disk.vmm_pid, state.vmm_pid);
    }

    #[tokio::test]
    async fn an_interrupted_start_is_cleaned_up_by_the_next_chvm() {
        let (_tmp, mut manager, mut state, vm_dir) = bootable().await;
        // The recorded pid is not even needed.
        let mut vmm = sleeping_vmm(&vm_dir);
        state.vmm_pid = 0;
        manager.state_store.save(&state).unwrap();
        let reaper = std::thread::spawn(move || vmm.wait());

        let starting = manager.state_store.op_lock(&state.id).unwrap();
        assert_eq!(manager.reconcile().await.unwrap(), 0, "still starting");
        drop(starting);
        assert_eq!(manager.reconcile().await.unwrap(), 1);
        reaper.join().unwrap().unwrap();
        let state = manager.state_store.load_state(&state.id).unwrap();
        assert_eq!(state.status, VmState::Failed);
        assert!(!state.start_in_progress);
        assert_eq!(
            state.transitions.last().unwrap().reason,
            "start failed: interrupted"
        );
        assert_eq!(manager.reconcile().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn remove_kills_a_vmm_the_state_does_not_know() {
        let (_tmp, mut manager, mut state, vm_dir) = bootable().await;
        state.start_in_progress = false;
        state.status = VmState::Failed;
        manager.state_store.save(&state).unwrap();
        let mut vmm = sleeping_vmm(&vm_dir);
        let reaper = std::thread::spawn(move || vmm.wait());

        manager.remove(&state.id, false).await.unwrap();
        reaper.join().unwrap().unwrap();
        assert!(!vm_dir.exists());
    }

    /// A VM recorded as running, with `vmm` as its hypervisor.
    fn running_vm(
        tmp: &tempfile::TempDir,
        manager: &mut VmManager,
        vmm: &std::process::Child,
    ) -> RuntimeState {
        let mut state = dead_running_state(tmp, "vm-b", "b");
        state.vmm_pid = vmm.id() as i32;
        state.vm_config.log_path = Some(
            manager
                .paths
                .vm_dir("vm-b")
                .join("console.log")
                .to_string_lossy()
                .into(),
        );
        manager.state_store.create(&state).unwrap();
        state
    }

    /// A guest that acknowledges a shutdown request and then calls `power_off`.
    fn serve_shutdown(vsock: &Path, power_off: impl FnOnce() + Send + 'static) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::UnixListener::bind(vsock).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("CONNECT "), "{line}");
            stream.write_all(b"OK 1024\n").await.unwrap();
            line.clear();
            stream.read_line(&mut line).await.unwrap();
            assert!(line.contains("shutdown"), "{line}");
            let ack = [crate::vsock::protocol::FRAME_SHUTDOWN_ACK, 0, 0, 0, 0];
            stream.write_all(&ack).await.unwrap();
            power_off();
        });
    }

    #[tokio::test]
    async fn stop_asks_the_guest_and_waits_for_it() {
        let (tmp, mut manager, _) = creatable();
        let vm_dir = manager.paths.vm_dir("vm-b");
        let mut vmm = sleeping_vmm(&vm_dir);
        running_vm(&tmp, &mut manager, &vmm);
        // Being contacted here would be a power cut.
        let api = std::os::unix::net::UnixListener::bind(vm_dir.join("api.sock")).unwrap();
        api.set_nonblocking(true).unwrap();
        serve_shutdown(&vm_dir.join("vsock.sock"), move || {
            std::thread::sleep(Duration::from_millis(100));
            vmm.kill().unwrap();
            vmm.wait().unwrap();
        });

        manager.stop("b", DEFAULT_STOP_TIMEOUT).await.unwrap();
        assert!(api.accept().is_err());
        let state = manager.state_store.load_state("vm-b").unwrap();
        assert_eq!(state.status, VmState::Stopped);
        assert!(!vm_dir.join("api.sock").exists());
    }

    #[tokio::test]
    async fn stop_kills_a_vmm_that_ignores_everything_else() {
        let (tmp, mut manager, _) = creatable();
        let vm_dir = manager.paths.vm_dir("vm-b");
        let mut vmm = std::process::Command::new("sh")
            .args(["-c", "trap '' TERM; while :; do sleep 0.1; done", "vmm"])
            .arg("--api-socket")
            .arg(vm_dir.join("api.sock"))
            .spawn()
            .unwrap();
        running_vm(&tmp, &mut manager, &vmm);
        std::thread::sleep(Duration::from_millis(200));
        let reaper = std::thread::spawn(move || vmm.wait());

        manager.stop("b", Duration::ZERO).await.unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            reaper.join().unwrap().unwrap().signal(),
            Some(libc::SIGKILL)
        );
        assert!(matches!(
            manager.stop("b", Duration::ZERO).await,
            Err(ChvmError::VmNotRunning)
        ));
    }

    #[tokio::test]
    async fn a_finished_workload_is_not_a_crash() {
        let (tmp, mut manager, _) = creatable();
        for (id, log, status, code) in [
            (
                "ok",
                &b"CHVM_EXIT_KEY=0123456789abcdef\nhi\xff\nCHVM_EXIT_CODE=0123456789abcdef:0\n"[..],
                VmState::Stopped,
                Some(0),
            ),
            (
                "bad",
                b"CHVM_EXIT_KEY=0123456789abcdef\r\nCHVM_EXIT_CODE=0123456789abcdef:3\r\n",
                VmState::Stopped,
                Some(3),
            ),
            (
                "forged",
                b"CHVM_EXIT_KEY=0123456789abcdef\nCHVM_EXIT_CODE=0\nKernel panic\n",
                VmState::Failed,
                None,
            ),
            ("crash", b"Kernel panic\n", VmState::Failed, None),
        ] {
            let mut state = dead_running_state(&tmp, id, id);
            let log_path = manager.paths.vm_dir(id).join("console.log");
            state.vm_config.log_path = Some(log_path.to_string_lossy().into());
            manager.state_store.create(&state).unwrap();
            std::fs::write(&log_path, log).unwrap();

            let state = manager.refresh_vm(id).await.unwrap().unwrap();
            assert_eq!((state.status, state.exit_code), (status, code), "{id}");
        }
        let ok = manager.state_store.load_state("ok").unwrap();
        assert_eq!(ok.transitions[0].reason, "exited with code 0");

        let mut created = make_state("new", "new");
        created.status = VmState::Created;
        manager.state_store.create(&created).unwrap();
        assert_eq!(manager.prune().await.unwrap().len(), 4);
        assert_eq!(manager.list().len(), 1);
    }

    #[tokio::test]
    async fn create_refuses_what_does_not_fit_the_kernel_cmdline() {
        let (_tmp, mut manager, mut opts) = creatable();
        opts.env = vec![format!("DATA={}", "x".repeat(2000))];
        let err = manager.create(opts).await.unwrap_err().to_string();
        assert!(err.contains("limited to 2047"), "{err}");
        assert!(manager.list().is_empty());
    }

    #[tokio::test]
    async fn mycelium_is_only_used_when_asked_for() {
        let (_tmp, mut manager, mut opts) = creatable();
        opts.network_mode = None;
        let network = manager.create(opts).await.unwrap().vm_config.network;
        assert_eq!(network.mode, NetworkMode::Tap);
        assert!(network.mycelium_peers.is_empty());

        let (_tmp, mut manager, mut opts) = creatable();
        opts.mycelium_peers = vec!["tcp://192.0.2.1:9651".into()];
        let err = manager.create(opts).await.unwrap_err().to_string();
        assert!(err.contains("needs --network mycelium"), "{err}");
    }

    #[tokio::test]
    async fn create_checks_the_user() {
        let (_tmp, mut manager, mut opts) = creatable();
        opts.user = Some("1000:app".into());
        let state = manager.create(opts).await.unwrap();
        assert!(state
            .vm_config
            .kernel
            .cmdline
            .contains(" chvm.user=1000:app"));
        for user in ["a b", "a:", ":b", "a:b:c", "a\nb"] {
            assert!(validate_user(user).is_err(), "{user:?}");
        }
    }

    #[tokio::test]
    async fn the_working_directory_must_be_absolute() {
        let (_tmp, mut manager, mut opts) = creatable();
        opts.working_dir = Some("etc".into());
        let err = manager.create(opts).await.unwrap_err().to_string();
        assert!(err.contains("absolute path"), "{err}");
    }

    #[tokio::test]
    async fn a_vm_has_at_most_the_cpus_of_the_host() {
        check_vcpus(4, 4).unwrap();
        let (_tmp, mut manager, mut opts) = creatable();
        opts.vcpu = Some(online_cpus() + 1);
        let err = manager.create(opts).await.unwrap_err().to_string();
        assert!(err.contains("more than this host has"), "{err}");
    }

    #[tokio::test]
    async fn memory_that_does_not_fit_the_kernel_is_refused() {
        let (tmp, mut manager, mut opts) = creatable();
        let kernel = tmp.path().join("vmlinux");
        let segment = (1, 16 << 20, 20 << 20);
        std::fs::write(&kernel, crate::kernel::tests::vmlinux(&[segment])).unwrap();
        opts.memory_mb = Some(43);
        let err = manager.create(opts).await.unwrap_err().to_string();
        assert!(
            err.contains("43 MB") && err.contains("at least 44 MB"),
            "{err}"
        );

        let mut opts = create_options(&kernel, &tmp.path().join("rootfs"));
        opts.memory_mb = Some(44);
        let state = manager.create(opts).await.unwrap();
        // The kernel is replaced by a bigger one.
        let segment = (1, 16 << 20, 60 << 20);
        std::fs::write(&kernel, crate::kernel::tests::vmlinux(&[segment])).unwrap();
        let err = manager.start(&state.id).await.unwrap_err().to_string();
        assert!(err.contains("at least 84 MB"), "{err}");
    }

    #[test]
    fn an_invalid_kernel_with_little_memory_gets_a_hint() {
        let error = |text: &str| ChvmError::ProcessError(text.into());
        let invalid = "Kernel Loader: Invalid bzImage";
        let hint = |e, mb| hint_at_memory(e, mb).to_string().contains("--memory");
        assert!(hint(error(invalid), 64));
        assert!(!hint(error(invalid), 512));
        assert!(!hint(error("no KVM"), 64));
    }

    #[test]
    fn names_are_restricted() {
        for name in ["web", "0", "Web_1.a-b", &"a".repeat(63)] {
            validate_name(name).unwrap();
        }
        for name in ["", "-f", ".x", "a b", "a/b", "ä", "a\n", &"a".repeat(64)] {
            assert!(validate_name(name).is_err(), "{name:?}");
        }
    }

    #[tokio::test]
    async fn create_uses_the_config_for_what_is_not_given() {
        let (tmp, mut manager, mut opts) = creatable();
        let kernel = opts.kernel_path.take();
        manager.config.kernel_path = kernel.clone();
        let vcpu = online_cpus().min(3);
        manager.config.default_vcpu = vcpu;
        manager.config.default_memory_mb = 1024;
        manager.config.default_network_mode = "none".into();
        opts.network_mode = None;
        let vm = manager.create(opts).await.unwrap().vm_config;
        assert_eq!(Some(vm.kernel.path), kernel);
        assert_eq!((vm.vcpu, vm.memory_mb), (vcpu, 1024));
        assert_eq!(vm.network.mode, NetworkMode::None);

        let mut opts = create_options(&tmp.path().join("vmlinux"), &tmp.path().join("rootfs"));
        opts.name = Some("vm2".into());
        opts.vcpu = Some(0);
        assert!(manager.create(opts).await.is_err());
    }

    #[tokio::test]
    async fn create_stores_a_checked_absolute_kernel() {
        let (tmp, mut manager, mut opts) = creatable();
        let indirect = tmp.path().join("rootfs/../vmlinux");
        opts.kernel_path = Some(indirect.to_string_lossy().into());
        let state = manager.create(opts).await.unwrap();
        let kernel = tmp.path().canonicalize().unwrap().join("vmlinux");
        assert_eq!(state.vm_config.kernel.path, kernel.to_string_lossy());

        std::fs::write(&kernel, b"not a kernel").unwrap();
        let mut opts = create_options(&kernel, &tmp.path().join("rootfs"));
        opts.name = Some("vm2".into());
        let err = manager.create(opts).await.unwrap_err().to_string();
        assert!(err.contains("not a bootable kernel"), "{err}");
    }

    #[test]
    fn only_an_unavailable_image_is_taken_from_a_local_runtime() {
        use oci_distribution::errors::OciDistributionError as E;
        let registry_error = |code: &str| {
            let envelope = format!(r#"{{"errors":[{{"code":"{code}"}}]}}"#);
            E::RegistryError {
                envelope: serde_json::from_str(&envelope).unwrap(),
                url: String::new(),
            }
        };
        let server_error = |code| E::ServerError {
            code,
            url: String::new(),
            message: String::new(),
        };
        let not_available = |e: E| is_not_available(&anyhow::Error::from(e).context("pull"));

        assert!(not_available(registry_error("MANIFEST_UNKNOWN")));
        assert!(not_available(registry_error("DENIED")));
        assert!(not_available(E::UnauthorizedError { url: "".into() }));
        assert!(not_available(server_error(404)));
        assert!(!not_available(registry_error("TOOMANYREQUESTS")));
        assert!(!not_available(server_error(503)));
        assert!(!not_available(E::IoError(
            std::io::ErrorKind::TimedOut.into()
        )));
        let mismatch = anyhow::anyhow!("digest mismatch").context("manifest verification failed");
        assert!(!is_not_available(&mismatch));
    }

    #[test]
    fn vm_events_returns_recorded_history() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        let mut manager = VmManager::new(Config::default(), paths).unwrap();

        let mut state = make_state("vm1", "my-vm");
        manager.transition(&mut state, VmState::Running, "started");
        manager.state_store.create(&state).unwrap();

        let events = manager.vm_events("vm1").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].from, VmState::Created);
        assert_eq!(events[0].to, VmState::Running);
        assert_eq!(events[0].reason, "started");

        // Resolution by name works too; unknown VMs error out.
        assert_eq!(manager.vm_events("my-vm").unwrap().len(), 1);
        assert!(matches!(
            manager.vm_events("nope"),
            Err(ChvmError::VmNotFound(_))
        ));
    }
}
