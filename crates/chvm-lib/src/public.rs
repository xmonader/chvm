//! What the `chvm` group may know.
//!
//! ```text
//! public/               root:chvm 0750
//!   images.json         root:chvm 0640
//!   vms/<id>.json       root:chvm 0640
//!   logs/<id>.log       the same file as vms/<id>/console.log
//! ```
//!
//! Root writes copies without secrets here whenever the originals change, and
//! never reads them back. Members of the group read them without any lock.
//!
//! A summary lists what it contains, so that something new in a VM's state is
//! not published by accident. It has the names of environment variables but not
//! their values, and the program but not its arguments: both are where people
//! put passwords. The output of a VM is published as it is.

use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::console::exit_code;
use crate::disk::DiskConfig;
use crate::error::{ChvmError, Result};
use crate::hypervisor::process::is_vmm;
use crate::oci::{CachedImage, ImageCache};
use crate::paths::{create_private_dir, set_dir_access, Paths};
use crate::permissions::{access_group, read_denied, set_access};
use crate::vm::manager::exit_outcome;
use crate::vm::state::{
    LanConfig, MountConfig, NetworkMode, NetworkState, PortForward, RootfsType, RuntimeState,
    TransitionRecord, VmState,
};
use crate::vm::StateStore;

/// A VM as the group sees it. Fields are where `chvm inspect` has them for
/// root, unless they differ in content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VmSummary {
    pub id: String,
    pub name: String,
    pub image_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    pub vm_config: ConfigSummary,
    pub status: VmState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_since: Option<String>,
    pub stop_requested: bool,
    pub transitions: Vec<TransitionRecord>,
    pub vmm_pid: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_state: Option<NetworkState>,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped_at: Option<DateTime<Utc>>,
    /// Tells its hypervisor from other processes. Only root can connect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_socket: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigSummary {
    pub vcpu: u32,
    pub memory_mb: u32,
    pub kernel: KernelSummary,
    pub rootfs: RootfsSummary,
    pub network: NetworkSummary,
    pub init: InitSummary,
    pub mounts: Vec<MountConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disks: Vec<DiskConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KernelSummary {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RootfsSummary {
    #[serde(rename = "type")]
    pub rootfs_type: RootfsType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_disk_size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writable_quota_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetworkSummary {
    pub mode: NetworkMode,
    pub port_forwards: Vec<PortForward>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan: Option<LanConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InitSummary {
    pub program: String,
    pub env_names: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

impl From<&RuntimeState> for VmSummary {
    fn from(state: &RuntimeState) -> Self {
        let config = &state.vm_config;
        // A whole command line in one argument has no program to tell apart.
        let program = (config.init.cmd.first())
            .and_then(|arg| arg.split_whitespace().next())
            .unwrap_or_default();
        let env_names = (config.init.env.iter())
            .filter_map(|var| Some(var.split_once('=')?.0.to_string()))
            .collect();
        Self {
            id: state.id.clone(),
            name: state.name.clone(),
            image_ref: state.image_ref.clone(),
            image_digest: state.image_digest.clone(),
            vm_config: ConfigSummary {
                vcpu: config.vcpu,
                memory_mb: config.memory_mb,
                kernel: KernelSummary {
                    path: config.kernel.path.clone(),
                },
                rootfs: RootfsSummary {
                    rootfs_type: config.rootfs.rootfs_type,
                    block_disk_size_bytes: config.rootfs.block_disk_size_bytes,
                    writable_quota_bytes: config.rootfs.writable_quota_bytes,
                },
                network: NetworkSummary {
                    mode: config.network.mode,
                    port_forwards: config.network.port_forwards.clone(),
                    lan: config.network.lan.clone(),
                },
                init: InitSummary {
                    program: program.to_string(),
                    env_names,
                    working_dir: config.init.working_dir.clone(),
                    user: config.init.user.clone(),
                },
                mounts: (config.mounts.iter().cloned())
                    .map(|mount| MountConfig {
                        socket: None,
                        ..mount
                    })
                    .collect(),
                // Without the image files, which only root can get at.
                disks: (config.disks.iter().cloned())
                    .map(|disk| DiskConfig { path: None, ..disk })
                    .collect(),
            },
            status: state.status,
            status_since: state.status_since.clone(),
            stop_requested: state.stop_requested,
            transitions: state.transitions.clone(),
            vmm_pid: state.vmm_pid,
            exit_code: state.exit_code,
            network_state: state.network_state.clone(),
            created_at: state.created_at,
            started_at: state.started_at,
            stopped_at: state.stopped_at,
            api_socket: config.api_socket_path(),
        }
    }
}

/// A cached image as the group sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageSummary {
    pub digest: String,
    pub refs: Vec<String>,
    pub size: u64,
    pub created_at: DateTime<Utc>,
}

impl From<&CachedImage> for ImageSummary {
    fn from(image: &CachedImage) -> Self {
        Self {
            digest: image.digest.clone(),
            refs: image.refs.clone(),
            size: image.size,
            created_at: image.created_at,
        }
    }
}

/// Where things are in `public/`.
#[derive(Debug, Clone)]
struct Layout {
    root: PathBuf,
    vms: PathBuf,
    logs: PathBuf,
    images: PathBuf,
}

impl Layout {
    fn new(paths: &Paths) -> Self {
        let root = paths.base.join("public");
        Self {
            vms: root.join("vms"),
            logs: root.join("logs"),
            images: root.join("images.json"),
            root,
        }
    }

    fn vm(&self, vm_id: &str) -> PathBuf {
        self.vms.join(format!("{vm_id}.json"))
    }

    fn log(&self, vm_id: &str) -> PathBuf {
        self.logs.join(format!("{vm_id}.log"))
    }

    fn temp_log(&self, vm_id: &str) -> PathBuf {
        self.logs.join(format!(".{vm_id}"))
    }
}

/// Root's side. What root does never depends on it, so a failure is only logged.
///
/// Callers hold the lock of what they publish, so that an older version cannot
/// replace a newer one.
#[derive(Debug, Clone)]
pub(crate) struct Publisher {
    layout: Layout,
}

impl Publisher {
    pub fn new(paths: &Paths) -> Self {
        Self {
            layout: Layout::new(paths),
        }
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        for dir in [&self.layout.root, &self.layout.vms, &self.layout.logs] {
            create_private_dir(dir)?;
            set_dir_access(dir, true)?;
        }
        Ok(())
    }

    pub fn publish_vm(&self, state: &RuntimeState, vm_dir: &Path) {
        let result = write_shared(&self.layout.vm(&state.id), &VmSummary::from(state))
            .and_then(|()| self.publish_log(&state.id, vm_dir));
        if let Err(e) = result {
            warn!(vm_id = %state.id, error = %e, "Failed to update what the chvm group sees of the VM");
        }
    }

    /// Give the log of the current run a second name that the group can reach.
    /// Its directory stays closed.
    fn publish_log(&self, vm_id: &str, vm_dir: &Path) -> std::io::Result<()> {
        let private = vm_dir.join("console.log");
        let public = self.layout.log(vm_id);
        let log = match open_nofollow(&private) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        set_access(&log, 0o600, access_group())?;
        let inode = |meta: std::fs::Metadata| (meta.dev(), meta.ino());
        let current = std::fs::symlink_metadata(&public).ok().map(inode);
        if current == Some(inode(log.metadata()?)) {
            return Ok(());
        }
        // Replaced at once, for those following it.
        let temp = self.layout.temp_log(vm_id);
        remove_if_exists(&temp)?;
        match std::fs::hard_link(&private, &temp) {
            // The administrator has moved vms/ to another disk.
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                debug!(
                    vm_id,
                    "The log is on another filesystem, the chvm group cannot read it"
                );
                return remove_if_exists(&public);
            }
            result => result?,
        }
        std::fs::rename(&temp, &public)
    }

    pub fn forget_vm(&self, vm_id: &str) {
        // The summary last: as long as it is there, the next chvm finishes this.
        for path in [
            self.layout.temp_log(vm_id),
            self.layout.log(vm_id),
            self.layout.vm(vm_id),
        ] {
            if let Err(e) = remove_if_exists(&path) {
                warn!(path = %path.display(), error = %e, "Failed to remove what the chvm group sees of a removed VM");
            }
        }
    }

    pub fn publish_images(&self, images: &[&CachedImage]) {
        if let Err(e) = write_shared(&self.layout.images, &summaries(images)) {
            warn!(error = %e, "Failed to update the image list of the chvm group");
        }
    }

    pub fn has_images(&self, images: &[&CachedImage]) -> bool {
        read_json(&self.layout.images)
            .is_ok_and(|seen: Vec<ImageSummary>| seen == summaries(images))
    }

    pub fn has_vm(&self, state: &RuntimeState) -> bool {
        read_json(&self.layout.vm(&state.id))
            .is_ok_and(|seen: VmSummary| seen == VmSummary::from(state))
    }

    /// The VMs that have a summary, whether they exist or not.
    pub fn vm_ids(&self) -> Vec<String> {
        vm_ids(&self.layout).unwrap_or_default()
    }
}

/// Publish everything anew, with the permissions for the group as it is now.
pub fn publish_all(paths: &Paths) -> Result<()> {
    StateStore::open(paths)?.publish_missed(true)?;
    ImageCache::open(paths)?.publish_missed(true)
}

fn summaries(images: &[&CachedImage]) -> Vec<ImageSummary> {
    images.iter().map(|image| (*image).into()).collect()
}

fn vm_ids(layout: &Layout) -> std::io::Result<Vec<String>> {
    Ok(std::fs::read_dir(&layout.vms)?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?;
            (!id.starts_with('.')).then(|| id.to_string())
        })
        .collect())
}

