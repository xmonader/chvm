use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

use crate::cli::DoctorArgs;
use chvm_lib::config::Config;
use chvm_lib::hypervisor::process::{is_vmm, resolve_ch_binary};
use chvm_lib::kernel::{validate_bootable_kernel, KernelManager};
use chvm_lib::network::exec::{device_exists, list_rules, remove_device, remove_rule, Removal};
use chvm_lib::network::gc::{try_vm_op_lock, VmOpLock};
use chvm_lib::network::mycelium_host;
use chvm_lib::network::rules::tap_device_name;
use chvm_lib::network::{teardown_owned, NetworkOwnership, TeardownOutcome};
use chvm_lib::paths::Paths;
use chvm_lib::permissions::is_root;
use chvm_lib::storage::block::{remove_unreferenced_base_image, unreferenced_base_images};
use chvm_lib::storage::image::find_chvm_init;
use chvm_lib::storage::overlay::qemu_img;
use chvm_lib::storage::virtiofs::find_virtiofsd_path;
use chvm_lib::utils::find_command;
use chvm_lib::vm::manager::StateStore;
use chvm_lib::vm::state::{RuntimeState, VmState};
use chvm_lib::vm::VmManager;

/// Oldest cloud-hypervisor that accepts the options chvm passes.
const MIN_CH_VERSION: u32 = 52;

/// Outcome of one check, with what to print about it.
enum Check {
    Ok(String),
    /// Works, but not everything or not as well.
    Warn(String),
    /// VMs with default settings cannot run.
    Fail(String),
}

use Check::{Fail, Ok as Good, Warn};

pub async fn execute(args: &DoctorArgs) -> anyhow::Result<()> {
    println!("CHVM Doctor - System Check\n");

    let paths = Paths::resolve();
    let (config, config_check) = match Config::load(&paths.config_file) {
        Ok(config) if hidden(&paths.config_file) => (config, needs_root(&paths.config_file)),
        Ok(config) if paths.config_file.exists() => (
            config,
            Good(format!("OK ({})", paths.config_file.display())),
        ),
        Ok(config) => (config, Good("OK (defaults)".into())),
        Err(e) => (Config::default(), Fail(format!("INVALID\n{e:#}"))),
    };
    let networking = config.default_network_mode != "none";

    let checks = [
        ("Configuration", config_check),
        ("Cloud Hypervisor", check_hypervisor(&config)),
        ("chvm-init", check_init()),
        ("virtiofsd", check_virtiofsd(&config)),
        ("Kernel", check_kernel(&config, &paths)),
        ("mkfs.ext4", check_mkfs(&config)),
        ("qemu-img", check_qemu_img()),
        (
            "ip command",
            check_command("ip", networking, "needed for networking"),
        ),
        (
            "iptables",
            check_command("iptables", networking, "needed for TAP networking"),
        ),
        ("ebtables", check_ebtables()),
        ("mycelium-host", check_mycelium_host(&config)),
        ("/dev/net/tun", check_tun(networking)),
        ("/dev/kvm", check_kvm()),
        ("Data directory", check_data_dir(&paths)),
    ];
    let mut all_ok = true;
    for (name, check) in checks {
        let text = match check {
            Good(text) | Warn(text) => text,
            Fail(text) => {
                all_ok = false;
                text
            }
        };
        println!("{name}: {}", text.replace('\n', "\n  "));
    }
    print_host_notes();

    println!();
    if all_ok {
        println!("All checks passed! CHVM is ready to use.");
    } else {
        println!("Some checks failed. Please fix the problems above.");
    }

    if args.gc {
        println!("\n--- Garbage Collection ---\n");
        gc_cleanup(args.dry_run).await?;
    }

    // Non-zero exit so `chvm doctor && deploy` doesn't proceed on a broken host.
    if !all_ok {
        std::process::exit(1);
    }

    Ok(())
}

fn check_hypervisor(config: &Config) -> Check {
    let path = match resolve_ch_binary(config.cloud_hypervisor_bin.as_deref()) {
        Ok(path) => path,
        Err(e) => {
            return Fail(format!(
                "NOT FOUND ({e})\n\
                 Install: https://github.com/cloud-hypervisor/cloud-hypervisor/releases"
            ))
        }
    };
    match Command::new(&path).arg("--version").output() {
        Ok(out) if out.status.success() => {
            let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
            match major_version(&version) {
                Some(major) if major < MIN_CH_VERSION => Fail(format!(
                    "TOO OLD ({path}) - {version}, v{MIN_CH_VERSION} or newer is needed"
                )),
                Some(_) => Good(format!("OK ({path}) - {version}")),
                None => Warn(format!(
                    "WARN ({path}) - unknown version {version:?}, v{MIN_CH_VERSION} or newer is needed"
                )),
            }
        }
        Ok(out) => Fail(format!("CANNOT RUN ({path}): {}", out.status)),
        Err(e) => Fail(format!("CANNOT RUN ({path}): {e}")),
    }
}

