use std::path::Path;

use tracing::{info, warn};

use crate::network::exec::{self, Removal};
use crate::network::rules::{
    bridge_chains, bridge_rules, legacy_bridge_rules, loopback_guard_rules,
};
use crate::utils::run_cmd;

pub const DEFAULT_BRIDGE_IP: &str = "192.168.200.1/24";
pub const DEFAULT_SUBNET: &str = "192.168.200.0/24";
/// Prefix used when assigning VM IPs on the bridge subnet.
pub const SUBNET_PREFIX: &str = "192.168.200";
/// Gateway IP for VMs on the bridge subnet.
pub const GATEWAY: &str = "192.168.200.1";

/// Bring the bridge and everything it depends on into the intended state.
///
/// Every step checks before it changes, so this runs on each VM start and
/// repairs whatever a firewall reload, a sysctl reset or an interrupted
/// earlier setup has undone.
pub fn ensure_bridge(name: &str) -> anyhow::Result<()> {
    validate_bridge_name(name)?;
    if !exec::device_exists(name) {
        check_subnet_is_free(name)?;
        info!(bridge = name, "Creating bridge");
        run_cmd("ip", &["link", "add", name, "type", "bridge"])?;
    } else if ip_output(&["-o", "link", "show", "dev", name, "type", "bridge"])?.is_empty() {
        anyhow::bail!("network interface {name} exists but is not a bridge");
    }

    pin_mac(name)?;

    let addresses = ip_output(&["-4", "-o", "addr", "show", "dev", name])?;
    if !addresses
        .split_whitespace()
        .any(|token| token == DEFAULT_BRIDGE_IP)
    {
        check_subnet_is_free(name)?;
        run_cmd("ip", &["addr", "add", DEFAULT_BRIDGE_IP, "dev", name])?;
    }

    // Before the link comes up: the host must not speak IPv6 to guests. This
    // drops whatever they send to the host or through it, to any of its
    // addresses, and needs no firewall tool.
    disable_ipv6(name)?;
    run_cmd("ip", &["link", "set", name, "up"])?;

    exec::write_sysctl("net/ipv4/ip_forward", "1")?;

    for chain in bridge_chains(name) {
        exec::ensure_chain(&chain)?;
    }
    for rule in bridge_rules(name) {
        exec::ensure_rule(&rule)?;
    }
    // Last, so that upgrading never leaves a gap without the new rules.
    for rule in legacy_bridge_rules(name) {
        let command = rule.delete_command();
        let removal = exec::remove_rule(&command)
            .map_err(|e| anyhow::anyhow!("failed to remove outdated firewall rule: {e}"))?;
        if removal == Removal::Removed {
            warn!(
                rule = %command,
                "Replaced a rule of an older chvm; restart VMs it started to restore their published ports"
            );
        }
    }
    Ok(())
}

/// Make the bridge keep its MAC address. Until one has been set, a bridge takes
/// the lowest of its ports, so that every VM that starts or stops may change it,
/// and the others send to the old address until they resolve the gateway anew.
/// Where udev sets one, this changes nothing.
fn pin_mac(name: &str) -> anyhow::Result<()> {
    let link = ip_output(&["-o", "link", "show", "dev", name])?;
    let mac = mac_of(&link).ok_or_else(|| anyhow::anyhow!("{name} has no MAC address"))?;
    run_cmd("ip", &["link", "set", "dev", name, "address", mac])?;
    Ok(())
}

/// The MAC address in the output of `ip -o link show`.
fn mac_of(link: &str) -> Option<&str> {
    let mut words = link.split_whitespace();
    words.find(|word| *word == "link/ether")?;
    words.next()
}

/// Turn IPv6 off on the bridge: chvm uses none, and guests could otherwise
/// reach services of the host that listen on `[::]` through link-local
/// addresses. The keys are missing if the kernel runs without IPv6.
fn disable_ipv6(name: &str) -> anyhow::Result<()> {
    for (key, value) in [("accept_ra", "0"), ("disable_ipv6", "1")] {
        let key = format!("net/ipv6/conf/{name}/{key}");
        if Path::new("/proc/sys").join(&key).exists() {
            exec::write_sysctl(&key, value)?;
        }
    }
    Ok(())
}

/// The bridge name comes from the configuration file and ends up in interface
/// names (15 bytes at most), firewall rules (where a trailing `+` would be a
/// wildcard) and `/proc/sys` paths.
pub(super) fn validate_bridge_name(name: &str) -> anyhow::Result<()> {
    let valid = (1..=15).contains(&name.len())
        && !name.starts_with(['-', '.'])
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    anyhow::ensure!(
        valid,
        "invalid bridge name {name:?}: use 1-15 letters, digits, '-', '_' or '.'"
    );
    Ok(())
}

fn ip_output(args: &[&str]) -> anyhow::Result<String> {
    exec::output("ip", args).map_err(|e| anyhow::anyhow!("ip {} failed: {e}", args.join(" ")))
}

