use std::future::Future;
use std::io::Write;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::oneshot;

use crate::cli::RunArgs;
use crate::commands::console_log::ConsoleLog;
use crate::commands::logs::failure;
use crate::commands::{announce_pull, build_create_options, require_terminal};
use chvm_lib::console::records::Source;
use chvm_lib::error::ChvmError;
use chvm_lib::hypervisor::process::{log_tail, STDERR_LOG, VMM_LOG};
use chvm_lib::vm::manager::{Client, DEFAULT_STOP_TIMEOUT};
use chvm_lib::vm::state::{RuntimeState, StdioOptions, VmState};
use chvm_lib::vm::VmManager;
use chvm_lib::vsock::proxy::{provide_input, InputEnd};

/// chvm failed, or guest init did, but not the workload.
pub const EXIT_CHVM_FAILED: i32 = 125;
/// The workload was killed before it could report a code (128 + SIGKILL).
const EXIT_KILLED: i32 = 137;
/// The command does not exist, as in a shell and as reported by the guest.
const EXIT_NOT_FOUND: i32 = 127;
/// Nobody reads our output any more (128 + SIGPIPE).
const EXIT_OUTPUT_CLOSED: i32 = 141;
const POLL_INTERVAL: Duration = Duration::from_millis(200);
/// How soon the end of the VM is noticed by the thread that prints the output.
const OUTPUT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Most of the boot log to show when a VM fails.
const MAX_BOOT_TAIL: usize = 16 * 1024;