fn open_nofollow(path: &Path) -> std::io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Replace a file of the group. It never exists with wrong permissions.
fn write_shared(path: &Path, content: &impl Serialize) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("/"));
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(serde_json::to_string_pretty(content)?.as_bytes())?;
    set_access(temp.as_file(), 0o600, access_group())?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> std::io::Result<T> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

/// The group's side.
pub struct Published {
    paths: Paths,
    layout: Layout,
}

impl Published {
    /// Fails with what to do about it if this user cannot read `public/`.
    pub fn open(paths: &Paths) -> Result<Self> {
        let published = Self {
            paths: paths.clone(),
            layout: Layout::new(paths),
        };
        std::fs::read_dir(&published.layout.vms).map_err(|e| published.explain(e))?;
        Ok(published)
    }

    fn explain(&self, error: std::io::Error) -> ChvmError {
        let base = self.paths.base.display();
        ChvmError::Other(match error.kind() {
            ErrorKind::PermissionDenied => read_denied(&self.paths.base),
            ErrorKind::NotFound => format!(
                "chvm is not set up: there is no data for the chvm group in {base}\n\
                 Ask an administrator to run: sudo chvm setup"
            ),
            _ => format!("cannot read {}: {error}", self.layout.root.display()),
        })
    }

    /// All VMs, the newest first, with the status they have now.
    pub fn vms(&self) -> Result<Vec<VmSummary>> {
        let mut vms = Vec::new();
        for id in vm_ids(&self.layout).map_err(|e| self.explain(e))? {
            match read_json(&self.layout.vm(&id)) {
                Ok(vm) => vms.push(self.with_actual_status(vm)),
                // Removed just now.
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) if e.kind() == ErrorKind::PermissionDenied => return Err(self.explain(e)),
                Err(e) => warn!(vm_id = %id, error = %e, "Cannot read the summary of a VM"),
            }
        }
        vms.sort_by_key(|vm| std::cmp::Reverse(vm.created_at));
        Ok(vms)
    }

    /// Find a VM like root does: by ID, by name, or by the start of its ID.
    pub fn vm(&self, id_or_name: &str) -> Result<VmSummary> {
        if id_or_name.is_empty() {
            return Err(ChvmError::Other("VM ID or name is empty".into()));
        }
        let mut vms = self.vms()?;
        let exact = (vms.iter().position(|vm| vm.id == id_or_name))
            .or_else(|| vms.iter().position(|vm| vm.name == id_or_name));
        if let Some(index) = exact {
            return Ok(vms.swap_remove(index));
        }
        vms.retain(|vm| vm.id.starts_with(id_or_name));
        match vms.len() {
            0 => Err(ChvmError::VmNotFound(id_or_name.into())),
            1 => Ok(vms.remove(0)),
            _ => {
                let mut ids: Vec<_> = vms.into_iter().map(|vm| vm.id).collect();
                ids.sort_unstable();
                Err(ChvmError::VmAmbiguous(id_or_name.into(), ids.join(", ")))
            }
        }
    }

    pub fn images(&self) -> Result<Vec<ImageSummary>> {
        match read_json(&self.layout.images) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            result => result.map_err(|e| self.explain(e)),
        }
    }

    /// The log of the VM's last run. Missing if it has never been started.
    pub fn log_path(&self, vm_id: &str) -> PathBuf {
        self.layout.log(vm_id)
    }

    /// Only root records that a VM has ended, with its next chvm command. Until
    /// then, tell from the process and the log.
    fn with_actual_status(&self, mut vm: VmSummary) -> VmSummary {
        if vm.status != VmState::Running || !vmm_is_gone(&vm) {
            return vm;
        }
        vm.exit_code = exit_code::read(&self.layout.log(&vm.id));
        vm.status = exit_outcome(vm.stop_requested, vm.vmm_pid, vm.exit_code).0;
        vm.status_since = None;
        if let Some(network) = &mut vm.network_state {
            network.mycelium_health = None;
        }
        vm
    }
}