/// Fail if the host already routes any part of the VM subnet elsewhere.
///
/// Only consulted before the address is assigned: afterwards the conflict, if
/// any, exists already and must not keep the bridge from being repaired.
fn check_subnet_is_free(bridge: &str) -> anyhow::Result<()> {
    let routes = ip_output(&["-4", "-o", "route", "show"])?;
    if let Some(route) = conflicting_route(&routes, bridge) {
        anyhow::bail!(
            "the VM subnet {DEFAULT_SUBNET} overlaps an existing route on this host: `{route}`. \
             VM networking would cut off that network; remove the route (VPN, other bridge) or \
             use `--network none`"
        );
    }
    Ok(())
}

/// First route in `ip -4 -o route show` output that overlaps the VM subnet.
fn conflicting_route<'a>(routes: &'a str, bridge: &str) -> Option<&'a str> {
    let (subnet, subnet_len) = parse_ipv4_net(DEFAULT_SUBNET)?;
    routes.lines().map(str::trim).find(|route| {
        let tokens: Vec<&str> = route.split_whitespace().collect();
        if tokens.windows(2).any(|w| w == ["dev", bridge]) {
            return false;
        }
        // The destination may follow a type such as `unreachable`.
        let Some((net, len)) = tokens.iter().take(2).find_map(|t| parse_ipv4_net(t)) else {
            return false; // `default via ...`
        };
        // 0.0.0.0/1 + 128.0.0.0/1 is how VPNs spell a default route.
        if len <= 1 {
            return false;
        }
        let mask = u32::MAX << (32 - len.min(subnet_len));
        net & mask == subnet & mask
    })
}

/// Parse `a.b.c.d[/len]` as printed by `ip route` (no suffix means /32).
fn parse_ipv4_net(text: &str) -> Option<(u32, u32)> {
    let (addr, len) = text.split_once('/').unwrap_or((text, "32"));
    let len: u32 = len.parse().ok().filter(|len| *len <= 32)?;
    let addr: std::net::Ipv4Addr = addr.parse().ok()?;
    Some((addr.into(), len))
}

/// Let connections to 127.0.0.1 on the host be forwarded to guests on `bridge`.
///
/// Such a connection keeps its 127.0.0.1 source while being routed out of the
/// bridge, and its reply has 127.0.0.1 as destination again while being routed
/// in from the bridge. The kernel drops both as martians unless the bridge has
/// `route_localnet`. Only the bridge needs it: the value is ORed with `all`,
/// and loopback traffic on `lo` is never subject to that check.
///
/// `route_localnet` alone would also let guests address the host's
/// loopback-only services, so the guard rules are installed first.
pub fn enable_localhost_forwarding(bridge: &str) -> anyhow::Result<()> {
    for rule in loopback_guard_rules() {
        exec::ensure_rule(&rule)?;
    }
    exec::write_sysctl(&format!("net/ipv4/conf/{bridge}/route_localnet"), "1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bridge_constants() {
        assert_eq!(DEFAULT_BRIDGE_IP, "192.168.200.1/24");
        assert_eq!(DEFAULT_SUBNET, "192.168.200.0/24");
        assert_eq!(SUBNET_PREFIX, "192.168.200");
        assert_eq!(GATEWAY, "192.168.200.1");
    }

    #[test]
    fn bridge_names_are_validated() {
        for name in ["chvm0", "br-lan.10", "123456789012345"] {
            assert!(validate_bridge_name(name).is_ok(), "{name}");
        }
        for name in ["", "1234567890123456", "../x", "-x", "br+", "a b", "a/b"] {
            assert!(validate_bridge_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn overlapping_routes_are_reported() {
        let conflict = |route: &str| conflicting_route(route, "chvm0").is_some();
        assert!(conflict(
            "192.168.200.0/24 dev virbr1 proto kernel scope link src 192.168.200.1"
        ));
        assert!(conflict("192.168.0.0/16 via 10.8.0.1 dev tun0"));
        assert!(conflict("192.168.200.77 dev wg0 scope link"));
        assert!(conflict("unreachable 192.168.200.0/25"));

        assert!(!conflict("default via 10.0.0.1 dev eth0 proto dhcp"));
        assert!(!conflict("0.0.0.0/1 via 10.8.0.1 dev tun0"));
        assert!(!conflict("192.168.1.0/24 dev eth0 proto kernel"));
        assert!(!conflict("192.168.201.0/24 dev eth0"));
        // Our own bridge's route is no conflict.
        assert!(!conflict(
            "192.168.200.0/24 dev chvm0 proto kernel scope link src 192.168.200.1"
        ));
        assert!(!conflict(""));
    }

    #[test]
    fn test_subnet_prefix_matches_gateway() {
        assert!(GATEWAY.starts_with(SUBNET_PREFIX));
    }

    #[test]
    fn test_default_bridge_ip_format() {
        assert!(DEFAULT_BRIDGE_IP.contains("/24"));
        assert!(DEFAULT_BRIDGE_IP.starts_with(SUBNET_PREFIX));
    }

    #[test]
    fn test_default_subnet_format() {
        assert!(DEFAULT_SUBNET.ends_with(".0/24"));
        assert!(DEFAULT_SUBNET.starts_with(SUBNET_PREFIX));
    }
}
