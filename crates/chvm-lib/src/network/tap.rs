use std::collections::HashSet;
use std::process::Command;

use tracing::{info, warn};

use crate::error::Result;
use crate::network::ownership::{remove_tagged_rules, teardown_owned, NetworkOwnership};
use crate::network::ports::validate_port_forwards;
use crate::network::rules::{
    anti_spoof_rules, bare_ip, legacy_port_forward_rules, peer_access_rules, port_forward_rules,
    tap_device_name,
};
use crate::network::traits::*;
use crate::network::{bridge, exec};
use crate::utils::run_cmd;

const DEFAULT_BRIDGE: &str = "chvm0";

/// TAP networking backend.
pub struct TapNetwork;

#[async_trait::async_trait]
impl NetworkBackend for TapNetwork {
    fn name(&self) -> &str {
        "tap"
    }

    async fn setup_with(
        &self,
        config: &SetupConfig,
        options: &SetupOptions,
    ) -> anyhow::Result<NetworkResult> {
        validate_port_forwards(&config.port_forwards)?;

        // Leftovers of an interrupted start of this same VM.
        remove_tagged_rules(&config.vm_id)?.into_result()?;

        let bridge_name = config.bridge.as_deref().unwrap_or(DEFAULT_BRIDGE);
        let mut ownership = NetworkOwnership {
            bridge: Some(bridge_name.to_string()),
            ..Default::default()
        };
        match install(config, options, bridge_name, &mut ownership) {
            Ok(result) => Ok(result),
            Err(e) => {
                if let Err(undo) = teardown_owned(&config.vm_id, &ownership).into_result() {
                    warn!(vm_id = %config.vm_id, error = %undo, "Incomplete rollback of network setup");
                }
                Err(e)
            }
        }
    }

    async fn teardown(&self, config: &TeardownConfig) -> anyhow::Result<()> {
        let device = NetworkOwnership {
            tap_device: Some(tap_device_name(&config.vm_id)),
            ..Default::default()
        };
        let device_result = teardown_owned(&config.vm_id, &device).into_result();

        if let Some(ref ip) = config.ip_address {
            for rule in legacy_port_forward_rules(ip, &config.port_forwards) {
                if let Err(e) = exec::remove_rule(&rule.delete_command()) {
                    warn!(vm_id = %config.vm_id, error = %e, "Failed to remove legacy port forward rule");
                }
            }
        }

        remove_tagged_rules(&config.vm_id)?.into_result()?;
        device_result
    }
}

/// Install everything one VM needs, recording each resource in `ownership` as
/// soon as it exists so the caller can roll back from any point.
fn install(
    config: &SetupConfig,
    options: &SetupOptions,
    bridge_name: &str,
    ownership: &mut NetworkOwnership,
) -> anyhow::Result<NetworkResult> {
    let tap_device = tap_device_name(&config.vm_id);

    // Create TAP device
    run_cmd("ip", &["tuntap", "add", "dev", &tap_device, "mode", "tap"])?;
    ownership.tap_device = Some(tap_device.clone());

    // Ensure bridge
    bridge::ensure_bridge(bridge_name)?;

    // Prefer the manager-assigned guest IP. Fall back to local discovery only if absent.
    let ip_address = match config.ip_address.clone() {
        Some(ip) => ip,
        None => {
            let instance_num = find_unused_ip(bridge_name)?;
            format!("{}.{}/24", bridge::SUBNET_PREFIX, instance_num)
        }
    };
    ownership.ip_address = Some(ip_address.clone());
    let gateway = config
        .gateway
        .clone()
        .unwrap_or_else(|| bridge::GATEWAY.to_string());

    // The address may have belonged to another VM until just now; without this
    // the host keeps sending to that VM's MAC until the entry expires.
    run_cmd(
        "ip",
        &[
            "neigh",
            "flush",
            "to",
            bare_ip(&ip_address),
            "dev",
            bridge_name,
        ],
    )?;

    let mut rules = Vec::new();
    if exec::ebtables_available() {
        rules.extend(anti_spoof_rules(
            &config.vm_id,
            &ip_address,
            config.mac_address.as_deref(),
        ));
    } else {
        warn!(vm_id = %config.vm_id, "ebtables not found: the guest can spoof addresses of other VMs");
    }
    if !options.isolated {
        rules.extend(peer_access_rules(&config.vm_id, bridge_name, &ip_address));
    }
    rules.extend(port_forward_rules(
        &config.vm_id,
        bridge_name,
        &ip_address,
        &config.port_forwards,
    ));
    for rule in rules {
        exec::add_rule(&rule)?;
        ownership
            .iptables_rules
            .push(rule.delete_command().to_string());
    }
    if !config.port_forwards.is_empty() {
        bridge::enable_localhost_forwarding(bridge_name)?;
    }

    // Filters are in place; only now let traffic flow.
    attach_tap(&tap_device, bridge_name, options.isolated)?;

    info!(
        tap = %tap_device,
        ip = %ip_address,
        gateway = %gateway,
        "TAP networking configured"
    );

    Ok(NetworkResult {
        tap_device: Some(tap_device),
        mac_address: config.mac_address.clone(),
        ip_address: Some(ip_address),
        gateway: Some(gateway),
        bridge: Some(bridge_name.to_string()),
        mycelium_enabled: false,
        mycelium_peers: Vec::new(),
        ownership: ownership.clone(),
    })
}

