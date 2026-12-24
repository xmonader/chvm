//! A DHCPv4 client (RFC 2131) for `eth0`, for VMs on a LAN of the host. Images
//! seldom have one, and those that do run it once and let the lease lapse.
//!
//! It asks for a lease, renews it from T1 with the server that gave it, from T2
//! with any server, and removes the address when the lease ends.
//!
//! It talks over an ordinary UDP socket bound to the interface, and asks the
//! server to answer by broadcast, as it cannot be answered at an address it
//! does not have yet. A server that ignores that request is not heard. It does
//! not probe the offered address for a conflict.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::network;

const INTERFACE: &str = "eth0";
const SERVER_PORT: u16 = 67;
const CLIENT_PORT: u16 = 68;
/// How long booting waits for the first lease.
const BOOT_WAIT: Duration = Duration::from_secs(10);
/// Shortest and longest time between two requests without an answer.
const FIRST_RETRY: Duration = Duration::from_secs(2);
const LAST_RETRY: Duration = Duration::from_secs(64);
/// How often a REQUEST for an offer is sent before starting over.
const REQUEST_ATTEMPTS: u32 = 4;
/// Shorter leases would have us do nothing but renew them.
const MIN_LEASE: u32 = 30;
const INFINITE_LEASE: u32 = u32::MAX;

const MAGIC: [u8; 4] = [99, 130, 83, 99];
const OPTIONS_AT: usize = 240;

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;

const OPT_MASK: u8 = 1;
const OPT_ROUTER: u8 = 3;
const OPT_DNS: u8 = 6;
const OPT_HOSTNAME: u8 = 12;
const OPT_DOMAIN: u8 = 15;
const OPT_REQUESTED_IP: u8 = 50;
const OPT_LEASE: u8 = 51;
const OPT_OVERLOAD: u8 = 52;
const OPT_TYPE: u8 = 53;
const OPT_SERVER: u8 = 54;
const OPT_PARAMETERS: u8 = 55;
const OPT_MAX_SIZE: u8 = 57;
const OPT_T1: u8 = 58;
const OPT_T2: u8 = 59;
const OPT_CLIENT_ID: u8 = 61;

type Options = BTreeMap<u8, Vec<u8>>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Lease {
    address: Ipv4Addr,
    prefix: u8,
    router: Option<Ipv4Addr>,
    dns: Vec<Ipv4Addr>,
    domain: Option<String>,
    server: Ipv4Addr,
    /// Seconds, as are `t1` and `t2`.
    lease: u32,
    t1: u32,
    t2: u32,
}

#[derive(Debug)]
struct Reply {
    kind: u8,
    address: Ipv4Addr,
    options: Options,
}

/// Get an address and keep it, on a thread of its own. Waits a while for the
/// first one, so that the command starts with a network if there is a server.
pub fn start(hostname: String, fallback_dns: Vec<String>) {
    let client = match Client::open(hostname, fallback_dns) {
        Ok(client) => client,
        Err(e) => return eprintln!("[init] Warning: Cannot start DHCP: {e}"),
    };
    let (bound, first) = mpsc::channel();
    if !crate::signal::spawn_thread("dhcp", move || client.run(&bound)) {
        return;
    }
    if first.recv_timeout(BOOT_WAIT).is_err() {
        eprintln!("[init] Warning: No DHCP lease yet, still trying");
    }
}

struct Client {
    socket: UdpSocket,
    mac: [u8; 6],
    hostname: String,
    fallback_dns: Vec<String>,
}

impl Client {
    fn open(hostname: String, fallback_dns: Vec<String>) -> std::io::Result<Self> {
        Ok(Self {
            mac: interface_mac(INTERFACE)?,
            socket: client_socket(INTERFACE)?,
            hostname,
            fallback_dns,
        })
    }

