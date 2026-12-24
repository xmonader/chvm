//! VM state on disk.
//!
//! ```text
//! vms/<id>/state.json      the VM
//! vms/.locks/<id>.lock     held for a whole lifecycle operation (op_lock)
//! vms/.locks/state-<id>.lock   held while state.json is written or removed
//! vms/.global.lock         held while a VM is created or an image is removed
//! vms/.new-<id>/           a VM being created
//! vms/.trash-<id>/         a VM being deleted
//! ```
//!
//! Locks live outside the VM's directory, so taking one can neither bring a
//! removed VM back nor get in the way of deleting it. Readers take none:
//! `state.json` is only ever replaced atomically.

use std::collections::{BTreeMap, HashMap};
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tracing::{debug, warn};

use crate::error::{ChvmError, Result};
use crate::paths::Paths;
use crate::public::Publisher;
use crate::utils::{atomic_write, FileLock};
use crate::vm::fsm;
use crate::vm::state::{RuntimeState, VmState};

/// How long to wait for another operation on the same VM.
const OP_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const SHARED_LOCK_TIMEOUT: Duration = Duration::from_secs(60);
const TRASH_PREFIX: &str = ".trash-";
const NEW_PREFIX: &str = ".new-";

/// StateStore manages VM state persistence on disk.
pub struct StateStore {
    state_dir: PathBuf,
    states: HashMap<String, RuntimeState>,
    unreadable: BTreeMap<String, String>,
    /// Gets a copy for the `chvm` group of whatever is written.
    publisher: Option<Publisher>,
}

impl StateStore {
    pub fn new(state_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(state_dir)?;
        let mut store = Self {
            state_dir: state_dir.to_path_buf(),
            states: HashMap::new(),
            unreadable: BTreeMap::new(),
            publisher: None,
        };
        store.load_all()?;
        Ok(store)
    }

    /// The VMs of a data directory, which the `chvm` group can see.
    pub fn open(paths: &Paths) -> Result<Self> {
        let mut store = Self::new(&paths.vms)?;
        store.publisher = Some(Publisher::new(paths));
        Ok(store)
    }

    /// Publish what an interrupted chvm did not, or everything with `force`.
    pub(crate) fn publish_missed(&self, force: bool) -> Result<()> {
        let Some(publisher) = &self.publisher else {
            return Ok(());
        };
        let outdated = (self.states.values())
            .filter(|state| force || !publisher.has_vm(state))
            .map(|state| state.id.clone());
        let removed = (publisher.vm_ids().into_iter())
            .filter(|id| !self.states.contains_key(id) && !self.unreadable.contains_key(id));
        for vm_id in outdated.chain(removed) {
            let _lock = self.state_lock(&vm_id)?;
            // What was loaded may itself be outdated.
            match self.load_state(&vm_id) {
                Ok(state) => publisher.publish_vm(&state, &self.vm_dir(&vm_id)),
                Err(ChvmError::VmNotFound(_)) => {
                    publisher.forget_vm(&vm_id);
                    self.remove_lock_files(&vm_id);
                }
                Err(e) => debug!(vm_id = %vm_id, error = %e, "Not publishing an unreadable state"),
            }
        }
        Ok(())
    }

    fn state_path(&self, vm_id: &str) -> PathBuf {
        self.vm_dir(vm_id).join("state.json")
    }

    fn vm_dir(&self, vm_id: &str) -> PathBuf {
        self.state_dir.join(vm_id)
    }

