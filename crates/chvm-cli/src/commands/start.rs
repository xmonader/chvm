use crate::cli::StartArgs;
use crate::commands::Outcomes;
use chvm_lib::vm::VmManager;

pub async fn execute(manager: &mut VmManager, args: &StartArgs) -> anyhow::Result<()> {
    let mut outcomes = Outcomes::default();
    for vm in &args.containers {
        outcomes.add(vm, manager.start(vm).await);
    }
    outcomes.finish()
}
