//! LAN mode: the VM's TAP is a port of a bridge that the host already has, and
//! the VM is a machine of its own on that network.
//!
//! chvm does not manage that bridge: it never creates, configures or deletes it,
//! its addresses, routes or sysctls. It only adds its TAP and, for that TAP:
//!
//! ```text
//! bridge port T        BPDU guard and root block on
//!
//! ebtables nat PREROUTING, only frames from T
//!   source MAC is not the VM's                  DROP
//!   VLAN-tagged (802.1Q, 802.1ad)               DROP
//!   to a link-local address 01:80:c2:00:00:0x   DROP   STP, LACP, EAPOL, LLDP
//!   ARP, sender MAC is not the VM's             DROP
//!   ARP, sender is not IP                       DROP   static address only
//!   IPv4 from udp/67                            DROP   no DHCP server
//!   IPv4, source is not IP                      DROP   static address only
//!   IPv6 router advertisement or redirect       DROP
//!   IPv6 from udp/547                           DROP   no DHCPv6 server
//!
//! iptables and ip6tables filter FORWARD, only with br_netfilter
//!   bridge to bridge, in from T                 ACCEPT
//!   bridge to bridge, out to T                  ACCEPT
//! ```
//!
//! With `net.bridge.bridge-nf-call-iptables=1`, as Docker sets it, bridged
//! frames pass the FORWARD chain, and Docker's policy there is DROP. The ACCEPT
//! rules put the VM's frames back to where they are without br_netfilter. They
//! are added whatever the policy is, as it can change while the VM runs.

use tracing::{info, warn};

use super::bridge::{validate_bridge_name, DEFAULT_BRIDGE_IP};
use super::exec;
use super::ownership::{remove_tagged_rules, teardown_owned, NetworkOwnership};
use super::rules::{bare_ip, tap_device_name, vm_tag, Placement, Program, Rule};
use super::traits::*;
use crate::utils::run_cmd;
use crate::vm::state::LanConfig;

/// The bridge chvm creates for its own VMs, whatever another config calls it.
const CHVM_BRIDGE: &str = "chvm0";

/// Network backend of one VM in LAN mode.
pub struct LanNetwork {
    pub lan: LanConfig,
    /// The bridge of TAP mode, which cannot be used.
    pub chvm_bridge: String,
}

/// What chvm needs to know about a bridge of the host.
#[derive(Debug, PartialEq, Eq)]
pub struct HostBridge {
    mtu: u32,
    nf_call_iptables: bool,
    nf_call_ip6tables: bool,
}

/// Look at the bridge `name`, refusing what is not a usable bridge of the host.
pub fn check_bridge(name: &str, chvm_bridge: &str) -> anyhow::Result<HostBridge> {
    validate_bridge_name(name)?;
    let own = |reason: &str| {
        anyhow::anyhow!(
            "{name} is {reason}, which has no connection to a LAN: \
             use --network tap, or name a bridge of your own"
        )
    };
    if name == chvm_bridge || name == CHVM_BRIDGE {
        return Err(own("the bridge of chvm's tap mode"));
    }
    anyhow::ensure!(
        exec::device_exists(name),
        "the bridge {name} does not exist: LAN mode uses a bridge that you have set up \
         (see the user guide), chvm does not create one"
    );
    let link = exec::output("ip", &["-d", "-j", "link", "show", "dev", name])
        .map_err(|e| anyhow::anyhow!("cannot look at {name}: {e}"))?;
    let bridge = parse_link(name, &link)?;
    let addresses = exec::output("ip", &["-4", "-o", "addr", "show", "dev", name])
        .map_err(|e| anyhow::anyhow!("cannot look at {name}: {e}"))?;
    if addresses.split_whitespace().any(|a| a == DEFAULT_BRIDGE_IP) {
        return Err(own("a bridge of chvm's tap mode"));
    }
    Ok(bridge)
}

