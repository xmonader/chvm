//! Published ports and the other programs of the host.
//!
//! The rules of a published port take over its traffic before any socket sees
//! it, so nothing else would notice that a program already serves the port.

use std::io::{ErrorKind, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket};
use std::os::fd::OwnedFd;

use tracing::debug;

use super::rules::protocol_of;
use crate::vm::state::PortForward;

/// A socket that would no longer get its traffic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortInUse {
    protocol: String,
    address: SocketAddr,
}

impl std::fmt::Display for PortInUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "host port {}/{} is already in use by a program that listens on {}",
            self.address.port(),
            self.protocol,
            self.address
        )
    }
}

/// The sockets that publishing `wanted` would cut off.
///
/// Looks for listening sockets instead of trying to bind the port: that also
/// fails for a while after a server has ended (TIME_WAIT), and for ports of
/// outgoing connections, which the rules do not affect.
pub fn find_ports_in_use(wanted: &[PortForward]) -> Result<Vec<PortInUse>> {
    let mut in_use = Vec::new();
    for protocol in ["tcp", "udp"] {
        let ports: Vec<u16> = (wanted.iter())
            .filter(|pf| protocol_of(pf) == protocol)
            .map(|pf| pf.host_port)
            .collect();
        if ports.is_empty() {
            continue;
        }
        for table in [protocol.to_string(), format!("{protocol}6")] {
            // Of this thread, as a thread can be in another network namespace.
            let sockets = match std::fs::read_to_string(format!("/proc/thread-self/net/{table}")) {
                // The kernel has no IPv6.
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                result => result?,
            };
            let affected = listening(&sockets, protocol)
                .filter(|address| ports.contains(&address.port()))
                .filter(|address| match address.ip() {
                    IpAddr::V6(Ipv6Addr::UNSPECIFIED) => accepts_ipv4(protocol, address.port()),
                    IpAddr::V6(ip) => ip.to_ipv4_mapped().is_some_and(is_captured),
                    IpAddr::V4(ip) => is_captured(ip),
                });
            for address in affected {
                let port = PortInUse {
                    protocol: protocol.into(),
                    address,
                };
                if !in_use.contains(&port) {
                    in_use.push(port);
                }
            }
        }
    }
    Ok(in_use)
}

/// Whether [`super::rules::port_forward_rules`] apply to what is sent to `ip`,
/// an address that a socket is bound to.
fn is_captured(ip: Ipv4Addr) -> bool {
    ip == Ipv4Addr::LOCALHOST || !(ip.is_loopback() || ip.is_multicast() || ip.is_broadcast())
}

/// The local addresses of listening sockets in `/proc/net/{tcp,udp}{,6}`.
fn listening<'a>(table: &'a str, protocol: &str) -> impl Iterator<Item = SocketAddr> + 'a {
    // LISTEN; UDP has only CLOSE for sockets without a peer.
    let state = if protocol == "tcp" { "0A" } else { "07" };
    table.lines().skip(1).filter_map(move |line| {
        let mut fields = line.split_whitespace().skip(1);
        let (local, _remote, st) = (fields.next()?, fields.next()?, fields.next()?);
        (st == state).then(|| parse_address(local)).flatten()
    })
}

