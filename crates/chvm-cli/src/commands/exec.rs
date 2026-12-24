use crate::cli::ExecArgs;
use chvm_lib::vm::manager::ExecOptions;
use chvm_lib::vm::VmManager;

pub async fn execute(manager: &VmManager, args: &ExecArgs) -> anyhow::Result<()> {
    let cmd = args.cmd().to_vec();
    if cmd.is_empty() {
        anyhow::bail!("no command specified");
    }

    let opts = ExecOptions {
        cmd,
        env: args.env.clone(),
        working_dir: args.workdir.clone(),
    };

    let exit_code = manager.exec(args.container(), opts).await?;
    std::process::exit(exit_code);
}
