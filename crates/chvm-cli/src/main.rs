mod cli;
mod commands;

use clap::{CommandFactory, Parser};
use clap_complete::CompleteEnv;
use tracing_subscriber::EnvFilter;

use chvm_lib::config::Config;
use chvm_lib::paths::Paths;
use chvm_lib::vm::VmManager;

use cli::{Cli, Commands};

#[derive(Debug, PartialEq, Eq)]
enum Access {
    /// Anyone.
    Open,
    /// Root and the `chvm` group (see docs/security.md).
    Read,
    /// Root only.
    Mutate,
}

fn required_access(command: &Commands) -> Access {
    match command {
        Commands::Version(_) | Commands::Login(_) | Commands::Logout(_) => Access::Open,
        // The checks tell a user what is missing before anything is set up.
        Commands::Doctor(args) if !args.gc => Access::Open,
        Commands::List(_)
        | Commands::Logs(_)
        | Commands::Inspect(_)
        | Commands::Stats(_)
        | Commands::Events(_) => Access::Read,
        Commands::Images(args) if args.command.is_none() => Access::Read,
        _ => Access::Mutate,
    }
}

/// Commands that can be ended at any time without leaving work half done.
fn only_displays(command: &Commands) -> bool {
    match command {
        Commands::Version(_) => true,
        Commands::Doctor(args) => !args.gc,
        command => required_access(command) == Access::Read,
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    CompleteEnv::with_factory(Cli::command).complete();

    let cli = Cli::parse();

    // Setup logging
    let filter = if cli.verbose {
        "chvm=debug,chvm_lib=debug"
    } else {
        "chvm=warn,chvm_lib=warn"
    };

    // stdout is for the output of commands, which scripts read.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(filter)),
        )
        .with_target(false)
        .without_time()
        .init();

    let check = match required_access(&cli.command) {
        Access::Open => Ok(()),
        Access::Read => chvm_lib::permissions::check_read_access(),
        Access::Mutate => chvm_lib::permissions::check_mutation_access(),
    };
    if let Err(msg) = check {
        anyhow::bail!(msg);
    }

    // Handle commands that don't need a full manager
    if matches!(&cli.command, Commands::Version(_) | Commands::Doctor(_))
        && only_displays(&cli.command)
    {
        chvm_lib::utils::exit_on_closed_pipe();
    }
    match &cli.command {
        Commands::Version(args) => return commands::version::execute(args),
        Commands::Doctor(args) => return commands::doctor::execute(args).await,
        Commands::Setup(args) => return commands::setup::execute(args),
        Commands::Kernel(args) => return commands::kernel::execute(args),
        Commands::Login(args) => return commands::login::execute(args),
        Commands::Logout(args) => return commands::logout::execute(args),
        _ => {}
    }

    // Initialize paths and config
    let paths = Paths::resolve();
    if chvm_lib::permissions::is_root() {
        paths.ensure_dirs()?;
    }

    let config = Config::load(&paths.config_file)?;
    let mut manager = VmManager::new(config, paths)?;
    // Not earlier: as root, this also cleans up after VMs that have crashed.
    if only_displays(&cli.command) {
        chvm_lib::utils::exit_on_closed_pipe();
    }

    match &cli.command {
        Commands::Pull(args) => commands::pull::execute(&mut manager, args).await,
        // Exits with the code of the workload, so chvm's own failures need one
        // that workloads do not normally use (as with docker run).
        Commands::Run(args) => match commands::run::execute(&mut manager, args).await {
            Ok(0) => Ok(()),
            Ok(code) => std::process::exit(code),
            Err(e) => {
                eprintln!("Error: {e:#}");
                std::process::exit(commands::run::EXIT_CHVM_FAILED);
            }
        },
        Commands::Create(args) => commands::create::execute(&mut manager, args).await,
        Commands::Start(args) => commands::start::execute(&mut manager, args).await,
        Commands::Stop(args) => commands::stop::execute(&mut manager, args).await,
        Commands::Rm(args) => commands::rm::execute(&mut manager, args).await,
        Commands::Exec(args) => commands::exec::execute(&manager, args).await,
        Commands::Attach(args) => commands::attach::execute(&manager, args).await,
        Commands::Console(args) => commands::console::execute(&mut manager, args).await,
        Commands::List(args) => commands::list::execute(&mut manager, args).await,
        Commands::Logs(args) => commands::logs::execute(&mut manager, args),
        Commands::Inspect(args) => commands::inspect::execute(&mut manager, args).await,
        Commands::Stats(args) => commands::stats::execute(&mut manager, args).await,
        Commands::Events(args) => commands::events::execute(&mut manager, args),
        Commands::Images(args) => commands::images::execute(&mut manager, args),
        Commands::Rmi(args) => commands::images::execute_remove(&mut manager, args),
        Commands::Prune(args) => commands::prune::execute(&mut manager, args).await,
        // Already handled above
        Commands::Version(_)
        | Commands::Doctor(_)
        | Commands::Setup(_)
        | Commands::Kernel(_)
        | Commands::Login(_)
        | Commands::Logout(_) => {
            unreachable!()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_that_change_something_need_root() {
        for (line, access, displays) in [
            ("version", Access::Open, true),
            ("login example.com", Access::Open, false),
            ("doctor", Access::Open, true),
            ("doctor --gc", Access::Mutate, false),
            ("doctor --gc --dry-run", Access::Mutate, false),
            ("images", Access::Read, true),
            ("images rm alpine", Access::Mutate, false),
            ("rmi alpine", Access::Mutate, false),
            ("logs web", Access::Read, true),
            ("stop web", Access::Mutate, false),
            ("kernel list", Access::Mutate, false),
        ] {
            let args = std::iter::once("chvm").chain(line.split(' '));
            let command = Cli::try_parse_from(args).unwrap().command;
            assert_eq!(required_access(&command), access, "{line}");
            assert_eq!(only_displays(&command), displays, "{line}");
        }
    }
}
