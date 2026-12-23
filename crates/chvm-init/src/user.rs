//! Run the workload as the user the image asks for.

use std::os::fd::RawFd;
use std::os::unix::process::CommandExt;
use std::process::Command;

#[derive(Debug, PartialEq, Eq)]
pub struct User {
    uid: u32,
    gid: u32,
    /// Supplementary groups, always including `gid`.
    groups: Vec<u32>,
    pub home: String,
}

/// Resolve `chvm.user` against the guest's /etc/passwd and /etc/group.
pub fn resolve(spec: &str) -> Result<User, String> {
    // Images without these files can still use numeric IDs
    let read = |path| {
        std::fs::read(path)
            .map(|data| String::from_utf8_lossy(&data).into_owned())
            .unwrap_or_default()
    };
    resolve_in(spec, &read("/etc/passwd"), &read("/etc/group"))
}

/// The rules are docker's: `user[:group]`, each a name or a number. A user ID
/// need not exist, and then has group 0. The supplementary groups are those
/// that list the user, unless a group is given.
fn resolve_in(spec: &str, passwd: &str, group: &str) -> Result<User, String> {
    let (user, group_spec) = spec.split_once(':').unwrap_or((spec, ""));
    let user = if user.is_empty() { "0" } else { user };

    // name:password:uid:gid:comment:home:shell
    let entry = passwd.lines().find_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        let (name, uid, gid) = (*f.first()?, parse_id(f.get(2)?)?, parse_id(f.get(3)?)?);
        (name == user || Some(uid) == parse_id(user)).then(|| (name, uid, gid, f.get(5).copied()))
    });
    let (name, uid, mut gid, home) = match entry {
        Some(entry) => entry,
        None => {
            let uid = parse_id(user).ok_or_else(|| format!("user {user:?} not found"))?;
            ("", uid, 0, None)
        }
    };

    // name:password:gid:member,member
    let all_groups = group.lines().filter_map(|line| {
        let f: Vec<&str> = line.split(':').collect();
        let members = f.get(3).copied().unwrap_or_default();
        Some((*f.first()?, parse_id(f.get(2)?)?, members))
    });
    let mut groups = Vec::new();
    if group_spec.is_empty() {
        groups.extend(
            all_groups
                .filter(|(_, _, members)| !name.is_empty() && members.split(',').any(|m| m == name))
                .map(|(_, id, _)| id),
        );
    } else {
        gid = all_groups
            .map(|(name, id, _)| (name, id))
            .find(|(name, _)| *name == group_spec)
            .map(|(_, id)| id)
            .or_else(|| parse_id(group_spec))
            .ok_or_else(|| format!("group {group_spec:?} not found"))?;
    }
    groups.push(gid);
    groups.sort_unstable();
    groups.dedup();

    Ok(User {
        uid,
        gid,
        groups,
        home: home.filter(|h| !h.is_empty()).unwrap_or("/").to_string(),
    })
}

/// Parse a user or group ID. The highest value is refused: to the kernel it
/// means "leave unchanged", which here would be root.
fn parse_id(s: &str) -> Option<u32> {
    s.parse().ok().filter(|id| *id != u32::MAX)
}

impl User {
    /// Make the command run as this user. If that fails, so does the spawn.
    pub fn apply(&self, cmd: &mut Command) {
        let (uid, gid, groups) = (self.uid, self.gid, self.groups.clone());
        let check = |result: libc::c_long| match result {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        };
        // SAFETY: only system calls between fork and exec. They are made
        // directly because the libc wrappers coordinate with other threads,
        // which do not exist in the forked child.
        unsafe {
            cmd.pre_exec(move || {
                check(libc::syscall(
                    libc::SYS_setgroups,
                    groups.len(),
                    groups.as_ptr(),
                ))?;
                check(libc::syscall(libc::SYS_setresgid, gid, gid, gid))?;
                check(libc::syscall(libc::SYS_setresuid, uid, uid, uid))
            });
        }
    }

    /// Give the user the console that serves as stdio. Images commonly log by
    /// opening /dev/stdout, which checks the permissions of the console.
    pub fn own_stdio(&self) {
        for fd in 0..=2 as RawFd {
            // -1: leave the group unchanged
            if unsafe { libc::fchown(fd, self.uid, u32::MAX) } != 0 {
                let e = std::io::Error::last_os_error();
                eprintln!("[init] Warning: cannot hand over stdio: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\n\
        garbage\n\
        postgres:x:70:71::/var/lib/postgresql:/bin/sh\n\
        nohome:x:80:80:::\n";
    const GROUP: &str = "root:x:0:\n\
        postgres:x:71:\n\
        ssl:x:101:other,postgres\n\
        almost:x:102:postgres2\n";

    fn user(uid: u32, gid: u32, groups: &[u32], home: &str) -> Result<User, String> {
        Ok(User {
            uid,
            gid,
            groups: groups.to_vec(),
            home: home.into(),
        })
    }

    #[test]
    fn resolves_like_docker() {
        let resolve = |spec| resolve_in(spec, PASSWD, GROUP);
        let pg = "/var/lib/postgresql";
        assert_eq!(resolve("postgres"), user(70, 71, &[71, 101], pg));
        assert_eq!(resolve("70"), user(70, 71, &[71, 101], pg));
        assert_eq!(resolve("postgres:ssl"), user(70, 101, &[101], pg));
        assert_eq!(resolve("postgres:5"), user(70, 5, &[5], pg));
        assert_eq!(resolve("1000"), user(1000, 0, &[0], "/"));
        assert_eq!(resolve("1000:1000"), user(1000, 1000, &[1000], "/"));
        assert_eq!(resolve("nohome"), user(80, 80, &[80], "/"));
        assert_eq!(resolve(":ssl"), user(0, 101, &[101], "/root"));
        assert_eq!(resolve("root"), user(0, 0, &[0], "/root"));
    }

    #[test]
    fn unknown_or_dangerous_users_are_refused() {
        for spec in [
            "nobody",
            "postgres:nogroup",
            "-1",
            "4294967295",
            "1:4294967295",
        ] {
            assert!(resolve_in(spec, PASSWD, GROUP).is_err(), "{spec}");
        }
    }

    #[test]
    fn failure_to_switch_user_prevents_the_command_from_running() {
        if unsafe { libc::geteuid() } == 0 {
            return; // would succeed
        }
        crate::process::tests::start_reaper();
        let mut cmd = Command::new("/bin/true");
        resolve_in("1:1", "", "").unwrap().apply(&mut cmd);
        let result = crate::process::spawn(&mut cmd, crate::process::Kind::Normal);
        assert_eq!(
            result.err().unwrap().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
}
