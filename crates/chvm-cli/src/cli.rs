use std::path::PathBuf;

use clap::{Parser, Subcommand};
use clap_complete::engine::{ArgValueCompleter, CompletionCandidate};

use chvm_lib::disk::Disks;
use chvm_lib::network::mycelium_host::Expose;
use chvm_lib::paths::Paths;
use chvm_lib::public::Published;
use chvm_lib::vm::manager::DEFAULT_STOP_TIMEOUT;
use chvm_lib::vm::state::NetworkMode;

fn parse_network_mode(raw: &str) -> Result<NetworkMode, String> {
    raw.parse()
}

fn parse_size_bytes(raw: &str) -> std::result::Result<u64, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err("size cannot be empty".into());
    }

    let split_at = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let (number, suffix) = value.split_at(split_at);
    if number.is_empty() {
        return Err(format!("invalid size: {raw}"));
    }

    let base: u64 = number
        .parse()
        .map_err(|_| format!("invalid size number: {raw}"))?;

    let multiplier = match suffix.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "ki" | "kib" => 1024,
        "m" | "mb" | "mi" | "mib" => 1024 * 1024,
        "g" | "gb" | "gi" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "ti" | "tib" => 1024_u64.pow(4),
        _ => return Err(format!("unsupported size suffix in {raw}")),
    };

    match base.checked_mul(multiplier) {
        None => Err(format!("size is too large: {raw}")),
        Some(0) => Err("size cannot be zero".into()),
        Some(size) => Ok(size),
    }
}

/// A plain number is in MB, as in the config.
fn parse_memory_mb(raw: &str) -> std::result::Result<u32, String> {
    const MB: u64 = 1024 * 1024;
    let mb = if raw.bytes().all(|b| b.is_ascii_digit()) {
        parse_size_bytes(raw)?
    } else {
        match parse_size_bytes(raw)? {
            bytes if bytes % MB == 0 => bytes / MB,
            _ => return Err(format!("not a whole number of MB: {raw}")),
        }
    };
    mb.try_into()
        .map_err(|_| format!("size is too large: {raw}"))
}

fn complete_vm(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let Some(current) = current.to_str() else {
        return vec![];
    };

    // The shell runs this without root, also for `sudo chvm ...`.
    let vms = Published::open(&Paths::resolve())
        .and_then(|published| published.vms())
        .unwrap_or_default();
    let mut candidates = vec![];
    for vm in vms {
        if vm.id.starts_with(current) {
            let id = CompletionCandidate::new(vm.id.as_str());
            candidates.push(id.help(Some(vm.name.clone().into())));
        }
        if vm.name.starts_with(current) && vm.name != vm.id {
            candidates.push(CompletionCandidate::new(vm.name).help(Some(vm.id.into())));
        }
    }
    candidates
}

/// Disk names, for whoever may read the data directory: the directory of the
/// disks is closed to everyone but root.
fn disk_names(current: &str) -> Vec<String> {
    let disks = Disks::new(Paths::resolve().disks)
        .list()
        .unwrap_or_default();
    (disks.into_iter().map(|disk| disk.name))
        .filter(|name| name.starts_with(current))
        .collect()
}

fn complete_disk(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let names = current.to_str().map(disk_names).unwrap_or_default();
    names.into_iter().map(CompletionCandidate::new).collect()
}

/// The name of `--disk`, up to where the guest path starts.
fn complete_disk_spec(current: &std::ffi::OsStr) -> Vec<CompletionCandidate> {
    let names = current.to_str().map(disk_names).unwrap_or_default();
    (names.into_iter())
        .map(|name| CompletionCandidate::new(format!("{name}:/")))
        .collect()
}

