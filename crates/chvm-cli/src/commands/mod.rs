pub mod attach;
pub mod console;
pub mod console_log;
pub mod create;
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

use crate::cli::VmArgs;
use chvm_lib::oci::{registry_from_image_ref, resolve_credentials};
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
    if args.rootfs.is_none() && manager.image_cache.get(&args.image).is_err() {
        eprintln!("Image {} is not cached, pulling it", args.image);
    }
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

    let registry = registry_from_image_ref(&args.image);
    let credentials = resolve_credentials(&registry);

    Ok(CreateOptions {
        name: args.name.clone(),
        image_ref: if args.rootfs.is_some() {
            None
        } else {
            Some(args.image.clone())
        },
        rootfs_path: args.rootfs.clone(),
        vcpu: args.cpus,
        memory_mb: args.memory,
        storage_backend: args.storage.clone(),
        block_disk_size_bytes: args.disk_size,
        writable_quota_bytes: args.storage_quota,
        network_mode: args.network,
        port_forwards,
        env: args.env.clone(),
        cmd: args.cmd.clone(),
        user: args.user.clone(),
        stdio: StdioOptions {
            stdin: args.interactive,
            tty: args.tty,
        },
        mounts,
        kernel_path: args.kernel.clone(),
        detach,
        remove_after,
        mycelium_peers: args.mycelium_peers.clone(),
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
