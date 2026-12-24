use crate::cli::{DiskArgs, DiskCommands};
use crate::commands::images::format_size;
use crate::commands::Outcomes;
use chvm_lib::disk::Disks;
use chvm_lib::vm::state::VmState;
use chvm_lib::vm::VmManager;

pub fn execute(manager: &mut VmManager, args: &DiskArgs) -> anyhow::Result<()> {
    match &args.command {
        DiskCommands::Create(args) => {
            Disks::new(manager.paths.disks.clone()).create(&args.name, args.size)?;
            println!("{}", args.name);
        }
        DiskCommands::List => {
            println!("{:<22} {:<10} {:<10} VM", "NAME", "SIZE", "USED");
            for (disk, vms) in manager.list_disks()? {
                let vms: Vec<String> = vms
                    .into_iter()
                    .map(|vm| match vm.status {
                        VmState::Running => format!("{} (running)", vm.name),
                        _ => vm.name,
                    })
                    .collect();
                println!(
                    "{:<22} {:<10} {:<10} {}",
                    disk.name,
                    format_size(disk.size),
                    format_size(disk.used),
                    match vms.is_empty() {
                        true => "-".to_string(),
                        false => vms.join(", "),
                    }
                );
            }
        }
        DiskCommands::Rm(args) => {
            let mut outcomes = Outcomes::default();
            for name in &args.names {
                outcomes.add(name, manager.remove_disk(name));
            }
            return outcomes.finish();
        }
    }
    Ok(())
}