/// Returns the exit code of the workload. With `--detach`, it is only known if
/// the command does not exist, and 0 otherwise.
pub async fn execute(manager: &mut VmManager, args: &RunArgs) -> anyhow::Result<i32> {
    if args.vm.tty && !args.detach {
        require_terminal("-t")?;
    }
    let opts = build_create_options(&args.vm, args.detach, args.rm)?;
    let stdio = opts.stdio;

    // Create VM
    manager.check_publish(&opts)?;
    announce_pull(manager, &args.vm);
    let state = manager.create(opts).await?;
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
    let client = (!args.detach).then(|| Client {
        size: chvm_lib::terminal::size(),
    });
    if let Err(e) = manager.start_for(&state.id, client).await {
        // The error has the output of the hypervisor, but not of the guest,
        // which is about to be deleted.
        let mut boot = Vec::new();
        let read =
            ConsoleLog::of(manager, &state).copy(|| false, Duration::ZERO, &mut |source, data| {
                if source == Source::Boot {
                    keep_tail(&mut boot, data);
                }
                Ok(())
            });
        if read.is_ok() {
            eprint_boot_log(&boot);
        }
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
    let mut output = Output::start(ConsoleLog::of(manager, &state), stdio, args.show_boot)?;
    let mut input = Input::start(&state, stdio);
    // These end chvm but not the VM. A terminal has to be restored first.
    let mut hangup = stdio.tty.then(HangupSignals::new).transpose()?;
    let mut output_closed = false;
    let ended = loop {
        let mut input_error = None;
        let stop = tokio::select! {
            () = tokio::time::sleep(POLL_INTERVAL) => false,
            () = signals.next() => true,
            () = output.closed(), if !output_closed => {
                output_closed = true;
                true
            }
            end = input.next() => match end {
                Ok(end) => return Ok(leave(input, &state, end.exit_code())),
                Err(e) => {
                    input_error = Some(e);
                    false
                }
            },
            code = async { hangup.as_mut().unwrap().next().await }, if hangup.is_some() => {
                return Ok(leave(input, &state, code));
            }
        };
        if stop {
            // Restores the terminal.
            input = Input::none();
            if !output_closed {
                let hint = "interrupt again to force";
                eprint(format!("Stopping {} ({hint})\n", state.name).as_bytes());
            }
            stop_vm(manager, &state, &mut signals).await;
        }
        // Only this VM is ours to look after.
        match manager.refresh_vm(&state.id).await {
            Ok(Some(s)) if s.status == VmState::Running => {
                if s.vmm_pid != pid {
                    anyhow::bail!("container {} was restarted by another chvm", state.name);
                }
                if let Some(e) = input_error {
                    eprintln!("Warning: Cannot send input to the VM: {e}");
                }
            }
            Ok(ended) => break ended,
            Err(e) => eprintln!("Warning: Failed to refresh VM status: {e}"),
        }
    };

    drop(input);
    let printed = tokio::select! {
        printed = output.finish() => printed,
        // Whoever reads our output does not go on.
        () = signals.next() => Printed::default(),
    };

    let failed = ended.as_ref().is_some_and(|s| s.status == VmState::Failed);
    let code = exit_code(ended.as_ref());
    if let Some(reason) = &printed.failure {
        eprint(&failure(reason));
    }
    let init_failed = printed.failure.is_some() && matches!(code, Ok(EXIT_CHVM_FAILED));
    if (failed || init_failed) && !args.show_boot {
        eprint_boot_log(&printed.boot_tail);
    }
    if failed {
        eprint_tails(&vm_dir, &[STDERR_LOG, VMM_LOG]);
    }
    // Remove if --rm
    if args.rm && ended.is_some() {
        if let Err(e) = manager.remove(&state.id, true).await {
            eprintln!("Warning: Failed to remove VM after exit: {e}");
        }
    }
    match printed.error {
        Some(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(EXIT_OUTPUT_CLOSED),
        Some(e) => Err(anyhow::anyhow!("cannot pass on the output: {e}")),
        None => code,
    }
}

/// End this chvm but not the VM. Returns the exit code.
fn leave(input: Input, state: &RuntimeState, code: i32) -> i32 {
    // Restores the terminal.
    drop(input);
    eprint(
        format!(
            "\nContainer {} keeps running in the background\n",
            state.name
        )
        .as_bytes(),
    );
    code
}

/// Stop the VM gracefully, or by force on a second signal. Its output is still
/// shown meanwhile.
async fn stop_vm(manager: &mut VmManager, state: &RuntimeState, signals: &mut StopSignals) {
    let graceful = tokio::select! {
        result = manager.stop(&state.id, DEFAULT_STOP_TIMEOUT) => Some(result),
        () = signals.next() => None,
    };
    let result = match graceful {
        Some(result) => result,
        None => manager.stop(&state.id, Duration::ZERO).await,
    };
    match result {
        // It may have ended by itself meanwhile.
        Ok(()) | Err(ChvmError::VmNotRunning) => {}
        Err(e) => eprint(format!("Warning: Failed to stop {}: {e}\n", state.name).as_bytes()),
    }
}

/// Passes our stdin and the size of our terminal on to the workload.
struct Input(Option<Pin<Box<dyn Future<Output = chvm_lib::error::Result<InputEnd>>>>>);

impl Input {
    fn none() -> Self {
        Self(None)
    }

    fn start(state: &RuntimeState, stdio: StdioOptions) -> Self {
        let socket = state.vm_config.vsock_socket_path();
        let Some(socket) = socket.filter(|_| stdio.stdin || stdio.tty) else {
            return Self::none();
        };
        Self(Some(Box::pin(async move {
            provide_input(&socket, stdio).await
        })))
    }

    /// Why the input has ended, or never if there is none.
    async fn next(&mut self) -> chvm_lib::error::Result<InputEnd> {
        let Some(input) = &mut self.0 else {
            return std::future::pending().await;
        };
        let end = input.await;
        self.0 = None;
        end
    }
}

/// Prints the output of the workload on a thread of its own, so that a slow
/// reader does not keep us from looking after the VM.
struct Output {
    /// The VM has ended, so the log is complete.
    ended: Arc<AtomicBool>,
    done: oneshot::Receiver<Printed>,
    printed: Option<Printed>,
}

#[derive(Default)]
struct Printed {
    /// Why the output could not be passed on.
    error: Option<std::io::Error>,
    /// Why guest init could not run the workload.
    failure: Option<Vec<u8>>,
    boot_tail: Vec<u8>,
}

impl Output {
    fn start(log: ConsoleLog, stdio: StdioOptions, show_boot: bool) -> std::io::Result<Self> {
        let ended = Arc::new(AtomicBool::new(false));
        let has_ended = ended.clone();
        let (sender, done) = oneshot::channel();
        std::thread::Builder::new().spawn(move || {
            // The terminal does not add carriage returns in raw mode.
            let raw = stdio.stdin && stdio.tty;
            let printed = print_output(log, &has_ended, show_boot, raw);
            let _ = sender.send(printed);
        })?;
        Ok(Self {
            ended,
            done,
            printed: None,
        })
    }

    /// Completes when printing has ended before the VM.
    async fn closed(&mut self) {
        self.printed = Some((&mut self.done).await.unwrap_or_default());
    }

    async fn finish(mut self) -> Printed {
        self.ended.store(true, Ordering::Release);
        match self.printed.take() {
            Some(printed) => printed,
            None => self.done.await.unwrap_or_default(),
        }
    }
}

fn print_output(mut log: ConsoleLog, ended: &AtomicBool, show_boot: bool, raw: bool) -> Printed {
    let mut printed = Printed::default();
    let mut sink = |source, data: &[u8]| match source {
        Source::Stdout => {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(data)?;
            stdout.flush()
        }
        Source::Stderr => std::io::stderr().write_all(data),
        Source::Failure => {
            printed.failure = Some(data.to_vec());
            Ok(())
        }
        Source::Boot => {
            keep_tail(&mut printed.boot_tail, data);
            if show_boot && raw {
                let text = String::from_utf8_lossy(data).replace('\n', "\r\n");
                eprint(text.as_bytes());
            } else if show_boot {
                eprint(data);
            }
            Ok(())
        }
    };
    let grows = || !ended.load(Ordering::Acquire);
    let result = log.copy(grows, OUTPUT_POLL_INTERVAL, &mut sink);
    printed.error = result.err();
    printed
}

fn keep_tail(tail: &mut Vec<u8>, data: &[u8]) {
    tail.extend_from_slice(data);
    tail.drain(..tail.len().saturating_sub(MAX_BOOT_TAIL));
}

fn eprint_boot_log(boot: &[u8]) {
    let boot = boot.trim_ascii();
    if !boot.is_empty() {
        eprint(&[b"--- boot log\n", boot, b"\n"].concat());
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

/// SIGHUP and SIGQUIT, caught for as long as chvm runs.
struct HangupSignals {
    hangup: Signal,
    quit: Signal,
}

impl HangupSignals {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            hangup: signal(SignalKind::hangup())?,
            quit: signal(SignalKind::quit())?,
        })
    }

    /// The exit code for the next one.
    async fn next(&mut self) -> i32 {
        tokio::select! {
            _ = self.hangup.recv() => 128 + libc::SIGHUP,
            _ = self.quit.recv() => 128 + libc::SIGQUIT,
        }
    }
}

/// Our reader may be gone, but the VM still has to be looked after.
fn show(data: &[u8]) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(data).and_then(|()| stdout.flush());
}

/// Like `eprint!`, which panics if stderr is closed.
fn eprint(data: &[u8]) {
    let _ = std::io::stderr().write_all(data);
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
    fn only_the_end_of_the_boot_log_is_kept() {
        let mut tail = Vec::new();
        keep_tail(&mut tail, b"start");
        keep_tail(&mut tail, &[b'x'; MAX_BOOT_TAIL - 1]);
        assert_eq!(tail.len(), MAX_BOOT_TAIL);
        assert!(tail.starts_with(b"tx"));
    }

    #[test]
    fn a_removed_vm_counts_as_killed() {
        assert_eq!(exit_code(None).unwrap(), EXIT_KILLED);
    }
}
