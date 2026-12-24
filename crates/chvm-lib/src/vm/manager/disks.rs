//! Data disks of VMs: who has which, and that two running VMs never share one.

use crate::disk::{DiskConfig, DiskInfo, Disks};
use crate::error::{ChvmError, Result};
use crate::hypervisor::cmdline::mount_params;
use crate::hypervisor::process::find_vmms;
use crate::network;
use crate::vm::state::RuntimeState;

use super::VmManager;

/// The parameter telling guest init which disks to mount where, with a space
/// before it; empty without disks.
///
/// Disks go where volumes do, under a tag of their own. A guest init that does
/// not know of them takes one for a volume, cannot mount it and stops the VM,
/// instead of letting the workload write to the root disk.
pub(super) fn cmdline_param(disks: &[DiskConfig]) -> String {
    let records: Vec<(String, String)> = disks
        .iter()
        .map(|disk| {
            let access = if disk.read_only { "ro" } else { "rw" };
            let tag = format!("disk:{access}:{}", disk.name);
            (tag, disk.target.clone())
        })
        .collect();
    mount_params(&records)
        .iter()
        .map(|param| format!(" {param}"))
        .collect()
}

impl VmManager {
    fn disks(&self) -> Disks {
        Disks::new(self.paths.disks.clone())
    }

    /// Fail unless every one of these disks exists.
    pub(super) fn check_disks_exist(&self, disks: &[DiskConfig]) -> Result<()> {
        for disk in disks {
            self.disks().existing(&disk.name)?;
        }
        Ok(())
    }

    /// Persist that `state` is being started, which also reserves its disks: a
    /// disk belongs to one starting or running VM at most. The caller holds the
    /// VM's op lock.
    pub(super) fn mark_starting(&mut self, state: &mut RuntimeState) -> Result<()> {
        if state.vm_config.disks.is_empty() {
            state.start_in_progress = true;
            return self.state_store.save(state);
        }
        // Held from the check until the reservation is on disk, and by
        // everything that creates VMs or removes disks.
        let _global = self.state_store.global_lock()?;
        self.state_store.reload()?;
        self.state_store.ensure_all_readable()?;
        self.check_disks_exist(&state.vm_config.disks)?;
        for other in self.state_store.list() {
            let shared = state.vm_config.disks.iter().find(|disk| {
                let others = &other.vm_config.disks;
                others.iter().any(|d| d.name == disk.name)
            });
            let Some(disk) = shared.filter(|_| other.id != state.id) else {
                continue;
            };
            if self.holds_its_disks(other)? {
                return Err(ChvmError::Other(format!(
                    "disk {} is in use by VM {}: stop it first (chvm stop {})",
                    disk.name, other.name, other.name
                )));
            }
        }
        state.start_in_progress = true;
        self.state_store.save(state)
    }

    /// Whether a VM is running or being started, whatever its state says.
    fn holds_its_disks(&self, state: &RuntimeState) -> Result<bool> {
        let socket = state.vm_config.api_socket_path();
        if socket.is_some_and(|socket| !find_vmms(&socket).is_empty()) {
            return Ok(true);
        }
        // Without a VMM yet, only the lock tells a start from a crashed one.
        Ok(state.start_in_progress
            && network::gc::try_vm_op_lock(&self.paths.vms, &state.id)?.is_none())
    }

    /// Put the disks of a VM that is starting into its configuration.
    pub(super) fn attach_disks(&self, state: &mut RuntimeState) -> Result<()> {
        let disks = self.disks();
        for disk in &mut state.vm_config.disks {
            let path = disks.existing(&disk.name)?;
            disk.path = Some(path.to_string_lossy().into_owned());
        }
        let param = cmdline_param(&state.vm_config.disks);
        state.vm_config.kernel.cmdline.push_str(&param);
        Ok(())
    }

    /// All data disks, each with the VMs that have it attached.
    pub fn list_disks(&self) -> Result<Vec<(DiskInfo, Vec<RuntimeState>)>> {
        let disks = self.disks().list()?;
        Ok(disks
            .into_iter()
            .map(|info| {
                let users = self.disk_users(&info.name);
                (info, users)
            })
            .collect())
    }

    fn disk_users(&self, name: &str) -> Vec<RuntimeState> {
        let mut users: Vec<RuntimeState> = self
            .state_store
            .list()
            .into_iter()
            .filter(|state| state.vm_config.disks.iter().any(|d| d.name == name))
            .cloned()
            .collect();
        users.sort_by(|a, b| a.name.cmp(&b.name));
        users
    }

