use crate::cli::StopArgs;
use crate::commands::Outcomes;
use chvm_lib::vm::VmManager;

pub async fn execute(manager: &mut VmManager, args: &StopArgs) -> anyhow::Result<()> {
    let timeout = std::time::Duration::from_secs(args.time);
    let mut outcomes = Outcomes::default();
    for vm in &args.containers {
        outcomes.add(vm, manager.stop(vm, timeout).await);
    }
    outcomes.finish()
}