/// Major version in `cloud-hypervisor v52.0` or `... v52.0-12-gabcdef`.
fn major_version(output: &str) -> Option<u32> {
    let version = output
        .split_whitespace()
        .find_map(|word| word.strip_prefix('v'))?;
    version.split(['.', '-']).next()?.parse().ok()
}

fn check_init() -> Check {
    match find_chvm_init() {
        Ok(path) => Good(format!("OK ({})", path.display())),
        Err(e) => Fail(format!("NOT FOUND\n{e:#}")),
    }
}

fn check_virtiofsd(config: &Config) -> Check {
    let Ok(path) = find_virtiofsd_path(config.virtiofsd_bin.as_deref()) else {
        return Warn(if config.default_storage_backend == "virtiofs" {
            "NOT FOUND (default virtiofs will fall back to block, volumes need it)".into()
        } else {
            "NOT FOUND (optional, needed for virtiofs storage and volumes)".into()
        });
    };
    match Command::new(&path).arg("--help").output() {
        Ok(out) if lists_readonly(&String::from_utf8_lossy(&out.stdout)) => {
            Good(format!("OK ({path})"))
        }
        Ok(_) => Warn(format!(
            "WARN ({path}) - has no --readonly option, needed for read-only volumes (-v ...:ro)"
        )),
        Err(e) => Warn(format!("CANNOT RUN ({path}): {e}")),
    }
}

/// Must agree with what storage::virtiofs asks for before a read-only share.
fn lists_readonly(help: &str) -> bool {
    help.split_whitespace().any(|word| word == "--readonly")
}

/// Whether the data directory keeps this user from even seeing `path`.
fn hidden(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == ErrorKind::PermissionDenied)
}

fn needs_root(path: &Path) -> Check {
    Warn(format!(
        "NOT CHECKED ({} can only be read by root; use: sudo chvm doctor)",
        path.display()
    ))
}

fn check_kernel(config: &Config, paths: &Paths) -> Check {
    let default = paths.kernels.join("vmlinux");
    let (path, configured) = match &config.kernel_path {
        Some(path) => (Path::new(path), true),
        None => (default.as_path(), false),
    };
    if hidden(path) {
        return needs_root(path);
    }
    if configured || path.exists() {
        return match validate_bootable_kernel(path) {
            Ok(_) => {
                let size = std::fs::metadata(path).map_or(0, |m| m.len());
                let mut text = format!("OK ({}) - {}MB", path.display(), size / 1_048_576);
                if config.default_storage_backend == "virtiofs"
                    && !KernelManager::new(&paths.kernels).kernel_supports_virtiofs_root(path)
                {
                    text +=
                        "\n  It cannot boot from virtiofs, so VMs get block storage by default.";
                }
                Good(text)
            }
            Err(e) => Fail(format!("NOT USABLE ({}): {e}", path.display())),
        };
    }
    match KernelManager::new(&paths.kernels).list_kernels() {
        Ok(kernels) if !kernels.is_empty() => Warn(format!(
            "WARN - No default kernel symlink, but {} kernels found",
            kernels.len()
        )),
        Ok(_) => Fail("NOT FOUND\nRun: chvm kernel extract-host".into()),
        Err(e) => Fail(format!("CANNOT READ ({}): {e}", paths.kernels.display())),
    }
}

/// Look for a command as root would, whose PATH has the sbin directories.
fn find_system_command(name: &str) -> Option<String> {
    let sbin = ["/usr/sbin", "/sbin"].map(|dir| format!("{dir}/{name}"));
    find_command(name, &sbin.each_ref().map(String::as_str))
}

fn check_command(name: &str, required: bool, purpose: &str) -> Check {
    match find_system_command(name) {
        Some(_) => Good("OK".into()),
        None if required => Fail(format!("NOT FOUND ({purpose})")),
        None => Warn(format!("NOT FOUND (optional, {purpose})")),
    }
}

