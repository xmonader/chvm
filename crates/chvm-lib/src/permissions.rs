//! Privilege model for chvm.
//!
//! chvm manipulates `/dev/kvm`, TAP devices, and iptables, so mutating
//! operations require root (euid 0). Read-only operations (`list`,
//! `inspect`, `logs`, `stats`, `images`, `events`) are also open to members
//! of the `chvm` group, created by `chvm setup`. The `console` is not one of
//! them: it takes input.

use std::fs::{File, Permissions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use nix::errno::Errno;
use nix::unistd::{fchown, Gid, Group, Uid};

/// Group granted read-only access to chvm state.
pub const ACCESS_GROUP: &str = "chvm";

pub fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

/// The user who called chvm through sudo or doas.
pub fn invoker_uid() -> Option<u32> {
    let name = std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("DOAS_USER"))
        .ok()?;
    let user = nix::unistd::User::from_name(&name).ok()??;
    Some(user.uid.as_raw())
}

/// The primary group of a user if nobody else is in it, as most distributions
/// set it up. Files such a group can write to are usual with umask 002.
pub(crate) fn private_group(uid: u32) -> Option<u32> {
    let user = nix::unistd::User::from_uid(uid.into()).ok()??;
    let group = Group::from_gid(user.gid).ok()??;
    let is_private = group.name == user.name && group.mem.iter().all(|name| *name == user.name);
    is_private.then_some(group.gid.as_raw())
}

/// The group whose members may read what chvm publishes; `None` if it does not
/// exist or this process could not give files to it.
pub fn access_group() -> Option<Gid> {
    let group = Group::from_name(ACCESS_GROUP).ok().flatten()?;
    is_root().then_some(group.gid)
}

/// Give an open file or directory to root with `mode`, and let `group` read it.
/// Nobody else gets access, and nothing is done if that is so already.
pub fn set_access(file: &File, mode: u32, group: Option<Gid>) -> std::io::Result<()> {
    let meta = file.metadata()?;
    let owner = Some(Uid::from_raw(0)).filter(|_| is_root());
    let has = |uid: Option<Uid>, gid: Option<Gid>| {
        uid.is_none_or(|uid| uid.as_raw() == meta.uid())
            && gid.is_none_or(|gid| gid.as_raw() == meta.gid())
    };
    let mut mode = mode;
    if group.is_some() {
        mode |= (mode & 0o500) >> 3;
    }
    if !has(owner, group) {
        // Not even for a moment may the new group have the old rights.
        file.set_permissions(Permissions::from_mode(mode & 0o700))?;
        match fchown(file.as_raw_fd(), owner, group) {
            // A user namespace need not have the group.
            Err(Errno::EINVAL) if group.is_some() => {
                tracing::warn!("The {ACCESS_GROUP} group does not exist here, giving it no access");
                return set_access(file, mode & 0o700, None);
            }
            result => result?,
        }
    } else if meta.mode() & 0o7777 == mode {
        return Ok(());
    }
    file.set_permissions(Permissions::from_mode(mode))
}

/// Whether the effective user belongs to the `chvm` access group, either via
/// a supplementary group or the primary group.
pub fn in_access_group() -> bool {
    let group = match nix::unistd::Group::from_name(ACCESS_GROUP) {
        Ok(Some(group)) => group,
        _ => return false,
    };

    if nix::unistd::getegid() == group.gid {
        return true;
    }

    nix::unistd::getgroups()
        .map(|groups| groups.contains(&group.gid))
        .unwrap_or(false)
}

/// Gate for read-only operations: root or `chvm` group member.
pub fn check_read_access() -> Result<(), String> {
    if is_root() || in_access_group() {
        return Ok(());
    }
    Err(format!(
        "permission denied: read-only chvm access requires root or membership in the '{ACCESS_GROUP}' group\n\
         Add yourself with: sudo usermod -aG {ACCESS_GROUP} $USER (then log in again)"
    ))
}

/// Gate for mutating operations (run/create/stop/rm/setup/exec/attach/...).
pub fn check_mutation_access() -> Result<(), String> {
    if is_root() {
        return Ok(());
    }
    Err(
        "permission denied: chvm mutating operations require root (they manage /dev/kvm, TAP devices, and iptables)\n\
         Re-run via doas/sudo, e.g.: sudo chvm <command>"
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_check_matches_euid() {
        assert_eq!(is_root(), nix::unistd::geteuid().is_root());
    }

    #[test]
    fn group_lookup_does_not_panic_for_missing_group() {
        // The chvm group may not exist on every machine; the check must
        // simply report no access rather than fail.
        let _ = in_access_group();
    }

    #[test]
    fn access_is_what_was_asked_for_whatever_it_was() {
        let file = tempfile::tempfile().unwrap();
        let mode = || file.metadata().unwrap().mode() & 0o7777;
        let own = nix::unistd::getegid();
        for before in [0o666, 0o4755, 0o000] {
            file.set_permissions(Permissions::from_mode(before))
                .unwrap();
            set_access(&file, 0o600, None).unwrap();
            assert_eq!(mode(), 0o600);
            set_access(&file, 0o600, Some(own)).unwrap();
            assert_eq!(mode(), 0o640);
            set_access(&file, 0o700, Some(own)).unwrap();
            assert_eq!(mode(), 0o750);
        }
    }

    #[test]
    fn mutation_error_mentions_privilege_escalation() {
        if is_root() {
            eprintln!("running as root — cannot test the unprivileged error path");
            return;
        }
        let err = check_mutation_access().unwrap_err();
        assert!(err.contains("doas/sudo"));
    }

    #[test]
    fn read_error_mentions_the_access_group() {
        if is_root() || in_access_group() {
            eprintln!("already privileged — cannot test the denied path");
            return;
        }
        let err = check_read_access().unwrap_err();
        assert!(err.contains(ACCESS_GROUP));
    }
}