/// Parse the output of `ip -d -j link show dev <name>`.
fn parse_link(name: &str, json: &str) -> anyhow::Result<HostBridge> {
    let links: serde_json::Value = serde_json::from_str(json)?;
    let link = &links[0];
    anyhow::ensure!(
        link["linkinfo"]["info_kind"] == "bridge",
        "network interface {name} is not a Linux bridge. An Ethernet interface has to be \
         a port of a bridge first (see the user guide); Wi-Fi interfaces cannot be bridged"
    );
    let up = link["flags"]
        .as_array()
        .is_some_and(|flags| flags.iter().any(|flag| flag == "UP"));
    anyhow::ensure!(up, "the bridge {name} is down: bring it up first");
    let flag = |key: &str| link["linkinfo"]["info_data"][key] == 1;
    Ok(HostBridge {
        mtu: link["mtu"]
            .as_u64()
            .and_then(|mtu| u32::try_from(mtu).ok())
            .ok_or_else(|| anyhow::anyhow!("cannot tell the MTU of {name}"))?,
        nf_call_iptables: flag("nf_call_iptables"),
        nf_call_ip6tables: flag("nf_call_ip6tables"),
    })
}

/// Filters on the frames the VM sends. `address` is its static one, if any.
pub fn filter_rules(vm_id: &str, mac: &str, address: Option<&str>) -> Vec<Rule> {
    let tap = tap_device_name(vm_id);
    let ip = address.map(bare_ip);
    let mut specs = vec![
        format!("-i {tap} -s ! {mac} -j DROP"),
        format!("-p 802_1Q -i {tap} -j DROP"),
        format!("-p 0x88a8 -i {tap} -j DROP"),
        format!("-i {tap} -d 01:80:c2:00:00:00/ff:ff:ff:ff:ff:f0 -j DROP"),
        format!("-p ARP -i {tap} --arp-mac-src ! {mac} -j DROP"),
    ];
    specs.extend(ip.map(|ip| format!("-p ARP -i {tap} --arp-ip-src ! {ip} -j DROP")));
    specs.push(format!(
        "-p IPv4 -i {tap} --ip-proto udp --ip-sport 67 -j DROP"
    ));
    specs.extend(ip.map(|ip| format!("-p IPv4 -i {tap} --ip-src ! {ip} -j DROP")));
    specs.extend(["router-advertisement", "redirect"].map(|kind| {
        format!("-p IPv6 -i {tap} --ip6-proto ipv6-icmp --ip6-icmp-type {kind} -j DROP")
    }));
    specs.push(format!(
        "-p IPv6 -i {tap} --ip6-proto udp --ip6-sport 547 -j DROP"
    ));
    specs
        .iter()
        .map(|spec| Rule {
            program: Program::Ebtables,
            table: "nat",
            chain: "PREROUTING".into(),
            placement: Placement::Append,
            spec: spec.split_whitespace().map(String::from).collect(),
        })
        .collect()
}

/// Rules accepting the VM's bridged frames in `program`'s FORWARD chain, on top
/// so that no policy or rule of others drops them.
pub fn forward_rules(vm_id: &str, bridge: &str, program: Program) -> Vec<Rule> {
    let (tap, tag) = (tap_device_name(vm_id), vm_tag(vm_id));
    ["--physdev-in", "--physdev-out"]
        .iter()
        .map(|side| Rule {
            program,
            table: "filter",
            chain: "FORWARD".into(),
            placement: Placement::Insert(1),
            spec: format!(
                "-i {bridge} -o {bridge} -m physdev {side} {tap} --physdev-is-bridged \
                 -m comment --comment {tag} -j ACCEPT"
            )
            .split_whitespace()
            .map(String::from)
            .collect(),
        })
        .collect()
}

/// Whether the sysctl `net.bridge.<key>` of this network namespace is on.
fn bridge_sysctl(key: &str) -> bool {
    std::fs::read_to_string(format!("/proc/sys/net/bridge/{key}"))
        .is_ok_and(|value| value.trim() == "1")
}

#[async_trait::async_trait]
impl NetworkBackend for LanNetwork {
    fn name(&self) -> &str {
        "lan"
    }

