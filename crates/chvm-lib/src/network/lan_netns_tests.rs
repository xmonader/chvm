//! LAN mode against a real kernel, in namespaces of its own like
//! [`super::netns_tests`]:
//!
//! ```text
//! cargo test -p chvm-lib netns -- --ignored --nocapture
//! ```
//!
//! "host" has the bridge `br0` with an uplink into the namespace "lan". No VM is
//! started: the TAP is swapped for a veth of the same name whose peer lives in a
//! "guest" namespace, which also sends the frames a hostile VM could.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::exec::output;
use super::lan::LanNetwork;
use super::netns_tests::{probe, serve, sh, within};
use super::rules::Program;
use super::*;
use crate::vm::state::LanConfig;

const CHILD_MARKER: &str = "CHVM_NETNS_LAN_TEST_CHILD";
const VM: &str = "eeeeeeee0005";
const TAP: &str = "tap-eeeeeeee";
const MAC: &str = "02:00:00:00:00:05";
const MAC_BYTES: [u8; 6] = [2, 0, 0, 0, 0, 5];
const GUEST: &str = "10.1.0.5";

fn lan_network(address: Option<&str>) -> LanNetwork {
    LanNetwork {
        lan: LanConfig {
            bridge: "br0".into(),
            address: address.map(Into::into),
            gateway: None,
        },
        chvm_bridge: "chvm0".into(),
    }
}

/// Set up the VM's network, then put a veth where the TAP was.
async fn start(address: Option<&str>) -> NetworkOwnership {
    let config = SetupConfig {
        vm_id: VM.into(),
        mode: "lan".into(),
        state_dir: "/nonexistent".into(),
        mac_address: Some(MAC.into()),
        ip_address: None,
        gateway: None,
        port_forwards: vec![],
        mycelium_peers: vec![],
        bridge: None,
    };
    let result = lan_network(address).setup(&config).await.unwrap();
    let link = sh(&format!("ip -d -o link show dev {TAP}"));
    assert!(link.contains("link/ether fe:ff:"), "{link}");
    assert!(link.contains(" mtu 1400 "), "{link}");
    assert!(
        link.contains("guard on") && link.contains("root_block on"),
        "{link}"
    );

    sh(&format!("ip link delete dev {TAP}"));
    sh("ip netns add guest");
    sh(&format!(
        "ip link add {TAP} mtu 1400 address fe:ff:00:00:00:01 type veth \
         peer name eth0 address {MAC} netns guest"
    ));
    sh(&format!("ip link set dev {TAP} master br0"));
    sh(&format!("ip link set dev {TAP} up"));
    sh(&format!("ip -n guest addr add {GUEST}/24 dev eth0"));
    sh("ip -n guest link set eth0 up");
    result.ownership
}

fn stop(ownership: &NetworkOwnership) {
    let outcome = teardown_owned(VM, ownership);
    assert!(outcome.remaining.is_none(), "{:?}", outcome.failures);
    sh("ip netns delete guest");
    assert!(!exec::device_exists(TAP));
}

/// All that must be as before once the VM is gone.
fn host_state() -> String {
    let link = sh("ip -d -o link show dev br0");
    // Timers count up and down by themselves.
    let mut words = link.split_whitespace();
    let mut fixed = Vec::new();
    while let Some(word) = words.next() {
        if word.ends_with("_timer") {
            words.next();
        } else {
            fixed.push(word);
        }
    }
    fixed.join(" ")
        + &sh("ip -o addr show dev br0").replace(" tentative", "")
        + &sh("iptables -S")
        + &sh("ip6tables -S")
        + &sh("ebtables -t nat -L")
        + &sh("cat /proc/sys/net/ipv6/conf/br0/disable_ipv6")
}

fn packet_socket(netns: &str) -> OwnedFd {
    within(netns, || {
        let all = (libc::ETH_P_ALL as u16).to_be();
        // SAFETY: plain syscalls with a valid address of the right size.
        unsafe {
            let fd = libc::socket(libc::AF_PACKET, libc::SOCK_RAW, all.into());
            assert!(fd >= 0);
            let mut address: libc::sockaddr_ll = std::mem::zeroed();
            address.sll_family = libc::AF_PACKET as u16;
            address.sll_protocol = all;
            address.sll_ifindex = nix::net::if_::if_nametoindex("eth0").unwrap() as i32;
            let size = std::mem::size_of_val(&address) as libc::socklen_t;
            assert_eq!(libc::bind(fd, (&raw const address).cast(), size), 0);
            let wait = libc::timeval {
                tv_sec: 0,
                tv_usec: 100_000,
            };
            let size = std::mem::size_of_val(&wait) as libc::socklen_t;
            let level = libc::SOL_SOCKET;
            libc::setsockopt(fd, level, libc::SO_RCVTIMEO, (&raw const wait).cast(), size);
            OwnedFd::from_raw_fd(fd)
        }
    })
}