/// `0100007F:1F90`: the address in words of the host's byte order.
fn parse_address(field: &str) -> Option<SocketAddr> {
    let (ip, port) = field.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let word = |i: usize| {
        let word = u32::from_str_radix(ip.get(i * 8..(i + 1) * 8)?, 16).ok()?;
        Some(word.to_ne_bytes())
    };
    let ip: IpAddr = match ip.len() {
        8 => word(0)?.into(),
        32 => {
            let words = [word(0)?, word(1)?, word(2)?, word(3)?].concat();
            <[u8; 16]>::try_from(words).ok()?.into()
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// Whether the socket on `[::]:port` serves IPv4 as well, which `/proc` does not
/// tell. If so, no IPv4 address can be bound. This one is not used by anything,
/// connections in TIME_WAIT included.
fn accepts_ipv4(protocol: &str, port: u16) -> bool {
    let address = (Ipv4Addr::new(127, 255, 255, 254), port);
    match protocol {
        "tcp" => TcpListener::bind(address).is_err(),
        _ => UdpSocket::bind(address).is_err(),
    }
}

/// Sockets on the published ports of a VM. As long as one is open, other
/// programs fail to listen on its port instead of never getting a connection.
/// Nothing arrives on them, because the rules come first.
///
/// They are for the hypervisor to inherit, which so holds the ports exactly as
/// long as the VM runs.
#[derive(Default)]
pub struct HeldPorts(pub(crate) Vec<OwnedFd>);

/// Hold the ports of `forwards`. Call it once their rules exist.
///
/// A port cannot be held next to, for example, a resolver on 127.0.0.53 or
/// connections that have it as their local port. It works nevertheless.
pub fn hold_ports(forwards: &[PortForward]) -> HeldPorts {
    let held = forwards.iter().filter_map(|pf| {
        let address = (Ipv4Addr::UNSPECIFIED, pf.host_port);
        let socket: Result<OwnedFd> = match protocol_of(pf).as_str() {
            "tcp" => TcpListener::bind(address).map(Into::into),
            _ => UdpSocket::bind(address).map(Into::into),
        };
        socket
            .inspect_err(|e| debug!(port = pf.host_port, error = %e, "Cannot hold host port"))
            .ok()
    });
    HeldPorts(held.collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;
    use std::os::fd::AsRawFd;

    use nix::sys::socket::{
        bind, listen, setsockopt, socket, sockopt, AddressFamily, Backlog, SockFlag, SockType,
        SockaddrIn6,
    };

    fn in_use(port: u16, protocol: &str) -> bool {
        let forward = PortForward {
            host_port: port,
            guest_port: 80,
            protocol: protocol.into(),
        };
        let found = find_ports_in_use(&[forward]).unwrap();
        assert!(found.iter().all(|p| p.address.port() == port), "{found:?}");
        !found.is_empty()
    }

    /// Whether nothing listens on the port once a moment has passed. A program
    /// that another test starts just now has a copy of the sockets we closed,
    /// until it calls exec.
    fn becomes_free(port: u16, protocol: &str) -> bool {
        (0..100).any(|_| {
            let free = !in_use(port, protocol);
            if !free {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            free
        })
    }

    fn tcp_on(address: &str) -> (TcpListener, u16) {
        let listener = TcpListener::bind(address).unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    #[test]
    fn listeners_on_any_captured_address_are_found() {
        for address in ["0.0.0.0:0", "127.0.0.1:0"] {
            let (listener, port) = tcp_on(address);
            assert!(in_use(port, "tcp"), "{address}");
            assert!(in_use(port, ""), "{address}");
            assert!(!in_use(port, "udp"), "{address}");
            drop(listener);
            assert!(becomes_free(port, "tcp"), "{address}");

            let socket = UdpSocket::bind(address).unwrap();
            let port = socket.local_addr().unwrap().port();
            assert!(in_use(port, "udp"), "{address}");
            // Now it only talks to its peer.
            socket.connect("127.0.0.1:9").unwrap();
            assert!(!in_use(port, "udp"), "{address}");
        }
        // The rules leave it alone, as systemd-resolved needs.
        let (_listener, port) = tcp_on("127.0.0.53:0");
        assert!(!in_use(port, "tcp"));
    }

    #[test]
    fn an_ipv6_wildcard_counts_if_it_accepts_ipv4() {
        // Unless the host has no IPv6.
        let Ok(listener) = TcpListener::bind("[::]:0") else {
            return;
        };
        assert!(in_use(listener.local_addr().unwrap().port(), "tcp"));
        let socket6 = UdpSocket::bind("[::]:0").unwrap();
        assert!(in_use(socket6.local_addr().unwrap().port(), "udp"));

        let only6 = socket(
            AddressFamily::Inet6,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC,
            None,
        )
        .unwrap();
        setsockopt(&only6, sockopt::Ipv6V6Only, &true).unwrap();
        let any: SocketAddr = "[::]:0".parse().unwrap();
        let SocketAddr::V6(any) = any else {
            unreachable!()
        };
        bind(only6.as_raw_fd(), &SockaddrIn6::from(any)).unwrap();
        listen(&only6, Backlog::new(1).unwrap()).unwrap();
        let only6 = TcpListener::from(only6);
        assert!(!in_use(only6.local_addr().unwrap().port(), "tcp"));
    }

    #[test]
    fn connections_do_not_count() {
        let (listener, port) = tcp_on("127.0.0.1:0");
        let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (server, _) = listener.accept().unwrap();
        assert!(!in_use(client.local_addr().unwrap().port(), "tcp"));
        // The side that closes first ends up in TIME_WAIT.
        drop((listener, server));
        drop(client);
        assert!(becomes_free(port, "tcp"));
    }

    #[test]
    fn held_ports_are_refused_to_others() {
        let port = tcp_on("0.0.0.0:0").1;
        assert!(becomes_free(port, "tcp"));
        let forward = |protocol: &str| PortForward {
            host_port: port,
            guest_port: 80,
            protocol: protocol.into(),
        };
        let held = hold_ports(&[forward("tcp"), forward("udp")]);
        assert_eq!(held.0.len(), 2);
        assert!(TcpListener::bind(("127.0.0.1", port)).is_err());
        assert!(UdpSocket::bind(("0.0.0.0", port)).is_err());
        assert!(in_use(port, "tcp") && in_use(port, "udp"));
        assert!(hold_ports(&[forward("tcp")]).0.is_empty());
        drop(held);
        assert!(becomes_free(port, "tcp") && becomes_free(port, "udp"));
    }

    #[test]
    fn proc_addresses_are_decoded() {
        if cfg!(target_endian = "big") {
            return;
        }
        let table = "  sl  local_address rem_address   st tx_queue rx_queue\n   \
                     0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000\n   \
                     1: 0200A8C0:0050 0100A8C0:C350 01 00000000:00000000 00:00000000\n   \
                     2: 0000000000000000FFFF00000200A8C0:0050 00000000000000000000000000000000:0000 0A\n   \
                     3: junk:0050 0:0 0A\n";
        let found: Vec<String> = listening(table, "tcp").map(|a| a.to_string()).collect();
        assert_eq!(found, ["127.0.0.1:8080", "[::ffff:192.168.0.2]:80"]);
        assert!(is_captured(Ipv4Addr::UNSPECIFIED));
        assert!(!is_captured(Ipv4Addr::new(224, 0, 0, 251)));
    }
}
