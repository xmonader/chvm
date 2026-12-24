//! `--network mycelium-host`: a VM uses the mycelium node of the host.
//!
//! A mycelium node owns the /64 of its address and hands every packet for it to
//! its TUN device, so the host can route single addresses of it to VMs. The VM
//! gets the normal TAP network plus a second NIC with one such address.
//!
//! The second NIC is a routed TAP, not a bridge port: routes and neighbour
//! entries are per device, so no VM can claim the address of another, and
//! everything a guest sends passes the host's firewall. For TAP `T`, VM address
//! `A` with MAC `M`, the node's TUN `U` and its prefix `P/64`, all rules tagged
//! `chvm:ID`:
//!
//! ```text
//! T: host address fe80::1 only, route A/128 dev T, ARP ignored
//! ip -6 rule iif T to 400::/7 -> table of T: 400::/7 dev U
//!
//! iptables  raw PREROUTING   from T                        DROP   (no IPv4)
//! ip6tables raw PREROUTING   from T, MAC is not M          DROP
//!                            from T, source is not A       DROP
//!                            from T, ND for fe80::1        ACCEPT
//!                            from T, to any host address   DROP
//!                            from T, to outside 400::/7    DROP
//!                            from T, to P/64               DROP
//! ip6tables INPUT            from T, ND for fe80::1        ACCEPT
//!                            from T                        DROP
//! ip6tables FORWARD          T -> U                        ACCEPT
//!                            from T                        DROP
//!                            U -> T, replies               ACCEPT
//!                            U -> T, to A, exposed ports   ACCEPT
//!                            to T                          DROP
//! ```
//!
//! IPv6 forwarding must be on already. chvm does not switch it on: that changes
//! how the whole host takes router advertisements and routes.

use std::net::Ipv6Addr;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::network::exec::{self, Removal};
use crate::network::ownership::{remove_tagged_rules, teardown_owned};
use crate::network::rules::{vm_tag, Placement, Program, Rule};
use crate::network::tap::TapNetwork;
use crate::network::traits::*;
use crate::utils::run_cmd;
use crate::vm::state::NetworkOwnership;

/// Name prefix of the second TAP of a VM.
pub const TAP_PREFIX: &str = "tap6-";
/// The host's address on every such TAP, and the guest's gateway. It must agree
/// with chvm-init.
const GATEWAY: &str = "fe80::1";
/// Solicited-node multicast address of [`GATEWAY`].
const GATEWAY_SOLICITED: &str = "ff02::1:ff00:1";
const NEIGHBOUR_SOLICITATION: u8 = 135;
const NEIGHBOUR_ADVERTISEMENT: u8 = 136;
const OVERLAY: &str = "400::/7";
/// Kernel parameter telling chvm-init about the second NIC.
pub const CMDLINE_PARAM: &str = "chvm.myc6=";
/// IPv6 does not work below this MTU.
const MIN_MTU: u32 = 1280;

/// What of the VM the overlay may connect to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Expose {
    All,
    Port { port: u16, udp: bool },
}

impl std::str::FromStr for Expose {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        if s == "all" {
            return Ok(Self::All);
        }
        let invalid = || format!("invalid exposed port {s:?}: expected PORT, PORT/udp or all");
        let (port, protocol) = s.split_once('/').unwrap_or((s, "tcp"));
        let udp = match protocol {
            "tcp" => false,
            "udp" => true,
            _ => return Err(invalid()),
        };
        let port = port.parse().ok().filter(|port| *port > 0);
        Ok(Self::Port {
            port: port.ok_or_else(invalid)?,
            udp,
        })
    }
}

impl std::fmt::Display for Expose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::All => f.write_str("all"),
            Self::Port { port, udp } => {
                write!(f, "{port}/{}", if *udp { "udp" } else { "tcp" })
            }
        }
    }
}

impl TryFrom<String> for Expose {
    type Error = String;

    fn try_from(s: String) -> Result<Self, String> {
        s.parse()
    }
}

impl From<Expose> for String {
    fn from(expose: Expose) -> Self {
        expose.to_string()
    }
}

