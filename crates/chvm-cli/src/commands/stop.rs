use crate::cli::StopArgs;
use chvm_lib::vm::VmManager;

pub async fn execute(manager: &mut VmManager, args: &StopArgs) -> anyhow::Result<()> {
    manager
        .stop(&args.container, std::time::Duration::from_secs(args.time))
        .await?;
    println!("{}", args.container);
    Ok(())
}
