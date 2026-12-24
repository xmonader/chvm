//! The filters of `mycelium-host` against a real kernel, in namespaces of their
//! own like [`super::netns_tests`], which also says how to run it.
//!
//! No mycelium runs: a veth holding a /7 address stands for the node's TUN, and
//! its peer for a remote node. Each TAP is swapped for a veth as well.

use super::exec::output;
use super::mycelium_host::*;
use super::netns_tests::{probe, serve, sh};
use super::*;

const CHILD_MARKER: &str = "CHVM_MYCELIUM_NETNS_TEST_CHILD";
const HOST_ADDRESS: &str = "537:1:2:3::1";
const REMOTE_ADDRESS: &str = "41e:9:9:9::1";
/// Another node's TUN address on this host.
const OTHER_NODE: &str = "5aa:8:8:8::1";

struct Vm {
    id: &'static str,
    netns: &'static str,
    link: Link,
    ownership: NetworkOwnership,
}

fn node() -> HostNode {
    HostNode {
        interface: "myc0".into(),
        address: HOST_ADDRESS.parse().unwrap(),
        mtu: 1400,
    }
}

/// What setup does for the second NIC, and what chvm-init does in the guest.
fn start(id: &'static str, netns: &'static str, expose: &[Expose]) -> Vm {
    let link = Link {
        tap_device: tap_name(id),
        mac_address: format!("02:00:00:00:00:{}", &id[..2]),
        mtu: 1400,
        address: format!("537:1:2:3::{}", &id[..2]).parse().unwrap(),
    };
    let tap = &link.tap_device;
    sh(&format!("ip netns add {netns}"));
    sh(&format!(
        "ip link add {tap} type veth peer name eth1 address {} netns {netns}",
        link.mac_address
    ));
    let mut ownership = NetworkOwnership {
        mycelium_tap: Some(tap.clone()),
        ..Default::default()
    };
    configure_link(id, &link, &node(), expose, &mut ownership).unwrap();

    let inside = format!("ip netns exec {netns} sysctl -qw");
    for key in ["accept_dad=0", "addr_gen_mode=1"] {
        sh(&format!("{inside} net.ipv6.conf.eth1.{key}"));
    }
    let ip = format!("ip -n {netns}");
    sh(&format!("{ip} link set lo up"));
    sh(&format!("{ip} link set eth1 mtu 1400 up"));
    sh(&format!(
        "{ip} addr add {}/128 dev eth1 nodad",
        link.address
    ));
    sh(&format!("{ip} -6 route add 400::/7 via fe80::1 dev eth1"));
    Vm {
        id,
        netns,
        link,
        ownership,
    }
}

fn address(vm: &Vm, port: u16) -> String {
    format!("[{}]:{port}", vm.link.address)
}

fn firewall() -> String {
    ["raw", "filter"]
        .map(|t| sh(&format!("ip6tables -t {t} -S")))
        .join("")
        + &sh("iptables -t raw -S")
}

fn scenario() {
    sh("mount -t tmpfs tmpfs /run");
    std::fs::create_dir_all("/run/netns").unwrap();
    sh("ip link set lo up");
    sh("sysctl -qw net.ipv6.conf.all.forwarding=1");
    sh("ip netns add remote");
    sh("ip link add myc0 type veth peer name myc0 netns remote");
    for (netns, address) in [("", HOST_ADDRESS), ("remote", REMOTE_ADDRESS)] {
        let (ip, inside) = match netns {
            "" => ("ip".to_string(), String::new()),
            _ => (format!("ip -n {netns}"), format!("ip netns exec {netns} ")),
        };
        // A TUN device has no neighbour discovery to wait for. This stand-in
        // does, and cannot answer while its link-local address is tentative.
        sh(&format!(
            "{inside}sysctl -qw net.ipv6.conf.myc0.accept_dad=0"
        ));
        sh(&format!("{ip} link set myc0 mtu 1400 up"));
        sh(&format!("{ip} addr add {address}/7 dev myc0 nodad"));
    }
    sh(&format!(
        "ip -n remote -6 route add 537:1:2:3::/64 via {HOST_ADDRESS} dev myc0"
    ));
    sh(&format!("ip addr add {OTHER_NODE}/128 dev lo"));
    // As Docker does.
    sh("ip6tables -P FORWARD DROP");
    let clean = firewall();

    let a = start("aa0000000001", "vma", &[]);
    let b = start("bb0000000002", "vmb", &["80".parse().unwrap()]);

    serve("remote", "[::]:80", "remote");
    serve("", "[::]:5301", "host");
    serve("", "0.0.0.0:5302", "host4");
    serve("vma", "[::]:80", "a80");
    serve("vmb", "[::]:80", "b80");
    serve("vmb", "[::]:81", "b81");

    // Out, and replies back, with the VM's own address.
    let answer = Some(format!("remote {}", a.link.address));
    assert_eq!(probe(a.netns, &format!("[{REMOTE_ADDRESS}]:80")), answer);

    // In: closed, unless exposed.
    assert_eq!(probe("remote", &address(&a, 80)), None);
    assert_eq!(
        probe("remote", &address(&b, 80)),
        Some(format!("b80 {REMOTE_ADDRESS}"))
    );
    assert_eq!(probe("remote", &address(&b, 81)), None);
    // Exposed to the overlay, not to other VMs of this host.
    assert_eq!(probe(a.netns, &address(&b, 80)), None);
    assert_eq!(probe(b.netns, &address(&a, 80)), None);

    // No service of the host, by none of its addresses.
    for target in [HOST_ADDRESS, OTHER_NODE] {
        assert_eq!(
            probe(a.netns, &format!("[{target}]:5301")),
            None,
            "{target}"
        );
    }
    let link_local = super::netns_tests::probe6_on(a.netns, "eth1", "fe80::1", 5301);
    assert_eq!(link_local, None);
    check_probe_works_without_filters(&a);

    check_spoofed_source_is_dropped(&a);
    check_ipv4_is_dropped(&a);

    // Restarting with other exposed ports leaves only the new ones.
    teardown_owned(b.id, &b.ownership).into_result().unwrap();
    sh("ip netns delete vmb");
    let b = start("bb0000000002", "vmb", &[Expose::All]);
    serve("vmb", "[::]:81", "all81");
    assert_eq!(
        probe("remote", &address(&b, 81)),
        Some(format!("all81 {REMOTE_ADDRESS}"))
    );

    for vm in [&a, &b] {
        let tap = &vm.link.tap_device;
        teardown_owned(vm.id, &vm.ownership).into_result().unwrap();
        assert!(!exec::device_exists(tap));
    }
    assert_eq!(firewall(), clean);
    assert!(!sh("ip -6 rule show").contains("tap6-"));
    assert!(!sh("ip -6 route show table all").contains("tap6-"));
}