/// The part of a VM's network configuration that only this mode has.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MyceliumHostConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expose: Vec<Expose>,
    /// The second NIC of the current run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<Link>,
}

impl MyceliumHostConfig {
    pub fn is_empty(&self) -> bool {
        self.expose.is_empty() && self.link.is_none()
    }
}

/// The second NIC of a running VM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub tap_device: String,
    pub mac_address: String,
    pub mtu: u32,
    pub address: Ipv6Addr,
}

impl Link {
    /// Parameter for chvm-init, with a space before it.
    pub fn cmdline_param(&self) -> String {
        format!(
            " {CMDLINE_PARAM}{},{},{}",
            self.address, self.mac_address, self.mtu
        )
    }

    /// The longest [`Self::cmdline_param`] there is, for checking lengths.
    pub fn longest_cmdline_param() -> String {
        Self {
            tap_device: String::new(),
            mac_address: "02:00:00:00:00:00".into(),
            mtu: 65535,
            address: Ipv6Addr::from([0xffff; 8]),
        }
        .cmdline_param()
    }
}

/// Name of the second TAP of a VM, at most 13 bytes.
pub fn tap_name(vm_id: &str) -> String {
    let tap = crate::network::rules::tap_device_name(vm_id);
    tap.replacen("tap-", TAP_PREFIX, 1)
}

fn hash(domain: &str, input: &str, round: u32) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update([0]);
    hasher.update(input);
    hasher.update(round.to_be_bytes());
    hasher.finalize().into()
}

/// The routing table that holds the overlay route for traffic from `tap`.
fn table_of(tap: &str) -> u32 {
    let h = hash("chvm-mycelium-table", tap, 0);
    // Far from the reserved tables and from the small numbers people use.
    0x4000_0000 | (u32::from_be_bytes([h[0], h[1], h[2], h[3]]) & 0x3fff_ffff)
}

/// Locally administered, so that it is no address of any hardware.
fn mac_of(vm_id: &str) -> String {
    let h = hash("chvm-mycelium-mac", vm_id, 0);
    format!(
        "02:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        h[0], h[1], h[2], h[3], h[4]
    )
}

/// The VM's address: the same on every start under one node, never one the host
/// has itself.
fn address_of(prefix: Ipv6Addr, vm_id: &str, taken: &[Ipv6Addr]) -> Ipv6Addr {
    let prefix = u128::from(prefix) & (u128::MAX << 64);
    let mut round = 0;
    loop {
        let h = hash("chvm-mycelium-address", vm_id, round);
        let host = u64::from_be_bytes(h[..8].try_into().expect("8 bytes"));
        let address = Ipv6Addr::from(prefix | u128::from(host));
        // Host part 0 is the routers' anycast address.
        if host != 0 && !taken.contains(&address) {
            return address;
        }
        round += 1;
    }
}

/// A mycelium node of this host, as its TUN device shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct HostNode {
    pub interface: String,
    pub address: Ipv6Addr,
    pub mtu: u32,
}

impl HostNode {
    /// The /64 the node owns.
    pub fn prefix(&self) -> Ipv6Addr {
        Ipv6Addr::from(u128::from(self.address) & (u128::MAX << 64))
    }

    pub fn owns(&self, address: Ipv6Addr) -> bool {
        u128::from(address) >> 64 == u128::from(self.address) >> 64
    }
}

/// Interfaces and addresses of mycelium nodes in `ip -6 -o addr show scope
/// global`: a mycelium TUN holds its address as a /7 of 400::/7.
fn parse_nodes(listing: &str) -> Vec<(String, Ipv6Addr)> {
    listing
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let interface = words.nth(1)?.split('@').next()?;
            let cidr = words.skip_while(|word| *word != "inet6").nth(1)?;
            let (address, length) = cidr.split_once('/')?;
            let address: Ipv6Addr = address.parse().ok()?;
            let overlay = address.segments()[0] & 0xfe00 == 0x0400;
            (length == "7" && overlay).then(|| (interface.to_string(), address))
        })
        .collect()
}

