//! LAN mode as a part of a VM's life: what it is created with, what its guest
//! is told, and which address it has. The host's side is in
//! [`crate::network::lan`].

use std::net::Ipv4Addr;
use std::time::Duration;

use tracing::debug;

use crate::config::Config;
use crate::error::{ChvmError, Result};
use crate::network;
use crate::vm::manager::VmManager;
use crate::vm::state::{LanConfig, NetworkMode, RuntimeState, VmState};
use crate::vsock::proxy::guest_address;

/// How long a guest may take to say which address it has.
const ADDRESS_TIMEOUT: Duration = Duration::from_secs(2);

/// What `create` is asked for about LAN mode.
#[derive(Debug, Clone, Default)]
pub struct LanOptions {
    pub bridge: Option<String>,
    /// Static address with prefix length.
    pub address: Option<String>,
    pub gateway: Option<String>,
}

impl LanOptions {
    /// The LAN settings of a VM with network `mode`, refusing what does not fit.
    pub fn resolve(&self, mode: NetworkMode, config: &Config) -> Result<Option<LanConfig>> {
        let usage = |message: String| Err(ChvmError::Usage(message));
        if mode != NetworkMode::Lan {
            let given = [
                ("--bridge", &self.bridge),
                ("--ip", &self.address),
                ("--gateway", &self.gateway),
            ];
            return match given.iter().find(|(_, value)| value.is_some()) {
                Some((flag, _)) => usage(format!(
                    "{flag} needs --network lan, but the network mode is {mode}"
                )),
                None => Ok(None),
            };
        }
        let Some(bridge) = self.bridge.clone().or_else(|| config.lan_bridge.clone()) else {
            return usage(
                "--network lan needs the bridge of your host to join: \
                 add --bridge NAME, or set lan_bridge in the config"
                    .into(),
            );
        };

        let address = match &self.address {
            Some(address) => Some(parse_address(address).map_err(ChvmError::Usage)?),
            None => None,
        };
        let gateway = match &self.gateway {
            None => None,
            Some(gateway) => {
                let Some((ip, prefix)) = address else {
                    return usage("--gateway needs --ip: with DHCP the server says it".into());
                };
                let Ok(gateway) = gateway.parse::<Ipv4Addr>() else {
                    return usage(format!(
                        "invalid --gateway {gateway:?}: not an IPv4 address"
                    ));
                };
                let mask = u32::MAX << (32 - prefix);
                if u32::from(gateway) & mask != u32::from(ip) & mask || gateway == ip {
                    return usage(format!(
                        "--gateway {gateway} has to be another address of the network of --ip {ip}/{prefix}"
                    ));
                }
                Some(gateway.to_string())
            }
        };
        Ok(Some(LanConfig {
            bridge,
            address: address.map(|(ip, prefix)| format!("{ip}/{prefix}")),
            gateway,
        }))
    }
}

/// An address of one host with its prefix length, such as `10.0.0.5/24`.
pub fn parse_address(text: &str) -> std::result::Result<(Ipv4Addr, u8), String> {
    let invalid = |why: &str| format!("invalid address {text:?}: {why}");
    let (ip, prefix) = text
        .split_once('/')
        .ok_or_else(|| invalid("give the prefix length too, such as 10.0.0.5/24"))?;
    let ip: Ipv4Addr = ip.parse().map_err(|_| invalid("not an IPv4 address"))?;
    let prefix: u8 = (prefix.parse().ok())
        .filter(|prefix| (1..=32).contains(prefix))
        .ok_or_else(|| invalid("the prefix length is 1 to 32"))?;
    let first = ip.octets()[0];
    if first == 0 || first == 127 || first >= 224 {
        return Err(invalid("not an address a host can have"));
    }
    let host_bits = u32::MAX.checked_shr(prefix.into()).unwrap_or(0);
    let host = u32::from(ip) & host_bits;
    if prefix <= 30 && (host == 0 || host == host_bits) {
        return Err(invalid("this is the network's own or broadcast address"));
    }
    Ok((ip, prefix))
}

/// A random locally administered unicast MAC address. Unlike those of the other
/// modes, it is on a network shared with other hosts, so more of it is random.
pub fn generate_mac() -> String {
    let b: [u8; 5] = rand::random();
    format!(
        "02:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        b[0], b[1], b[2], b[3], b[4]
    )
}

/// Kernel parameter telling the guest to get its address with DHCP, under the
/// name of the VM; empty for a static address.
pub(crate) fn dhcp_param(lan: Option<&LanConfig>, vm_name: &str) -> String {
    match lan {
        Some(lan) if lan.address.is_none() => format!(" chvm.dhcp={}", host_name(vm_name)),
        _ => String::new(),
    }
}

/// A VM name as a DNS label.
fn host_name(vm_name: &str) -> String {
    let label: String = vm_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(63)
        .collect();
    match label.trim_matches('-') {
        "" => "chvm".into(),
        label => label.into(),
    }
}

/// Whether only the guest knows the address of this VM.
fn has_leased_address(state: &RuntimeState) -> bool {
    state.status == VmState::Running
        && (state.vm_config.network.lan.as_ref()).is_some_and(|lan| lan.address.is_none())
}