    async fn setup_with(
        &self,
        config: &SetupConfig,
        _options: &SetupOptions,
    ) -> anyhow::Result<NetworkResult> {
        anyhow::ensure!(
            config.port_forwards.is_empty(),
            "a VM in LAN mode has an address of its own and publishes no ports"
        );
        // Leftovers of an interrupted start of this same VM.
        remove_tagged_rules(&config.vm_id)?.into_result()?;

        let bridge = check_bridge(&self.lan.bridge, &self.chvm_bridge)?;
        let mut ownership = NetworkOwnership {
            bridge: Some(self.lan.bridge.clone()),
            ..Default::default()
        };
        match self.install(config, &bridge, &mut ownership) {
            Ok(result) => Ok(result),
            Err(e) => {
                if let Err(undo) = teardown_owned(&config.vm_id, &ownership).into_result() {
                    warn!(vm_id = %config.vm_id, error = %undo, "Incomplete rollback of network setup");
                }
                Err(e)
            }
        }
    }

    async fn teardown(&self, vm_id: &str) -> anyhow::Result<()> {
        super::tap::TapNetwork.teardown(vm_id).await
    }
}

impl LanNetwork {
    fn install(
        &self,
        config: &SetupConfig,
        bridge: &HostBridge,
        ownership: &mut NetworkOwnership,
    ) -> anyhow::Result<NetworkResult> {
        let (vm_id, name) = (&config.vm_id, &self.lan.bridge);
        let mac = config
            .mac_address
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("the VM has no MAC address"))?;
        let tap = tap_device_name(vm_id);
        run_cmd("ip", &["tuntap", "add", "dev", &tap, "mode", "tap"])?;
        ownership.tap_device = Some(tap.clone());

        // A bridge without a MAC address of its own takes the lowest of its
        // ports, and one without an MTU of its own the smallest. Adding this
        // port must change neither.
        let tap_mac = host_side_mac();
        let mtu = bridge.mtu.to_string();
        run_cmd(
            "ip",
            &["link", "set", "dev", &tap, "address", &tap_mac, "mtu", &mtu],
        )?;

        let mut rules = Vec::new();
        if exec::ebtables_available() {
            rules.extend(filter_rules(vm_id, mac, self.lan.address.as_deref()));
        } else {
            warn!(vm_id = %vm_id, "ebtables not found: the guest can spoof addresses on the LAN and serve DHCP there");
        }
        for (program, sysctl, per_bridge) in [
            (
                Program::Iptables,
                "bridge-nf-call-iptables",
                bridge.nf_call_iptables,
            ),
            (
                Program::Ip6tables,
                "bridge-nf-call-ip6tables",
                bridge.nf_call_ip6tables,
            ),
        ] {
            if !per_bridge && !bridge_sysctl(sysctl) {
                continue;
            }
            if which::which(program.name()).is_ok() {
                rules.extend(forward_rules(vm_id, name, program));
            } else {
                warn!(vm_id = %vm_id, "{sysctl} is on but {} is not installed: a FORWARD policy of DROP would cut the VM off", program.name());
            }
        }
        for rule in rules {
            exec::add_rule(&rule)?;
            ownership
                .iptables_rules
                .push(rule.delete_command().to_string());
        }

        // Filters are in place; only now let traffic flow.
        run_cmd("ip", &["link", "set", "dev", &tap, "master", name])?;
        run_cmd(
            "ip",
            &[
                "link",
                "set",
                "dev",
                &tap,
                "type",
                "bridge_slave",
                "guard",
                "on",
                "root_block",
                "on",
            ],
        )?;
        run_cmd("ip", &["link", "set", "dev", &tap, "up"])?;

        info!(tap = %tap, bridge = %name, "LAN networking configured");
        Ok(NetworkResult {
            tap_device: Some(tap),
            mac_address: Some(mac.to_string()),
            ip_address: self.lan.address.clone(),
            gateway: self.lan.gateway.clone(),
            bridge: Some(name.clone()),
            mycelium_enabled: false,
            mycelium_peers: Vec::new(),
            mycelium_link: None,
            ownership: ownership.clone(),
        })
    }
}