    fn run(self, bound: &mpsc::Sender<()>) {
        loop {
            let (mut lease, mut since) = self.acquire();
            self.apply(&lease, None);
            println!(
                "[init] DHCP lease: ip={}/{} gw={} for {}s",
                lease.address,
                lease.prefix,
                lease
                    .router
                    .map_or("none".into(), |router| router.to_string()),
                lease.lease
            );
            let _ = bound.send(());

            while let Some((new, at)) = self.extend(&lease, since) {
                if new.address != lease.address {
                    println!("[init] DHCP address changed to {}", new.address);
                }
                self.apply(&new, Some(&lease));
                (lease, since) = (new, at);
            }
            eprintln!("[init] Warning: DHCP lease of {} ended", lease.address);
            if let Err(e) = network::remove_ipv4(INTERFACE) {
                eprintln!("[init] Warning: Cannot remove the address: {e}");
            }
        }
    }

    /// DISCOVER and REQUEST until a server acknowledges. Returns the lease and
    /// when it was asked for.
    fn acquire(&self) -> (Lease, Instant) {
        let mut retry = FIRST_RETRY;
        // The same for every retry, as a slow server answers an earlier one.
        let mut xid = random_u32();
        loop {
            self.send(DISCOVER, xid, None, &[], Ipv4Addr::BROADCAST);
            let offer = self.receive(xid, retry, |reply| {
                (reply.kind == OFFER).then(|| Some((reply.address, server_of(reply)?)))?
            });
            let Some((address, server)) = offer else {
                retry = (retry * 2).min(LAST_RETRY);
                continue;
            };
            let chosen = [
                (OPT_REQUESTED_IP, address.octets().to_vec()),
                (OPT_SERVER, server.octets().to_vec()),
            ];
            let mut wait = FIRST_RETRY;
            for _ in 0..REQUEST_ATTEMPTS {
                let at = Instant::now();
                self.send(REQUEST, xid, None, &chosen, Ipv4Addr::BROADCAST);
                let answer = self.receive(xid, wait, |reply| {
                    match (reply.kind, server_of(reply)) {
                        (ACK, _) => lease_from(reply, server).map(Some),
                        // Only the server we chose can refuse.
                        (NAK, Some(from)) if from == server => Some(None),
                        _ => None,
                    }
                });
                match answer {
                    Some(Some(lease)) => return (lease, at),
                    Some(None) => break,
                    None => wait *= 2,
                }
            }
            std::thread::sleep(FIRST_RETRY);
            xid = random_u32();
        }
    }

    /// Wait until the lease wants renewing and renew it. `None` once it has
    /// ended or a server has withdrawn it.
    fn extend(&self, lease: &Lease, since: Instant) -> Option<(Lease, Instant)> {
        if lease.lease == INFINITE_LEASE {
            loop {
                std::thread::park();
            }
        }
        let after = |seconds: u32| since + Duration::from_secs(seconds.into());
        std::thread::sleep(after(lease.t1).saturating_duration_since(Instant::now()));
        let xid = random_u32();
        loop {
            let now = Instant::now();
            let (to, wait) = renewal(lease, now.saturating_duration_since(since))?;
            self.send(REQUEST, xid, Some(lease.address), &[], to);
            let answer = self.receive(xid, wait, |reply| match reply.kind {
                ACK => lease_from(reply, lease.server).map(Some),
                NAK => Some(None),
                _ => None,
            });
            match answer {
                Some(Some(new)) => return Some((new, now)),
                Some(None) => return None,
                None => {}
            }
        }
    }

    fn send(
        &self,
        kind: u8,
        xid: u32,
        current: Option<Ipv4Addr>,
        more: &[(u8, Vec<u8>)],
        to: Ipv4Addr,
    ) {
        let message = message(kind, xid, self.mac, current, &self.hostname, more);
        // A failure to send is as good as no answer: the caller tries again.
        if let Err(e) = self
            .socket
            .send_to(&message, SocketAddrV4::new(to, SERVER_PORT))
        {
            eprintln!("[init] Warning: Cannot send a DHCP request: {e}");
        }
    }

