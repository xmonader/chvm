//! End-to-end check of the documented rule set against a real kernel.
//!
//! Runs unprivileged: the test re-executes itself inside new user, network and
//! mount namespaces, so the host's network and firewall are never touched. It
//! needs `unshare`, `ip`, `iptables`, `ebtables` and unprivileged user
//! namespaces, hence ignored by default:
//!
//! ```text
//! cargo test -p chvm-lib netns -- --ignored --nocapture
//! ```
//!
//! No VM is started. Each TAP is swapped for a veth of the same name whose
//! peer lives in a "guest" network namespace.

use std::io::{Read, Write};
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsRawFd;
use std::time::Duration;

use super::exec::output;
use super::tap::{attach_tap, TapNetwork};
use super::*;
use crate::vm::state::PortForward;

const CHILD_MARKER: &str = "CHVM_NETNS_TEST_CHILD";
const BRIDGE: &str = "chvm0";

struct Guest {
    id: &'static str,
    ip: &'static str,
    mac: &'static str,
}

const A: Guest = Guest {
    id: "aaaaaaaa0001",
    ip: "192.168.200.2",
    mac: "52:54:00:00:00:0a",
};
const B: Guest = Guest {
    id: "bbbbbbbb0002",
    ip: "192.168.200.3",
    mac: "52:54:00:00:00:0b",
};
/// Reuses A's address after A stopped.
const C: Guest = Guest {
    id: "cccccccc0003",
    ip: A.ip,
    mac: "52:54:00:00:00:0c",
};
const OPEN: Guest = Guest {
    id: "dddddddd0004",
    ip: "192.168.200.5",
    mac: "52:54:00:00:00:0d",
};

pub(super) fn sh(command: &str) -> String {
    let args: Vec<&str> = command.split_whitespace().collect();
    output(args[0], &args[1..]).unwrap_or_else(|e| panic!("`{command}` failed: {e}"))
}

/// Run `f` on a thread that has entered `netns` (empty: the "host").
pub(super) fn within<T: Send + 'static>(netns: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let netns = netns.to_string();
    std::thread::spawn(move || {
        if !netns.is_empty() {
            let ns = std::fs::File::open(format!("/run/netns/{netns}")).unwrap();
            // SAFETY: plain syscall on a valid fd; affects only this thread.
            assert_eq!(
                unsafe { libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNET) },
                0
            );
        }
        f()
    })
    .join()
    .unwrap()
}

/// Serve `addr` in `netns`, answering "<name> <client ip>".
pub(super) fn serve(netns: &str, addr: &'static str, name: &'static str) {
    let listener = within(netns, move || TcpListener::bind(addr).unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let peer = stream.peer_addr().unwrap().ip();
            let _ = write!(stream, "{name} {peer}");
        }
    });
}

pub(super) fn probe(netns: &str, addr: &str) -> Option<String> {
    let addr: SocketAddr = addr.parse().unwrap();
    within(netns, move || connect(addr))
}

/// [`probe`] a link-local address over `eth0` of a guest.
fn probe6(netns: &str, addr: &str, port: u16) -> Option<String> {
    probe6_on(netns, "eth0", addr, port)
}

pub(super) fn probe6_on(
    netns: &str,
    interface: &'static str,
    addr: &str,
    port: u16,
) -> Option<String> {
    let addr: Ipv6Addr = addr.parse().unwrap();
    within(netns, move || {
        // `if_nametoindex` asks the namespace of the calling thread.
        let interface = nix::net::if_::if_nametoindex(interface).unwrap();
        connect(SocketAddrV6::new(addr, port, 0, interface).into())
    })
}

fn connect(addr: SocketAddr) -> Option<String> {
    let timeout = Duration::from_millis(700);
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    stream.set_read_timeout(Some(timeout)).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    Some(answer)
}

