use std::process::{Command, Stdio};
use std::time::Duration;

use crate::process;

const RESTART_DELAY: Duration = Duration::from_secs(2);
const SPAWN_RETRIES: u32 = 5;

/// Configuration needed to spawn and supervise the mycelium daemon.
pub struct MyceliumConfig {
    pub binary: String,
    pub args: Vec<String>,
}

/// Parse kernel cmdline for mycelium configuration and return a `MyceliumConfig`
/// if mycelium peers are configured. Does not spawn the process.
pub fn setup_mycelium() -> Result<Option<MyceliumConfig>, Box<dyn std::error::Error>> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let mut peers = None;
    let mut key_path = None;

    for part in cmdline.split_whitespace() {
        if let Some(val) = part.strip_prefix("chvm.mycelium_peer=") {
            peers = Some(val.to_string());
        }
        if let Some(val) = part.strip_prefix("chvm.mycelium_key=") {
            key_path = Some(val.to_string());
        }
    }

    let peers = match peers {
        Some(p) => p,
        None => return Ok(None),
    };

    let mycelium_bin =
        crate::helpers::find_binary("mycelium", &[]).ok_or("mycelium binary not found")?;

    std::fs::create_dir_all("/etc/mycelium")?;
    let key = key_path.unwrap_or_else(|| "/etc/mycelium/priv_key.bin".to_string());

    let mut args = vec![
        "--key-file".to_string(),
        key,
        "--tun-name".to_string(),
        "mycelium".to_string(),
        "--disable-quic".to_string(),
    ];

    for peer in peers.split(',') {
        let peer = peer.trim();
        if !peer.is_empty() {
            args.push("--peers".into());
            args.push(peer.to_string());
        }
    }

    println!("[init] Mycelium configured with peers: {peers}");

    Ok(Some(MyceliumConfig {
        binary: mycelium_bin,
        args,
    }))
}

/// Run the mycelium daemon and restart it whenever it exits. Returns when it
/// cannot be started, or when the VM is shutting down.
pub fn supervise(config: &MyceliumConfig) {
    let mut failures = 0;
    loop {
        println!("[init] Starting mycelium...");
        let mut cmd = Command::new(&config.binary);
        cmd.args(&config.args)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        match process::spawn(&mut cmd, process::Kind::Normal) {
            Ok(child) => {
                failures = 0;
                let pid = child.pid();
                println!("[init] Mycelium started (PID {pid})");
                let code = child.wait();
                eprintln!("[init] Mycelium (PID {pid}) exited ({code}), scheduling restart...");
            }
            Err(_) if process::is_shutting_down() => return,
            Err(e) => {
                failures += 1;
                eprintln!("[init] Mycelium spawn attempt {failures}/{SPAWN_RETRIES} failed: {e}");
                if failures >= SPAWN_RETRIES {
                    eprintln!("[init] Giving up on mycelium");
                    return;
                }
            }
        }
        std::thread::sleep(RESTART_DELAY);
    }
}