fn choose_node<'a>(
    nodes: &'a [(String, Ipv6Addr)],
    configured: Option<&str>,
) -> Result<&'a (String, Ipv6Addr), String> {
    let names = || {
        let names: Vec<&str> = nodes.iter().map(|(name, _)| name.as_str()).collect();
        names.join(", ")
    };
    if let Some(wanted) = configured {
        return nodes
            .iter()
            .find(|(name, _)| name == wanted)
            .ok_or_else(|| {
                let others = match nodes {
                    [] => "there is none".into(),
                    _ => format!("running nodes use {}", names()),
                };
                format!(
                    "no mycelium node runs on the interface {wanted} set as mycelium_interface \
                 ({others}): start it, or correct the setting"
                )
            });
    }
    match nodes {
        [node] => Ok(node),
        [] => Err(
            "no mycelium node is running on this host: no interface has an address in \
             400::/7 with prefix length 7. Start mycelium with a TUN device (without --no-tun)"
                .into(),
        ),
        _ => Err(format!(
            "several mycelium nodes run on this host ({}): set mycelium_interface in \
             config.json to the one the VMs should use",
            names()
        )),
    }
}

fn mtu_of(link_listing: &str) -> Option<u32> {
    let mut words = link_listing.split_whitespace();
    words.find(|word| *word == "mtu")?;
    words.next()?.parse().ok()
}

fn ip(args: &[&str]) -> Result<String, String> {
    exec::output("ip", args).map_err(|e| format!("ip {} failed: {e}", args.join(" ")))
}

/// The node VMs are to use, and the addresses of all nodes of this host.
fn find_node(configured: Option<&str>) -> Result<(HostNode, Vec<Ipv6Addr>), String> {
    let nodes = parse_nodes(&ip(&["-6", "-o", "addr", "show", "scope", "global"])?);
    let (interface, address) = choose_node(&nodes, configured)?.clone();
    let mtu = mtu_of(&ip(&["-o", "link", "show", "dev", &interface])?)
        .ok_or_else(|| format!("cannot read the MTU of {interface}"))?;
    if mtu < MIN_MTU {
        return Err(format!(
            "the MTU of {interface} is {mtu}, but IPv6 needs at least {MIN_MTU}"
        ));
    }
    let node = HostNode {
        interface,
        address,
        mtu,
    };
    Ok((
        node,
        nodes.into_iter().map(|(_, address)| address).collect(),
    ))
}

/// Interface of the IPv6 default route in `ip -6 route show default`.
fn default_route_interface(routes: &str) -> Option<&str> {
    let mut words = routes.split_whitespace();
    words.find(|word| *word == "dev")?;
    words.next()
}

fn forwarding_instructions(uplink: Option<&str>) -> String {
    let (uplink, hint) = match uplink {
        Some(uplink) => (uplink, ""),
        None => (
            "<UPLINK>",
            "\n(no IPv6 default route found: leave out the first command if this host does \
             not get IPv6 from router advertisements)",
        ),
    };
    format!(
        "IPv6 forwarding is off, so the host cannot pass packets between the VM and mycelium. \
         chvm does not switch it on: with it, the host stops accepting router advertisements \
         (and can lose its IPv6 default route) unless accept_ra is 2, and routes between all \
         its interfaces unless a firewall says otherwise. To switch it on:\n  \
         sysctl -w net.ipv6.conf.{uplink}.accept_ra=2\n  \
         sysctl -w net.ipv6.conf.all.forwarding=1{hint}\n\
         and put both settings into /etc/sysctl.d/ to keep them after a reboot"
    )
}

fn check_forwarding() -> Result<(), String> {
    let key = Path::new("/proc/sys/net/ipv6/conf/all/forwarding");
    let value = std::fs::read_to_string(key)
        .map_err(|e| format!("the host has no IPv6 ({}: {e})", key.display()))?;
    if value.trim() == "1" {
        return Ok(());
    }
    let routes = ip(&["-6", "route", "show", "default"]).unwrap_or_default();
    Err(forwarding_instructions(default_route_interface(&routes)))
}