fn config(guest: &Guest, forwards: &[(u16, u16)]) -> SetupConfig {
    SetupConfig {
        vm_id: guest.id.into(),
        mode: "tap".into(),
        state_dir: "/nonexistent".into(),
        mac_address: Some(guest.mac.into()),
        ip_address: Some(format!("{}/24", guest.ip)),
        gateway: None,
        port_forwards: forwards
            .iter()
            .map(|(host_port, guest_port)| PortForward {
                host_port: *host_port,
                guest_port: *guest_port,
                protocol: "tcp".into(),
            })
            .collect(),
        mycelium_peers: vec![],
        bridge: Some(BRIDGE.into()),
    }
}

async fn start(guest: &Guest, forwards: &[(u16, u16)], isolated: bool) -> NetworkOwnership {
    let result = TapNetwork
        .setup_with(&config(guest, forwards), &SetupOptions { isolated })
        .await
        .unwrap();
    let tap = result.tap_device.unwrap();
    let ns = &guest.id[..8];
    sh(&format!("ip link delete dev {tap}"));
    sh(&format!("ip netns add {ns}"));
    sh(&format!(
        "ip link add {tap} type veth peer name eth0 address {} netns {ns}",
        guest.mac
    ));
    attach_tap(&tap, BRIDGE, isolated).unwrap();
    sh(&format!("ip -n {ns} addr add {}/24 dev eth0", guest.ip));
    sh(&format!("ip -n {ns} link set lo up"));
    sh(&format!("ip -n {ns} link set eth0 up"));
    sh(&format!(
        "ip -n {ns} route add default via {}",
        bridge::GATEWAY
    ));
    result.ownership
}

fn firewall() -> String {
    ["nat", "filter", "raw"]
        .map(|t| sh(&format!("iptables -t {t} -S")))
        .join("")
        + &sh("ebtables -t nat -L PREROUTING")
}

fn check_paths(published_by: &str, bridge_nf: bool) {
    let answer = |client: &str| Some(format!("{published_by} {client}"));
    // Published port, from (i) another machine, (ii) the host's own address,
    // (iii) loopback, (iv) another guest via either host address.
    assert_eq!(probe("lan", "10.0.0.1:8080"), answer("10.0.0.2"));
    assert_eq!(probe("", "10.0.0.1:8080"), answer("10.0.0.1"));
    assert_eq!(probe("", "127.0.0.1:8080"), answer("192.168.200.1"));
    for address in ["10.0.0.1:8080", "192.168.200.1:8080"] {
        // The limitation documented in the module: isolation wins.
        let expected = if bridge_nf {
            None
        } else {
            answer("192.168.200.1")
        };
        assert_eq!(probe("bbbbbbbb", address), expected);
    }
    // The same port elsewhere is not hijacked, and egress is masqueraded.
    assert_eq!(
        probe("bbbbbbbb", "10.0.0.2:8080"),
        Some("lan 10.0.0.1".into())
    );
    // Guests reach services on the gateway.
    assert_eq!(
        probe("bbbbbbbb", "192.168.200.1:5300"),
        Some("host 192.168.200.3".into())
    );
    // Not without publishing: from outside by routing, from another guest.
    assert_eq!(probe("lan", "192.168.200.2:80"), None);
    assert_eq!(probe("bbbbbbbb", "192.168.200.2:80"), None);
}

fn check_guest_cannot_spoof() {
    sh("ip -n bbbbbbbb addr del 192.168.200.3/24 dev eth0");
    sh("ip -n bbbbbbbb addr add 192.168.200.77/24 dev eth0");
    sh("ip -n bbbbbbbb route add default via 192.168.200.1");
    assert_eq!(probe("bbbbbbbb", "10.0.0.2:8080"), None);
    sh("ip -n bbbbbbbb addr del 192.168.200.77/24 dev eth0");
    sh("ip -n bbbbbbbb addr add 192.168.200.3/24 dev eth0");
    sh("ip -n bbbbbbbb route add default via 192.168.200.1");
}

const HOST_LL: &str = "fe80::1";

/// Give a guest a known link-local address, without waiting for detection of
/// duplicates.
fn add_link_local(netns: &str, addr: &str) {
    sh(&format!("ip -n {netns} addr add {addr}/64 dev eth0 nodad"));
}