    /// The first reply to `xid` within `wait` that `accept` makes something of.
    fn receive<T>(
        &self,
        xid: u32,
        wait: Duration,
        accept: impl Fn(&Reply) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + wait;
        let mut buffer = [0u8; 2048];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            if self.socket.set_read_timeout(Some(left)).is_err() {
                std::thread::sleep(left);
                return None;
            }
            match self.socket.recv(&mut buffer) {
                Ok(n) => {
                    let found = parse(&buffer[..n], xid, self.mac).and_then(|r| accept(&r));
                    if found.is_some() {
                        return found;
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return None;
                }
                // Such as the interface going down. Do not spin on it.
                Err(_) => std::thread::sleep(left.min(FIRST_RETRY)),
            }
        }
    }

    /// Configure the interface and resolv.conf, changing only what differs.
    fn apply(&self, lease: &Lease, old: Option<&Lease>) {
        let net = |l: &Lease| (l.address, l.prefix, l.router);
        if old.map(net) != Some(net(lease)) {
            // Removes the old address and its routes.
            if old.is_some() {
                let _ = network::remove_ipv4(INTERFACE);
            }
            let cidr = format!("{}/{}", lease.address, lease.prefix);
            let router = lease.router.map(|router| router.to_string());
            if let Err(e) = network::configure_leased(INTERFACE, &cidr, router.as_deref()) {
                eprintln!("[init] Warning: Cannot configure {cidr}: {e}");
            }
        }
        let names = |l: &Lease| (l.dns.clone(), l.domain.clone());
        if old.map(names) != Some(names(lease)) {
            let servers: Vec<String> = if lease.dns.is_empty() {
                self.fallback_dns.clone()
            } else {
                lease.dns.iter().map(ToString::to_string).collect()
            };
            network::setup_dns(&servers, lease.domain.as_deref());
        }
    }
}

/// Where to send the next renewal of a lease that is `age` old, and how long to
/// wait for the answer. `None` once it has ended.
fn renewal(lease: &Lease, age: Duration) -> Option<(Ipv4Addr, Duration)> {
    let seconds = |s: u32| Duration::from_secs(s.into());
    let (to, until) = if age < seconds(lease.t2) {
        (lease.server, seconds(lease.t2))
    } else {
        (Ipv4Addr::BROADCAST, seconds(lease.lease))
    };
    let left = until.checked_sub(age).filter(|left| !left.is_zero())?;
    // Half of what is left, but not so often that the server is flooded.
    Some((to, (left / 2).clamp(FIRST_RETRY, LAST_RETRY).min(left)))
}

fn message(
    kind: u8,
    xid: u32,
    mac: [u8; 6],
    current: Option<Ipv4Addr>,
    hostname: &str,
    more: &[(u8, Vec<u8>)],
) -> Vec<u8> {
    let mut message = vec![0u8; OPTIONS_AT];
    // BOOTREQUEST, Ethernet, address length.
    message[..3].copy_from_slice(&[1, 1, 6]);
    message[4..8].copy_from_slice(&xid.to_be_bytes());
    match current {
        Some(address) => message[12..16].copy_from_slice(&address.octets()),
        // No address to answer at: broadcast.
        None => message[10] = 0x80,
    }
    message[28..34].copy_from_slice(&mac);
    message[236..OPTIONS_AT].copy_from_slice(&MAGIC);

    let client_id = [&[1u8][..], &mac].concat();
    let options = [
        (OPT_TYPE, vec![kind]),
        (OPT_CLIENT_ID, client_id),
        (OPT_HOSTNAME, hostname.as_bytes().to_vec()),
        (OPT_MAX_SIZE, 1500u16.to_be_bytes().to_vec()),
        (
            OPT_PARAMETERS,
            vec![
                OPT_MASK, OPT_ROUTER, OPT_DNS, OPT_DOMAIN, OPT_LEASE, OPT_SERVER, OPT_T1, OPT_T2,
            ],
        ),
    ];
    for (code, value) in options.iter().chain(more) {
        let value = &value[..value.len().min(255)];
        message.extend([*code, value.len() as u8]);
        message.extend_from_slice(value);
    }
    message.push(255);
    // Some servers and relays drop shorter ones than BOOTP's.
    message.resize(message.len().max(300), 0);
    message
}

