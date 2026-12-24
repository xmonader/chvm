use crate::cli::CreateArgs;
use crate::commands::{announce_pull, build_create_options};
use chvm_lib::vm::VmManager;

pub async fn execute(manager: &mut VmManager, args: &CreateArgs) -> anyhow::Result<()> {
    let opts = build_create_options(&args.vm, false, false)?;
    manager.check_publish(&opts)?;
    announce_pull(manager, &args.vm);
    let state = manager.create(opts).await?;
    println!("{}", state.id);
    Ok(())
}