#[derive(Parser)]
#[command(
    name = "chvm",
    about = "Cloud Hypervisor MicroVM Manager",
    version = env!("CHVM_FULL_VERSION")
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,

    /// Enable verbose output
    #[arg(long, global = true)]
    pub verbose: bool,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Pull an image from a registry
    Pull(PullArgs),

    /// Create and start a container
    Run(RunArgs),

    /// Create a container without starting it
    Create(CreateArgs),

    /// Start stopped containers
    Start(StartArgs),

    /// Stop running containers
    Stop(StopArgs),

    /// Remove containers
    Rm(RmArgs),

    /// Execute a command in a running container
    Exec(ExecArgs),

    /// Attach to a running container
    Attach(AttachArgs),

    /// Open the serial rescue console of a running container
    Console(ConsoleArgs),

    /// List containers
    #[command(alias = "ps", alias = "ls")]
    List(ListArgs),

    /// Show container logs
    Logs(LogsArgs),

    /// Show detailed container information
    Inspect(InspectArgs),

    /// Show resource usage statistics for a container
    Stats(StatsArgs),

    /// Show lifecycle transition history of a container
    Events(EventsArgs),

    /// List images
    Images(ImagesArgs),

    /// Remove an image
    Rmi(ImageRmArgs),

    /// Remove stopped and failed containers
    Prune(PruneArgs),

    /// Check system requirements
    Doctor(DoctorArgs),

    /// Setup system dependencies
    Setup(SetupArgs),

    /// Manage data disks
    Disk(DiskArgs),

    /// Manage kernels
    Kernel(KernelArgs),

    /// Show version information
    Version(VersionArgs),

    /// Log in to a container registry
    Login(LoginArgs),

    /// Log out from a container registry
    Logout(LogoutArgs),
}

#[derive(clap::Args)]
pub struct PullArgs {
    /// Image reference (e.g., alpine:latest)
    pub image: String,
}

#[derive(clap::Args)]
pub struct RunArgs {
    /// Run in background
    #[arg(short, long)]
    pub detach: bool,

    /// Remove container when it exits
    #[arg(long)]
    pub rm: bool,

    /// Also show messages of the guest's kernel and init, on stderr
    #[arg(long, conflicts_with = "detach")]
    pub show_boot: bool,

    #[command(flatten)]
    pub vm: VmArgs,
}

#[derive(clap::Args)]
pub struct CreateArgs {
    #[command(flatten)]
    pub vm: VmArgs,
}

/// What a new container is made of.
#[derive(clap::Args)]
pub struct VmArgs {
    /// Container name
    #[arg(long)]
    pub name: Option<String>,

    /// Number of vCPUs [default: default_vcpu of the config, or 1]
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub cpus: Option<u32>,

    /// Memory in MB, or with a suffix (for example: 512m, 1g) [default: default_memory_mb of the config, or 512]
    #[arg(long, value_name = "SIZE", value_parser = parse_memory_mb)]
    pub memory: Option<u32>,

    /// Storage backend [default: default_storage_backend of the config, or virtiofs]
    #[arg(long, value_parser = ["block", "virtiofs"])]
    pub storage: Option<String>,

    /// Rootfs size for the block backend (for example: 2G, 1536M)
    #[arg(long, value_parser = parse_size_bytes)]
    pub disk_size: Option<u64>,

    /// Writable-layer quota for the virtiofs backend (for example: 4G)
    #[arg(long, value_parser = parse_size_bytes)]
    pub storage_quota: Option<u64>,

    /// Network mode: tap, mycelium, mycelium-host, lan or none [default: default_network_mode of the config, or tap]
    #[arg(long, value_parser = parse_network_mode)]
    pub network: Option<NetworkMode>,

    /// Bridge of the host to join with --network lan [default: lan_bridge of the config]
    #[arg(long, value_name = "NAME")]
    pub bridge: Option<String>,

    /// Static address with --network lan, such as 10.0.0.5/24 [default: from DHCP]
    #[arg(long, value_name = "ADDRESS/PREFIX")]
    pub ip: Option<String>,

    /// Default gateway of the static address
    #[arg(long, value_name = "ADDRESS")]
    pub gateway: Option<String>,