/// Whether a frame that the guest sends arrives on the LAN.
fn arrives(frame: &[u8]) -> bool {
    let receiver = packet_socket("lan");
    let sender = packet_socket("guest");
    let mut frame = frame.to_vec();
    frame.resize(frame.len().max(60), 0);
    // SAFETY: the buffers outlive the calls.
    unsafe {
        let sent = libc::send(sender.as_raw_fd(), frame.as_ptr().cast(), frame.len(), 0);
        assert_eq!(sent, frame.len() as isize);
        let mut buffer = [0u8; 2048];
        for _ in 0..20 {
            let n = libc::recv(
                receiver.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                0,
            );
            // VLAN tags are taken off received frames, so compare the end.
            if n < 0 {
                return false;
            }
            if buffer[..n as usize].ends_with(&frame[frame.len() - 20..]) {
                return true;
            }
        }
    }
    false
}

fn frame(to: [u8; 6], from: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = [&to[..], &from, &ethertype.to_be_bytes(), payload].concat();
    // Told apart from anything the kernel sends.
    frame.resize(frame.len().max(60), 0);
    frame.extend_from_slice(b"chvm-test-frame-mark");
    fix_ip_header(ethertype, &mut frame[14..]);
    frame
}

/// br_netfilter drops packets whose length or checksum is wrong.
fn fix_ip_header(ethertype: u16, packet: &mut [u8]) {
    let len = packet.len();
    match ethertype {
        0x0800 => {
            packet[2..4].copy_from_slice(&(len as u16).to_be_bytes());
            let mut sum: u32 = (packet[..20].chunks(2))
                .map(|w| u32::from(u16::from_be_bytes([w[0], w[1]])))
                .sum();
            sum = (sum & 0xffff) + (sum >> 16);
            packet[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        }
        0x86dd => packet[4..6].copy_from_slice(&(len as u16 - 40).to_be_bytes()),
        _ => {}
    }
}

fn ipv4_udp(source: [u8; 4], from_port: u16, to_port: u16) -> Vec<u8> {
    let mut packet = vec![0x45, 0, 0, 92, 0, 0, 0, 0, 64, 17, 0, 0];
    packet.extend(source);
    packet.extend([255; 4]);
    packet.extend(from_port.to_be_bytes());
    packet.extend(to_port.to_be_bytes());
    packet.extend([0, 72, 0, 0]);
    packet
}

fn icmpv6(kind: u8) -> Vec<u8> {
    let mut packet = vec![0x60, 0, 0, 0, 0, 60, 58, 255];
    let mut source = [0u8; 16];
    source[..2].copy_from_slice(&[0xfe, 0x80]);
    source[15] = 5;
    let mut to = [0u8; 16];
    to[..2].copy_from_slice(&[0xff, 0x02]);
    to[15] = 1;
    packet.extend(source);
    packet.extend(to);
    packet.extend([kind, 0, 0, 0]);
    packet
}

fn ipv6_udp(from_port: u16, to_port: u16) -> Vec<u8> {
    let mut packet = icmpv6(0);
    packet[6] = 17;
    packet.truncate(40);
    packet.extend(from_port.to_be_bytes());
    packet.extend(to_port.to_be_bytes());
    packet.extend([0, 60, 0, 0]);
    packet
}

fn check_hostile_frames(address: Option<[u8; 4]>) {
    let all = [0xff; 6];
    let v6 = [0x33, 0x33, 0, 0, 0, 1];
    let guest = [10, 1, 0, 5];
    let other = [10, 1, 0, 99];
    let ip4 = |from, sport, dport| frame(all, MAC_BYTES, 0x0800, &ipv4_udp(from, sport, dport));
    let ip6 = |payload: Vec<u8>| frame(v6, MAC_BYTES, 0x86dd, &payload);

    // What a VM may send.
    assert!(arrives(&ip4(guest, 4000, 4000)), "IPv4");
    assert!(
        arrives(&ip4([0; 4], 68, 67)) || address.is_some(),
        "DHCP client"
    );
    assert!(arrives(&ip6(icmpv6(128))), "ping6");
    assert!(arrives(&ip6(icmpv6(135))), "neighbor solicitation");
    assert!(arrives(&ip6(ipv6_udp(546, 547))), "DHCPv6 client");

    // What it may not.
    let forged = [2, 0, 0, 0, 0, 99];
    assert!(
        !arrives(&frame(all, forged, 0x0800, &ipv4_udp(guest, 1, 1))),
        "MAC"
    );
    assert!(!arrives(&ip4(guest, 67, 68)), "DHCP server");
    assert!(!arrives(&ip6(icmpv6(134))), "router advertisement");
    assert!(!arrives(&ip6(icmpv6(137))), "redirect");
    assert!(!arrives(&ip6(ipv6_udp(547, 546))), "DHCPv6 server");
    for ethertype in [0x8100u16, 0x88a8] {
        let tagged = [&[0, 0, 0x08, 0x00][..], &ipv4_udp(guest, 1, 1)].concat();
        assert!(!arrives(&frame(all, MAC_BYTES, ethertype, &tagged)), "VLAN");
    }
    for last in [0, 3, 0x0e] {
        let to = [0x01, 0x80, 0xc2, 0, 0, last];
        assert!(
            !arrives(&frame(to, MAC_BYTES, 0x0027, &[0x42; 39])),
            "BPDU and co"
        );
    }
    let mut arp = vec![0, 1, 8, 0, 6, 4, 0, 2];
    arp.extend(forged);
    arp.extend(guest);
    arp.extend([0; 10]);
    assert!(!arrives(&frame(all, MAC_BYTES, 0x0806, &arp)), "ARP MAC");

    // Addresses are pinned only if chvm knows them.
    let mut claim = vec![0, 1, 8, 0, 6, 4, 0, 2];
    claim.extend(MAC_BYTES);
    claim.extend(other);
    claim.extend([0; 10]);
    let claim = frame(all, MAC_BYTES, 0x0806, &claim);
    assert_eq!(arrives(&claim), address.is_none(), "ARP address");
    assert_eq!(
        arrives(&ip4(other, 4000, 4000)),
        address.is_none(),
        "source address"
    );
}

async fn scenario() {
    sh("mount -t tmpfs tmpfs /run");
    std::fs::create_dir_all("/run/netns").unwrap();
    sh("ip link set lo up");
    sh("ip netns add lan");
    // A bridge of the host, with an address, an MTU and an uplink.
    sh("ip link add br0 type bridge");
    sh("ip link add up0 mtu 1400 type veth peer name eth0 netns lan");
    sh("ip link set up0 master br0");
    sh("ip link set up0 up");
    sh("ip link set br0 up");
    sh("ip addr add 10.1.0.1/24 dev br0");
    sh("ip -n lan link set eth0 mtu 1400 up");
    sh("ip -n lan addr add 10.1.0.2/24 dev eth0");
    // As Docker does.
    sh("iptables -P FORWARD DROP");
    sh("ip6tables -P FORWARD DROP");
    let filtered = output("sysctl", &["-n", "net.bridge.bridge-nf-call-iptables"])
        .is_ok_and(|v| v.trim() == "1");
    if !filtered {
        println!("br_netfilter not active: its rules are not tested");
    }
    let before = host_state();

    let address = format!("{GUEST}/24");
    let owned = start(Some(&address)).await;
    serve("lan", "10.1.0.2:80", "lan");
    serve("guest", "0.0.0.0:22", "guest");
    serve("", "10.1.0.1:81", "host");
    assert_eq!(probe("guest", "10.1.0.2:80"), Some("lan 10.1.0.5".into()));
    assert_eq!(probe("lan", "10.1.0.5:22"), Some("guest 10.1.0.2".into()));
    assert_eq!(probe("guest", "10.1.0.1:81"), Some("host 10.1.0.5".into()));
    assert_eq!(probe("", "10.1.0.5:22"), Some("guest 10.1.0.1".into()));
    check_hostile_frames(Some([10, 1, 0, 5]));

    if filtered {
        // Without the accept rules the FORWARD policy cuts the VM off.
        let accept = super::lan::forward_rules(VM, "br0", Program::Iptables);
        for rule in &accept {
            exec::remove_rule(&rule.delete_command()).unwrap();
        }
        assert_eq!(probe("guest", "10.1.0.2:80"), None);
        for rule in &accept {
            exec::add_rule(rule).unwrap();
        }
        assert_eq!(probe("guest", "10.1.0.2:80"), Some("lan 10.1.0.5".into()));
        // They name the VM's port only.
        let listed = sh("iptables -S FORWARD");
        assert!(listed.lines().skip(1).all(|l| l.contains(TAP)), "{listed}");
    }
    stop(&owned);
    assert_eq!(host_state(), before, "after a static VM");

    // DHCP: no address to pin. Rules found by tag, without a record.
    start(None).await;
    check_hostile_frames(None);
    lan_network(None).teardown(VM).await.unwrap();
    sh("ip netns delete guest");
    assert_eq!(host_state(), before, "after a DHCP VM");
}

#[test]
#[ignore = "needs unprivileged user namespaces, iptables and ebtables"]
fn netns_lan_mode_behaves_as_documented() {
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
        .args(["netns_lan_mode", "--ignored", "--nocapture"])
        .env(CHILD_MARKER, "1")
        .status()
        .unwrap();
    assert!(status.success());
}
