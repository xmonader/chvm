pub mod attach;
pub mod console;
pub mod console_log;
pub mod create;
pub mod disk;
pub mod doctor;
pub mod events;
pub mod exec;
pub mod images;
pub mod inspect;
pub mod kernel;
pub mod list;
pub mod login;
pub mod logout;
pub mod logs;
pub mod member;
pub mod prune;
pub mod pull;
pub mod rm;
pub mod run;
pub mod setup;
pub mod start;
pub mod stats;
pub mod stop;
pub mod version;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::cli::VmArgs;
use chvm_lib::error::ChvmError;
use chvm_lib::oci::{registry_from_image_ref, resolve_credentials};
use chvm_lib::vm::lan::LanOptions;
use chvm_lib::vm::manager::CreateOptions;
use chvm_lib::vm::state::{MountConfig, PortForward, StdioOptions};
use chvm_lib::vm::VmManager;

/// Truncate a string to max length, adding "..." if truncated.
/// Uses char boundaries to avoid splitting multi-byte UTF-8 characters.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max <= 3 {
        return ".".repeat(max);
    }
    // Find the byte index of the (max - 3)th character
    let keep = max - 3;
    let end = s
        .char_indices()
        .nth(keep)
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    format!("{}...", &s[..end])
}

/// Reports on a command with several VMs, which goes on after a failure.
#[derive(Default)]
pub struct Outcomes {
    failed: bool,
}

impl Outcomes {
    /// Print `vm` if all went well with it, or else why not.
    pub fn add(&mut self, vm: &str, result: Result<(), ChvmError>) {
        match result {
            Ok(()) => println!("{vm}"),
            Err(e) => {
                eprintln!("Error: {vm}: {e}");
                self.failed = true;
            }
        }
    }

    /// Exits with 1 if anything failed, which has been reported already.
    pub fn finish(self) -> anyhow::Result<()> {
        if self.failed {
            std::process::exit(1);
        }
        Ok(())
    }
}

/// Fail if stdin is not a terminal, which `what` needs.
pub fn require_terminal(what: &str) -> anyhow::Result<()> {
    if chvm_lib::terminal::on_stdin() {
        return Ok(());
    }
    anyhow::bail!(
        "{what} needs a terminal, but stdin is not one; use -i without -t for piped input"
    )
}

/// Announce a download before `run` or `create`, which else seem to hang.
pub fn announce_pull(manager: &VmManager, args: &VmArgs) {
    if args.rootfs.is_none() && manager.image_cache.get(args.image()).is_err() {
        eprintln!("Image {} is not cached, pulling it", args.image());
    }
}

/// The variables of `--env-file` and `-e` options as `NAME=VALUE`, those of the
/// files first, so that `-e` wins. Like docker, take the value of a mere `NAME`
/// from our own environment, and leave it out if it has none.
pub fn resolve_env(files: &[PathBuf], vars: &[String]) -> anyhow::Result<Vec<String>> {
    let lookup = |name: &str| std::env::var_os(name);
    let mut resolved = Vec::new();
    for file in files {
        let content = std::fs::read(file)
            .with_context(|| format!("cannot read the env file {}", file.display()))?;
        let vars = parse_env_file(file, &content)?;
        let vars = resolve_env_from(&vars, lookup);
        resolved.extend(vars.with_context(|| file.display().to_string())?);
    }
    resolved.extend(resolve_env_from(vars, lookup)?);
    Ok(resolved)
}