    /// Publish ports (HOST:GUEST)
    #[arg(short, long)]
    pub publish: Vec<String>,

    /// Environment variable; without =VALUE, the one that chvm itself has
    #[arg(short, long, value_name = "NAME[=VALUE]")]
    pub env: Vec<String>,

    /// File with a NAME=VALUE or NAME per line; -e wins over it
    #[arg(long, value_name = "FILE")]
    pub env_file: Vec<PathBuf>,

    /// Keep the command's stdin open and connect it to ours
    #[arg(short, long)]
    pub interactive: bool,

    /// Run the command on a terminal
    #[arg(short, long)]
    pub tty: bool,

    /// User to run the command as (USER[:GROUP], default: the image's user)
    #[arg(short, long)]
    pub user: Option<String>,

    /// Working directory of the command (default: the image's)
    #[arg(short, long, value_name = "DIR")]
    pub workdir: Option<String>,

    /// Volume mounts (HOST:GUEST[:ro])
    #[arg(short = 'v', long)]
    pub volume: Vec<String>,

    /// Attach a data disk (NAME:GUEST[:ro]), see `chvm disk`
    #[arg(long, value_name = "NAME:PATH[:ro]", add = ArgValueCompleter::new(complete_disk_spec))]
    pub disk: Vec<String>,

    /// Kernel path [default: kernel_path of the config, or the installed kernel]
    #[arg(long)]
    pub kernel: Option<String>,

    /// Local rootfs directory
    #[arg(long)]
    pub rootfs: Option<String>,

    /// Mycelium peer addresses, with --network mycelium
    #[arg(long)]
    pub mycelium_peers: Vec<String>,

    /// Let the mycelium network connect to this port of the VM, with --network
    /// mycelium-host: PORT, PORT/udp or all
    #[arg(long, value_name = "PORT")]
    pub mycelium_expose: Vec<Expose>,

    /// Image reference, and the command to run with its arguments. Options of
    /// chvm go before the image
    #[arg(required = true, trailing_var_arg = true, value_names = ["IMAGE", "CMD"])]
    image_and_cmd: Vec<String>,
}

impl VmArgs {
    pub fn image(&self) -> &str {
        split_command(&self.image_and_cmd).0
    }

    pub fn cmd(&self) -> &[String] {
        split_command(&self.image_and_cmd).1
    }
}

/// Split what is run from the command that follows, with or without a `--`
/// between them.
///
/// clap has them as one argument. It would take an option between two
/// arguments for one of chvm.
fn split_command(args: &[String]) -> (&str, &[String]) {
    let (target, cmd) = args.split_first().expect("required by clap");
    let cmd = match cmd {
        [separator, cmd @ ..] if separator == "--" => cmd,
        cmd => cmd,
    };
    (target, cmd)
}

#[derive(clap::Args)]
pub struct StartArgs {
    /// Container IDs or names
    #[arg(required = true, value_name = "CONTAINER", add = ArgValueCompleter::new(complete_vm))]
    pub containers: Vec<String>,
}

#[derive(clap::Args)]
pub struct StopArgs {
    /// Container IDs or names
    #[arg(required = true, value_name = "CONTAINER", add = ArgValueCompleter::new(complete_vm))]
    pub containers: Vec<String>,

    /// Seconds to let the guest shut down before forcing it; 0 forces it at once
    #[arg(short, long, value_name = "SECONDS", default_value_t = DEFAULT_STOP_TIMEOUT.as_secs(), value_parser = clap::value_parser!(u64).range(..=86400))]
    pub time: u64,
}

#[derive(clap::Args)]
pub struct RmArgs {
    /// Container IDs or names
    #[arg(required = true, value_name = "CONTAINER", add = ArgValueCompleter::new(complete_vm))]
    pub containers: Vec<String>,

    /// Force removal of running container
    #[arg(short, long)]
    pub force: bool,
}