fn check_mkfs(config: &Config) -> Check {
    let required = config.default_storage_backend == "block";
    check_command("mkfs.ext4", required, "needed for block storage")
}

fn check_qemu_img() -> Check {
    match qemu_img() {
        Some(path) => Good(format!("OK ({})", path.display())),
        None => Warn("NOT FOUND (block storage will copy the whole disk for every VM)".into()),
    }
}

fn check_ebtables() -> Check {
    if ["ebtables", "ebtables-nft"]
        .iter()
        .any(|name| find_system_command(name).is_some())
    {
        Good("OK".into())
    } else {
        Warn("NOT FOUND (guests can spoof each other's addresses without it)".into())
    }
}

/// Whether `--network mycelium-host` works here. Most hosts do not use it, so
/// it only fails the check if it is the default.
fn check_mycelium_host(config: &Config) -> Check {
    match mycelium_host::check_host(config.mycelium_interface.as_deref()) {
        Ok(node) => Good(format!(
            "OK (node on {}, VM addresses in {}/64)",
            node.interface,
            node.prefix()
        )),
        Err(e) if config.default_network_mode == "mycelium-host" => {
            Fail(format!("NOT USABLE: {e}"))
        }
        Err(e) => Warn(format!(
            "NOT USABLE (only --network mycelium-host needs it): {e}"
        )),
    }
}

/// Opening a device tells more than its existence: the driver may be missing.
fn open_device(path: &str) -> std::io::Result<()> {
    let options = &mut std::fs::File::options();
    options.read(true).write(true).open(path).map(drop)
}

fn check_tun(required: bool) -> Check {
    match open_device("/dev/net/tun") {
        Ok(()) => Good("OK".into()),
        Err(e) if required => Fail(format!(
            "CANNOT OPEN ({e}), needed for TAP networking\nTry: modprobe tun"
        )),
        Err(e) => Warn(format!("CANNOT OPEN ({e}), needed for TAP networking")),
    }
}

fn check_kvm() -> Check {
    match open_device("/dev/kvm") {
        Ok(()) => Good("OK".into()),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            Fail("NOT FOUND\nEnable KVM: modprobe kvm_intel (or kvm_amd)".into())
        }
        Err(e) if e.kind() == ErrorKind::PermissionDenied && !is_root() => {
            Good("OK (exists; run as root to check that it can be opened)".into())
        }
        Err(e) => Fail(format!(
            "CANNOT OPEN ({e})\nIs virtualization enabled in the firmware, or for this VM?"
        )),
    }
}

fn check_data_dir(paths: &Paths) -> Check {
    match paths.check() {
        Err(e) => Fail(format!("NOT SAFE\n{e}")),
        Ok(()) if paths.base.exists() => Good(format!("OK ({})", paths.base.display())),
        Ok(()) => Good(format!("Will be created at {}", paths.base.display())),
    }
}

/// Settings of the host that are not wrong, but good to know about.
fn print_host_notes() {
    let is_on = |key: &str| {
        std::fs::read_to_string(Path::new("/proc/sys").join(key)).is_ok_and(|v| v.trim() == "1")
    };
    if is_on("net/bridge/bridge-nf-call-iptables") {
        println!("bridge-nf-call-iptables: NOTE - enabled (usually by Docker)");
        println!("  VMs cannot reach each other's published ports through the host.");
    }
    // Older chvm versions set this globally. It is not ours to reset: another
    // tool may rely on it by now.
    if is_on("net/ipv4/conf/all/route_localnet") {
        println!("route_localnet: WARN - enabled on all interfaces");
        println!("  This can expose loopback-only services to the local network, and may have");
        println!("  been set by an older chvm. Unless another tool needs it:");
        println!("  sysctl -w net.ipv4.conf.all.route_localnet=0");
    }
}

/// VMs sorted by whether garbage collection may touch their resources.
struct GcScope {
    /// Not running, and their operation lock is held by us.
    idle: Vec<RuntimeState>,
    /// Running, or being started/stopped/removed by another chvm.
    live: Vec<RuntimeState>,
    /// Keeps `idle` idle for as long as the scope exists.
    locks: HashMap<String, VmOpLock>,
}