    fn load_all(&mut self) -> Result<()> {
        let entries = match std::fs::read_dir(&self.state_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };

        for entry in entries {
            let entry = entry?;
            if !entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                continue;
            }
            let vm_id = entry.file_name().to_string_lossy().to_string();
            // Locks and trash, not VMs.
            if vm_id.starts_with('.') {
                continue;
            }
            match self.load_state(&vm_id) {
                Ok(state) => {
                    self.states.insert(vm_id, state);
                }
                // Removed just now.
                Err(ChvmError::VmNotFound(_)) => debug!(vm_id = %vm_id, "No state in VM directory"),
                Err(e) => {
                    warn!(vm_id = %vm_id, error = %e, "Cannot read VM state");
                    self.unreadable.insert(vm_id, e.to_string());
                }
            }
        }
        Ok(())
    }

    /// VMs whose state exists but cannot be read, with the reason.
    pub fn unreadable(&self) -> &BTreeMap<String, String> {
        &self.unreadable
    }

    /// Fail unless every VM is known. For decisions that would be wrong if a
    /// VM were overlooked, such as whether a name or an address is free.
    pub fn ensure_all_readable(&self) -> Result<()> {
        match self.unreadable.first_key_value() {
            None => Ok(()),
            Some((vm_id, reason)) => Err(unreadable_error(&self.state_path(vm_id), vm_id, reason)),
        }
    }

    fn locks_dir(&self) -> Result<PathBuf> {
        let dir = self.state_dir.join(".locks");
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Acquire an exclusive lock covering a whole lifecycle operation (start,
    /// stop, remove) on a single VM, waiting a moment for one in progress.
    /// Must stay the same file as in `network::gc::try_vm_op_lock`.
    pub fn op_lock(&self, vm_id: &str) -> Result<FileLock> {
        self.op_lock_within(vm_id, OP_LOCK_TIMEOUT)
    }

    pub fn op_lock_within(&self, vm_id: &str, timeout: Duration) -> Result<FileLock> {
        let path = self.locks_dir()?.join(vm_id);
        FileLock::exclusive_within(&path, timeout)?.ok_or_else(|| {
            let name = self.get(vm_id).map_or(vm_id, |state| &state.name);
            ChvmError::Other(format!(
                "another chvm operation on {name} is in progress (waited {} seconds)",
                timeout.as_secs()
            ))
        })
    }

    /// Serializes writing and deleting one VM's state file.
    fn state_lock(&self, vm_id: &str) -> Result<FileLock> {
        let path = self.locks_dir()?.join(format!("state-{vm_id}"));
        Ok(FileLock::exclusive(&path)?)
    }

    /// Acquire the global creation lock, serializing the name/ID uniqueness
    /// check with the subsequent save so concurrent creates can't collide.
    pub fn global_lock(&self) -> Result<FileLock> {
        std::fs::create_dir_all(&self.state_dir)?;
        self.shared_lock(".global")
    }

    /// Acquire the lock under which addresses and host ports are handed out.
    pub(super) fn network_lock(&self) -> Result<FileLock> {
        self.shared_lock(".network-allocation")
    }

    /// Lock shared by operations on all VMs. It is only held briefly.
    fn shared_lock(&self, name: &str) -> Result<FileLock> {
        let path = self.state_dir.join(name);
        FileLock::exclusive_within(&path, SHARED_LOCK_TIMEOUT)?.ok_or_else(|| {
            ChvmError::Other(format!(
                "another chvm process has been holding {}.lock for over {} seconds",
                path.display(),
                SHARED_LOCK_TIMEOUT.as_secs()
            ))
        })
    }

    pub(super) fn load_state(&self, vm_id: &str) -> Result<RuntimeState> {
        let data = match std::fs::read(self.state_path(vm_id)) {
            Ok(data) => data,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(ChvmError::VmNotFound(vm_id.to_string()))
            }
            Err(e) => return Err(e.into()),
        };
        let state: RuntimeState = serde_json::from_slice(&data)?;
        // Paths are built from the ID, some of which get deleted.
        ensure_valid_id(vm_id)?;
        if state.id != vm_id {
            return Err(ChvmError::Other(format!(
                "it is that of another VM, {:?}",
                state.id
            )));
        }
        Ok(state)
    }

    /// Store a new VM. Fails if its directory exists. The directory appears
    /// only with the state in it. The caller holds the global lock.
    pub fn create(&mut self, state: &RuntimeState) -> Result<()> {
        ensure_valid_id(&state.id)?;
        // Creations are serialized, so these are left from interrupted ones.
        self.remove_dirs(NEW_PREFIX);
        let _lock = self.state_lock(&state.id)?;
        let vm_dir = self.vm_dir(&state.id);
        if vm_dir.try_exists()? {
            return Err(ChvmError::VmAlreadyExists(state.id.clone()));
        }
        let new_dir = self.state_dir.join(format!("{NEW_PREFIX}{}", state.id));
        std::fs::DirBuilder::new().mode(0o700).create(&new_dir)?;
        let result = write_state(&new_dir, state)
            .and_then(|()| std::fs::rename(&new_dir, &vm_dir).map_err(Into::into));
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&new_dir);
            return result;
        }
        self.publish(state);
        self.states.insert(state.id.clone(), state.clone());
        Ok(())
    }

    fn publish(&self, state: &RuntimeState) {
        if let Some(publisher) = &self.publisher {
            publisher.publish_vm(state, &self.vm_dir(&state.id));
        }
    }

    /// Update an existing VM. Fails with `VmNotFound` if it has been removed.
    pub fn save(&mut self, state: &RuntimeState) -> Result<()> {
        let _lock = self.state_lock(&state.id)?;
        if !self.state_path(&state.id).try_exists()? {
            self.states.remove(&state.id);
            // Taking the lock has made the file again.
            self.remove_lock_files(&state.id);
            return Err(ChvmError::VmNotFound(state.id.clone()));
        }
        self.write(state)
    }

    fn write(&mut self, state: &RuntimeState) -> Result<()> {
        write_state(&self.vm_dir(&state.id), state)?;
        self.publish(state);
        self.states.insert(state.id.clone(), state.clone());
        Ok(())
    }

    pub fn reload(&mut self) -> Result<()> {
        self.states.clear();
        self.unreadable.clear();
        self.load_all()
    }

    /// Load one VM afresh; `None` if it does not exist (any more).
    pub fn reload_vm(&mut self, vm_id: &str) -> Result<Option<RuntimeState>> {
        match self.load_state(vm_id) {
            Ok(state) => {
                self.states.insert(vm_id.to_string(), state.clone());
                Ok(Some(state))
            }
            Err(ChvmError::VmNotFound(_)) => {
                self.states.remove(vm_id);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub fn get(&self, vm_id: &str) -> Result<&RuntimeState> {
        self.states
            .get(vm_id)
            .ok_or_else(|| ChvmError::VmNotFound(vm_id.to_string()))
    }

    pub fn get_by_name(&self, name: &str) -> Result<&RuntimeState> {
        self.states
            .values()
            .find(|s| s.name == name)
            .ok_or_else(|| ChvmError::VmNotFound(name.to_string()))
    }

    /// Match a VM by unique ID prefix.
    fn get_by_id_prefix(&self, prefix: &str) -> Result<&RuntimeState> {
        let matches: Vec<&RuntimeState> = self
            .states
            .iter()
            .filter(|(id, _)| id.starts_with(prefix))
            .map(|(_, state)| state)
            .collect();

        match matches.len() {
            0 => Err(ChvmError::VmNotFound(prefix.to_string())),
            1 => Ok(matches[0]),
            _ => {
                let mut ids: Vec<&str> = matches.iter().map(|s| s.id.as_str()).collect();
                ids.sort_unstable();
                Err(ChvmError::VmAmbiguous(prefix.to_string(), ids.join(", ")))
            }
        }
    }

    /// Resolve a VM by ID or name, returning the state.
    ///
    /// Resolution order: exact ID → exact name → unique ID prefix.
    pub fn resolve(&self, id_or_name: &str) -> Result<&RuntimeState> {
        // Would be a prefix of every ID, and so select the only VM.
        if id_or_name.is_empty() {
            return Err(ChvmError::Other("VM ID or name is empty".into()));
        }
        // 1. Exact ID match
        if let Ok(state) = self.get(id_or_name) {
            return Ok(state);
        }
        if let Some(reason) = self.unreadable.get(id_or_name) {
            let path = self.state_path(id_or_name);
            return Err(unreadable_error(&path, id_or_name, reason));
        }
        // 2. Exact name match
        if let Ok(state) = self.get_by_name(id_or_name) {
            return Ok(state);
        }
        // 3. ID prefix match
        self.get_by_id_prefix(id_or_name)
    }

    /// Resolve a VM by ID or name, returning a mutable clone.
    /// This also reloads the state from disk to get the latest version.
    pub fn resolve_clone(&mut self, id_or_name: &str) -> Result<RuntimeState> {
        let vm_id = self.resolve(id_or_name)?.id.clone();
        self.reload_vm(&vm_id)?
            .ok_or_else(|| ChvmError::VmNotFound(id_or_name.to_string()))
    }

    pub fn list(&self) -> Vec<&RuntimeState> {
        self.states.values().collect()
    }

    /// Delete a VM's directory. The VM is gone as soon as the directory has
    /// been renamed, even if deleting the contents is interrupted.
    pub fn delete(&mut self, vm_id: &str) -> Result<()> {
        ensure_valid_id(vm_id)?;
        let _lock = self.state_lock(vm_id)?;
        let trash = self.state_dir.join(format!("{TRASH_PREFIX}{vm_id}"));
        match std::fs::rename(self.vm_dir(vm_id), &trash) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        self.states.remove(vm_id);
        if let Some(publisher) = &self.publisher {
            publisher.forget_vm(vm_id);
        }
        // Including what earlier, interrupted deletions left.
        self.remove_dirs(TRASH_PREFIX);
        self.remove_lock_files(vm_id);
        Ok(())
    }

    /// Delete the lock files of a VM that is gone. IDs are not used again, so
    /// whoever still waits for one of these locks finds no VM afterwards.
    pub(super) fn remove_lock_files(&self, vm_id: &str) {
        for name in [vm_id.to_string(), format!("state-{vm_id}")] {
            let path = self.state_dir.join(".locks").join(name + ".lock");
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    warn!(path = %path.display(), error = %e, "Failed to delete a lock file");
                }
                _ => {}
            }
        }
    }

    /// Delete all directories whose name starts with `prefix`.
    fn remove_dirs(&self, prefix: &str) {
        let Ok(entries) = std::fs::read_dir(&self.state_dir) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with(prefix) {
                continue;
            }
            match std::fs::remove_dir_all(entry.path()) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    warn!(path = %entry.path().display(), error = %e, "Failed to delete leftover files of a VM");
                }
                _ => {}
            }
        }
    }

    /// Fail unless a new VM with this ID and name, and all others, could be
    /// told apart: a name must not also select a VM by its ID.
    pub fn ensure_distinct(&self, vm_id: &str, name: &str) -> Result<()> {
        if self.exists_by_name(name) {
            return Err(ChvmError::VmAlreadyExists(name.to_string()));
        }
        if let Some(id) = self.states.keys().find(|id| id.starts_with(name)) {
            return Err(ChvmError::Other(format!(
                "the name {name} would also select the VM with ID {id}, choose another one"
            )));
        }
        if self.is_id_taken(vm_id) {
            return Err(ChvmError::VmAlreadyExists(vm_id.to_string()));
        }
        Ok(())
    }

    /// Whether an ID is in use or would be selected by the name of a VM.
    pub fn is_id_taken(&self, vm_id: &str) -> bool {
        self.states.contains_key(vm_id)
            || (self.states.values()).any(|s| vm_id.starts_with(&s.name))
    }

    pub fn exists_by_name(&self, name: &str) -> bool {
        self.states.values().any(|s| s.name == name)
    }

    /// Update a VM's status, validating the change against the FSM edge table
    /// and recording it in the transition ring. Rejected edges leave the
    /// persisted state untouched.
    pub fn update_status(&mut self, vm_id: &str, status: VmState) -> Result<()> {
        let _lock = self.state_lock(vm_id)?;
        let mut state = self.load_state(vm_id)?;
        if !fsm::transition_allowed(state.status, status) {
            return Err(ChvmError::Other(format!(
                "invalid VM state transition: {} -> {}",
                state.status, status
            )));
        }
        state.record_transition(status, "update_status");
        self.write(&state)
    }
}