/// MAC address for the host's end of a TAP. As high as a unicast address gets,
/// so that a bridge, which takes the lowest of its ports, keeps its own.
fn host_side_mac() -> String {
    let b: [u8; 4] = rand::random();
    format!("fe:ff:{:02x}:{:02x}:{:02x}:{:02x}", b[0], b[1], b[2], b[3])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::rules::RuleCommand;

    const VM: &str = "0123456789ab";
    const MAC: &str = "02:11:22:33:44:55";

    fn specs(rules: &[Rule]) -> Vec<String> {
        rules.iter().map(|r| r.spec.join(" ")).collect()
    }

    #[test]
    fn a_dhcp_vm_is_pinned_to_its_mac_and_serves_no_addresses() {
        assert_eq!(
            specs(&filter_rules(VM, MAC, None)),
            [
                "-i tap-01234567 -s ! 02:11:22:33:44:55 -j DROP",
                "-p 802_1Q -i tap-01234567 -j DROP",
                "-p 0x88a8 -i tap-01234567 -j DROP",
                "-i tap-01234567 -d 01:80:c2:00:00:00/ff:ff:ff:ff:ff:f0 -j DROP",
                "-p ARP -i tap-01234567 --arp-mac-src ! 02:11:22:33:44:55 -j DROP",
                "-p IPv4 -i tap-01234567 --ip-proto udp --ip-sport 67 -j DROP",
                "-p IPv6 -i tap-01234567 --ip6-proto ipv6-icmp --ip6-icmp-type router-advertisement -j DROP",
                "-p IPv6 -i tap-01234567 --ip6-proto ipv6-icmp --ip6-icmp-type redirect -j DROP",
                "-p IPv6 -i tap-01234567 --ip6-proto udp --ip6-sport 547 -j DROP",
            ]
        );
    }

    #[test]
    fn a_static_address_is_pinned_too() {
        let with = specs(&filter_rules(VM, MAC, Some("10.0.0.5/24")));
        let added: Vec<&String> = with
            .iter()
            .filter(|s| !specs(&filter_rules(VM, MAC, None)).contains(s))
            .collect();
        assert_eq!(
            added,
            [
                "-p ARP -i tap-01234567 --arp-ip-src ! 10.0.0.5 -j DROP",
                "-p IPv4 -i tap-01234567 --ip-src ! 10.0.0.5 -j DROP",
            ]
        );
    }

    #[test]
    fn every_rule_concerns_only_the_vms_tap_and_can_be_removed() {
        let mut rules = filter_rules(VM, MAC, Some("10.0.0.5/24"));
        rules.extend(forward_rules(VM, "br0", Program::Iptables));
        rules.extend(forward_rules(VM, "br0", Program::Ip6tables));
        for rule in rules {
            let spec = &rule.spec;
            assert!(
                spec.windows(2).any(|w| {
                    matches!(w[0].as_str(), "-i" | "--physdev-in" | "--physdev-out")
                        && w[1] == "tap-01234567"
                }),
                "{spec:?}"
            );
            let delete = rule.delete_command();
            let record = delete.to_string();
            assert_eq!(
                RuleCommand::parse_owned_delete(&record, VM),
                Some(delete),
                "{record}"
            );
            assert_eq!(
                RuleCommand::parse_owned_delete(&record, "ffffffffffff"),
                None
            );
        }
    }

    #[test]
    fn only_a_bridge_that_is_up_will_do() {
        let link = r#"[{"ifname":"br0","flags":["BROADCAST","UP"],"mtu":9000,
            "linkinfo":{"info_kind":"bridge","info_data":{"nf_call_iptables":1}}}]"#;
        assert_eq!(
            parse_link("br0", link).unwrap(),
            HostBridge {
                mtu: 9000,
                nf_call_iptables: true,
                nf_call_ip6tables: false,
            }
        );
        let down = link.replace(",\"UP\"", "");
        assert!(parse_link("br0", &down)
            .unwrap_err()
            .to_string()
            .contains("down"));
        for other in [
            r#"[{"mtu":1500,"flags":["UP"]}]"#,
            &link.replace("\"bridge\"", "\"veth\""),
        ] {
            let error = parse_link("br0", other).unwrap_err().to_string();
            assert!(error.contains("not a Linux bridge"), "{error}");
        }
    }

    #[test]
    fn chvms_own_bridge_is_refused() {
        for name in ["chvm0", "mybr0"] {
            let error = check_bridge(name, "mybr0").unwrap_err().to_string();
            assert!(error.contains("tap mode"), "{error}");
        }
    }

    #[test]
    fn the_host_side_mac_is_a_local_unicast_one() {
        let mac = host_side_mac();
        assert!(mac.starts_with("fe:ff:") && mac.len() == 17, "{mac}");
    }
}