/// Whether this host can run VMs in this mode, and with which node.
pub fn check_host(configured: Option<&str>) -> Result<HostNode, String> {
    Ok(check(configured)?.0)
}

fn check(configured: Option<&str>) -> Result<(HostNode, Vec<Ipv6Addr>), String> {
    for tool in ["ip6tables", "iptables"] {
        if !exec::installed(tool) {
            return Err(format!(
                "{tool} is not installed: chvm does not connect a VM to mycelium unfiltered"
            ));
        }
    }
    let node = find_node(configured)?;
    check_forwarding()?;
    Ok(node)
}

fn rule(program: Program, table: &'static str, chain: &str, position: usize, spec: String) -> Rule {
    Rule {
        program,
        table,
        chain: chain.to_string(),
        placement: Placement::Insert(position),
        spec: spec.split_whitespace().map(String::from).collect(),
    }
}

/// All firewall rules of one VM's second NIC. Within each chain they are
/// inserted in order at the top, ahead of whatever else is there.
fn link_rules(vm_id: &str, link: &Link, node: &HostNode, expose: &[Expose]) -> Vec<Rule> {
    let (tap, address, tun) = (&link.tap_device, link.address, &node.interface);
    let comment = format!("-m comment --comment {}", vm_tag(vm_id));
    let neighbour = |target: &str, kind: u8| {
        format!(
            "-i {tap} -p ipv6-icmp -d {target} -m icmp6 --icmpv6-type {kind} {comment} -j ACCEPT"
        )
    };
    let discovery = [
        neighbour(GATEWAY, NEIGHBOUR_SOLICITATION),
        neighbour(GATEWAY_SOLICITED, NEIGHBOUR_SOLICITATION),
        neighbour(GATEWAY, NEIGHBOUR_ADVERTISEMENT),
    ];

    let mut raw = vec![
        format!(
            "-i {tap} -m mac ! --mac-source {} {comment} -j DROP",
            link.mac_address
        ),
        format!("-i {tap} ! -s {address} {comment} -j DROP"),
    ];
    raw.extend(discovery.iter().cloned());
    raw.extend([
        format!("-i {tap} -m addrtype --dst-type LOCAL {comment} -j DROP"),
        format!("-i {tap} ! -d {OVERLAY} {comment} -j DROP"),
        format!("-i {tap} -d {}/64 {comment} -j DROP", node.prefix()),
    ]);

    let mut input = discovery.to_vec();
    input.push(format!("-i {tap} {comment} -j DROP"));

    let mut forward = vec![
        format!("-i {tap} -o {tun} {comment} -j ACCEPT"),
        format!("-i {tap} {comment} -j DROP"),
        format!("-i {tun} -o {tap} -m conntrack --ctstate RELATED,ESTABLISHED {comment} -j ACCEPT"),
    ];
    let inbound = format!("-i {tun} -o {tap} -d {address}");
    if expose.contains(&Expose::All) {
        forward.push(format!("{inbound} {comment} -j ACCEPT"));
    } else {
        for port in expose {
            if let Expose::Port { port, udp } = port {
                let protocol = if *udp { "udp" } else { "tcp" };
                forward.push(format!(
                    "{inbound} -p {protocol} --dport {port} {comment} -j ACCEPT"
                ));
            }
        }
    }
    forward.push(format!("-o {tap} {comment} -j DROP"));

    let mut rules = vec![rule(
        Program::Iptables,
        "raw",
        "PREROUTING",
        1,
        format!("-i {tap} {comment} -j DROP"),
    )];
    for (table, chain, specs) in [
        ("raw", "PREROUTING", raw),
        ("filter", "INPUT", input),
        ("filter", "FORWARD", forward),
    ] {
        rules.extend(
            specs
                .into_iter()
                .enumerate()
                .map(|(i, spec)| rule(Program::Ip6tables, table, chain, i + 1, spec)),
        );
    }
    rules
}

