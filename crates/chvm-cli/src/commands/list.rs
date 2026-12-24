use chrono::{DateTime, Utc};

use crate::cli::ListArgs;
use crate::commands::truncate;
use chvm_lib::vm::state::VmState;
use chvm_lib::vm::VmManager;

pub struct Row<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub image: &'a str,
    pub status: VmState,
    pub created_at: DateTime<Utc>,
    pub vcpu: u32,
    pub memory_mb: u32,
}

pub async fn execute(manager: &mut VmManager, args: &ListArgs) -> anyhow::Result<()> {
    if let Err(e) = manager.refresh_status().await {
        eprintln!("Warning: Failed to refresh VM status: {e}");
    }

    print_header();
    for vm in manager.list() {
        if args.all || vm.status == VmState::Running {
            print_vm(&Row {
                id: &vm.id,
                name: &vm.name,
                image: &vm.image_ref,
                status: vm.status,
                created_at: vm.created_at,
                vcpu: vm.vm_config.vcpu,
                memory_mb: vm.vm_config.memory_mb,
            });
        }
    }

    // Shown even without --all: they may be running, and block other commands.
    for vm_id in manager.state_store.unreadable().keys() {
        println!("{:<14} {:<20} {:<30} {:<10}", vm_id, "-", "-", "unreadable");
    }

    Ok(())
}

pub fn print_header() {
    println!(
        "{:<14} {:<20} {:<30} {:<10} {:<24} {:<6} {:<8}",
        "CONTAINER ID", "NAME", "IMAGE", "STATUS", "CREATED", "CPUS", "MEMORY"
    );
}

pub fn print_vm(vm: &Row) {
    println!(
        "{:<14} {:<20} {:<30} {:<10} {:<24} {:<6} {:<8}",
        &vm.id[..std::cmp::min(12, vm.id.len())],
        vm.name,
        truncate(vm.image, 28),
        vm.status,
        vm.created_at.format("%Y-%m-%d %H:%M:%S").to_string(),
        vm.vcpu,
        format!("{}MB", vm.memory_mb),
    );
}
