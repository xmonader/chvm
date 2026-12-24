//! Privilege model for chvm.
//!
//! Everything needs root, except that members of the `chvm` group, created by
//! `chvm setup`, may run `list`, `inspect`, `logs`, `images` and `events`.
//! They read what root publishes for them, see [`crate::public`]. It is the
//! permissions of those files that count, not a check in chvm.

use std::fs::{File, Permissions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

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

/// Whether the user is in the group, and whether this process is. The latter
/// was decided at login.
fn membership(group: &Group) -> (bool, bool) {
    let in_process = nix::unistd::getegid() == group.gid
        || nix::unistd::getgroups().is_ok_and(|groups| groups.contains(&group.gid));
    let user = nix::unistd::User::from_uid(nix::unistd::geteuid());
    let in_database = user
        .ok()
        .flatten()
        .is_some_and(|user| user.gid == group.gid || group.mem.contains(&user.name));
    (in_database || in_process, in_process)
}

/// Why this user cannot read what chvm publishes in `data_dir`, and what to do.
pub fn read_denied(data_dir: &Path) -> String {
    let advice = match Group::from_name(ACCESS_GROUP).ok().flatten() {
        None => format!(
            "The group does not exist yet. Set it up with: sudo chvm setup\n\
             Then add yourself with: sudo usermod -aG {ACCESS_GROUP} $USER (and log in again)"
        ),
        Some(group) => match membership(&group) {
            (false, _) => format!(
                "Add yourself with: sudo usermod -aG {ACCESS_GROUP} $USER (then log in again)"
            ),
            (true, false) => format!(
                "You are a member, but were not when you logged in: log in again, or run: newgrp {ACCESS_GROUP}"
            ),
            (true, true) => format!(
                "You are a member, but {} is closed to the group. Open it with: sudo chvm setup",
                data_dir.display()
            ),
        },
    };
    format!(
        "permission denied: read-only chvm access requires root or membership in the '{ACCESS_GROUP}' group\n{advice}"
    )
}

/// Gate for everything that is not open to the group.
pub fn check_root() -> Result<(), String> {
    if is_root() {
        return Ok(());
    }
    Err("permission denied: this chvm command requires root\n\
         Re-run via doas/sudo, e.g.: sudo chvm <command>"
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_check_matches_euid() {
        assert_eq!(is_root(), nix::unistd::geteuid().is_root());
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
    fn errors_say_what_to_do() {
        if !is_root() {
            assert!(check_root().unwrap_err().contains("doas/sudo"));
        }
        let err = read_denied(Path::new("/data"));
        assert!(err.contains("'chvm' group"), "{err}");
        assert!(["usermod", "newgrp", "chvm setup"]
            .iter()
            .any(|s| err.contains(s)));
    }
}