/// Remove the second TAP and the policy route that goes with it. Its filters
/// are rules of their own.
pub(super) fn remove_link(tap: &str) -> Result<Removal, String> {
    let table = table_of(tap).to_string();
    // There is one rule; a second one would be left by a chvm that was killed.
    while ip(&["-6", "rule", "del", "iif", tap, "lookup", &table]).is_ok() {}
    // The route is gone already if the node has ended.
    let _ = ip(&["-6", "route", "del", OVERLAY, "table", &table]);
    exec::remove_device(tap)
}

/// Create the TAP of the second NIC, filtered before it comes up. Every
/// resource is recorded in `ownership` as soon as it exists.
fn install_link(
    vm_id: &str,
    link: &Link,
    node: &HostNode,
    expose: &[Expose],
    ownership: &mut NetworkOwnership,
) -> anyhow::Result<()> {
    let tap = link.tap_device.as_str();
    run_cmd("ip", &["tuntap", "add", "dev", tap, "mode", "tap"])?;
    ownership.mycelium_tap = Some(tap.to_string());
    configure_link(vm_id, link, node, expose, ownership)
}

/// Everything about the TAP but its creation.
pub(super) fn configure_link(
    vm_id: &str,
    link: &Link,
    node: &HostNode,
    expose: &[Expose],
    ownership: &mut NetworkOwnership,
) -> anyhow::Result<()> {
    let tap = link.tap_device.as_str();

    // The host configures nothing on this link by what the guest says, and has
    // no address on it but fe80::1. Without accept_dad that one works at once.
    for (key, value) in [
        ("disable_ipv6", "0"),
        ("accept_ra", "0"),
        ("accept_redirects", "0"),
        ("accept_dad", "0"),
        ("autoconf", "0"),
        ("addr_gen_mode", "1"),
    ] {
        exec::write_sysctl(&format!("net/ipv6/conf/{tap}/{key}"), value)?;
    }
    // Reply to no ARP request: IPv4 has no business here.
    exec::write_sysctl(&format!("net/ipv4/conf/{tap}/arp_ignore"), "8")?;
    let mtu = link.mtu.to_string();
    run_cmd("ip", &["link", "set", "dev", tap, "mtu", &mtu])?;

    // Inserting at position n needs the n-1 rules before it, which the order
    // of link_rules ensures.
    for rule in link_rules(vm_id, link, node, expose) {
        exec::add_rule(&rule)?;
        ownership
            .iptables_rules
            .push(rule.delete_command().to_string());
    }

    let gateway = format!("{GATEWAY}/64");
    let route = format!("{}/128", link.address);
    let table = table_of(tap).to_string();
    let tun = node.interface.as_str();
    run_cmd("ip", &["link", "set", "dev", tap, "up"])?;
    run_cmd("ip", &["-6", "addr", "add", &gateway, "dev", tap, "nodad"])?;
    // `add`, not `replace`: a route to this address would be someone else's.
    run_cmd("ip", &["-6", "route", "add", &route, "dev", tap])?;
    // With several nodes, the main table may send the overlay to another one.
    run_cmd(
        "ip",
        &[
            "-6", "route", "replace", OVERLAY, "dev", tun, "table", &table,
        ],
    )?;
    run_cmd(
        "ip",
        &[
            "-6", "rule", "add", "iif", tap, "to", OVERLAY, "lookup", &table,
        ],
    )?;
    Ok(())
}

/// The TAP backend plus a second NIC on the host's mycelium node.
#[derive(Default)]
pub struct MyceliumHostNetwork {
    /// `mycelium_interface` of the configuration.
    pub interface: Option<String>,
    pub expose: Vec<Expose>,
}

#[async_trait::async_trait]
impl NetworkBackend for MyceliumHostNetwork {
    fn name(&self) -> &str {
        "mycelium-host"
    }