#[derive(clap::Args)]
pub struct ExecArgs {
    /// Container ID or name, and the command to execute with its arguments.
    /// Options of chvm go before the container
    #[arg(
        required = true,
        trailing_var_arg = true,
        value_names = ["CONTAINER", "CMD"],
        add = ArgValueCompleter::new(complete_vm)
    )]
    container_and_cmd: Vec<String>,

    /// Pass our stdin on to the command
    #[arg(short, long)]
    pub interactive: bool,

    /// Run the command on a terminal
    #[arg(short, long)]
    pub tty: bool,

    /// Environment variable; without =VALUE, the one that chvm itself has
    #[arg(short, long, value_name = "NAME[=VALUE]")]
    pub env: Vec<String>,

    /// File with a NAME=VALUE or NAME per line; -e wins over it
    #[arg(long, value_name = "FILE")]
    pub env_file: Vec<PathBuf>,

    /// Working directory
    #[arg(short, long)]
    pub workdir: Option<String>,
}

impl ExecArgs {
    pub fn container(&self) -> &str {
        split_command(&self.container_and_cmd).0
    }

    pub fn cmd(&self) -> &[String] {
        split_command(&self.container_and_cmd).1
    }
}

#[derive(clap::Args)]
pub struct AttachArgs {
    /// Container ID or name
    #[arg(add = ArgValueCompleter::new(complete_vm))]
    pub container: String,
}

#[derive(clap::Args)]
pub struct ConsoleArgs {
    /// Container ID or name
    #[arg(add = ArgValueCompleter::new(complete_vm))]
    pub container: String,
}

#[derive(clap::Args)]
pub struct ListArgs {
    /// Show all containers (default shows only running)
    #[arg(short, long)]
    pub all: bool,

    /// Print only the IDs
    #[arg(short, long)]
    pub quiet: bool,
}

#[derive(clap::Args)]
pub struct LogsArgs {
    /// Container ID or name
    #[arg(add = ArgValueCompleter::new(complete_vm))]
    pub container: String,

    /// Follow log output until the container stops
    #[arg(short, long)]
    pub follow: bool,

    /// Show the messages of the guest's kernel and init instead
    #[arg(long)]
    pub boot: bool,
}

#[derive(clap::Args)]
pub struct InspectArgs {
    /// Container ID or name
    #[arg(add = ArgValueCompleter::new(complete_vm))]
    pub container: String,

    /// Run mycelium health check before displaying state
    #[arg(long)]
    pub check_mycelium_health: bool,
}

#[derive(clap::Args)]
pub struct StatsArgs {
    /// Container ID or name
    #[arg(add = ArgValueCompleter::new(complete_vm))]
    pub container: String,

    /// Output in JSON format
    #[arg(long)]
    pub json: bool,
}

#[derive(clap::Args)]
pub struct EventsArgs {
    /// Container ID or name
    #[arg(add = ArgValueCompleter::new(complete_vm))]
    pub container: String,
}

#[derive(clap::Args)]
pub struct ImagesArgs {
    #[command(subcommand)]
    pub command: Option<ImageCommands>,
}

#[derive(Subcommand)]
pub enum ImageCommands {
    /// Remove a cached image by reference or digest
    #[command(alias = "remove")]
    Rm(ImageRmArgs),
}

#[derive(clap::Args, Clone)]
pub struct ImageRmArgs {
    /// Image reference (e.g. ubuntu:24.04) or digest (e.g. sha256:...)
    pub image: String,
}

#[derive(clap::Args)]
pub struct PruneArgs {
    /// Skip the confirmation prompt
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(clap::Args)]
pub struct DoctorArgs {
    /// Clean up leaked TAP devices, iptables rules, and dead VM resources
    #[arg(long)]
    pub gc: bool,

    /// With --gc: only print what would be removed
    #[arg(long, requires = "gc")]
    pub dry_run: bool,
}

