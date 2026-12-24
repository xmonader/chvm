use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;

use crate::cli::DoctorArgs;
use chvm_lib::config::Config;
use chvm_lib::hypervisor::process::{find_ch_binary, is_vmm};
use chvm_lib::network::exec::{
    device_exists, ebtables_available, list_rules, remove_device, remove_rule, Removal,
};
use chvm_lib::network::gc::{try_vm_op_lock, VmOpLock};
use chvm_lib::network::rules::{stale_ips, tap_device_name};
use chvm_lib::network::{teardown_owned, TeardownOutcome};
use chvm_lib::paths::Paths;
use chvm_lib::utils::FileLock;
use chvm_lib::vm::manager::StateStore;
use chvm_lib::vm::state::{RuntimeState, VmState};
use chvm_lib::vm::VmManager;

pub async fn execute(args: &DoctorArgs) -> anyhow::Result<()> {
    println!("CHVM Doctor - System Check\n");

    let mut all_ok = true;
    let paths = Paths::resolve();
    let config = Config::load(&paths.config_file).unwrap_or_default();
    let default_storage_backend = config.default_storage_backend.as_str();

    // Check Cloud Hypervisor
    print!("Cloud Hypervisor: ");
    match find_ch_binary() {
        Some(path) => {
            let version = Command::new(&path)
                .arg("--version")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_else(|_| "unknown version".into());
            println!("OK ({path}) - {version}");
        }
        None => {
            println!("NOT FOUND");
            println!("  Install: https://github.com/cloud-hypervisor/cloud-hypervisor/releases");
            all_ok = false;
        }
    }

    // Check virtiofsd
    print!("virtiofsd: ");
    let virtiofsd_paths = [
        "virtiofsd",
        "/usr/libexec/virtiofsd",
        "/usr/lib/virtiofsd",
        "/usr/lib/qemu/virtiofsd",
        "/usr/local/bin/virtiofsd",
    ];
    let found = virtiofsd_paths
        .iter()
        .any(|p| which::which(p).is_ok() || std::path::Path::new(p).exists());
    if found {
        println!("OK");
    } else if default_storage_backend == "virtiofs" {
        println!("NOT FOUND (default virtiofs will fall back to block)");
    } else {
        println!("NOT FOUND (optional, needed for virtiofs storage)");
    }

    // Check kernel
    print!("Kernel: ");
    let default_kernel = paths.kernels.join("vmlinux");
    if default_kernel.exists() {
        let size = std::fs::metadata(&default_kernel)
            .map(|m| format!("{}MB", m.len() / 1_048_576))
            .unwrap_or_else(|_| "?".into());
        println!("OK ({}) - {size}", default_kernel.display());
    } else {
        let kernel_count = std::fs::read_dir(&paths.kernels)
            .map(|e| e.count())
            .unwrap_or(0);
        if kernel_count > 0 {
            println!(
                "WARN - No default kernel symlink, but {} kernels found",
                kernel_count
            );
        } else {
            println!("NOT FOUND");
            println!("  Run: chvm kernel extract-host");
            all_ok = false;
        }
    }

    // Check mkfs.ext4
    print!("mkfs.ext4: ");
    if which::which("mkfs.ext4").is_ok() {
        println!("OK");
    } else if default_storage_backend == "block" {
        println!("NOT FOUND (required for default block storage)");
        all_ok = false;
    } else {
        println!("NOT FOUND (optional, needed for block storage)");
    }

    // Check iptables
    print!("iptables: ");
    if which::which("iptables").is_ok() {
        println!("OK");
    } else {
        println!("NOT FOUND (needed for TAP networking)");
    }

    print!("ebtables: ");
    if ebtables_available() {
        println!("OK");
    } else {
        println!("NOT FOUND (guests can spoof each other's addresses without it)");
    }

    if std::fs::read_to_string("/proc/sys/net/bridge/bridge-nf-call-iptables")
        .is_ok_and(|v| v.trim() == "1")
    {
        println!("bridge-nf-call-iptables: NOTE - enabled (usually by Docker)");
        println!("  VMs cannot reach each other's published ports through the host.");
    }

    // Check ip command
    print!("ip command: ");
    if which::which("ip").is_ok() {
        println!("OK");
    } else {
        println!("NOT FOUND (needed for networking)");
        all_ok = false;
    }

    // Older chvm versions set this globally. It is not ours to reset: another
    // tool may rely on it by now.
    if std::fs::read_to_string("/proc/sys/net/ipv4/conf/all/route_localnet")
        .is_ok_and(|v| v.trim() == "1")
    {
        println!("route_localnet: WARN - enabled on all interfaces");
        println!("  This can expose loopback-only services to the local network, and may have");
        println!("  been set by an older chvm. Unless another tool needs it:");
        println!("  sysctl -w net.ipv4.conf.all.route_localnet=0");
    }

    // Check /dev/kvm
    print!("/dev/kvm: ");
    if std::path::Path::new("/dev/kvm").exists() {
        println!("OK");
    } else {
        println!("NOT FOUND");
        println!("  Enable KVM: modprobe kvm_intel (or kvm_amd)");
        all_ok = false;
    }

    // Check data directory
    print!("Data directory: ");
    if paths.base.exists() {
        println!("OK ({})", paths.base.display());
    } else {
        println!("Will be created at {}", paths.base.display());
    }

    println!();
    if all_ok {
        println!("All checks passed! CHVM is ready to use.");
    } else {
        println!("Some checks failed. Please install missing dependencies.");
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

fn vm_ip(state: &RuntimeState) -> Option<&str> {
    state
        .network_state
        .as_ref()
        .and_then(|ns| ns.ip_address.as_deref())
        .or(state.vm_config.network.ip_address.as_deref())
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
    let mut store = StateStore::new(&vms_dir)?;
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
    if let Err(e) = gc_network(&mut store, &scope, &vms_dir, dry_run) {
        eprintln!("Warning: Network cleanup incomplete: {e}");
    }
    gc_orphaned_virtiofsd(&mut store, &scope, &vms_dir, dry_run);

    // Reconcile ownership: under sudo/doas, root-owned files accumulate in the
    // user's data dir and lock out non-root read commands. Hand them
    // back to the invoking user (no-op when not running under sudo/doas).
    if !dry_run && chvm_lib::paths::invoker_ids().is_some() {
        print!("Reconciling data directory ownership ... ");
        chvm_lib::paths::chown_data_dir_to_invoker(&base_dir);
        println!("done");
    }

    Ok(())
}

fn gc_network(
    store: &mut StateStore,
    scope: &GcScope,
    vms_dir: &Path,
    dry_run: bool,
) -> anyhow::Result<()> {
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
            for tap in ownership.tap_device.iter().filter(|t| device_exists(t)) {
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
    let live_taps: HashSet<String> = scope.live.iter().map(|s| tap_device_name(&s.id)).collect();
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
        for rule in listed.iter().filter(|r| r.belongs_to(&state.id)) {
            let command = rule.delete_command();
            report.remove(&command.to_string(), &state.name, || remove_rule(&command));
        }
    }

    // Heuristic: untagged rules of VMs started by a chvm that predates tagging
    // can only be matched by address. No address may be handed out meanwhile.
    let _allocation = FileLock::exclusive(&vms_dir.join(".network-allocation"))?;
    store.reload()?;
    let idle: HashSet<&str> = scope.idle.iter().map(|s| s.id.as_str()).collect();
    let states = store.list();
    let stale = stale_ips(
        scope.idle.iter().filter_map(vm_ip),
        states
            .iter()
            .filter(|s| !idle.contains(s.id.as_str()))
            .filter_map(|s| vm_ip(s)),
    );
    for rule in &listed {
        if rule.legacy_guest_ip().is_some_and(|ip| stale.contains(ip)) {
            let command = rule.delete_command();
            report.remove(&command.to_string(), "untagged, by address", || {
                remove_rule(&command)
            });
        }
    }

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
    fn a_virtiofsd_belongs_to_the_vm_it_has_its_socket_in() {
        let vms = Path::new("/home/u/.chvm/vms");
        let id = |cmdline: &str| virtiofsd_vm_id(cmdline.as_bytes(), vms);
        for path in ["storage/virtiofsd.sock", "mount-0/storage/virtiofsd.sock"] {
            assert_eq!(
                id(&format!(
                    "virtiofsd\0--socket-path=/home/u/.chvm/vms/abc123/{path}\0--shared-dir=/x\0"
                )),
                Some("abc123".into())
            );
        }
        for foreign in [
            "virtiofsd\0--socket-path=/run/other.sock\0",
            "virtiofsd\0--socket-path=/run/other.sock\0--shared-dir=/home/u/.chvm/vms/abc123/x\0",
            "virtiofsd\0--socket-path=/backup/home/u/.chvm/vms/abc123/v.sock\0",
            "virtiofsd\0--socket-path=/home/u/.chvm/vms/.locks/x\0",
            "virtiofsd\0--socket-path=/home/u/.chvm/vms/my.sock\0",
            "virtiofsd\0--shared-dir=/home/u/.chvm/vms/\0",
        ] {
            assert_eq!(id(foreign), None, "{foreign}");
        }
    }
}
