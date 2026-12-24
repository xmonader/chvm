use crate::cli::RmArgs;
use crate::commands::Outcomes;
use chvm_lib::vm::VmManager;

pub async fn execute(manager: &mut VmManager, args: &RmArgs) -> anyhow::Result<()> {
    let mut outcomes = Outcomes::default();
    for vm in &args.containers {
        outcomes.add(vm, manager.remove(vm, args.force).await);
    }
    outcomes.finish()
}