/// An ID names files and directories.
fn ensure_valid_id(vm_id: &str) -> Result<()> {
    let is_valid = !vm_id.is_empty()
        && vm_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if is_valid {
        return Ok(());
    }
    Err(ChvmError::Other(format!("invalid VM ID {vm_id:?}")))
}

fn write_state(vm_dir: &Path, state: &RuntimeState) -> Result<()> {
    let data = serde_json::to_string_pretty(state)?;
    atomic_write(&vm_dir.join("state.json"), data.as_bytes())?;
    Ok(())
}

fn unreadable_error(path: &Path, vm_id: &str, reason: &str) -> ChvmError {
    ChvmError::Other(format!(
        "cannot read the state of VM {vm_id} ({}): {reason}; \
         repair the file or move its directory away",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::state::tests::sample_runtime_state;

    fn state(id: &str) -> RuntimeState {
        let mut state = sample_runtime_state();
        state.id = id.into();
        state.name = id.into();
        state
    }

    #[test]
    fn saving_a_removed_vm_does_not_bring_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(dir.path()).unwrap();
        store.create(&state("vm1")).unwrap();
        let mut other = StateStore::new(dir.path()).unwrap();
        store.delete("vm1").unwrap();

        assert!(matches!(
            other.save(&state("vm1")),
            Err(ChvmError::VmNotFound(_))
        ));
        assert!(other.update_status("vm1", VmState::Stopped).is_err());
        assert!(other.reload_vm("vm1").unwrap().is_none());
        assert!(!dir.path().join("vm1").exists());
        assert!(!dir.path().join(".trash-vm1").exists());
    }

    #[test]
    fn a_removed_vm_leaves_no_lock_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(dir.path()).unwrap();
        store.create(&state("vm1")).unwrap();
        let _op = store.op_lock("vm1").unwrap();
        let mut other = StateStore::new(dir.path()).unwrap();
        store.delete("vm1").unwrap();
        assert!(other.save(&state("vm1")).is_err());

        let locks = std::fs::read_dir(dir.path().join(".locks")).unwrap();
        assert_eq!(locks.count(), 0);
    }

    #[test]
    fn a_busy_vm_is_reported_instead_of_waited_for_forever() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(dir.path()).unwrap();
        let mut vm = state("vm1");
        vm.name = "web".into();
        store.create(&vm).unwrap();

        let held = store.op_lock("vm1").unwrap();
        let lock = || store.op_lock_within("vm1", Duration::from_millis(20));
        let err = lock().err().unwrap().to_string();
        assert!(err.contains("operation on web is in progress"), "{err}");
        drop(held);
        lock().unwrap();
    }

    #[test]
    fn ids_and_names_stay_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(dir.path()).unwrap();
        let mut vm = state("abc123");
        vm.name = "de".into();
        store.create(&vm).unwrap();

        for (id, name) in [
            ("ffffff", "de"),
            ("ffffff", "abc123"),
            ("ffffff", "abc"),
            ("abc123", "web"),
            ("def000", "web"),
        ] {
            assert!(store.ensure_distinct(id, name).is_err(), "{id} {name}");
        }
        store.ensure_distinct("ffffff", "abc1234").unwrap();
        assert!(store.resolve("").is_err());
        assert_eq!(store.resolve("abc").unwrap().id, "abc123");
    }

    #[test]
    fn create_refuses_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(dir.path()).unwrap();
        store.create(&state("vm1")).unwrap();
        assert!(matches!(
            store.create(&state("vm1")),
            Err(ChvmError::VmAlreadyExists(_))
        ));
    }

    #[test]
    fn an_interrupted_creation_is_not_a_vm_and_is_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(dir.path()).unwrap();
        let interrupted = dir.path().join(".new-vm1");
        std::fs::create_dir(&interrupted).unwrap();
        std::fs::write(interrupted.join(".tmpabc"), b"{").unwrap();
        store.reload().unwrap();
        assert!(store.list().is_empty());

        store.create(&state("vm2")).unwrap();
        assert!(!interrupted.exists());
        assert!(!dir.path().join(".new-vm2").exists());
        assert!(dir.path().join("vm2/state.json").exists());
    }

    #[test]
    fn a_state_with_a_foreign_id_is_not_acted_on() {
        let dir = tempfile::tempdir().unwrap();
        let vms = dir.path().join("vms");
        let precious = dir.path().join("precious/file");
        std::fs::create_dir(precious.parent().unwrap()).unwrap();
        std::fs::write(&precious, b"").unwrap();
        let mut store = StateStore::new(&vms).unwrap();
        store.create(&state("vm1")).unwrap();
        store.create(&state("vm2")).unwrap();
        let path = vms.join("vm1/state.json");
        for id in ["../precious", "vm2", ""] {
            let mut edited = state("vm1");
            edited.id = id.into();
            std::fs::write(&path, serde_json::to_vec(&edited).unwrap()).unwrap();
            store.reload().unwrap();
            assert_eq!(store.list().len(), 1, "{id:?}");
            assert!(store.resolve("vm1").is_err());
            assert!(store.reload_vm("vm1").is_err());
        }
        for id in ["../precious", "..", ".", "", "/etc"] {
            assert!(store.delete(id).is_err());
            assert!(store.create(&state(id)).is_err());
        }
        assert!(precious.exists());
    }

    #[test]
    fn no_locks_are_kept_in_the_vm_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(dir.path()).unwrap();
        store.create(&state("vm1")).unwrap();
        store.save(&state("vm1")).unwrap();
        store.reload().unwrap();
        let files: Vec<_> = std::fs::read_dir(dir.path().join("vm1"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(files, ["state.json"]);
    }

    #[test]
    fn an_interrupted_deletion_is_not_a_vm_and_is_finished_later() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(dir.path()).unwrap();
        store.create(&state("vm1")).unwrap();
        store.create(&state("vm2")).unwrap();
        std::fs::rename(dir.path().join("vm1"), dir.path().join(".trash-vm1")).unwrap();

        store.reload().unwrap();
        assert_eq!(store.list().len(), 1);
        store.ensure_all_readable().unwrap();
        store.delete("vm2").unwrap();
        assert!(!dir.path().join(".trash-vm1").exists());
    }

    #[test]
    fn an_unreadable_state_is_reported_and_an_empty_directory_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = StateStore::new(dir.path()).unwrap();
        store.create(&state("vm1")).unwrap();
        std::fs::create_dir(dir.path().join("empty")).unwrap();
        store.reload().unwrap();
        store.ensure_all_readable().unwrap();

        std::fs::write(dir.path().join("vm1/state.json"), b"{ truncated").unwrap();
        store.reload().unwrap();
        assert!(store.list().is_empty());
        assert_eq!(store.unreadable().keys().collect::<Vec<_>>(), ["vm1"]);
        assert!(store.ensure_all_readable().is_err());
        let err = store.resolve("vm1").unwrap_err().to_string();
        assert!(err.contains("cannot read the state of VM vm1"), "{err}");
    }
}