/// Guest B cannot reach a service of the host that listens on `[::]`, neither
/// with both protections nor with either one alone.
fn check_guest_cannot_reach_host_over_ipv6() {
    let key = format!("net.ipv6.conf.{BRIDGE}.disable_ipv6");
    let drop_rule = rules::anti_spoof_rules(B.id, B.ip, None)
        .into_iter()
        .find(|r| r.spec.iter().any(|s| s == "IPv6"))
        .unwrap();
    let enable = || {
        sh(&format!("sysctl -qw {key}=0"));
        sh(&format!("ip addr add {HOST_LL}/64 dev {BRIDGE} nodad"));
    };
    let answer = Some("host6 fe80::b".to_string());

    // As installed: the bridge has no IPv6 address at all.
    assert_eq!(sh(&format!("ip -6 addr show dev {BRIDGE}")), "");
    assert_eq!(probe6("bbbbbbbb", HOST_LL, 5301), None);
    // IPv4 works for the same service.
    assert_eq!(
        probe("bbbbbbbb", "192.168.200.1:5301"),
        Some("host6 ::ffff:192.168.200.3".into())
    );

    // The ebtables rule alone.
    enable();
    assert_eq!(probe6("bbbbbbbb", HOST_LL, 5301), None);
    // The probe itself works: without either the service is exposed.
    exec::remove_rule(&drop_rule.delete_command()).unwrap();
    assert_eq!(probe6("bbbbbbbb", HOST_LL, 5301), answer);
    // The bridge setting alone, as on a host without ebtables. A start of any
    // VM restores it.
    bridge::ensure_bridge(BRIDGE).unwrap();
    assert_eq!(sh(&format!("sysctl -n {key}")), "1\n");
    assert_eq!(probe6("bbbbbbbb", HOST_LL, 5301), None);
    // Nor when the host happens to have the address.
    assert_eq!(sh(&format!("ip -6 addr show dev {BRIDGE}")), "");
    exec::add_rule(&drop_rule).unwrap();
}

/// Guest B cannot spoof its address in a frame tagged with VLAN id 0, which
/// the host would take like an untagged one.
fn check_guest_cannot_tag_past_the_filters() {
    let socket = UdpSocket::bind("192.168.200.1:5302").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let delivered = || {
        within("bbbbbbbb", || {
            let guest = UdpSocket::bind("192.168.200.77:0").unwrap();
            guest.send_to(b"spoofed", "192.168.200.1:5302").unwrap();
        });
        socket.recv(&mut [0; 16]).is_ok()
    };
    // Not from sysfs, which shows the namespace it was mounted in.
    let link = sh(&format!("ip -o link show dev {BRIDGE}"));
    let mut words = link.split_whitespace();
    words.find(|w| *w == "link/ether").unwrap();
    let bridge_mac = words.next().unwrap();

    for (protocol, rule) in [("802.1Q", "802_1Q"), ("802.1ad", "0x88a8")] {
        let ip = "ip -n bbbbbbbb";
        sh(&format!(
            "{ip} link add link eth0 name v0 type vlan proto {protocol} id 0"
        ));
        sh(&format!("{ip} link set v0 up"));
        sh(&format!("{ip} addr add 192.168.200.77/32 dev v0"));
        sh(&format!("{ip} route add 192.168.200.1/32 dev v0"));
        // Replies arrive untagged, so resolving the host would fail.
        sh(&format!(
            "{ip} neigh add 192.168.200.1 lladdr {} dev v0",
            bridge_mac
        ));
        assert!(!delivered(), "{protocol}");

        let drop_rule = rules::anti_spoof_rules(B.id, B.ip, None)
            .into_iter()
            .find(|r| r.spec.iter().any(|s| s == rule))
            .unwrap();
        exec::remove_rule(&drop_rule.delete_command()).unwrap();
        assert!(delivered(), "{protocol}: the probe itself must work");
        exec::add_rule(&drop_rule).unwrap();
        sh(&format!("{ip} link delete v0"));
    }
}

