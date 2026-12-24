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

    println!("{:<28} {:<10} {:<10} REASON", "TIME", "FROM", "TO");
    for event in events {
        println!(
            "{:<28} {:<10} {:<10} {}",
            event.at, event.from, event.to, event.reason
        );
    }
}
