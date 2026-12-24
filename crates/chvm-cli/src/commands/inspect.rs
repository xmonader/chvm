use crate::cli::InspectArgs;
use chvm_lib::vm::VmManager;

pub async fn execute(manager: &mut VmManager, args: &InspectArgs) -> anyhow::Result<()> {
    if args.check_mycelium_health {
        if let Err(e) = manager.check_mycelium_health(&args.container).await {
            eprintln!("Warning: mycelium health check failed: {e}");
        }
    }

    if let Err(e) = manager.refresh_lan_address(&args.container).await {
        eprintln!("Warning: failed to ask the VM for its address: {e}");
    }

    let state = manager.get(&args.container)?;
    let json = serde_json::to_string_pretty(&state)?;
    println!("{json}");
    Ok(())
}
