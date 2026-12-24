//! Non-blocking access to the locks that lifecycle operations hold, so garbage
//! collection can leave VMs alone that are being started, stopped or removed.

use std::fs::File;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};

/// Holds a VM's operation lock until dropped.
pub struct VmOpLock {
    _flock: Flock<File>,
}

/// Try to take the lock `StateStore::op_lock` takes for start/stop/remove.
///
/// Returns `None` if a lifecycle operation on the VM is in progress. While the
/// guard is held no such operation can begin, but state loaded *before* taking
/// it may be stale: reload afterwards.
pub fn try_vm_op_lock(vms_dir: &Path, vm_id: &str) -> std::io::Result<Option<VmOpLock>> {
    // Must stay the same file as StateStore::op_lock + FileLock::exclusive.
    let locks_dir = vms_dir.join(".locks");
    std::fs::create_dir_all(&locks_dir)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .truncate(false)
        .open(locks_dir.join(vm_id).with_extension("lock"))?;
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(flock) => Ok(Some(VmOpLock { _flock: flock })),
        Err((_, Errno::EWOULDBLOCK)) => Ok(None),
        Err((_, e)) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::manager::StateStore;

    #[test]
    fn excludes_and_is_excluded_by_the_lifecycle_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path()).unwrap();

        let op = store.op_lock("0123456789ab").unwrap();
        assert!(try_vm_op_lock(dir.path(), "0123456789ab")
            .unwrap()
            .is_none());
        assert!(try_vm_op_lock(dir.path(), "other").unwrap().is_some());

        drop(op);
        assert!(try_vm_op_lock(dir.path(), "0123456789ab")
            .unwrap()
            .is_some());
    }
}
