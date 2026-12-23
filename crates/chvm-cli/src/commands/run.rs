use std::io::Write;
use std::time::Duration;

use crate::cli::RunArgs;
use crate::commands::build_create_options;
use crate::commands::console_log::ConsoleLog;
use chvm_lib::vm::state::{RuntimeState, VmState};
use chvm_lib::vm::VmManager;

/// chvm failed, not the workload.
pub const EXIT_CHVM_FAILED: i32 = 125;
/// The workload was killed before it could report a code (128 + SIGKILL).
const EXIT_KILLED: i32 = 137;

/// Returns the exit code of the workload, or 0 with `--detach`.
pub async fn execute(manager: &mut VmManager, args: &RunArgs) -> anyhow::Result<i32> {
    let opts = build_create_options(args, args.detach, args.rm)?;

    // Create VM
    let state = manager.create(opts).await?;
    println!("{}", state.id);

    // Start VM
    if let Err(e) = manager.start(&state.id).await {
        if let Err(remove_err) = manager.remove(&state.id, true).await {
            eprintln!("Warning: Failed to clean up VM after start failure: {remove_err}");
        }
        return Err(e.into());
    }

    if args.detach {
        println!("Container {} started in background", state.name);
        return Ok(0);
    }

    let mut log = ConsoleLog::of(manager, &state);
    let ended = loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        // Only this VM is ours to look after.
        match manager.refresh_vm(&state.id).await {
            Ok(Some(s)) if s.status == VmState::Running => {}
            Ok(ended) => break ended,
            Err(e) => eprintln!("Warning: Failed to refresh VM status: {e}"),
        }
    };

    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(&log.read_new()?);
    let _ = stdout.write_all(&log.finish());
    let _ = stdout.flush();
    drop(stdout);

    // Remove if --rm
    if args.rm && ended.is_some() {
        if let Err(e) = manager.remove(&state.id, true).await {
            eprintln!("Warning: Failed to remove VM after exit: {e}");
        }
    }
    exit_code(ended.as_ref())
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
