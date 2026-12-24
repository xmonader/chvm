//! The commands of a user in the `chvm` group, who sees what root publishes.

use crate::cli::{Commands, InspectArgs, ListArgs, LogsArgs};
use crate::commands::console_log::ConsoleLog;
use crate::commands::{events, images, list, logs};
use chvm_lib::paths::Paths;
use chvm_lib::public::Published;
use chvm_lib::vm::state::VmState;

pub fn execute(command: &Commands) -> anyhow::Result<()> {
    let published = Published::open(&Paths::resolve())?;
    match command {
        Commands::List(args) => list_vms(&published, args),
        Commands::Images(_) => {
            images::print(&published.images()?);
            Ok(())
        }
        Commands::Inspect(args) => inspect(&published, args),
        Commands::Events(args) => {
            let vm = published.vm(&args.container)?;
            events::print(&args.container, &vm.transitions);
            let recorded = vm.transitions.last().map(|event| event.to);
            if recorded == Some(VmState::Running) && vm.status != VmState::Running {
                eprintln!(
                    "The VM has {} since. The next chvm command of root records it.",
                    vm.status
                );
            }
            Ok(())
        }
        Commands::Logs(args) => show_logs(&published, args),
        _ => anyhow::bail!(chvm_lib::permissions::check_root()
            .err()
            .unwrap_or_default()),
    }
}

fn list_vms(published: &Published, args: &ListArgs) -> anyhow::Result<()> {
    list::print_header(args);
    for vm in published.vms()? {
        if args.all || vm.status == VmState::Running {
            list::print_vm(
                args,
                &list::Row {
                    id: &vm.id,
                    name: &vm.name,
                    image: &vm.image_ref,
                    status: vm.status,
                    exit_code: vm.exit_code,
                    created_at: vm.created_at,
                    vcpu: vm.vm_config.vcpu,
                    memory_mb: vm.vm_config.memory_mb,
                    network: vm.vm_config.network.mode,
                    ports: &vm.vm_config.network.port_forwards,
                    lan_address: list::lan_address(vm.vm_config.network.mode, &vm.network_state),
                },
            );
        }
    }
    Ok(())
}

fn inspect(published: &Published, args: &InspectArgs) -> anyhow::Result<()> {
    if args.check_mycelium_health {
        eprintln!("Warning: the mycelium health check needs root, showing the last result");
    }
    let vm = published.vm(&args.container)?;
    println!("{}", serde_json::to_string_pretty(&vm)?);
    Ok(())
}

fn show_logs(published: &Published, args: &LogsArgs) -> anyhow::Result<()> {
    let vm = published.vm(&args.container)?;
    let path = published.log_path(&vm.id);
    if !path.exists() {
        eprintln!(
            "{}",
            match vm.started_at {
                None => "No output yet: the VM has not been started",
                Some(_) => "The log is not available to the chvm group, use: sudo chvm logs",
            }
        );
    }
    logs::show(ConsoleLog::new(path), args, || {
        (published.vm(&vm.id)).is_ok_and(|vm| vm.status == VmState::Running)
    })
}