    async fn setup_with(
        &self,
        config: &SetupConfig,
        options: &SetupOptions,
    ) -> anyhow::Result<NetworkResult> {
        let vm_id = config.vm_id.as_str();
        // Before anything is created.
        let (node, taken) = check(self.interface.as_deref()).map_err(anyhow::Error::msg)?;
        let link = Link {
            tap_device: tap_name(vm_id),
            mac_address: mac_of(vm_id),
            mtu: node.mtu,
            address: address_of(node.prefix(), vm_id, &taken),
        };

        // Leftovers of an interrupted start: the link before its filters.
        remove_link(&link.tap_device).map_err(anyhow::Error::msg)?;
        remove_tagged_rules(vm_id)?.into_result()?;

        let mut result = TapNetwork.setup_with(config, options).await?;
        if let Err(e) = install_link(vm_id, &link, &node, &self.expose, &mut result.ownership) {
            if let Err(undo) = teardown_owned(vm_id, &result.ownership).into_result() {
                warn!(vm_id, error = %undo, "Incomplete rollback of network setup");
            }
            return Err(e);
        }

        info!(
            tap = %link.tap_device,
            address = %link.address,
            node = %node.interface,
            "Mycelium address routed to the VM"
        );
        result.mycelium_enabled = true;
        result.mycelium_link = Some(link);
        Ok(result)
    }

    async fn teardown(&self, vm_id: &str) -> anyhow::Result<()> {
        // First, as the TAP backend removes all rules of the VM.
        remove_link(&tap_name(vm_id)).map_err(anyhow::Error::msg)?;
        TapNetwork.teardown(vm_id).await
    }
}