/// Whether the VM's hypervisor certainly does not run any more.
fn vmm_is_gone(vm: &VmSummary) -> bool {
    if (vm.api_socket.as_deref()).is_none_or(|socket| is_vmm(vm.vmm_pid, socket)) {
        return false;
    }
    // With hidepid, processes of root cannot be seen at all, PID 1 included.
    std::fs::read("/proc/1/cmdline").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::state::tests::sample_runtime_state;

    fn fixture() -> (tempfile::TempDir, Paths, StateStore) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::new(tmp.path().join("chvm"));
        paths.ensure_dirs().unwrap();
        let store = StateStore::open(&paths).unwrap();
        (tmp, paths, store)
    }

    fn vm(paths: &Paths, id: &str, name: &str) -> RuntimeState {
        let mut state = sample_runtime_state();
        state.id = id.into();
        state.name = name.into();
        state.status = VmState::Created;
        state.vm_config.state_dir = Some(paths.vm_dir(id).to_string_lossy().into());
        state
    }

    #[test]
    fn secrets_are_not_published() {
        let (_tmp, paths, mut store) = fixture();
        let mut state = vm(&paths, "aaa", "web");
        let secret = "hunter2";
        let encoded = "aHVudGVyMg==";
        state.vm_config.init.cmd = vec!["/bin/serve".into(), format!("--password={secret}")];
        state.vm_config.init.env = vec![format!("TOKEN={secret}"), secret.into()];
        state.vm_config.kernel.cmdline = format!("chvm.env={encoded}");
        let mut disk: DiskConfig = "data:/data:ro".parse().unwrap();
        disk.path = Some("/private/data.img".into());
        state.vm_config.disks = vec![disk.clone()];
        store.create(&state).unwrap();

        let text = std::fs::read_to_string(paths.base.join("public/vms/aaa.json")).unwrap();
        assert!(!text.contains("/private/"), "{text}");
        assert!(!text.contains(secret) && !text.contains(encoded), "{text}");
        let seen = Published::open(&paths).unwrap().vm("web").unwrap();
        assert_eq!(seen.vm_config.init.program, "/bin/serve");
        assert_eq!(seen.vm_config.init.env_names, ["TOKEN"]);
        disk.path = None;
        assert_eq!(seen.vm_config.disks, [disk]);

        state.vm_config.init.cmd = vec![format!("serve --password={secret}")];
        assert_eq!(VmSummary::from(&state).vm_config.init.program, "serve");
    }

    #[test]
    fn the_group_sees_every_change_and_removal() {
        let (_tmp, paths, mut store) = fixture();
        let published = Published::open(&paths).unwrap();
        assert!(published.vms().unwrap().is_empty());
        assert!(published.images().unwrap().is_empty());

        let mut state = vm(&paths, "abc1", "web");
        store.create(&state).unwrap();
        store.create(&vm(&paths, "abc2", "db")).unwrap();
        assert!(matches!(
            published.vm("abc"),
            Err(ChvmError::VmAmbiguous(..))
        ));
        assert!(matches!(published.vm("x"), Err(ChvmError::VmNotFound(_))));
        assert!(published.vm("").is_err());
        assert_eq!(published.vm("abc2").unwrap().name, "db");

        // Each run has a new log.
        let log = paths.vm_dir("abc1").join("console.log");
        for run in ["one", "two"] {
            let _ = std::fs::remove_file(&log);
            std::fs::write(&log, run).unwrap();
            state.record_transition(VmState::Failed, run);
            store.save(&state).unwrap();
            assert_eq!(published.vm("web").unwrap().transitions, state.transitions);
            let seen = std::fs::read_to_string(published.log_path("abc1")).unwrap();
            assert_eq!(seen, run);
        }

        store.delete("abc1").unwrap();
        assert_eq!(published.vms().unwrap().len(), 1);
        assert!(!published.log_path("abc1").exists());
    }

    #[test]
    fn a_vm_that_has_ended_is_not_shown_as_running() {
        let (_tmp, paths, mut store) = fixture();
        let mut state = vm(&paths, "abc", "web");
        state.status = VmState::Running;
        // Exists, but is no hypervisor.
        state.vmm_pid = std::process::id() as i32;
        store.create(&state).unwrap();
        let published = Published::open(&paths).unwrap();
        assert_eq!(published.vm("abc").unwrap().status, VmState::Failed);

        let log = paths.vm_dir("abc").join("console.log");
        let output = "CHVM_EXIT_KEY=0123456789abcdef\nbye\nCHVM_EXIT_CODE=0123456789abcdef:3\n";
        std::fs::write(log, output).unwrap();
        store.save(&state).unwrap();
        let seen = published.vm("abc").unwrap();
        assert_eq!((seen.status, seen.exit_code), (VmState::Stopped, Some(3)));
        // Recording it is up to root.
        let stored: VmSummary = read_json(&published.layout.vm("abc")).unwrap();
        assert_eq!(stored.status, VmState::Running);
    }

    #[test]
    fn what_was_missed_is_published_later() {
        let (_tmp, paths, mut store) = fixture();
        store.create(&vm(&paths, "aaa", "a")).unwrap();
        store.create(&vm(&paths, "bbb", "b")).unwrap();
        let file = |id: &str| paths.base.join(format!("public/vms/{id}.json"));
        std::fs::rename(file("aaa"), file("gone")).unwrap();
        std::fs::write(file("bbb"), "{").unwrap();

        store.publish_missed(false).unwrap();
        let published = Published::open(&paths).unwrap();
        let mut ids: Vec<_> = published.vms().unwrap().into_iter().map(|v| v.id).collect();
        ids.sort();
        assert_eq!(ids, ["aaa", "bbb"]);
        assert!(!file("gone").exists());
    }

    #[test]
    fn a_missing_public_dir_is_explained_and_does_not_disturb_root() {
        let (_tmp, paths, mut store) = fixture();
        std::fs::remove_dir_all(paths.base.join("public")).unwrap();
        let err = Published::open(&paths).err().unwrap().to_string();
        assert!(err.contains("sudo chvm setup"), "{err}");
        store.create(&vm(&paths, "aaa", "a")).unwrap();
        store.delete("aaa").unwrap();
    }

    #[test]
    fn only_a_visible_process_list_proves_that_a_vm_is_gone() {
        let mut vm = VmSummary::from(&sample_runtime_state());
        vm.vmm_pid = 0;
        vm.api_socket = None;
        assert!(!vmm_is_gone(&vm));
        vm.api_socket = Some("/nonexistent/api.sock".into());
        assert_eq!(vmm_is_gone(&vm), Path::new("/proc/1/cmdline").exists());
    }
}