impl GcScope {
    fn build(store: &mut StateStore, vms_dir: &Path, dry_run: bool) -> anyhow::Result<Self> {
        let mut locks = HashMap::new();
        for state in store.list() {
            if is_running(state, dry_run) {
                continue;
            }
            match try_vm_op_lock(vms_dir, &state.id)? {
                Some(lock) => {
                    locks.insert(state.id.clone(), lock);
                }
                None => println!(
                    "Skipping VM {} ({}): another chvm operation is in progress",
                    state.name, state.id
                ),
            }
        }

        // States read before their lock was taken may be outdated by now.
        store.reload()?;
        let (idle, live) = store
            .list()
            .into_iter()
            .cloned()
            .partition(|s| locks.contains_key(&s.id) && !is_running(s, dry_run));
        Ok(Self { idle, live, locks })
    }
}

/// A real run reconciles crashed VMs first, so there `Running` is taken at
/// face value. A dry run changes nothing and has to look at the process.
fn is_running(state: &RuntimeState, dry_run: bool) -> bool {
    state.status == VmState::Running && (!dry_run || vmm_alive(state))
}

fn vmm_alive(state: &RuntimeState) -> bool {
    (state.vm_config.api_socket_path()).is_some_and(|socket| is_vmm(state.vmm_pid, &socket))
}

async fn gc_cleanup(dry_run: bool) -> anyhow::Result<()> {
    let paths = Paths::resolve();
    if !dry_run {
        paths.ensure_dirs()?;
    }
    let vms_dir = paths.vms.clone();
    let base_dir = paths.base.clone();
    if !vms_dir.exists() {
        println!("No VMs, nothing to clean up");
        return Ok(());
    }

    // Level 1: crashed VMs. Counted before a VmManager exists, because merely
    // constructing one reconciles them. For that reason a dry run must not
    // construct one at all.
    let mut store = StateStore::open(&paths)?;
    let crashed = store
        .list()
        .iter()
        .filter(|s| s.status == VmState::Running && !vmm_alive(s))
        .count();
    if !dry_run {
        let mut manager = VmManager::new(Config::load(&paths.config_file)?, paths)?;
        manager.refresh_status().await?;
        store.reload()?;
    }
    match (crashed, dry_run) {
        (0, _) => println!("No crashed VMs found"),
        (n, false) => println!("Cleaned up {n} crashed VM(s)"),
        (n, true) => println!("Would clean up {n} crashed VM(s)"),
    }

    // Level 2: Only remove resources we can tie to CHVM state on disk.
    let scope = GcScope::build(&mut store, &vms_dir, dry_run)?;
    if let Err(e) = gc_network(&mut store, &scope, dry_run) {
        eprintln!("Warning: Network cleanup incomplete: {e}");
    }
    gc_orphaned_virtiofsd(&mut store, &scope, &vms_dir, dry_run);
    if let Err(e) = gc_base_images(&base_dir, dry_run) {
        eprintln!("Warning: Base image cleanup incomplete: {e:#}");
    }

    Ok(())
}

fn gc_network(store: &mut StateStore, scope: &GcScope, dry_run: bool) -> anyhow::Result<()> {
    let mut report = GcReport {
        dry_run,
        resources: 0,
    };

    // Exact: whatever each idle VM is on record as owning.
    for state in &scope.idle {
        let Some(ownership) = &state.network_ownership else {
            continue;
        };
        if dry_run {
            let taps = ownership.tap_device.iter().chain(&ownership.mycelium_tap);
            for tap in taps.filter(|t| device_exists(t)) {
                report.resource(&format!("TAP device {tap}"), &state.name);
            }
            for rule in &ownership.iptables_rules {
                report.resource(rule, &state.name);
            }
            continue;
        }
        let outcome = teardown_owned(&state.id, ownership);
        report.outcome(&outcome, &state.name);
        let mut updated = state.clone();
        updated.network_ownership = outcome.remaining;
        store.save(&updated)?;
    }

    // Unrecorded: TAPs and tagged rules of an interrupted start.
    let live_taps: HashSet<String> = (scope.live.iter())
        .flat_map(|s| [tap_device_name(&s.id), mycelium_host::tap_name(&s.id)])
        .collect();
    let listed = list_rules()?;
    for state in &scope.idle {
        if dry_run && state.network_ownership.is_some() {
            continue; // already reported from the record
        }
        let tap = tap_device_name(&state.id);
        if device_exists(&tap) && !live_taps.contains(&tap) {
            report.remove(&format!("TAP device {tap}"), &state.name, || {
                remove_device(&tap)
            });
        }
        // With its policy route, so through the ownership teardown.
        let myc = mycelium_host::tap_name(&state.id);
        if device_exists(&myc) && !live_taps.contains(&myc) {
            let resource = format!("TAP device {myc}");
            if dry_run {
                report.resource(&resource, &state.name);
            } else {
                let only = NetworkOwnership {
                    mycelium_tap: Some(myc),
                    ..Default::default()
                };
                report.outcome(&teardown_owned(&state.id, &only), &state.name);
            }
        }
        for rule in listed.iter().filter(|r| r.belongs_to(&state.id)) {
            let command = rule.delete_command();
            report.remove(&command.to_string(), &state.name, || remove_rule(&command));
        }
    }

    // A VM may have been created since.
    store.reload()?;
    let states = store.list();
    // Tagged for a VM we have no state of: possibly another CHVM_HOME's.
    let unknown: BTreeSet<&str> = listed
        .iter()
        .filter_map(|r| r.tagged_vm_id())
        .filter(|id| !states.iter().any(|s| s.id == *id))
        .collect();
    for id in unknown {
        println!("Note: leaving firewall rules of unknown VM {id} (another CHVM_HOME?)");
    }

    if report.resources == 0 {
        println!("No orphaned TAP devices or iptables rules found");
    }
    Ok(())
}

