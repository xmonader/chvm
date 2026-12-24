use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Standard PATH directories for binary lookup.
pub const STANDARD_PATH: &[&str] = &[
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

/// Standard PATH string for environment setup.
pub const PATH_ENV: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Default DNS servers.
pub const DNS_SERVERS: &[&str] = &["8.8.8.8", "8.8.4.4", "1.1.1.1"];

/// Kernel modules needed for vsock and virtiofs (in dependency order).
/// NOTE: Keep in sync with KERNEL_MODULES in chvm-lib/src/storage/image.rs
/// (the host side uses full relative paths for injection from the host kernel tree).
pub const GUEST_KERNEL_MODULES: &[&str] = &[
    "vsock.ko",
    "vmw_vsock_virtio_transport_common.ko",
    "vmw_vsock_virtio_transport.ko",
    "virtiofs.ko",
];

/// Whether the kernel has the driver that `module_file` is for, loaded or built
/// in. The vsock modules serve one driver together.
pub fn has_module_driver(module_file: &str) -> bool {
    let driver = match module_file {
        "virtiofs.ko" => "virtiofs",
        _ => "vmw_vsock_virtio_transport",
    };
    Path::new("/sys/bus/virtio/drivers").join(driver).exists()
}

/// Find a binary by name, searching the given directories.
/// Returns the full path if found.
pub fn find_binary(name: &str, extra_dirs: &[&str]) -> Option<String> {
    // Check extra dirs first (specific paths)
    for dir in extra_dirs {
        let path = if dir.contains('/') && !dir.ends_with('/') {
            // It's already a full path
            dir.to_string()
        } else {
            format!("{dir}/{name}")
        };
        if std::path::Path::new(&path).exists() {
            return Some(path);
        }
    }

    // Then check standard PATH directories
    for dir in STANDARD_PATH {
        let full = format!("{dir}/{name}");
        if std::path::Path::new(&full).exists() {
            return Some(full);
        }
    }
    None
}

/// Environment for a process started on the user's behalf: defaults for PATH,
/// HOME and TERM, overridden by `KEY=VALUE` entries of which the last wins.
pub fn build_env(home: &str, user_env: &[String]) -> BTreeMap<String, String> {
    let mut env = BTreeMap::from([
        ("PATH".to_string(), PATH_ENV.to_string()),
        ("HOME".to_string(), home.to_string()),
        ("TERM".to_string(), "xterm".to_string()),
    ]);
    env.extend(
        user_env
            .iter()
            .filter_map(|entry| entry.split_once('='))
            // The OS cannot represent an empty name
            .filter(|(key, _)| !key.is_empty())
            .map(|(key, value)| (key.to_string(), value.to_string())),
    );
    env
}

/// Prepare a command the way a shell would run it: `argv[0]` is looked up in
/// the PATH the command itself will have, unless it contains a slash.
pub fn user_command(
    argv: &[String],
    env: &BTreeMap<String, String>,
    working_dir: &str,
) -> std::io::Result<Command> {
    let (name, args) = argv
        .split_first()
        .ok_or_else(|| std::io::Error::other("no command specified"))?;
    // Otherwise reported by exec as if the command did not exist
    if !working_dir.is_empty() && !Path::new(working_dir).is_dir() {
        return Err(std::io::Error::other(format!(
            "working directory {working_dir} does not exist"
        )));
    }
    let program = if name.contains('/') {
        PathBuf::from(name)
    } else {
        search_path(
            name,
            env.get("PATH").map_or("", String::as_str),
            working_dir,
        )
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{name:?}: command not found in PATH"),
            )
        })?
    };

    let mut cmd = Command::new(program);
    cmd.arg0(name).args(args).envs(env);
    if !working_dir.is_empty() {
        cmd.current_dir(working_dir);
    }
    Ok(cmd)
}

/// Find an executable file. As usual, relative and empty PATH entries are
/// relative to the directory the command runs in.
fn search_path(name: &str, path: &str, working_dir: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    path.split(':')
        .map(|dir| Path::new("/").join(working_dir).join(dir).join(name))
        .find(|file| {
            std::fs::metadata(file)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Exit code for a command that could not be started, by shell convention:
/// 127 if it does not exist, 126 if it cannot be executed.
pub fn spawn_failure_code(e: &std::io::Error) -> i32 {
    match e.kind() {
        std::io::ErrorKind::NotFound => 127,
        _ => 126,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn user_environment_overrides_defaults() {
        let env = build_env("/root", &[]);
        assert_eq!(env["PATH"], PATH_ENV);
        assert_eq!(env["HOME"], "/root");
        assert_eq!(env["TERM"], "xterm");

        let user = strings(&["PATH=/a", "PATH=/b", "HOME=/h", "X=a=b", "junk", "=x"]);
        let env = build_env("/root", &user);
        assert_eq!(env["PATH"], "/b");
        assert_eq!(env["HOME"], "/h");
        assert_eq!(env["X"], "a=b");
        assert_eq!(env.len(), 4);
    }

    #[test]
    fn command_is_looked_up_in_its_own_path() {
        let program = |argv: &[&str], path: &str, dir: &str| {
            let env = build_env("/", &[format!("PATH={path}")]);
            user_command(&strings(argv), &env, dir).map(|c| PathBuf::from(c.get_program()))
        };
        let not_found =
            |r: std::io::Result<PathBuf>| r.unwrap_err().kind() == std::io::ErrorKind::NotFound;
        assert_eq!(
            program(&["sh"], "/nonexistent:/bin", "/").unwrap(),
            Path::new("/bin/sh")
        );
        assert_eq!(
            program(&["sh"], "bin", "/usr").unwrap(),
            Path::new("/usr/bin/sh")
        );
        assert!(not_found(program(&["sh"], "/nonexistent", "/")));
        // A directory and a file that is not executable
        assert!(not_found(program(&["bin"], "/usr", "/")));
        assert!(not_found(program(&["passwd"], "/etc", "/")));
        assert!(not_found(program(&[""], "/bin", "/")));
        assert_eq!(
            program(&["./run"], "/bin", "/").unwrap(),
            Path::new("./run")
        );
        assert!(!not_found(program(&["sh"], "/bin", "/nonexistent")));
    }
}