/// The probes above must be able to succeed.
fn check_probe_works_without_filters(vm: &Vm) {
    let drop = format!("-i {} -m addrtype --dst-type LOCAL", vm.link.tap_device);
    let tag = format!("-m comment --comment chvm:{}", vm.id);
    let raw = format!("PREROUTING {drop} {tag} -j DROP");
    let input = format!("INPUT -i {} {tag} -j DROP", vm.link.tap_device);
    sh(&format!("ip6tables -t raw -D {raw}"));
    sh(&format!("ip6tables -D {input}"));
    // The raw rule for the own /64 still covers the node's address.
    assert!(probe(vm.netns, &format!("[{OTHER_NODE}]:5301")).is_some());
    sh(&format!("ip6tables -t raw -I {raw}"));
    sh(&format!("ip6tables -A {input}"));
}

fn check_spoofed_source_is_dropped(vm: &Vm) {
    let ip = format!("ip -n {}", vm.netns);
    let own = vm.link.address;
    sh(&format!("{ip} addr del {own}/128 dev eth1"));
    sh(&format!("{ip} addr add 537:1:2:3::dead/128 dev eth1 nodad"));
    let remote = format!("[{REMOTE_ADDRESS}]:80");
    assert_eq!(probe(vm.netns, &remote), None);
    sh(&format!("{ip} addr del 537:1:2:3::dead/128 dev eth1"));
    sh(&format!("{ip} addr add {own}/128 dev eth1 nodad"));
    sh(&format!(
        "{ip} -6 route replace 400::/7 via fe80::1 dev eth1"
    ));
    assert!(probe(vm.netns, &remote).is_some());
}

fn check_ipv4_is_dropped(vm: &Vm) {
    let tap = &vm.link.tap_device;
    // The host's side has no IPv4 address; the guest sends to another one of
    // the host all the same.
    sh("ip addr add 10.9.9.1/32 dev lo");
    let mac = sh(&format!("ip -o link show dev {tap}"));
    let mut words = mac.split_whitespace();
    words.find(|w| *w == "link/ether").unwrap();
    let mac = words.next().unwrap();
    let ip = format!("ip -n {}", vm.netns);
    sh(&format!("{ip} addr add 10.9.8.2/32 dev eth1"));
    sh(&format!("{ip} route add 10.9.9.1/32 dev eth1"));
    sh(&format!("{ip} neigh add 10.9.9.1 lladdr {mac} dev eth1"));
    sh(&format!("ip route add 10.9.8.2/32 dev {tap}"));
    sh(&format!("sysctl -qw net.ipv4.conf.{tap}.rp_filter=0"));
    sh(&format!(
        "ip neigh add 10.9.8.2 lladdr {} dev {tap}",
        vm.link.mac_address
    ));
    assert_eq!(probe(vm.netns, "10.9.9.1:5302"), None);
    // The probe itself works.
    let rule = format!(
        "PREROUTING -i {tap} -m comment --comment chvm:{} -j DROP",
        vm.id
    );
    sh(&format!("iptables -t raw -D {rule}"));
    assert!(probe(vm.netns, "10.9.9.1:5302").is_some());
    sh(&format!("iptables -t raw -I {rule}"));
    sh(&format!("ip route del 10.9.8.2/32 dev {tap}"));
}

#[test]
#[ignore = "needs unprivileged user namespaces, iptables and ip6tables"]
fn netns_mycelium_host_filters_behave_as_documented() {
    if std::env::var_os(CHILD_MARKER).is_some() {
        output("ip6tables", &["-S"]).unwrap();
        scenario();
        return;
    }
    let status = std::process::Command::new("unshare")
        .args(["-Urnmpf", "--mount-proc"])
        .arg(std::env::current_exe().unwrap())
        .args(["netns_mycelium_host", "--ignored", "--nocapture"])
        .env(CHILD_MARKER, "1")
        .status()
        .unwrap();
    assert!(status.success());
}