#[derive(clap::Args)]
pub struct SetupArgs {
    /// What to setup (all, kernel, network)
    #[arg(default_value = "all")]
    pub component: String,
}

#[derive(clap::Args)]
pub struct DiskArgs {
    #[command(subcommand)]
    pub command: DiskCommands,
}

#[derive(Subcommand)]
pub enum DiskCommands {
    /// Create an empty data disk
    Create(DiskCreateArgs),
    /// List data disks and the containers that have them
    #[command(alias = "ls")]
    List,
    /// Delete data disks, with all that is on them
    #[command(alias = "remove")]
    Rm(DiskRmArgs),
}

#[derive(clap::Args)]
pub struct DiskCreateArgs {
    /// Disk name
    pub name: String,

    /// Capacity (for example: 10G); only what is written takes up space
    #[arg(long, value_parser = parse_size_bytes)]
    pub size: u64,
}

#[derive(clap::Args)]
pub struct DiskRmArgs {
    /// Disk names
    #[arg(required = true, value_name = "NAME", add = ArgValueCompleter::new(complete_disk))]
    pub names: Vec<String>,
}

#[derive(clap::Args)]
pub struct KernelArgs {
    #[command(subcommand)]
    pub command: KernelCommands,
}

#[derive(Subcommand)]
pub enum KernelCommands {
    /// List available kernels
    List,
    /// Set default kernel
    SetDefault(KernelSetDefaultArgs),
    /// Extract host kernel
    ExtractHost,
    /// Check kernel capabilities
    Check(KernelCheckArgs),
}

#[derive(clap::Args)]
pub struct KernelSetDefaultArgs {
    /// Kernel name
    pub name: String,
}

#[derive(clap::Args)]
pub struct KernelCheckArgs {
    /// Kernel path (defaults to default kernel)
    pub path: Option<String>,
}

#[derive(clap::Args)]
pub struct VersionArgs {}

#[derive(clap::Args)]
pub struct LoginArgs {
    /// Registry server (default: docker.io)
    #[arg(default_value = "docker.io")]
    pub server: String,

    /// Username
    #[arg(short, long)]
    pub username: Option<String>,

    /// Password
    #[arg(short, long)]
    pub password: Option<String>,

    /// Read password from stdin
    #[arg(long)]
    pub password_stdin: bool,
}

#[derive(clap::Args)]
pub struct LogoutArgs {
    /// Registry server (default: docker.io)
    #[arg(default_value = "docker.io")]
    pub server: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    fn create(args: &[&str]) -> Result<VmArgs, clap::Error> {
        let line = ["chvm", "create"].iter().chain(args);
        Cli::try_parse_from(line).map(|cli| match cli.command {
            Commands::Create(args) => args.vm,
            _ => unreachable!(),
        })
    }

    #[test]
    fn values_that_cannot_work_are_rejected() {
        for (flag, value) in [
            ("--cpus", "0"),
            ("--memory", "0"),
            ("--memory", "4294967296"),
            ("--memory", "4194304g"),
            ("--memory", "1500k"),
            ("--memory", "-1"),
            ("--memory", ""),
            ("--storage", "zfs"),
            ("--disk-size", "0"),
            ("--network", "bridge"),
        ] {
            assert!(create(&[flag, value, "alpine"]).is_err(), "{flag} {value}");
        }
        let args = create(&["--cpus", "2", "--network", "tap", "alpine"]).unwrap();
        assert_eq!(args.cpus, Some(2));
        assert_eq!(args.network, Some(NetworkMode::Tap));
    }

    #[test]
    fn memory_is_in_mb_unless_it_has_a_suffix() {
        for (raw, mb) in [("512", 512), ("512m", 512), ("1g", 1024), ("2048K", 2)] {
            assert_eq!(parse_memory_mb(raw), Ok(mb), "{raw}");
        }
    }

