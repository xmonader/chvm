//! The second NIC of `--network mycelium-host`: one address of the host's
//! mycelium node, set up from the kernel command line.

use std::io::{Error, Result};
use std::net::Ipv6Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const PARAM: &str = "chvm.myc6=";
/// The host's address on the other end; it must agree with chvm.
const GATEWAY: Ipv6Addr = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);

#[derive(Debug, PartialEq)]
struct Link {
    address: Ipv6Addr,
    mac: String,
    mtu: u32,
}

fn parse(cmdline: &str) -> Option<Link> {
    let value = (cmdline.split_whitespace()).find_map(|word| word.strip_prefix(PARAM))?;
    let mut fields = value.split(',');
    Some(Link {
        address: fields.next()?.parse().ok()?,
        mac: fields.next()?.to_ascii_lowercase(),
        mtu: fields.next()?.parse().ok()?,
    })
}

/// The interface with this MAC address; the order of NICs is not promised.
fn interface_of(mac: &str) -> Option<String> {
    std::fs::read_dir("/sys/class/net")
        .ok()?
        .flatten()
        .find(|entry| {
            std::fs::read_to_string(entry.path().join("address"))
                .is_ok_and(|address| address.trim() == mac)
        })
        .and_then(|entry| entry.file_name().into_string().ok())
}

/// Configure the NIC, if the VM has one. Without iproute2 in the image, so by
/// ioctl.
pub fn setup() -> Result<()> {
    let cmdline = std::fs::read_to_string("/proc/cmdline")?;
    if !cmdline.contains(PARAM) {
        return Ok(());
    }
    let link = parse(&cmdline).ok_or_else(|| Error::other(format!("invalid {PARAM}")))?;
    let name = interface_of(&link.mac)
        .ok_or_else(|| Error::other(format!("no interface has the address {}", link.mac)))?;

    // The guest takes nothing from the network here and has no other address
    // on this link: the host drops all but `link.address`. The address is its
    // own by construction, so there is nothing to detect duplicates of.
    for (key, value) in [
        ("disable_ipv6", "0"),
        ("accept_ra", "0"),
        ("accept_redirects", "0"),
        ("accept_dad", "0"),
        ("autoconf", "0"),
        ("addr_gen_mode", "1"),
    ] {
        std::fs::write(format!("/proc/sys/net/ipv6/conf/{name}/{key}"), value)
            .map_err(|e| Error::other(format!("cannot set {key} of {name}: {e}")))?;
    }
    configure(&name, &link)?;
    println!("[init] Mycelium address {} on {name}", link.address);
    Ok(())
}

/// `struct in6_rtmsg`, whose fields libc keeps to itself.
#[repr(C)]
struct Route {
    destination: [u8; 16],
    source: [u8; 16],
    gateway: [u8; 16],
    kind: u32,
    destination_length: u16,
    source_length: u16,
    metric: u32,
    info: libc::c_ulong,
    flags: u32,
    index: libc::c_int,
}

fn socket(domain: libc::c_int) -> Result<OwnedFd> {
    // SAFETY: the descriptor is new and owned by nobody else.
    unsafe {
        let fd = libc::socket(domain, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// `ioctl` with a pointer to `argument`, naming `what` failed.
fn ioctl<T>(socket: &OwnedFd, request: libc::Ioctl, argument: &mut T, what: &str) -> Result<()> {
    // SAFETY: every request used here takes a pointer to the given type.
    if unsafe { libc::ioctl(socket.as_raw_fd(), request, argument as *mut T) } != 0 {
        let e = Error::last_os_error();
        return Err(Error::other(format!("cannot {what}: {e}")));
    }
    Ok(())
}

fn configure(name: &str, link: &Link) -> Result<()> {
    let inet = socket(libc::AF_INET)?;
    let inet6 = socket(libc::AF_INET6)?;

    // SAFETY: an all-zero ifreq is valid; the name is shorter than IFNAMSIZ.
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in (ifr.ifr_name.iter_mut()).zip(name.bytes().take(libc::IFNAMSIZ - 1)) {
        *to = from as libc::c_char;
    }

    ifr.ifr_ifru.ifru_mtu = link.mtu as libc::c_int;
    ioctl(&inet, libc::SIOCSIFMTU as _, &mut ifr, "set the MTU")?;
    ioctl(&inet, libc::SIOCGIFFLAGS as _, &mut ifr, "read the flags")?;
    // SAFETY: SIOCGIFFLAGS has just filled in the flags.
    unsafe { ifr.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short };
    ioctl(
        &inet,
        libc::SIOCSIFFLAGS as _,
        &mut ifr,
        "bring the link up",
    )?;
    ioctl(&inet, libc::SIOCGIFINDEX as _, &mut ifr, "find the index")?;
    // SAFETY: SIOCGIFINDEX has just filled in the index.
    let index = unsafe { ifr.ifr_ifru.ifru_ifindex };

    let mut address = libc::in6_ifreq {
        ifr6_addr: libc::in6_addr {
            s6_addr: link.address.octets(),
        },
        ifr6_prefixlen: 128,
        ifr6_ifindex: index,
    };
    ioctl(
        &inet6,
        libc::SIOCSIFADDR as _,
        &mut address,
        "add the address",
    )?;

    // 400::/7 via the host, and nothing else.
    let mut route = Route {
        destination: Ipv6Addr::new(0x0400, 0, 0, 0, 0, 0, 0, 0).octets(),
        source: [0; 16],
        gateway: GATEWAY.octets(),
        kind: 0,
        destination_length: 7,
        source_length: 0,
        metric: 1024,
        info: 0,
        flags: u32::from(libc::RTF_UP | libc::RTF_GATEWAY),
        index,
    };
    ioctl(&inet6, libc::SIOCADDRT as _, &mut route, "add the route")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_parameter_is_read() {
        let link = parse("root=/dev/vda chvm.myc6=537:4167::5,02:AB:00:00:00:01,1400 rw").unwrap();
        assert_eq!(link.address, "537:4167::5".parse::<Ipv6Addr>().unwrap());
        assert_eq!((link.mac.as_str(), link.mtu), ("02:ab:00:00:00:01", 1400));
        for bad in ["", "chvm.myc6=", "chvm.myc6=537::5", "chvm.myc6=x,y,1"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }
}
