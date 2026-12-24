//! Host networking for VMs: a bridge with one TAP per VM, NAT and port forwards.
//!
//! # Rule set
//!
//! For bridge `B` (`chvm0`) with subnet `S` (192.168.200.0/24) and gateway `G`
//! (.1), and a VM with id `ID`, TAP `T`, address `IP`, publishing host port `H`
//! as guest port `P`. Built in [`rules`]. Shared rules carry the comment
//! `chvm-bridge:B` and are re-checked on every VM start; per-VM rules carry
//! `chvm:ID` (or name `T`) and are recorded in the VM's [`NetworkOwnership`].
//!
//! ```text
//! bridge port T          isolated on (unless SetupOptions::isolated is false)
//! net.ipv6.conf.B.disable_ipv6=1   no IPv6 between guests and the host
//!
//! ebtables nat PREROUTING, per VM
//!  E1  from T, source MAC is not the VM's       DROP
//!  E2  VLAN-tagged from T (802.1Q, 802.1ad)     DROP
//!  E3  IPv6 from T                              DROP
//!  E4  ARP  from T, sender is not IP            DROP
//!  E5  IPv4 from T, 0.0.0.0 -> udp/67           ACCEPT   DHCP
//!  E6  IPv4 from T, source is not IP            DROP
//!
//! iptables raw PREROUTING, only once a port is published
//!  R1  not from lo, destination 127/8           DROP
//!  R2  not from lo, source 127/8                DROP
//!      with net.ipv4.conf.B.route_localnet=1
//!
//! iptables nat, per published port
//!  N1  PREROUTING   to a local address, port H             DNAT IP:P
//!  N2  OUTPUT       to a local address not in 127/8, port H DNAT IP:P
//!  N3  OUTPUT       to 127.0.0.1, port H                   DNAT IP:P
//!  N4  POSTROUTING  from 127/8 to IP:P                     MASQUERADE
//!  N5  POSTROUTING  from S to IP:P, was DNATed             MASQUERADE
//! iptables nat, shared
//!  N6  POSTROUTING  from S, not leaving through B          MASQUERADE
//!
//! iptables filter FORWARD -> CHVM-FWD-B, shared
//!  F1  out B, RELATED,ESTABLISHED               ACCEPT
//!  F2  in B, source not in S                    DROP
//!  F3  out B                                    -> CHVM-PUB-B
//!  F4  out B                                    DROP
//!  F5  in B                                     ACCEPT
//! iptables filter CHVM-PUB-B, per VM
//!  P1  out B, to IP:P, was DNATed               ACCEPT   per published port
//!  P2  in B, out B, from IP / to IP             ACCEPT   only if not isolated
//! ```
//!
//! # Packet paths
//!
//! * Guest to internet: E pass, F5 accepts, N6 masquerades. Replies: F1.
//! * Guest to a service on `G` (DNS, DHCP): E pass, delivered locally; no
//!   forwarding rule is involved.
//! * Published port from
//!   1. another machine: N1, then P1 through F3. The client address is kept.
//!      The reply enters from B and passes F5.
//!   2. the host by its own external address: N2; no forwarding. The source is
//!      that same address, which the guest answers via `G`.
//!   3. the host by 127.0.0.1: N3, routed out of B with a loopback source
//!      thanks to `route_localnet`, then N4 rewrites the source to `G`. The
//!      reply arrives addressed to `G`, so R1 does not see a loopback address;
//!      conntrack restores 127.0.0.1 after that.
//!   4. another guest: N1, then P1 through F3, and N5 so that the reply returns
//!      to the host for un-NATing instead of (unsuccessfully, the ports being
//!      isolated) going to the other guest directly. Replies pass F1.
//!      Limitation: with `net.bridge.bridge-nf-call-iptables=1` (typical on
//!      Docker hosts) the kernel applies N1 inside the bridge and then passes
//!      the frame straight from port to port, where isolation drops it. This
//!      path then only works if one of the two VMs is not isolated.
//! * Unpublished port from outside the bridge: F4. From another guest: stopped
//!   by port isolation if sent directly, by F4 if routed through `G`.
//!
//! VMs in LAN mode are on a bridge of the host instead, see [`lan`].
//!
//! A program of the host that listens on `H` would never see a connection, so
//! [`host_ports`] refuses such ports, and has the VM's hypervisor hold them.
//!
//! `--network mycelium-host` adds a second, routed TAP; see [`mycelium_host`].

pub mod bridge;
pub mod exec;
pub mod gc;
pub mod host_ports;
pub mod lan;
#[cfg(test)]
mod lan_netns_tests;
pub mod mycelium;
pub mod mycelium_host;
#[cfg(test)]
mod mycelium_host_netns_tests;
#[cfg(test)]
mod netns_tests;
pub mod ownership;
pub mod ports;
pub mod rules;
pub mod tap;
pub mod traits;

pub use host_ports::{find_ports_in_use, hold_ports, HeldPorts, PortInUse};
pub use ownership::{
    remove_tagged_rules, teardown_owned, NetworkOwnership, RemovalFailure, TeardownOutcome,
};
pub use ports::{find_port_conflicts, validate_port_forwards, PortConflict};
pub use traits::*;