    /// Delete a data disk that no VM has attached, running or not.
    pub fn remove_disk(&mut self, name: &str) -> Result<()> {
        // No VM may be created with the disk between the check and the removal.
        let _global = self.state_store.global_lock()?;
        self.state_store.reload()?;
        self.state_store.ensure_all_readable()?;
        self.disks().existing(name)?;
        let users: Vec<String> = self
            .disk_users(name)
            .into_iter()
            .map(|state| state.name)
            .collect();
        if !users.is_empty() {
            return Err(ChvmError::Other(format!(
                "disk {name} is attached to VM {}: remove it first (chvm rm {})",
                users.join(", "),
                users.join(" ")
            )));
        }
        self.disks().delete(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::manager::tests::{creatable, sleeping_vmm};
    use crate::vm::manager::CreateOptions;
    use crate::vm::state::VmState;

    /// A manager with the disk `data`, and options for VMs that have it.
    fn with_disk() -> (tempfile::TempDir, VmManager, CreateOptions) {
        let (tmp, manager, mut opts) = creatable();
        manager.disks().create("data", 16 << 20).unwrap();
        opts.name = None;
        opts.disks = vec!["data:/data".parse().unwrap()];
        (tmp, manager, opts)
    }

    #[tokio::test]
    async fn create_refuses_a_disk_that_does_not_exist() {
        let (_tmp, mut manager, mut opts) = with_disk();
        opts.disks = vec!["none:/data".parse().unwrap()];
        let err = manager.create(opts).await.unwrap_err().to_string();
        assert!(err.contains("chvm disk create none"), "{err}");
        assert!(manager.list().is_empty());
    }

    #[tokio::test]
    async fn attaching_puts_the_image_and_the_mount_path_into_the_config() {
        let (_tmp, mut manager, opts) = with_disk();
        let mut state = manager.create(opts).await.unwrap();
        assert!(!state.vm_config.kernel.cmdline.contains("chvm.mounts_b64"));
        manager.attach_disks(&mut state).unwrap();
        let disk = &state.vm_config.disks[0];
        let image = manager.paths.disks.join("data.img");
        assert_eq!(disk.path.as_deref(), image.to_str());
        // "disk:rw:data=/data"
        let cmdline = &state.vm_config.kernel.cmdline;
        assert!(cmdline.ends_with(" chvm.mounts_b64=ZGlzazpydzpkYXRhPS9kYXRh"));
    }

    #[tokio::test]
    async fn a_disk_belongs_to_one_starting_or_running_vm() {
        let (_tmp, mut manager, opts) = with_disk();
        let mut a = manager.create(opts).await.unwrap();
        // Another VM with the same disk.
        let mut b = a.clone();
        (b.id, b.name) = ("other".into(), "other".into());
        b.vm_config.state_dir = Some(manager.paths.vm_dir("other").display().to_string());
        manager.state_store.create(&b).unwrap();

        // `a` is being started by another chvm, which has no VMM yet.
        let starting = manager.state_store.op_lock(&a.id).unwrap();
        manager.mark_starting(&mut a).unwrap();
        let err = manager.mark_starting(&mut b).unwrap_err().to_string();
        assert!(err.contains(&format!("in use by VM {}", a.name)), "{err}");
        assert!(!b.start_in_progress);

        // It died: its marker alone reserves nothing.
        drop(starting);
        manager.mark_starting(&mut b).unwrap();

        // A running VM holds it, whoever's lock is held.
        a.start_in_progress = false;
        a.status = VmState::Running;
        manager.state_store.save(&a).unwrap();
        let mut vmm = sleeping_vmm(&manager.paths.vm_dir(&a.id));
        b.start_in_progress = false;
        manager.state_store.save(&b).unwrap();
        assert!(manager.mark_starting(&mut b).is_err());

        vmm.kill().unwrap();
        vmm.wait().unwrap();
        manager.mark_starting(&mut b).unwrap();
    }

    #[tokio::test]
    async fn only_disk_rm_deletes_a_disk_and_only_an_unused_one() {
        let (_tmp, mut manager, mut opts) = with_disk();
        opts.name = Some("web".into());
        let state = manager.create(opts).await.unwrap();
        let err = manager.remove_disk("data").unwrap_err().to_string();
        assert!(err.contains("attached to VM web"), "{err}");
        assert_eq!(manager.list_disks().unwrap()[0].1[0].id, state.id);

        manager.remove(&state.id, true).await.unwrap();
        manager.prune().await.unwrap();
        assert!(manager.paths.disks.join("data.img").exists());

        manager.remove_disk("data").unwrap();
        assert!(manager.list_disks().unwrap().is_empty());
        assert!(manager.remove_disk("data").is_err());
    }
}