impl VmManager {
    /// Ask a running LAN VM with DHCP which address it has, and record that.
    /// A guest that does not answer, or a VM that is busy, keeps what is on
    /// record.
    pub async fn refresh_lan_address(&mut self, id_or_name: &str) -> Result<()> {
        let probed = self.state_store.resolve_clone(id_or_name)?;
        if !has_leased_address(&probed) {
            return Ok(());
        }
        let Some(socket) = probed.vm_config.vsock_socket_path() else {
            return Ok(());
        };
        let address = match tokio::time::timeout(ADDRESS_TIMEOUT, guest_address(&socket)).await {
            // Not to be trusted: keep only what is an address.
            Ok(Ok(address)) => address.filter(|a| parse_address(a).is_ok()),
            _ => {
                debug!(vm_id = %probed.id, "The guest does not tell its address");
                return Ok(());
            }
        };
        let Some(_op) = network::gc::try_vm_op_lock(&self.paths.vms, &probed.id)? else {
            return Ok(());
        };
        let Some(mut state) = self.state_store.reload_vm(&probed.id)? else {
            return Ok(());
        };
        if !has_leased_address(&state) || state.vmm_pid != probed.vmm_pid {
            return Ok(());
        }
        match state.network_state {
            Some(ref mut network) if network.ip_address != address => {
                network.ip_address = address;
                self.state_store.save(&state)
            }
            _ => Ok(()),
        }
    }

    /// [`Self::refresh_lan_address`] for every VM.
    pub async fn refresh_lan_addresses(&mut self) -> Result<()> {
        let ids: Vec<String> = (self.state_store.list().into_iter())
            .filter(|state| has_leased_address(state))
            .map(|state| state.id.clone())
            .collect();
        for id in ids {
            self.refresh_lan_address(&id).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(bridge: Option<&str>, ip: Option<&str>, gateway: Option<&str>) -> LanOptions {
        LanOptions {
            bridge: bridge.map(Into::into),
            address: ip.map(Into::into),
            gateway: gateway.map(Into::into),
        }
    }

    #[test]
    fn the_flags_need_lan_mode_and_lan_mode_needs_a_bridge() {
        let config = Config::default();
        for mode in [NetworkMode::Tap, NetworkMode::Mycelium, NetworkMode::None] {
            assert_eq!(
                options(None, None, None).resolve(mode, &config).unwrap(),
                None
            );
            for (given, flag) in [
                (options(Some("br0"), None, None), "--bridge"),
                (options(None, Some("10.0.0.5/24"), None), "--ip"),
                (options(None, None, Some("10.0.0.1")), "--gateway"),
            ] {
                let error = given.resolve(mode, &config).unwrap_err().to_string();
                assert!(error.contains(flag), "{error}");
            }
        }
        let lan = NetworkMode::Lan;
        let error = options(None, None, None).resolve(lan, &config).unwrap_err();
        assert!(error.to_string().contains("lan_bridge"), "{error}");

        let config = Config {
            lan_bridge: Some("br1".into()),
            ..Config::default()
        };
        let resolved = options(None, None, None).resolve(lan, &config).unwrap();
        assert_eq!(resolved.unwrap().bridge, "br1");
        let resolved = options(Some("br2"), None, None).resolve(lan, &config);
        assert_eq!(resolved.unwrap().unwrap().bridge, "br2");
    }

    #[test]
    fn static_addresses_and_gateways_are_checked() {
        let resolve = |ip, gateway| {
            options(Some("br0"), ip, gateway).resolve(NetworkMode::Lan, &Config::default())
        };
        let lan = resolve(Some("10.0.0.5/24"), Some("10.0.0.1"))
            .unwrap()
            .unwrap();
        assert_eq!(lan.address.as_deref(), Some("10.0.0.5/24"));
        assert_eq!(lan.gateway.as_deref(), Some("10.0.0.1"));
        assert!(resolve(Some("10.0.0.5/32"), None).is_ok());
        for (ip, gateway) in [
            (Some("10.0.0.5"), None),
            (Some("10.0.0.5/0"), None),
            (Some("10.0.0.5/33"), None),
            (Some("10.0.0.0/24"), None),
            (Some("10.0.0.255/24"), None),
            (Some("127.0.0.2/8"), None),
            (Some("224.0.0.1/24"), None),
            (Some("fd00::1/64"), None),
            (Some("10.0.0.5/24 x"), None),
            (None, Some("10.0.0.1")),
            (Some("10.0.0.5/24"), Some("10.0.1.1")),
            (Some("10.0.0.5/24"), Some("10.0.0.5")),
            (Some("10.0.0.5/24"), Some("gw")),
        ] {
            assert!(resolve(ip, gateway).is_err(), "{ip:?} {gateway:?}");
        }
    }

    #[test]
    fn mac_addresses_are_local_unicast_and_differ() {
        let (one, two) = (generate_mac(), generate_mac());
        assert!(one.starts_with("02:") && one.len() == 17, "{one}");
        assert_ne!(one, two);
    }

    #[test]
    fn only_dhcp_guests_are_told_their_name() {
        let mut lan = LanConfig {
            bridge: "br0".into(),
            address: None,
            gateway: None,
        };
        assert_eq!(dhcp_param(Some(&lan), "web_1.x"), " chvm.dhcp=web-1-x");
        assert_eq!(dhcp_param(Some(&lan), "_"), " chvm.dhcp=chvm");
        lan.address = Some("10.0.0.5/24".into());
        assert_eq!(dhcp_param(Some(&lan), "web"), "");
        assert_eq!(dhcp_param(None, "web"), "");
    }
}
