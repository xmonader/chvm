use chrono::DateTime;

use crate::cli::EventsArgs;
use chvm_lib::vm::state::TransitionRecord;
use chvm_lib::vm::VmManager;

pub fn execute(manager: &mut VmManager, args: &EventsArgs) -> anyhow::Result<()> {
    print(&args.container, &manager.vm_events(&args.container)?);
    Ok(())
}

pub fn print(vm: &str, events: &[TransitionRecord]) {
    if events.is_empty() {
        println!("No transitions recorded for '{vm}'");
        return;
    }

    println!("{:<24} {:<8} {:<8} REASON", "TIME", "FROM", "TO");
    for event in events {
        println!("{}", row(event));
    }
}

fn row(event: &TransitionRecord) -> String {
    // UTC, as in `chvm list`.
    let at = match DateTime::parse_from_rfc3339(&event.at) {
        Ok(at) => at.to_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        Err(_) => event.at.clone(),
    };
    format!(
        "{at:<24} {:<8} {:<8} {}",
        event.from, event.to, event.reason
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chvm_lib::vm::state::VmState;

    #[test]
    fn the_columns_are_aligned() {
        let event = TransitionRecord {
            at: "2026-12-24T15:38:27.958271754+00:00".into(),
            from: VmState::Created,
            to: VmState::Failed,
            reason: "start failed".into(),
        };
        assert_eq!(
            row(&event),
            "2026-12-24 15:38:27.958  created  failed   start failed"
        );
    }
}