/// A guest that routes 127.0.0.1 to the host instead of its own loopback.
fn check_guest_cannot_reach_host_loopback() {
    let ns = "ip netns exec bbbbbbbb";
    sh(&format!(
        "{ns} sysctl -qw net.ipv4.conf.all.route_localnet=1"
    ));
    sh("ip -n bbbbbbbb route del local 127.0.0.1 dev lo table local");
    sh("ip -n bbbbbbbb route del local 127.0.0.0/8 dev lo table local");
    sh("ip -n bbbbbbbb route add 127.0.0.1/32 via 192.168.200.1 src 192.168.200.3");
    assert_eq!(probe("bbbbbbbb", "127.0.0.1:9999"), None);

    // The probe itself works: without the guard the service is exposed.
    let guard = rules::loopback_guard_rules();
    for rule in &guard {
        exec::remove_rule(&rule.delete_command()).unwrap();
    }
    assert!(probe("bbbbbbbb", "127.0.0.1:9999").is_some());
    bridge::enable_localhost_forwarding(BRIDGE).unwrap();
    assert_eq!(probe("bbbbbbbb", "127.0.0.1:9999"), None);
}

async fn scenario() {
    sh("mount -t tmpfs tmpfs /run");
    std::fs::create_dir_all("/run/netns").unwrap();
    // New namespaces inherit these from the host.
    sh("sysctl -qw net.ipv4.conf.all.route_localnet=0");
    sh("sysctl -qw net.ipv4.conf.default.route_localnet=0");
    sh("ip link set lo up");
    sh("ip netns add lan");
    sh("ip link add eth0 type veth peer name eth0 netns lan");
    sh("ip addr add 10.0.0.1/24 dev eth0");
    sh("ip link set eth0 up");
    sh("ip -n lan addr add 10.0.0.2/24 dev eth0");
    sh("ip -n lan link set eth0 up");
    sh("ip -n lan route add 192.168.200.0/24 via 10.0.0.1");
    // As Docker does.
    sh("iptables -P FORWARD DROP");

    let owned_a = start(&A, &[(8080, 80)], true).await;
    let owned_b = start(&B, &[], true).await;
    // A lower one than any other: the bridge must not take it over, as guests
    // would go on sending to the address they know.
    let bridge_mac = || sh(&format!("ip -br link show dev {BRIDGE}"));
    let before = bridge_mac();
    sh("ip link add low0 address 02:00:00:00:00:01 type dummy");
    sh(&format!("ip link set low0 master {BRIDGE}"));
    assert_eq!(bridge_mac(), before);
    sh("ip link delete low0");
    assert_eq!(sh("cat /proc/sys/net/ipv4/conf/all/route_localnet"), "0\n");
    assert_eq!(sh("cat /proc/sys/net/ipv6/conf/chvm0/accept_ra"), "0\n");
    serve("lan", "0.0.0.0:8080", "lan");
    serve("aaaaaaaa", "0.0.0.0:80", "A");
    serve("bbbbbbbb", "0.0.0.0:80", "B");
    serve("", "192.168.200.1:5300", "host");
    serve("", "127.0.0.1:9999", "loopback");
    serve("", "[::]:5301", "host6");
    add_link_local("bbbbbbbb", "fe80::b");

    // Docker hosts run bridged packets through iptables, others do not.
    let bridge_nf = "net.bridge.bridge-nf-call-iptables";
    let variants: &[u8] = if output("sysctl", &[bridge_nf]).is_ok() {
        &[0, 1]
    } else {
        println!("br_netfilter not loaded: testing without it only");
        &[0]
    };
    for value in variants {
        println!("bridge-nf-call-iptables variant {value}");
        if variants.len() > 1 {
            sh(&format!("sysctl -qw {bridge_nf}={value}"));
        }
        check_paths("A", *value == 1);
        check_guest_cannot_spoof();
        check_guest_cannot_reach_host_over_ipv6();
        check_guest_cannot_tag_past_the_filters();

        let owned = start(&OPEN, &[], false).await;
        serve("dddddddd", "0.0.0.0:80", "open");
        assert_eq!(
            probe("bbbbbbbb", "192.168.200.5:80"),
            Some("open 192.168.200.3".into())
        );
        assert_eq!(
            probe("dddddddd", "192.168.200.3:80"),
            Some("B 192.168.200.5".into())
        );
        assert_eq!(
            probe("dddddddd", "10.0.0.1:8080"),
            Some("A 192.168.200.1".into())
        );
        // Nor other guests over IPv6, even where IPv4 is bridged.
        add_link_local("dddddddd", "fe80::d");
        serve("dddddddd", "[::]:81", "open6");
        assert_eq!(probe6("bbbbbbbb", "fe80::d", 81), None);
        assert!(teardown_owned(OPEN.id, &owned).remaining.is_none());
        sh("ip netns delete dddddddd");
    }

    if variants.len() > 1 {
        sh(&format!("sysctl -qw {bridge_nf}=0"));
    }

    // Repair after a firewall reload and an ip_forward reset; idempotence.
    let before = firewall();
    bridge::ensure_bridge(BRIDGE).unwrap();
    assert_eq!(firewall(), before, "a second run must change nothing");
    sh("iptables -F FORWARD");
    sh("iptables -D CHVM-FWD-chvm0 3");
    sh("iptables -t nat -D POSTROUTING 1");
    sh("sysctl -qw net.ipv4.ip_forward=0");
    bridge::ensure_bridge(BRIDGE).unwrap();
    check_paths("A", false);
    let order = |rules: &str| -> Vec<String> {
        rules
            .lines()
            .filter(|l| l.starts_with("-A CHVM-FWD"))
            .map(String::from)
            .collect()
    };
    assert_eq!(order(&firewall()), order(&before));

    // A failing setup leaves nothing behind.
    let before = firewall();
    // The MAC rule succeeds, the first rule with the address does not.
    let mut broken = config(&OPEN, &[(1, 1)]);
    broken.ip_address = Some("fd00::1/64".into());
    let error = TapNetwork.setup(&broken).await.unwrap_err();
    assert!(error.to_string().contains("--arp-ip-src"), "{error}");
    assert_eq!(firewall(), before);
    assert!(!exec::device_exists("tap-dddddddd"));

    // A stops, C gets its address and port; removing A again, by the fallback
    // or by a stale record, must not touch C.
    let outcome = teardown_owned(A.id, &owned_a);
    assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    assert!(!firewall().contains(A.id) && !firewall().contains("tap-aaaaaaaa"));
    // The host still remembers A's MAC for that address.
    sh(&format!(
        "ip neigh replace {} lladdr {} dev {BRIDGE} nud reachable",
        A.ip, A.mac
    ));
    let owned_c = start(&C, &[(8080, 80)], true).await;
    serve("cccccccc", "0.0.0.0:80", "C");
    teardown_owned(A.id, &owned_a).into_result().unwrap();
    TapNetwork.teardown(A.id).await.unwrap();
    check_paths("C", false);

    check_guest_cannot_reach_host_loopback();

    println!("--- firewall with one publishing (C) and one plain (B) VM ---");
    println!("{}", firewall());

    // Teardown without a record finds everything by tag.
    drop(owned_c);
    TapNetwork.teardown(C.id).await.unwrap();
    assert!(!firewall().contains(C.id) && !firewall().contains("tap-cccccccc"));
    assert!(teardown_owned(B.id, &owned_b).remaining.is_none());
    assert!(!firewall().contains("tap-"));
}

#[test]
#[ignore = "needs unprivileged user namespaces, iptables and ebtables"]
fn netns_rule_set_behaves_as_documented() {
    if std::env::var_os(CHILD_MARKER).is_some() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(scenario());
        return;
    }
    let status = std::process::Command::new("unshare")
        .args(["-Urnmpf", "--mount-proc"])
        .arg(std::env::current_exe().unwrap())
        .args(["netns_rule_set", "--ignored", "--nocapture"])
        .env(CHILD_MARKER, "1")
        .status()
        .unwrap();
    assert!(status.success());
}