struct GcReport {
    dry_run: bool,
    resources: usize,
}

impl GcReport {
    fn resource(&mut self, resource: &str, owner: &str) {
        self.resources += 1;
        let verb = if self.dry_run {
            "Would remove"
        } else {
            "Removed"
        };
        println!("{verb} {resource} ({owner})");
    }

    fn failure(&mut self, resource: &str, error: &str) {
        self.resources += 1;
        eprintln!("Warning: Failed to remove {resource}: {error}");
    }

    fn outcome(&mut self, outcome: &TeardownOutcome, owner: &str) {
        for resource in &outcome.removed {
            self.resource(resource, owner);
        }
        for f in &outcome.failures {
            self.failure(&f.resource, &f.error);
        }
    }

    fn remove(
        &mut self,
        resource: &str,
        owner: &str,
        remove: impl FnOnce() -> Result<Removal, String>,
    ) {
        if self.dry_run {
            return self.resource(resource, owner);
        }
        match remove() {
            Ok(Removal::Removed) => self.resource(resource, owner),
            Ok(Removal::Absent) => {}
            Err(e) => self.failure(resource, &e),
        }
    }
}

/// Kill virtiofsd daemons that listen in our vms dir but whose VM is
/// no longer running (e.g. leaked by a crash mid-start). A SIGKILL mid-create
/// can orphan these root-owned daemons; nothing else reaps them.
fn gc_orphaned_virtiofsd(store: &mut StateStore, scope: &GcScope, vms_dir: &Path, dry_run: bool) {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        eprintln!("Warning: Failed to scan /proc for virtiofsd");
        return;
    };
    let mut found = 0;

    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        // Only real virtiofsd processes.
        if std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|c| c.trim() != "virtiofsd")
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let Some(vmid) = virtiofsd_vm_id(&raw, vms_dir) else {
            continue; // not one of ours
        };

        // A VM outside the scope may have been created or started since the
        // scope was built, or have lost its state: decide under its own lock.
        let _lock = if scope.locks.contains_key(&vmid) {
            None
        } else {
            match try_vm_op_lock(vms_dir, &vmid) {
                Ok(Some(lock)) => Some(lock),
                Ok(None) => continue,
                Err(e) => {
                    eprintln!("Warning: Cannot lock VM {vmid}, leaving its virtiofsd: {e}");
                    continue;
                }
            }
        };
        if let Err(e) = store.reload() {
            eprintln!("Warning: Cannot reload VM states, leaving virtiofsd {pid}: {e}");
            continue;
        }
        if store.get(&vmid).is_ok_and(|s| is_running(s, dry_run)) {
            continue;
        }

        found += 1;
        if dry_run {
            println!("Would kill orphaned virtiofsd (pid {pid}, vm {vmid})");
            continue;
        }
        print!("Killing orphaned virtiofsd (pid {pid}, vm {vmid}) ... ");
        match Command::new("kill").args(["-9", &pid.to_string()]).output() {
            Ok(out) if out.status.success() => println!("done"),
            Ok(out) => println!("failed: {}", String::from_utf8_lossy(&out.stderr).trim()),
            Err(e) => println!("failed: {e}"),
        }
    }

    if found == 0 {
        println!("No orphaned virtiofsd found");
    }
}