/// The lines of an env file that name a variable, as `-e` would take them.
/// Nothing is quoted or expanded. Errors must not show what is in the file,
/// which may be secret.
fn parse_env_file(path: &Path, content: &[u8]) -> anyhow::Result<Vec<String>> {
    let content = content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(content);
    let mut vars = Vec::new();
    for (index, line) in content.split(|&byte| byte == b'\n').enumerate() {
        let error = |problem| anyhow::anyhow!("{}:{}: {problem}", path.display(), index + 1);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let line = std::str::from_utf8(line).map_err(|_| error("not valid UTF-8"))?;
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // It would separate variables on their way into the guest.
        if line.contains('\0') {
            return Err(error("contains a NUL byte"));
        }
        let name = line.split_once('=').map_or(line, |(name, _)| name);
        if name.is_empty() {
            return Err(error("the variable has no name"));
        }
        if name.contains(char::is_whitespace) {
            return Err(error("the name of the variable contains whitespace"));
        }
        vars.push(line.to_string());
    }
    Ok(vars)
}

fn resolve_env_from(
    vars: &[String],
    lookup: impl Fn(&str) -> Option<OsString>,
) -> anyhow::Result<Vec<String>> {
    let mut resolved = Vec::new();
    for var in vars {
        let name = var.split_once('=').map_or(var.as_str(), |(name, _)| name);
        if name.is_empty() {
            anyhow::bail!("invalid environment variable {var:?}: it has no name");
        }
        if name.len() < var.len() {
            resolved.push(var.clone());
        } else if let Some(value) = lookup(name) {
            let value = value.into_string().map_err(|_| {
                anyhow::anyhow!("the value of the environment variable {name} is not valid UTF-8")
            })?;
            resolved.push(format!("{name}={value}"));
        }
    }
    Ok(resolved)
}