fn read_options(mut field: &[u8], options: &mut Options) {
    while let Some((&code, rest)) = field.split_first() {
        field = rest;
        match code {
            0 => continue,
            255 => return,
            _ => {}
        }
        let Some((&len, rest)) = field.split_first() else {
            return;
        };
        let Some((value, rest)) = rest.split_at_checked(len.into()) else {
            return;
        };
        // An option given twice is one value split in two (RFC 3396).
        options.entry(code).or_default().extend_from_slice(value);
        field = rest;
    }
}

/// A server's reply to the request `xid` of the interface with `mac`.
fn parse(packet: &[u8], xid: u32, mac: [u8; 6]) -> Option<Reply> {
    if packet.len() < OPTIONS_AT
        || packet[0] != 2
        || packet[4..8] != xid.to_be_bytes()
        || packet[28..34] != mac
        || packet[236..OPTIONS_AT] != MAGIC
    {
        return None;
    }
    let mut options = Options::new();
    read_options(&packet[OPTIONS_AT..], &mut options);
    let overload = options.get(&OPT_OVERLOAD).and_then(|v| v.first().copied());
    if matches!(overload, Some(1 | 3)) {
        read_options(&packet[108..236], &mut options);
    }
    if matches!(overload, Some(2 | 3)) {
        read_options(&packet[44..108], &mut options);
    }
    Some(Reply {
        kind: *options.get(&OPT_TYPE)?.first()?,
        address: Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]),
        options,
    })
}

fn addresses(options: &Options, code: u8) -> Vec<Ipv4Addr> {
    (options.get(&code).map_or(&[][..], Vec::as_slice))
        .chunks_exact(4)
        .map(|a| Ipv4Addr::new(a[0], a[1], a[2], a[3]))
        .collect()
}

fn number(options: &Options, code: u8) -> Option<u32> {
    let value = options.get(&code)?;
    Some(u32::from_be_bytes(value.as_slice().try_into().ok()?))
}

fn server_of(reply: &Reply) -> Option<Ipv4Addr> {
    addresses(&reply.options, OPT_SERVER).first().copied()
}

/// The lease an ACK grants, `None` if it is not one that can be used.
fn lease_from(reply: &Reply, asked: Ipv4Addr) -> Option<Lease> {
    let options = &reply.options;
    let address = reply.address;
    if address.is_unspecified() || address.is_broadcast() || address.is_multicast() {
        return None;
    }
    let lease = number(options, OPT_LEASE)?.max(MIN_LEASE);
    let mask = addresses(options, OPT_MASK).first().map_or_else(
        // The historic class of the address.
        || match address.octets()[0] {
            0..=127 => 0xff00_0000,
            128..=191 => 0xffff_0000,
            _ => 0xffff_ff00,
        },
        |mask| u32::from(*mask),
    );
    let t2 = number(options, OPT_T2)
        .filter(|t2| *t2 < lease)
        .unwrap_or(lease - lease / 8);
    let t1 = number(options, OPT_T1)
        .filter(|t1| *t1 < t2)
        .unwrap_or((lease / 2).min(t2));
    let domain = options.get(&OPT_DOMAIN).and_then(|value| {
        let name = std::str::from_utf8(value).ok()?.trim_end_matches('\0');
        let valid = !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'));
        valid.then(|| name.to_string())
    });
    Some(Lease {
        address,
        prefix: mask.leading_ones() as u8,
        router: addresses(options, OPT_ROUTER).first().copied(),
        dns: addresses(options, OPT_DNS),
        domain,
        server: server_of(reply).unwrap_or(asked),
        lease,
        t1,
        t2,
    })
}

fn random_u32() -> u32 {
    let mut bytes = [0u8; 4];
    if let Ok(mut source) = std::fs::File::open("/dev/urandom") {
        let _ = source.read_exact(&mut bytes);
    }
    u32::from_ne_bytes(bytes)
}

fn interface_mac(name: &str) -> std::io::Result<[u8; 6]> {
    let text = std::fs::read_to_string(format!("/sys/class/net/{name}/address"))?;
    parse_mac(text.trim())
        .ok_or_else(|| std::io::Error::other(format!("{name} has no MAC address")))
}

fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = text.split(':');
    for byte in &mut mac {
        *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

/// UDP port 68 on `interface`, which may have no address yet.
fn client_socket(interface: &str) -> std::io::Result<UdpSocket> {
    let check = |result: libc::c_int| match result {
        0.. => Ok(result),
        _ => Err(std::io::Error::last_os_error()),
    };
    unsafe {
        let fd = check(libc::socket(
            libc::AF_INET,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            0,
        ))?;
        let owned = OwnedFd::from_raw_fd(fd);
        let set = |option: libc::c_int, value: &[u8]| {
            check(libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                option,
                value.as_ptr().cast(),
                value.len() as libc::socklen_t,
            ))
        };
        let on = 1i32.to_ne_bytes();
        set(libc::SO_REUSEADDR, &on)?;
        set(libc::SO_BROADCAST, &on)?;
        set(libc::SO_BINDTODEVICE, interface.as_bytes())?;
        let mut address: libc::sockaddr_in = std::mem::zeroed();
        address.sin_family = libc::AF_INET as libc::sa_family_t;
        address.sin_port = CLIENT_PORT.to_be();
        check(libc::bind(
            fd,
            (&raw const address).cast(),
            std::mem::size_of_val(&address) as libc::socklen_t,
        ))?;
        Ok(UdpSocket::from(owned))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [2, 1, 2, 3, 4, 5];

    fn reply(kind: u8, options: &[(u8, &[u8])]) -> Vec<u8> {
        let mut packet = vec![0u8; OPTIONS_AT];
        packet[0] = 2;
        packet[4..8].copy_from_slice(&7u32.to_be_bytes());
        packet[16..20].copy_from_slice(&[10, 0, 0, 5]);
        packet[28..34].copy_from_slice(&MAC);
        packet[236..].copy_from_slice(&MAGIC);
        packet.extend([OPT_TYPE, 1, kind]);
        for (code, value) in options {
            packet.extend([*code, value.len() as u8]);
            packet.extend_from_slice(value);
        }
        packet.push(255);
        packet
    }

    fn lease(options: &[(u8, &[u8])]) -> Option<Lease> {
        let packet = reply(ACK, options);
        lease_from(&parse(&packet, 7, MAC)?, Ipv4Addr::new(10, 0, 0, 9))
    }

    #[test]
    fn a_full_ack_is_understood() {
        let found = lease(&[
            (OPT_MASK, &[255, 255, 0, 0]),
            (OPT_ROUTER, &[10, 0, 0, 1]),
            // Split in two.
            (OPT_DNS, &[10, 0, 0, 2, 1, 1]),
            (OPT_DNS, &[1, 1]),
            (OPT_DOMAIN, b"lan.example\0"),
            (OPT_SERVER, &[10, 0, 0, 3]),
            (OPT_LEASE, &[0, 0, 14, 16]),
        ])
        .unwrap();
        assert_eq!(
            found,
            Lease {
                address: Ipv4Addr::new(10, 0, 0, 5),
                prefix: 16,
                router: Some(Ipv4Addr::new(10, 0, 0, 1)),
                dns: vec![Ipv4Addr::new(10, 0, 0, 2), Ipv4Addr::new(1, 1, 1, 1)],
                domain: Some("lan.example".into()),
                server: Ipv4Addr::new(10, 0, 0, 3),
                lease: 3600,
                t1: 1800,
                t2: 3150,
            }
        );
    }

    #[test]
    fn missing_and_nonsensical_values_have_defaults() {
        let time = 120u32.to_be_bytes();
        let found = lease(&[
            (OPT_LEASE, &time),
            (OPT_T1, &500u32.to_be_bytes()),
            (OPT_DOMAIN, b"a\nnameserver 6.6.6.6"),
        ])
        .unwrap();
        assert_eq!((found.prefix, found.router, found.domain), (8, None, None));
        assert_eq!((found.lease, found.t1, found.t2), (120, 60, 105));
        assert_eq!(found.server, Ipv4Addr::new(10, 0, 0, 9));
        let early = lease(&[(OPT_LEASE, &time), (OPT_T1, &[0, 0, 0, 10])]).unwrap();
        assert_eq!(early.t1, 10);
        assert_eq!(
            lease(&[(OPT_LEASE, &[0, 0, 0, 1])]).unwrap().lease,
            MIN_LEASE
        );
        // Without a lease time it is no lease.
        assert_eq!(lease(&[]), None);
    }

    #[test]
    fn replies_to_others_are_ignored() {
        let packet = reply(OFFER, &[]);
        assert!(parse(&packet, 7, MAC).is_some());
        assert!(parse(&packet, 8, MAC).is_none());
        assert!(parse(&packet, 7, [0; 6]).is_none());
        assert!(parse(&packet[..OPTIONS_AT - 1], 7, MAC).is_none());
        // A request, not a reply.
        let request = message(DISCOVER, 7, MAC, None, "vm", &[]);
        assert!(parse(&request, 7, MAC).is_none());
        // A truncated option ends the list.
        let mut cut = reply(OFFER, &[]);
        cut.pop();
        cut.extend([OPT_DNS, 200, 1]);
        assert_eq!(parse(&cut, 7, MAC).unwrap().kind, OFFER);
    }

    #[test]
    fn options_may_continue_in_the_name_fields() {
        let mut packet = reply(ACK, &[(OPT_OVERLOAD, &[3])]);
        packet[108..115].copy_from_slice(&[OPT_LEASE, 4, 0, 0, 1, 0, 255]);
        packet[44..51].copy_from_slice(&[OPT_ROUTER, 4, 10, 0, 0, 1, 255]);
        let found = lease_from(&parse(&packet, 7, MAC).unwrap(), Ipv4Addr::LOCALHOST).unwrap();
        assert_eq!(found.lease, 256);
        assert_eq!(found.router, Some(Ipv4Addr::new(10, 0, 0, 1)));
    }

    #[test]
    fn requests_ask_for_a_broadcast_only_without_an_address() {
        let discover = message(DISCOVER, 7, MAC, None, "web", &[]);
        assert!(discover.len() >= 300);
        assert_eq!(discover[10], 0x80);
        assert_eq!(discover[28..34], MAC);
        let mut options = Options::new();
        read_options(&discover[OPTIONS_AT..], &mut options);
        assert_eq!(options[&OPT_HOSTNAME], b"web");
        assert_eq!(options[&OPT_CLIENT_ID], [1, 2, 1, 2, 3, 4, 5]);

        let renew = message(
            REQUEST,
            7,
            MAC,
            Some(Ipv4Addr::new(10, 0, 0, 5)),
            "web",
            &[],
        );
        assert_eq!(renew[10], 0);
        assert_eq!(renew[12..16], [10, 0, 0, 5]);
    }

    #[test]
    fn renewal_goes_to_the_server_then_to_anyone_then_ends() {
        let time = 1000u32.to_be_bytes();
        let lease = lease(&[(OPT_LEASE, &time)]).unwrap();
        let at = |seconds| renewal(&lease, Duration::from_secs(seconds));
        let seconds = Duration::from_secs;
        assert_eq!(at(500), Some((lease.server, seconds(64))));
        assert_eq!(at(869), Some((lease.server, seconds(3))));
        assert_eq!(at(874), Some((lease.server, seconds(1))));
        assert_eq!(
            at(875),
            Some((Ipv4Addr::BROADCAST, Duration::from_millis(62_500)))
        );
        assert_eq!(at(999), Some((Ipv4Addr::BROADCAST, seconds(1))));
        assert_eq!(at(1000), None);
    }

    #[test]
    fn mac_addresses_are_read() {
        assert_eq!(parse_mac("02:01:02:03:04:05"), Some(MAC));
        for bad in [
            "",
            "02:01:02:03:04",
            "02:01:02:03:04:05:06",
            "gg:01:02:03:04:05",
        ] {
            assert_eq!(parse_mac(bad), None, "{bad}");
        }
    }
}