/// Whether `/proc/net/if_inet6` of a guest lists `address`.
pub fn has_address(if_inet6: &str, address: Ipv6Addr) -> bool {
    let wanted = format!("{:032x}", u128::from(address));
    if_inet6
        .lines()
        .any(|line| line.split_whitespace().next() == Some(wanted.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::rules::RuleCommand;

    const VM: &str = "0123456789ab";

    fn node() -> HostNode {
        HostNode {
            interface: "mycelium".into(),
            address: "537:4167:7a4f:49f0:dd00:fcc8:d629:36db".parse().unwrap(),
            mtu: 1400,
        }
    }

    fn link() -> Link {
        Link {
            tap_device: tap_name(VM),
            mac_address: mac_of(VM),
            mtu: 1400,
            address: address_of(node().prefix(), VM, &[]),
        }
    }

    fn commands(expose: &[Expose]) -> Vec<String> {
        link_rules(VM, &link(), &node(), expose)
            .iter()
            .map(|rule| rule.add_command().to_string())
            .collect()
    }

    #[test]
    fn exposed_ports_are_parsed_and_stored_as_text() {
        let port = |port, udp| Expose::Port { port, udp };
        assert_eq!("80".parse(), Ok(port(80, false)));
        assert_eq!("80/tcp".parse(), Ok(port(80, false)));
        assert_eq!("53/udp".parse(), Ok(port(53, true)));
        assert_eq!("all".parse(), Ok(Expose::All));
        for bad in ["", "0", "65536", "80/sctp", "80:80", "ALL", "-1", "80/"] {
            assert!(bad.parse::<Expose>().is_err(), "{bad:?}");
        }
        let exposed = vec![port(80, false), port(53, true), Expose::All];
        let json = serde_json::to_string(&exposed).unwrap();
        assert_eq!(json, r#"["80/tcp","53/udp","all"]"#);
        assert_eq!(serde_json::from_str::<Vec<Expose>>(&json).unwrap(), exposed);
    }

    #[test]
    fn addresses_are_stable_distinct_and_never_the_nodes_own() {
        let prefix = node().prefix();
        let address = address_of(prefix, VM, &[]);
        assert_eq!(address, address_of(prefix, VM, &[]));
        assert!(node().owns(address));
        assert_ne!(address, address_of(prefix, "ba9876543210", &[]));

        let moved = address_of(prefix, VM, &[address]);
        assert_ne!(moved, address);
        assert!(node().owns(moved));

        // Another key of the node, another prefix, the same host part.
        let other: Ipv6Addr = "41e:e5e9:141c:d3bc::".parse().unwrap();
        let renumbered = address_of(other, VM, &[]);
        assert_eq!(renumbered.segments()[..4], other.segments()[..4]);
        assert_eq!(renumbered.segments()[4..], address.segments()[4..]);
    }

    #[test]
    fn names_fit_and_differ_from_the_first_tap() {
        assert_eq!(tap_name(VM), "tap6-01234567");
        assert_ne!(table_of("tap6-01234567"), table_of("tap6-01234568"));
        assert!(table_of("tap6-01234567") >= 0x4000_0000);
        assert!(mac_of(VM).starts_with("02:"));
        assert_ne!(mac_of(VM), mac_of("ba9876543210"));
    }

    #[test]
    fn only_mycelium_tuns_are_taken_for_nodes() {
        let listing = "\
2: eth0    inet6 2a01:4f8::2/64 scope global \\       valid_lft forever
3: mycelium    inet6 537:4167:7a4f:49f0:dd00:fcc8:d629:36db/7 scope global \\ x
4: br0    inet6 537:4167:7a4f:49f0::1/64 scope global \\ x
5: ygg0    inet6 200:1111::1/7 scope global \\ x
6: novamyc0    inet6 41e:e5e9:141c:d3bc:34ed:361f:c065:4c2d/7 scope global \\ x
";
        let nodes = parse_nodes(listing);
        let names: Vec<&str> = nodes.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["mycelium", "novamyc0"]);

        let ambiguous = choose_node(&nodes, None).unwrap_err();
        assert!(ambiguous.contains("mycelium, novamyc0"), "{ambiguous}");
        assert!(ambiguous.contains("mycelium_interface"), "{ambiguous}");
        assert_eq!(choose_node(&nodes, Some("novamyc0")).unwrap().0, "novamyc0");
        assert!(choose_node(&nodes, Some("br0"))
            .unwrap_err()
            .contains("running nodes use"));
        assert_eq!(choose_node(&nodes[..1], None).unwrap().0, "mycelium");
        assert!(choose_node(&[], None)
            .unwrap_err()
            .contains("no mycelium node is running"));
        assert!(choose_node(&[], Some("x"))
            .unwrap_err()
            .contains("there is none"));
    }

    #[test]
    fn link_properties_are_read() {
        assert_eq!(mtu_of("3: x: <UP> mtu 1400 qdisc fq"), Some(1400));
        assert_eq!(mtu_of(""), None);
        assert_eq!(
            default_route_interface("default via fe80::1 dev enp3s0 proto ra metric 1024"),
            Some("enp3s0")
        );
        assert_eq!(default_route_interface(""), None);
    }

    #[test]
    fn the_forwarding_error_names_the_commands() {
        let text = forwarding_instructions(Some("enp3s0"));
        assert!(text.contains("net.ipv6.conf.enp3s0.accept_ra=2"), "{text}");
        assert!(text.contains("net.ipv6.conf.all.forwarding=1"), "{text}");
        assert!(forwarding_instructions(None).contains("<UPLINK>"));
    }

    #[test]
    fn a_closed_vm_takes_only_replies() {
        let commands = commands(&[]);
        let inbound: Vec<&String> = commands
            .iter()
            .filter(|c| c.contains("-i mycelium -o tap6-") && c.ends_with("ACCEPT"))
            .collect();
        assert_eq!(inbound.len(), 1);
        assert!(inbound[0].contains("RELATED,ESTABLISHED"));
    }

    #[test]
    fn exposing_opens_exactly_what_was_asked_for() {
        let address = link().address.to_string();
        let some = commands(&["80".parse().unwrap(), "53/udp".parse().unwrap()]);
        for wanted in ["-p tcp --dport 80 ", "-p udp --dport 53 "] {
            assert!(
                some.iter()
                    .any(|c| c.contains(wanted) && c.contains(&format!("-d {address} "))),
                "{wanted}"
            );
        }
        let all = commands(&[Expose::All, "80".parse().unwrap()]);
        assert!(all.iter().all(|c| !c.contains("--dport")));
        assert!(all
            .iter()
            .any(|c| c.contains(&format!("-o tap6-01234567 -d {address} -m comment"))));
    }

    #[test]
    fn every_chain_ends_in_a_drop_of_the_tap() {
        let commands = commands(&[Expose::All]);
        for (chain, last) in [
            ("ip6tables -w 30 -t filter -I INPUT", "-i tap6-01234567 -m"),
            (
                "ip6tables -w 30 -t filter -I FORWARD",
                "-o tap6-01234567 -m",
            ),
        ] {
            let in_chain: Vec<&String> = commands.iter().filter(|c| c.starts_with(chain)).collect();
            for (i, command) in in_chain.iter().enumerate() {
                assert!(
                    command.starts_with(&format!("{chain} {} ", i + 1)),
                    "{command}"
                );
            }
            let end = in_chain.last().unwrap();
            assert!(end.contains(last) && end.ends_with("-j DROP"), "{end}");
        }
        assert!(commands[0].starts_with("iptables -w 30 -t raw"));
        assert!(commands[0].ends_with("-j DROP"));
    }

    #[test]
    fn every_recorded_rule_can_be_deleted_again() {
        for rule in link_rules(VM, &link(), &node(), &["80".parse().unwrap()]) {
            let record = rule.delete_command().to_string();
            assert_eq!(
                RuleCommand::parse_owned_delete(&record, VM),
                Some(rule.delete_command()),
                "{record}"
            );
            assert_eq!(
                RuleCommand::parse_owned_delete(&record, "ffffffffffff"),
                None
            );
        }
    }

    #[test]
    fn guest_addresses_are_found() {
        let address: Ipv6Addr = "537:4167:7a4f:49f0::5".parse().unwrap();
        let listing = "053741677a4f49f00000000000000005 03 80 00 80     eth1\n";
        assert!(has_address(listing, address));
        assert!(!has_address(listing, "537::5".parse().unwrap()));
    }

    #[test]
    fn without_the_mode_state_and_devices_are_as_before() {
        use crate::vm::state::{NetworkConfig, NetworkMode};

        // As v0.1.1 wrote them.
        let network: NetworkConfig = serde_json::from_str(r#"{"mode":"tap"}"#).unwrap();
        assert_eq!(network.mycelium_host, MyceliumHostConfig::default());
        assert_eq!(
            serde_json::to_value(&network).unwrap(),
            serde_json::json!({ "mode": "tap" })
        );
        let ownership: NetworkOwnership =
            serde_json::from_str(r#"{"tap_device":"tap-01234567"}"#).unwrap();
        assert_eq!(ownership.mycelium_tap, None);

        let mode = serde_json::to_string(&NetworkMode::MyceliumHost).unwrap();
        assert_eq!(mode, r#""mycelium-host""#);
        assert_eq!(NetworkMode::MyceliumHost.to_string(), "mycelium-host");

        let mut vm = crate::vm::builder::VmBuilder::new(VM.into(), "vm".into())
            .build(&crate::config::Config::default());
        vm.network.tap_device = Some("tap-01234567".into());
        let nets = |vm: &crate::vm::state::VmConfig| {
            let config = crate::hypervisor::process::vm_config(vm, Path::new("/vm"));
            config["net"].as_array().unwrap().clone()
        };
        let one = nets(&vm);
        assert_eq!(one.len(), 1);
        vm.network.mycelium_host.link = Some(link());
        let two = nets(&vm);
        assert_eq!(two[0], one[0]);
        assert_eq!(
            two[1],
            serde_json::json!({
                "tap": "tap6-01234567",
                "mac": mac_of(VM),
                "mtu": 1400,
                "offload_csum": true,
                "offload_tso": true,
            })
        );
    }

    #[test]
    fn the_kernel_parameter_fits_the_reserved_length() {
        let param = link().cmdline_param();
        assert!(
            param.starts_with(" chvm.myc6=537:4167:7a4f:49f0:"),
            "{param}"
        );
        assert!(param.len() <= Link::longest_cmdline_param().len());
    }
}