/// Build CreateOptions from the arguments of `run` or `create`.
pub fn build_create_options(
    args: &VmArgs,
    detach: bool,
    remove_after: bool,
) -> anyhow::Result<CreateOptions> {
    let port_forwards: Vec<PortForward> = args
        .publish
        .iter()
        .map(|p| p.parse())
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e: String| anyhow::anyhow!(e))?;

    let mounts: Vec<MountConfig> = args
        .volume
        .iter()
        .map(|v| v.parse())
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e: String| anyhow::anyhow!(e))?;

    let disks = args
        .disk
        .iter()
        .map(|d| d.parse())
        .collect::<std::result::Result<Vec<_>, String>>()
        .map_err(ChvmError::Usage)?;

    let registry = registry_from_image_ref(args.image());
    let credentials = resolve_credentials(&registry);

    Ok(CreateOptions {
        name: args.name.clone(),
        image_ref: if args.rootfs.is_some() {
            None
        } else {
            Some(args.image().to_string())
        },
        rootfs_path: args.rootfs.clone(),
        vcpu: args.cpus,
        memory_mb: args.memory,
        storage_backend: args.storage.clone(),
        block_disk_size_bytes: args.disk_size,
        writable_quota_bytes: args.storage_quota,
        network_mode: args.network,
        port_forwards,
        env: resolve_env(&args.env_file, &args.env)?,
        cmd: args.cmd().to_vec(),
        user: args.user.clone(),
        working_dir: args.workdir.clone(),
        stdio: StdioOptions {
            stdin: args.interactive,
            tty: args.tty,
        },
        mounts,
        disks,
        kernel_path: args.kernel.clone(),
        detach,
        remove_after,
        mycelium_peers: args.mycelium_peers.clone(),
        lan: LanOptions {
            bridge: args.bridge.clone(),
            address: args.ip.clone(),
            gateway: args.gateway.clone(),
        },
        mycelium_expose: args.mycelium_expose.clone(),
        credentials: Some(credentials),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Commands};
    use clap::Parser;

    fn create_args(args: &[&str]) -> VmArgs {
        let line = ["chvm", "create"].iter().chain(args);
        match Cli::try_parse_from(line).map(|cli| cli.command) {
            Ok(Commands::Create(args)) => args.vm,
            Ok(_) => unreachable!(),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn variables_without_a_value_come_from_our_environment() {
        let resolve = |vars: &[&str]| {
            let vars: Vec<String> = vars.iter().map(ToString::to_string).collect();
            resolve_env_from(&vars, |name| match name {
                "SET" => Some("a=b c".into()),
                "EMPTY" => Some("".into()),
                "BINARY" => Some(std::os::unix::ffi::OsStringExt::from_vec(vec![0xff])),
                _ => None,
            })
        };
        assert_eq!(
            resolve(&["SET", "UNSET", "EMPTY", "X=", "SET=own=1"]).unwrap(),
            ["SET=a=b c", "EMPTY=", "X=", "SET=own=1"]
        );
        for bad in ["", "=", "=x"] {
            assert!(resolve(&[bad]).unwrap_err().to_string().contains("no name"));
        }
        assert!(resolve(&["BINARY"]).is_err());
    }

    #[test]
    fn env_files_are_taken_literally() {
        let content = b"\xef\xbb\xbf# comment\r\n\n  \t\n  # indented\nA=1\r\n  B=\"two words\" # kept  \nC=$A='x'\nD=\nBARE";
        assert_eq!(
            parse_env_file(Path::new("f"), content).unwrap(),
            ["A=1", "B=\"two words\" # kept  ", "C=$A='x'", "D=", "BARE"]
        );
    }

    #[test]
    fn errors_in_env_files_name_the_line_but_not_what_is_on_it() {
        for (line, problem) in [
            (&b"=hunter2"[..], "no name"),
            (b"export KEY=hunter2", "whitespace"),
            (b"KEY = hunter2", "whitespace"),
            (b"hunter2 and more", "whitespace"),
            (b"KEY=hunter2\0", "NUL"),
            (b"KEY=hunter2\xff", "UTF-8"),
        ] {
            let content = [b"OK=1\n", line].concat();
            let error = parse_env_file(Path::new("my.env"), &content).unwrap_err();
            let error = format!("{error:#}");
            assert!(error.starts_with("my.env:2: "), "{error}");
            assert!(error.contains(problem), "{error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn options_win_over_env_files_whatever_their_order() {
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (dir.path().join("one"), dir.path().join("two"));
        std::fs::write(&one, "A=one\nB=one\n").unwrap();
        std::fs::write(&two, "B=two\n").unwrap();
        let args = create_args(&[
            "-e",
            "A=option",
            "--env-file",
            one.to_str().unwrap(),
            "--env-file",
            two.to_str().unwrap(),
            "alpine",
        ]);
        let env = resolve_env(&args.env_file, &args.env).unwrap();
        // The last one of a name counts.
        assert_eq!(env, ["A=one", "B=one", "B=two", "A=option"]);

        let error = resolve_env(&[dir.path().join("none")], &[]).unwrap_err();
        assert!(format!("{error:#}").contains("cannot read the env file"));
    }

    #[test]
    fn build_create_options_leaves_storage_unset_when_not_overridden() {
        let args = create_args(&["ubuntu:24.04"]);
        let opts = build_create_options(&args, false, false).unwrap();
        assert_eq!(opts.storage_backend, None);
        assert_eq!((opts.vcpu, opts.memory_mb), (None, None));
        assert!(opts.network_mode.is_none());
        assert_eq!(opts.block_disk_size_bytes, None);
        assert_eq!(opts.writable_quota_bytes, None);
    }

    #[test]
    fn build_create_options_preserves_storage_override() {
        let args = create_args(&["--storage", "block", "ubuntu:24.04"]);
        let opts = build_create_options(&args, false, false).unwrap();
        assert_eq!(opts.storage_backend.as_deref(), Some("block"));
    }

    #[test]
    fn build_create_options_parses_size_flags() {
        let args = create_args(&[
            "--storage",
            "virtiofs",
            "--disk-size",
            "2G",
            "--storage-quota",
            "1536M",
            "ubuntu:24.04",
        ]);
        let opts = build_create_options(&args, false, false).unwrap();
        assert_eq!(opts.block_disk_size_bytes, Some(2 * 1024 * 1024 * 1024));
        assert_eq!(opts.writable_quota_bytes, Some(1536 * 1024 * 1024));
    }
}