/// Make `tap` a port of `bridge` and bring it up. Isolated ports exchange
/// frames with the bridge itself, but not with each other.
pub(super) fn attach_tap(tap: &str, bridge: &str, isolated: bool) -> anyhow::Result<()> {
    run_cmd("ip", &["link", "set", "dev", tap, "master", bridge])?;
    let isolated = if isolated { "on" } else { "off" };
    run_cmd(
        "ip",
        &[
            "link",
            "set",
            "dev",
            tap,
            "type",
            "bridge_slave",
            "isolated",
            isolated,
        ],
    )?;
    run_cmd("ip", &["link", "set", "dev", tap, "up"])
}

/// Find the first unused IP address in the subnet (2-254).
/// Parses IPs currently assigned to TAPs on the bridge to avoid collisions.
fn find_unused_ip(bridge: &str) -> Result<u16> {
    let used = get_used_ips(bridge);
    // .1 is the gateway, start from .2
    for i in 2u16..255 {
        if !used.contains(&i) {
            return Ok(i);
        }
    }
    Err(crate::error::ChvmError::NetworkError(format!(
        "no free IP in subnet for bridge {bridge}"
    )))
}

/// Get the set of IP last-octet values currently in use on TAPs attached to the bridge.
fn get_used_ips(bridge: &str) -> HashSet<u16> {
    let mut used = HashSet::new();
    let output = Command::new("ip")
        .args(["-4", "-o", "addr", "show"])
        .output();

    if let Ok(out) = output {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            // Also check which devices are on this bridge
            let bridge_devs = get_bridge_devices(bridge);
            for line in stdout.lines() {
                // Format: "N: dev    inet A.B.C.D/M ..."
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 4 {
                    let dev = parts[1].trim_end_matches(':');
                    if bridge_devs.contains(dev) || dev.starts_with("tap-") {
                        // Parse the IP
                        let addr = parts[3];
                        if let Some(ip) = addr.split('/').next() {
                            if ip.starts_with(&format!("{}.", bridge::SUBNET_PREFIX)) {
                                if let Some(last) = ip.rsplit('.').next() {
                                    if let Ok(n) = last.parse::<u16>() {
                                        used.insert(n);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Also count the gateway as used
    used.insert(1);
    used
}

/// Get devices attached to a bridge.
fn get_bridge_devices(bridge: &str) -> HashSet<String> {
    let mut devs = HashSet::new();
    let output = Command::new("ip")
        .args(["link", "show", "master", bridge])
        .output();

    if let Ok(out) = output {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            for line in stdout.lines() {
                // Lines starting with a number have device names
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 && parts[0].ends_with(':') {
                    let dev = parts[1].trim_end_matches(':');
                    devs.insert(dev.to_string());
                }
            }
        }
    }
    devs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_unused_ip_empty_bridge() {
        let used = HashSet::new();
        let mut used_with_gateway = used.clone();
        used_with_gateway.insert(1);

        let ip = find_unused_ip("nonexistent-bridge").unwrap();
        assert!((2..255).contains(&ip));
    }

    #[test]
    fn test_get_used_ips_includes_gateway() {
        let used = get_used_ips("nonexistent-bridge");
        assert!(
            used.contains(&1),
            "Gateway IP (.1) should always be marked as used"
        );
    }

    #[test]
    fn test_tap_network_backend_name() {
        let tap = TapNetwork;
        assert_eq!(tap.name(), "tap");
    }

    #[test]
    fn test_default_bridge_constant() {
        assert_eq!(DEFAULT_BRIDGE, "chvm0");
    }
}
