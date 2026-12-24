use crate::cli::SetupArgs;
use chvm_lib::paths::Paths;
use chvm_lib::permissions::{self, ACCESS_GROUP};

/// What scripts/build-kernel.sh builds by default.
const BUILT_KERNEL_VERSION: &str = "6.12.123";

pub fn execute(args: &SetupArgs) -> anyhow::Result<()> {
    let paths = Paths::resolve();

    match args.component.as_str() {
        "all" => {
            println!("Setting up CHVM...\n");

            // First, so that the directories are given to it.
            let has_group = create_access_group();
            paths.ensure_dirs()?;
            paths.share_with_group()?;
            println!("Created directories at {}", paths.base.display());
            if let Err(e) = chvm_lib::public::publish_all(&paths) {
                eprintln!("  Warning: could not update what the {ACCESS_GROUP} group sees: {e}");
            }
            if has_group {
                println!("\nAccess group '{ACCESS_GROUP}' ready.");
                println!("Grant read-only access (list/inspect/logs/events/images) with:");
                println!("  sudo usermod -aG {ACCESS_GROUP} <user>");
            } else {
                eprintln!(
                    "  Warning: there is no '{ACCESS_GROUP}' group, so only root can use chvm.\n  \
                     Create it, then run this again."
                );
            }

            // Try to download/extract kernel
            println!("\nKernel setup:");
            let kernel_mgr = chvm_lib::kernel::KernelManager::new(&paths.kernels);
            match kernel_mgr.extract_host_kernel() {
                Ok(path) => println!("  Extracted host kernel to {path}"),
                Err(e) => println!("  Could not extract host kernel: {e}"),
            }

            // Set default kernel if available
            let default = paths.kernels.join("vmlinux");
            if !default.exists() {
                if let Ok(kernels) = kernel_mgr.list_kernels() {
                    if let Some(k) = kernels.first() {
                        match kernel_mgr.set_default(&k.name) {
                            Ok(()) => println!("  Set default kernel: {}", k.name),
                            Err(e) => eprintln!("  Warning: Failed to set default kernel: {e}"),
                        }
                    }
                }
            }

            println!("\nSetup complete! Run 'sudo chvm doctor' to verify.");
            println!("\nFor best performance, build a custom kernel:");
            println!("  bash scripts/build-kernel.sh");
            println!("  chvm kernel set-default vmlinux-chvm-{BUILT_KERNEL_VERSION}");
        }
        "kernel" => {
            paths.ensure_dirs()?;
            let kernel_mgr = chvm_lib::kernel::KernelManager::new(&paths.kernels);
            match kernel_mgr.extract_host_kernel() {
                Ok(path) => println!("Extracted host kernel to {path}"),
                Err(e) => println!("Could not extract host kernel: {e}"),
            }
        }
        "network" => {
            println!("Network setup is automatic on first VM start.");
        }
        other => {
            anyhow::bail!("unknown component: {other}. Use 'all', 'kernel', or 'network'.");
        }
    }

    Ok(())
}

/// Create the group that may read what chvm publishes, unless it exists.
fn create_access_group() -> bool {
    // The second is that of busybox.
    for (tool, args) in [("groupadd", ["--system"]), ("addgroup", ["-S"])] {
        if permissions::access_group().is_some() {
            break;
        }
        let result = std::process::Command::new(tool)
            .args(args)
            .arg(ACCESS_GROUP)
            .output();
        match result {
            Ok(output) if !output.status.success() => eprintln!(
                "  Warning: {tool} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                eprintln!("  Warning: cannot run {tool}: {e}");
            }
            _ => {}
        }
    }
    permissions::access_group().is_some()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_suggested_kernel_is_the_one_the_script_builds() {
        let script = include_str!("../../../../scripts/build-kernel.sh");
        let line = format!("DEFAULT_KERNEL_VERSION={}", super::BUILT_KERNEL_VERSION);
        assert!(script.lines().any(|l| l == line));
    }
}
