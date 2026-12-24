use std::io::Write;
use std::time::Duration;

use crate::cli::LogsArgs;
use crate::commands::console_log::ConsoleLog;
use chvm_lib::vm::VmManager;

pub fn execute(manager: &mut VmManager, args: &LogsArgs) -> anyhow::Result<()> {
    let state = manager.get(&args.container)?;
    show(ConsoleLog::of(manager, &state), args.follow)
}

pub fn show(mut log: ConsoleLog, follow: bool) -> anyhow::Result<()> {
    let mut stdout = std::io::stdout().lock();
    loop {
        stdout.write_all(&log.read_new()?)?;
        stdout.flush()?;
        if !follow {
            stdout.write_all(&log.finish())?;
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}
