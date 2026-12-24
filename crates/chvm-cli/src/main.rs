mod cli;
mod commands;

use clap::{CommandFactory, Parser};
use clap_complete::CompleteEnv;
use tracing_subscriber::EnvFilter;

use chvm_lib::config::Config;
use chvm_lib::paths::Paths;
use chvm_lib::vm::VmManager;

use cli::{Cli, Commands};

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

    // Privilege gates: mutating commands need root; read-only commands also
    // accept membership in the 'chvm' group (see docs/security.md).
    let ungated = matches!(
        &cli.command,
        Commands::Version(_) | Commands::Login(_) | Commands::Logout(_)
    );
    if !ungated {
        let check = match &cli.command {
            Commands::List(_)
            | Commands::Logs(_)
            | Commands::Inspect(_)
            | Commands::Stats(_)
            | Commands::Images(_)
            | Commands::Events(_) => chvm_lib::permissions::check_read_access(),
            _ => chvm_lib::permissions::check_mutation_access(),
        };
        if let Err(msg) = check {
            anyhow::bail!(msg);
        }
    }

    // Handle commands that don't need a full manager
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
    paths.ensure_dirs()?;

    let config = Config::load(&paths.config_file)?;
    let mut manager = VmManager::new(config, paths)?;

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