/// Delete shared base images that no VM's disk refers to. They only save time:
/// the next VM of the same image builds its base again.
fn gc_base_images(data_dir: &Path, dry_run: bool) -> anyhow::Result<()> {
    let mut found = false;
    for base in unreferenced_base_images(data_dir)? {
        // The files are sparse.
        let bytes = std::fs::metadata(&base).map_or(0, |m| m.blocks() * 512);
        // False if a VM started to use it meanwhile.
        if !dry_run && !remove_unreferenced_base_image(data_dir, &base)? {
            continue;
        }
        found = true;
        let verb = if dry_run { "Would remove" } else { "Removed" };
        println!(
            "{verb} unused base image {} ({}MB)",
            base.display(),
            bytes / 1_048_576
        );
    }
    if !found {
        println!("No unused base images found");
    }
    Ok(())
}

/// VM whose virtiofsd has this command line: the component below `vms_dir` in
/// the path of its socket. Other arguments say nothing about who started it;
/// somebody may share a file of a VM with a virtiofsd of their own.
fn virtiofsd_vm_id(cmdline: &[u8], vms_dir: &Path) -> Option<String> {
    let socket = cmdline
        .split(|byte| *byte == 0)
        .find_map(|arg| arg.strip_prefix(b"--socket-path="))?;
    let below = Path::new(OsStr::from_bytes(socket))
        .strip_prefix(vms_dir)
        .ok()?;
    let mut components = below.components();
    let id = components.next()?.as_os_str().to_str()?;
    // Dot entries in the vms dir are locks, not VMs.
    (components.next().is_some() && !id.starts_with('.')).then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hypervisor_versions_are_understood() {
        assert_eq!(major_version("cloud-hypervisor v52.0"), Some(52));
        assert_eq!(major_version("cloud-hypervisor v9.0-12-gabcdef"), Some(9));
        assert_eq!(major_version("cloud-hypervisor v54"), Some(54));
        assert_eq!(major_version("something else"), None);
    }

    #[test]
    fn a_configured_but_missing_or_broken_hypervisor_fails_the_check() {
        // `false` exits with an error whatever it is asked.
        for bin in ["/nonexistent/vmm", "/bin/false"] {
            let check = check_hypervisor(&Config {
                cloud_hypervisor_bin: Some(bin.into()),
                ..Config::default()
            });
            assert!(matches!(check, Fail(text) if text.contains(bin)));
        }
    }

    #[test]
    fn a_configured_kernel_must_be_usable() {
        let config = Config {
            kernel_path: Some("/nonexistent/vmlinux".into()),
            ..Config::default()
        };
        let paths = Paths::new("/nonexistent".into());
        assert!(matches!(check_kernel(&config, &paths), Fail(_)));
        assert!(matches!(check_kernel(&Config::default(), &paths), Fail(_)));
    }

    #[test]
    fn read_only_support_is_recognised_as_an_option() {
        assert!(lists_readonly("  --readonly   Set readonly"));
        assert!(!lists_readonly("  --readonly-foo  or readonly"));
    }

    #[test]
    fn a_virtiofsd_belongs_to_the_vm_it_has_its_socket_in() {
        let vms = Path::new("/var/lib/chvm/vms");
        let id = |cmdline: &str| virtiofsd_vm_id(cmdline.as_bytes(), vms);
        for path in ["storage/virtiofsd.sock", "mount-0/storage/virtiofsd.sock"] {
            assert_eq!(
                id(&format!(
                    "virtiofsd\0--socket-path=/var/lib/chvm/vms/abc123/{path}\0--shared-dir=/x\0"
                )),
                Some("abc123".into())
            );
        }
        for foreign in [
            "virtiofsd\0--socket-path=/run/other.sock\0",
            "virtiofsd\0--socket-path=/run/other.sock\0--shared-dir=/var/lib/chvm/vms/abc123/x\0",
            "virtiofsd\0--socket-path=/backup/var/lib/chvm/vms/abc123/v.sock\0",
            "virtiofsd\0--socket-path=/var/lib/chvm/vms/.locks/x\0",
            "virtiofsd\0--socket-path=/var/lib/chvm/vms/my.sock\0",
            "virtiofsd\0--shared-dir=/var/lib/chvm/vms/\0",
        ] {
            assert_eq!(id(foreign), None, "{foreign}");
        }
    }
}