    #[test]
    fn parse_size_bytes_accepts_common_suffixes() {
        assert_eq!(parse_size_bytes("512").unwrap(), 512);
        assert_eq!(parse_size_bytes("1K").unwrap(), 1024);
        assert_eq!(parse_size_bytes("2MiB").unwrap(), 2 * 1024 * 1024);
        assert_eq!(parse_size_bytes("3g").unwrap(), 3 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parse_size_bytes_rejects_unknown_suffix() {
        assert!(parse_size_bytes("10P").is_err());
        assert!(parse_size_bytes("0G").is_err());
        assert!(parse_size_bytes("18446744073709551615K").is_err());
    }

    fn exec(args: &[&str]) -> Result<ExecArgs, clap::Error> {
        let line = ["chvm", "exec"].iter().chain(args);
        Cli::try_parse_from(line).map(|cli| match cli.command {
            Commands::Exec(args) => args,
            _ => unreachable!(),
        })
    }

    #[test]
    fn the_command_keeps_its_own_options() {
        for cmd in [
            &["ls", "-la", "--name", "x", "--", "-e"][..],
            // Options that chvm has too, right at the start.
            &["-w", "/etc", "pwd"],
            &["-e", "B=2"],
            &["--name", "x"],
            &["--env=B=2", "--verbose", "--help"],
            &["-h"],
            &["--unknown"],
        ] {
            let args = create(&[&["-eA=1", "alpine"], cmd].concat()).unwrap();
            assert_eq!((args.image(), args.cmd()), ("alpine", &strings(cmd)[..]));
            assert_eq!((args.name, args.env), (None, strings(&["A=1"])));

            let args = exec(&[&["-e", "A=1", "web"], cmd].concat()).unwrap();
            assert_eq!((args.container(), args.cmd()), ("web", &strings(cmd)[..]));
            assert_eq!((args.workdir, args.env), (None, strings(&["A=1"])));
        }

        let run = Cli::try_parse_from(["chvm", "run", "--rm", "alpine", "sh", "-c", "exit 3"]);
        let Commands::Run(run) = run.unwrap().command else {
            unreachable!()
        };
        assert!(run.rm);
        assert_eq!(run.vm.cmd(), ["sh", "-c", "exit 3"]);
    }

    #[test]
    fn a_separator_before_the_command_is_optional() {
        assert_eq!(
            exec(&["web", "--", "ls", "--"]).unwrap().cmd(),
            ["ls", "--"]
        );
        assert_eq!(exec(&["--", "web", "ls"]).unwrap().container(), "web");
        assert_eq!(create(&["alpine", "--", "ls"]).unwrap().cmd(), ["ls"]);
        assert!(create(&["alpine"]).unwrap().cmd().is_empty());
    }

    #[test]
    fn several_vms_can_be_named_at_once() {
        for line in ["start a b", "stop a -t 5 b", "rm a b -f"] {
            let cli = Cli::try_parse_from(std::iter::once("chvm").chain(line.split(' ')));
            let containers = match cli.unwrap().command {
                Commands::Start(args) => args.containers,
                Commands::Stop(args) => args.containers,
                Commands::Rm(args) => args.containers,
                _ => unreachable!(),
            };
            assert_eq!(containers, ["a", "b"], "{line}");
        }
        assert!(Cli::try_parse_from(["chvm", "rm", "-f"]).is_err());
    }

    #[test]
    fn unknown_options_before_the_command_are_errors() {
        assert!(create(&["--unknown", "alpine"]).is_err());
        assert!(exec(&["-x", "web", "ls"]).is_err());
        assert!(exec(&[]).is_err());
    }

    #[test]
    fn exec_takes_input_and_terminal_options_before_the_container() {
        let args = exec(&["-it", "web", "sh", "-i"]).unwrap();
        assert!(args.interactive && args.tty);
        assert_eq!(args.cmd(), ["sh", "-i"]);
    }

    #[test]
    fn the_command_line_definition_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
