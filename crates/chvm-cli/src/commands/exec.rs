use crate::cli::ExecArgs;
use crate::commands::{require_terminal, resolve_env};
use chvm_lib::vm::manager::ExecOptions;
use chvm_lib::vm::state::StdioOptions;
use chvm_lib::vm::VmManager;

pub async fn execute(manager: &VmManager, args: &ExecArgs) -> anyhow::Result<()> {
    let cmd = args.cmd().to_vec();
    if cmd.is_empty() {
        anyhow::bail!("no command specified");
    }

    if args.tty {
        require_terminal("-t")?;
    }

    let opts = ExecOptions {
        cmd,
        env: resolve_env(&args.env_file, &args.env)?,
        working_dir: args.workdir.clone(),
        stdio: StdioOptions {
            stdin: args.interactive,
            tty: args.tty,
        },
    };

    let exit_code = manager.exec(args.container(), opts).await?;
    std::process::exit(exit_code);
}
