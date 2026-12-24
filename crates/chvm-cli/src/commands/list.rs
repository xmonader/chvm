use chrono::{DateTime, Utc};

use crate::cli::ListArgs;
use crate::commands::truncate;
use chvm_lib::vm::state::{NetworkMode, NetworkState, PortForward, VmState};
use chvm_lib::vm::VmManager;

pub struct Row<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub image: &'a str,
    pub status: VmState,
    pub exit_code: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub vcpu: u32,
    pub memory_mb: u32,
    pub network: NetworkMode,
    pub ports: &'a [PortForward],
    /// Of a VM in LAN mode, which is reached there and not at published ports.
    pub lan_address: Option<&'a str>,
}

pub async fn execute(manager: &mut VmManager, args: &ListArgs) -> anyhow::Result<()> {
    if let Err(e) = manager.refresh_status().await {
        eprintln!("Warning: Failed to refresh VM status: {e}");
    }

    if let Err(e) = manager.refresh_lan_addresses().await {
        eprintln!("Warning: Failed to ask VMs for their addresses: {e}");
    }

    let unreadable = manager.state_store.unreadable();
    if args.quiet {
        for vm_id in unreadable.keys() {
            eprintln!("Warning: The state of VM {vm_id} is unreadable");
        }
    }

    print_header(args);
    for vm in manager.list() {
        if args.all || vm.status == VmState::Running {
            print_vm(
                args,
                &Row {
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
                    lan_address: lan_address(vm.vm_config.network.mode, &vm.network_state),
                },
            );
        }
    }

    // Shown even without --all: they may be running, and block other commands.
    if !args.quiet {
        for vm_id in unreadable.keys() {
            println!("{:<14} {:<20} {:<30} {:<13}", vm_id, "-", "-", "unreadable");
        }
    }

    Ok(())
}

pub fn lan_address(mode: NetworkMode, state: &Option<NetworkState>) -> Option<&str> {
    let state = state.as_ref().filter(|_| mode == NetworkMode::Lan)?;
    state.ip_address.as_deref()
}

pub fn print_header(args: &ListArgs) {
    if !args.quiet {
        println!(
            "{:<14} {:<20} {:<30} {:<13} {:<20} {:<6} {:<8} PORTS",
            "CONTAINER ID", "NAME", "IMAGE", "STATUS", "CREATED", "CPUS", "MEMORY"
        );
    }
}

pub fn print_vm(args: &ListArgs, vm: &Row) {
    if args.quiet {
        println!("{}", vm.id);
    } else {
        println!("{}", format_vm(vm));
    }
}

fn format_vm(vm: &Row) -> String {
    let status = match vm.exit_code {
        Some(code) if vm.status.has_ended() => format!("{} ({code})", vm.status),
        _ => vm.status.to_string(),
    };
    // As with docker, only ports that are published now.
    let mut ports: Vec<String> = (vm.ports.iter())
        .filter(|_| vm.status == VmState::Running && vm.network != NetworkMode::None)
        .map(|p| format!("{}->{}/{}", p.host_port, p.guest_port, p.protocol))
        .collect();
    if vm.status == VmState::Running {
        ports.extend(vm.lan_address.map(String::from));
    }
    let row = format!(
        "{:<14} {:<20} {:<30} {status:<13} {:<20} {:<6} {:<8} {}",
        &vm.id[..std::cmp::min(12, vm.id.len())],
        vm.name,
        truncate(vm.image, 28),
        vm.created_at.format("%Y-%m-%d %H:%M:%S").to_string(),
        vm.vcpu,
        format!("{}MB", vm.memory_mb),
        ports.join(", "),
    );
    row.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_has_the_exit_code_or_the_published_ports() {
        let ports = ["8080:80", "53:5353/udp"].map(|p| p.parse().unwrap());
        let mut vm = Row {
            id: "0123456789ab",
            name: "web",
            image: "alpine:latest",
            status: VmState::Running,
            exit_code: None,
            created_at: DateTime::UNIX_EPOCH,
            vcpu: 1,
            memory_mb: 512,
            network: NetworkMode::Tap,
            ports: &ports,
            lan_address: None,
        };
        let running = format_vm(&vm);
        assert!(
            running.ends_with("  512MB    8080->80/tcp, 53->5353/udp"),
            "{running}"
        );

        vm.status = VmState::Stopped;
        vm.exit_code = Some(137);
        let stopped = format_vm(&vm);
        assert!(stopped.contains(" stopped (137) 1970-01-01"), "{stopped}");
        assert!(stopped.ends_with(" 512MB"), "{stopped}");
        assert_eq!(running.find("1970"), stopped.find("1970"));

        vm.status = VmState::Failed;
        vm.exit_code = None;
        assert!(format_vm(&vm).contains(" failed  "));

        vm.status = VmState::Running;
        vm.network = NetworkMode::None;
        assert!(format_vm(&vm).ends_with(" 512MB"));

        vm.network = NetworkMode::Lan;
        vm.ports = &[];
        vm.lan_address = Some("10.0.0.5/24");
        assert!(format_vm(&vm).ends_with("  512MB    10.0.0.5/24"));
    }
}
