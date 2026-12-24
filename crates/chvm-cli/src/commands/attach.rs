use crate::cli::AttachArgs;
use crate::commands::require_terminal;
use chvm_lib::vm::VmManager;

pub async fn execute(manager: &VmManager, args: &AttachArgs) -> anyhow::Result<()> {
    require_terminal("chvm attach")?;
    let exit_code = manager.attach(&args.container).await?;
    std::process::exit(exit_code);
}
