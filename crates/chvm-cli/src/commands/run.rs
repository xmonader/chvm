use std::io::Write;
use std::path::Path;
use std::time::Duration;

use tokio::signal::unix::{signal, Signal, SignalKind};

use crate::cli::RunArgs;
use crate::commands::console_log::ConsoleLog;
use crate::commands::{announce_pull, build_create_options};
use chvm_lib::error::ChvmError;
use chvm_lib::hypervisor::process::{log_tail, STDERR_LOG, VMM_LOG};
use chvm_lib::vm::manager::DEFAULT_STOP_TIMEOUT;
use chvm_lib::vm::state::{RuntimeState, VmState};
use chvm_lib::vm::VmManager;

/// chvm failed, not the workload.
pub const EXIT_CHVM_FAILED: i32 = 125;
/// The workload was killed before it could report a code (128 + SIGKILL).
const EXIT_KILLED: i32 = 137;
/// The command does not exist, as in a shell and as reported by the guest.
const EXIT_NOT_FOUND: i32 = 127;
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Returns the exit code of the workload. With `--detach`, it is only known if
/// the command does not exist, and 0 otherwise.
pub async fn execute(manager: &mut VmManager, args: &RunArgs) -> anyhow::Result<i32> {
    let opts = build_create_options(&args.vm, args.detach, args.rm)?;

    // Create VM
    announce_pull(manager, &args.vm);
    let state = manager.create(opts).await?;
    if !args.detach {
        show(format!("{}\n", state.id).as_bytes());
    }

    // In the foreground, the guest reports this.
    if let Some(program) = manager.missing_program(&state).filter(|_| args.detach) {
        eprintln!("Error: {program:?}: command not found in the image");
        manager.remove(&state.id, true).await?;
        return Ok(EXIT_NOT_FOUND);
    }

    // From here on Ctrl-C must not end chvm before the VM. During the start it
    // is only remembered: an interrupted start would have to be undone.
    let mut signals = StopSignals::new()?;
    let vm_dir = manager.paths.vm_dir(&state.id);

    // Start VM
    if let Err(e) = manager.start(&state.id).await {
        // The error has the output of the hypervisor, but not of the guest,
        // which is about to be deleted.
        eprint_tails(&vm_dir, &["console.log"]);
        if let Err(remove_err) = manager.remove(&state.id, true).await {
            eprintln!("Warning: Failed to clean up VM after start failure: {remove_err}");
        }
        return Err(e.into());
    }

    if args.detach {
        // Nothing else, for scripts, and only for a VM that exists.
        show(format!("{}\n", state.id).as_bytes());
        return Ok(0);
    }

    let pid = manager.state_store.get(&state.id)?.vmm_pid;
    let mut log = ConsoleLog::of(manager, &state);
    let ended = loop {
        let stop = tokio::select! {
            () = tokio::time::sleep(POLL_INTERVAL) => false,
            () = signals.next() => true,
        };
        show_new(&mut log);
        if stop {
            stop_vm(manager, &state, &mut log, &mut signals).await;
        }
        // Only this VM is ours to look after.
        match manager.refresh_vm(&state.id).await {
            Ok(Some(s)) if s.status == VmState::Running => {
                if s.vmm_pid != pid {
                    anyhow::bail!("container {} was restarted by another chvm", state.name);
                }
            }
            Ok(ended) => break ended,
            Err(e) => eprintln!("Warning: Failed to refresh VM status: {e}"),
        }
    };

    show_new(&mut log);
    show(&log.finish());

    if ended.as_ref().is_some_and(|s| s.status == VmState::Failed) {
        eprint_tails(&vm_dir, &[STDERR_LOG, VMM_LOG]);
    }
    // Remove if --rm
    if args.rm && ended.is_some() {
        if let Err(e) = manager.remove(&state.id, true).await {
            eprintln!("Warning: Failed to remove VM after exit: {e}");
        }
    }
    exit_code(ended.as_ref())
}

/// Stop the VM gracefully, showing what it still prints, or by force on a
/// second signal.
async fn stop_vm(
    manager: &mut VmManager,
    state: &RuntimeState,
    log: &mut ConsoleLog,
    signals: &mut StopSignals,
) {
    eprintln!("Stopping {} (interrupt again to force)", state.name);
    let graceful = {
        let mut stop = std::pin::pin!(manager.stop(&state.id, DEFAULT_STOP_TIMEOUT));
        loop {
            tokio::select! {
                result = &mut stop => break Some(result),
                () = signals.next() => break None,
                () = tokio::time::sleep(POLL_INTERVAL) => show_new(log),
            }
        }
    };
    let result = match graceful {
        Some(result) => result,
        None => manager.stop(&state.id, Duration::ZERO).await,
    };
    match result {
        // It may have ended by itself meanwhile.
        Ok(()) | Err(ChvmError::VmNotRunning) => {}
        Err(e) => eprintln!("Warning: Failed to stop {}: {e}", state.name),
    }
}

/// SIGINT and SIGTERM, caught for as long as this exists.
struct StopSignals {
    interrupt: Signal,
    terminate: Signal,
}

impl StopSignals {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    async fn next(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

fn show_new(log: &mut ConsoleLog) {
    match log.read_new() {
        Ok(data) => show(&data),
        Err(e) => eprintln!("Warning: Failed to read the console log: {e}"),
    }
}

/// Our reader may be gone, but the VM still has to be looked after.
fn show(data: &[u8]) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(data).and_then(|()| stdout.flush());
}

fn eprint_tails(vm_dir: &Path, logs: &[&str]) {
    for name in logs {
        let tail = log_tail(&vm_dir.join(name));
        if !tail.is_empty() {
            eprintln!("{}", tail.trim_start());
        }
    }
}

/// The exit code for a VM that has ended; `None` if it was removed meanwhile.
fn exit_code(ended: Option<&RuntimeState>) -> anyhow::Result<i32> {
    match ended {
        Some(RuntimeState {
            exit_code: Some(code),
            ..
        }) => Ok(*code),
        Some(state) if state.status == VmState::Failed => {
            let reason = state.transitions.last().map(|t| t.reason.as_str());
            anyhow::bail!("VM failed: {}", reason.unwrap_or("unknown reason"))
        }
        // Forced to stop by another chvm.
        _ => Ok(EXIT_KILLED),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn signals_are_caught_and_remembered_until_asked_for() {
        let mut signals = StopSignals::new().unwrap();
        for signal in ["-INT", "-TERM"] {
            let own_pid = std::process::id().to_string();
            let kill = std::process::Command::new("kill")
                .args([signal, &own_pid])
                .status();
            assert!(kill.unwrap().success());
            signals.next().await;
        }
    }

    #[test]
    fn a_removed_vm_counts_as_killed() {
        assert_eq!(exit_code(None).unwrap(), EXIT_KILLED);
    }
}
