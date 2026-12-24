use std::io::{ErrorKind, Write};
use std::time::Duration;

use crate::cli::LogsArgs;
use crate::commands::console_log::ConsoleLog;
use chvm_lib::console::records::Source;
use chvm_lib::vm::VmManager;

/// How often to look whether a VM still runs.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

pub fn execute(manager: &mut VmManager, args: &LogsArgs) -> anyhow::Result<()> {
    let state = manager.get(&args.container)?;
    let log = ConsoleLog::of(manager, &state);
    show(log, args, || manager.is_active(&state.id))
}

/// Print a log, with `--follow` until the VM is not `active` any more.
pub fn show(
    mut log: ConsoleLog,
    args: &LogsArgs,
    mut active: impl FnMut() -> bool,
) -> anyhow::Result<()> {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    let mut sink = |source, data: &[u8]| match (source, args.boot) {
        (Source::Stdout, false) | (Source::Boot, true) => {
            stdout.write_all(data)?;
            stdout.flush()
        }
        (Source::Stderr, false) => stderr.write_all(data),
        (Source::Failure, false) => stderr.write_all(&failure(data)),
        _ => Ok(()),
    };
    match log.copy(|| args.follow && active(), POLL_INTERVAL, &mut sink) {
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

/// The message for users about a workload that guest init could not run.
pub fn failure(reason: &[u8]) -> Vec<u8> {
    [b"chvm: ", reason].concat()
}
