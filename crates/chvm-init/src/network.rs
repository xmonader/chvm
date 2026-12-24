use std::ffi::CString;
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Command;

use crate::process;

pub fn setup_network() -> Result<(), Box<dyn std::error::Error>> {
    let ip_cmd = crate::helpers::find_binary("ip", &["/sbin/ip", "/chvm-bin/ip"]);

    ensure_hosts(Path::new("/etc/hosts"));

    // Bring up loopback — use ioctl directly so it works even without iproute2
    bring_up_loopback();

    let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
    let mut ip_addr = None;
    let mut gateway = None;
    let mut dns_servers = Vec::new();
    // In LAN mode without a static address: the name to ask for a lease with.
    let mut dhcp_name = None;

    for part in cmdline.split_whitespace() {
        if let Some(val) = part.strip_prefix("chvm.ip=") {
            ip_addr = Some(val.to_string());
        } else if ip_addr.is_none() {
            if let Some(val) = part.strip_prefix("ip=") {
                ip_addr = Some(val.to_string());
            }
        }

        if let Some(val) = part.strip_prefix("chvm.gw=") {
            gateway = Some(val.to_string());
        } else if gateway.is_none() {
            if let Some(val) = part.strip_prefix("gw=") {
                gateway = Some(val.to_string());
            }
        }

        if let Some(val) = part.strip_prefix("chvm.dhcp=") {
            dhcp_name = Some(val.to_string());
        }

        if let Some(val) = part.strip_prefix("chvm.dns=") {
            dns_servers.extend(
                val.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
            );
        }
    }

    if dns_servers.is_empty() {
        dns_servers = crate::helpers::DNS_SERVERS
            .iter()
            .map(|server| server.to_string())
            .collect();
    }

    // Bring up eth0 — prefer a real ip implementation when available.
    if !run_ip(&ip_cmd, &["link", "set", "eth0", "up"]) {
        bring_up_interface("eth0");
    }

    if let Some(ref addr) = ip_addr {
        println!(
            "[init] Configuring network: ip={addr} gw={}",
            gateway.as_deref().unwrap_or("none")
        );

        let configured_with_ip = run_ip(&ip_cmd, &["addr", "add", addr, "dev", "eth0"])
            && gateway
                .as_deref()
                .is_none_or(|gw| run_ip(&ip_cmd, &["route", "add", "default", "via", gw]));

        if !configured_with_ip {
            if let Err(e) = configure_static_ipv4("eth0", addr, gateway.as_deref()) {
                eprintln!("[init] Warning: static network configuration failed: {e}");
            }
        }

        setup_dns(&dns_servers, None);
    } else if let Some(name) = dhcp_name {
        println!("[init] Asking for an address with DHCP...");
        crate::dhcp::start(name, dns_servers);
        // The lease says which DNS servers to use; there may be none yet.
        return Ok(());
    } else {
        println!("[init] No static IP configured, trying DHCP...");
        let dhcp_clients = [
            "/sbin/dhclient",
            "/usr/sbin/dhclient",
            "/sbin/udhcpc",
            "/bin/udhcpc",
        ];
        let mut found = false;
        for d in &dhcp_clients {
            if Path::new(d).exists() {
                // Bound the DHCP attempt so a leaseless bridge degrades to a
                // no-IP warning instead of blocking boot forever: busybox
                // udhcpc retries indefinitely and ISC dhclient backs off
                // indefinitely, and waiting for it would hang init.
                let args = dhcp_client_args(d);
                match process::run_captured(Command::new(d).args(&args)) {
                    Ok((code, stderr)) if code != 0 => {
                        eprintln!("[init] Warning: DHCP client {d} failed: {stderr}");
                    }
                    Err(e) => {
                        eprintln!("[init] Warning: Failed to run DHCP client {d}: {e}");
                    }
                    _ => {}
                }
                found = true;
                break;
            }
        }
        if !found {
            setup_dns(&dns_servers, None);
        }
    }

    // Always ensure DNS
    if !Path::new("/etc/resolv.conf").exists() {
        setup_dns(&dns_servers, None);
    }

    Ok(())
}

/// Build a bounded argument list for the given DHCP client binary.
///
/// A leaseless network must not block boot: without these flags busybox
/// `udhcpc` retries forever and ISC `dhclient` backs off indefinitely.
/// - udhcpc: `-i eth0 -n -q -t 3 -T 3` -> at most 3 discovers, 3s apart,
///   then exit (`-n`) after acquiring or failing (`-q`).
/// - dhclient: `-1 eth0` -> try once, exit if no lease is obtained.
fn dhcp_client_args(client_path: &str) -> Vec<String> {
    let is_udhcpc = Path::new(client_path)
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.contains("udhcpc"))
        .unwrap_or(false);

    if is_udhcpc {
        ["-i", "eth0", "-n", "-q", "-t", "3", "-T", "3"]
            .iter()
            .map(ToString::to_string)
            .collect()
    } else {
        ["-1", "eth0"].iter().map(ToString::to_string).collect()
    }
}

/// Run an `ip` command best-effort. Returns true if the command succeeded.
fn run_ip(ip_cmd: &Option<String>, args: &[&str]) -> bool {
    if let Some(ref ip) = ip_cmd {
        match process::run_captured(Command::new(ip).args(args)) {
            Ok((code, stderr)) if code != 0 => {
                eprintln!("[init] Warning: ip {} failed: {stderr}", args.join(" "));
                false
            }
            Err(e) => {
                eprintln!("[init] Warning: Failed to run ip {}: {e}", args.join(" "));
                false
            }
            _ => true,
        }
    } else {
        false
    }
}

/// Bring up a network interface using ioctl, no external binaries needed.
fn bring_up_interface(name: &str) {
    unsafe {
        let sock = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if sock < 0 {
            return;
        }

        let mut ifr = new_ifreq(name);

        // Get current flags
        if libc::ioctl(sock, libc::SIOCGIFFLAGS as _, &mut ifr) == 0 {
            // Set IFF_UP
            ifr.ifr_ifru.ifru_flags |= libc::IFF_UP as i16;
            libc::ioctl(sock, libc::SIOCSIFFLAGS as _, &ifr);
        }

        libc::close(sock);
    }
}

fn bring_up_loopback() {
    bring_up_interface("lo");
}

fn configure_static_ipv4(
    ifname: &str,
    cidr: &str,
    gateway: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (ip, netmask) = parse_ipv4_cidr(cidr)?;

    unsafe {
        let sock = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if sock < 0 {
            return Err(std::io::Error::last_os_error().into());
        }

        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            set_ifreq_sockaddr(sock, ifname, libc::SIOCSIFADDR as _, ip)?;
            let configured_ip = get_ifreq_sockaddr(sock, ifname, libc::SIOCGIFADDR as _)?;
            if configured_ip != ip {
                return Err(format!(
                    "configured IPv4 mismatch on {ifname}: expected {ip}, got {configured_ip}"
                )
                .into());
            }

            set_ifreq_sockaddr(sock, ifname, libc::SIOCSIFNETMASK as _, netmask)?;

            if let Some(gw) = gateway {
                add_default_route(sock, ifname, gw)?;
            }
            Ok(())
        })();

        libc::close(sock);
        result
    }
}

fn parse_ipv4_cidr(cidr: &str) -> Result<(Ipv4Addr, Ipv4Addr), Box<dyn std::error::Error>> {
    let (ip, prefix) = cidr
        .split_once('/')
        .ok_or_else(|| format!("invalid CIDR address: {cidr}"))?;

    let ip: Ipv4Addr = ip.parse()?;
    let prefix_len: u8 = prefix.parse()?;
    if prefix_len > 32 {
        return Err(format!("invalid IPv4 prefix length: {prefix_len}").into());
    }

    let mask = if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - prefix_len)
    };

    Ok((ip, Ipv4Addr::from(mask.to_be_bytes())))
}

unsafe fn set_ifreq_sockaddr(
    sock: libc::c_int,
    ifname: &str,
    request: libc::Ioctl,
    addr: Ipv4Addr,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut ifr = new_ifreq(ifname);
    ifr.ifr_ifru.ifru_addr = sockaddr_from_ipv4(addr);

    if libc::ioctl(sock, request, &ifr) != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    Ok(())
}

unsafe fn get_ifreq_sockaddr(
    sock: libc::c_int,
    ifname: &str,
    request: libc::Ioctl,
) -> Result<Ipv4Addr, Box<dyn std::error::Error>> {
    let mut ifr = new_ifreq(ifname);

    if libc::ioctl(sock, request, &mut ifr) != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    sockaddr_to_ipv4(ifr.ifr_ifru.ifru_addr)
}

unsafe fn add_default_route(
    sock: libc::c_int,
    ifname: &str,
    gateway: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    add_route(sock, ifname, Some(gateway.parse()?))
}

/// The default route through `gateway`.
unsafe fn add_route(
    sock: libc::c_int,
    ifname: &str,
    gateway: Option<Ipv4Addr>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut route: libc::rtentry = std::mem::zeroed();
    route.rt_dst = sockaddr_from_ipv4(Ipv4Addr::UNSPECIFIED);
    route.rt_gateway = sockaddr_from_ipv4(gateway.unwrap_or(Ipv4Addr::UNSPECIFIED));
    route.rt_genmask = sockaddr_from_ipv4(Ipv4Addr::UNSPECIFIED);
    route.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
    add_rtentry(sock, ifname, route)
}

/// A route to one host on the link of `ifname`.
unsafe fn add_route_to(
    sock: libc::c_int,
    ifname: &str,
    host: Ipv4Addr,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut route: libc::rtentry = std::mem::zeroed();
    route.rt_dst = sockaddr_from_ipv4(host);
    route.rt_genmask = sockaddr_from_ipv4(Ipv4Addr::BROADCAST);
    route.rt_flags = libc::RTF_UP | libc::RTF_HOST;
    add_rtentry(sock, ifname, route)
}

unsafe fn add_rtentry(
    sock: libc::c_int,
    ifname: &str,
    mut route: libc::rtentry,
) -> Result<(), Box<dyn std::error::Error>> {
    let ifname = CString::new(ifname)?;
    route.rt_dev = ifname.as_ptr() as *mut libc::c_char;

    if libc::ioctl(sock, libc::SIOCADDRT as _, &route) != 0 {
        return Err(std::io::Error::last_os_error().into());
    }

    Ok(())
}

unsafe fn new_ifreq(ifname: &str) -> libc::ifreq {
    let mut ifr: libc::ifreq = std::mem::zeroed();
    let name_bytes = ifname.as_bytes();
    let copy_len = name_bytes.len().min(libc::IFNAMSIZ - 1);
    std::ptr::copy_nonoverlapping(
        name_bytes.as_ptr(),
        ifr.ifr_name.as_mut_ptr() as *mut u8,
        copy_len,
    );
    ifr
}

fn sockaddr_from_ipv4(addr: Ipv4Addr) -> libc::sockaddr {
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    sa.sin_family = libc::AF_INET as libc::sa_family_t;
    sa.sin_addr = libc::in_addr {
        s_addr: u32::from_ne_bytes(addr.octets()),
    };

    unsafe { std::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(sa) }
}

fn sockaddr_to_ipv4(sa: libc::sockaddr) -> Result<Ipv4Addr, Box<dyn std::error::Error>> {
    if sa.sa_family != libc::AF_INET as libc::sa_family_t {
        return Err(format!("unexpected sockaddr family: {}", sa.sa_family).into());
    }

    let sin: libc::sockaddr_in = unsafe { std::mem::transmute(sa) };
    Ok(Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes()))
}

/// Give `ifname` a leased address. Unlike a static one, its router may be
/// outside the subnet, as some providers have it.
pub fn configure_leased(
    ifname: &str,
    cidr: &str,
    router: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    configure_static_ipv4(ifname, cidr, None)?;
    let Some(router) = router else {
        return Ok(());
    };
    let router: Ipv4Addr = router.parse()?;
    with_socket(|sock| {
        if unsafe { add_route(sock, ifname, Some(router)) }.is_ok() {
            return Ok(());
        }
        // Say that the router is on this link, then try again.
        unsafe {
            add_route_to(sock, ifname, router)?;
            add_route(sock, ifname, Some(router))
        }
    })
}

/// Take the IPv4 address of `ifname`, and with it its routes.
pub fn remove_ipv4(ifname: &str) -> Result<(), Box<dyn std::error::Error>> {
    with_socket(|sock| unsafe {
        set_ifreq_sockaddr(sock, ifname, libc::SIOCSIFADDR as _, Ipv4Addr::UNSPECIFIED)
    })
}

/// The IPv4 address of `ifname` with its prefix length, if it has one.
pub fn ipv4_of(ifname: &str) -> Option<String> {
    let mut found = None;
    with_socket(|sock| unsafe {
        let address = get_ifreq_sockaddr(sock, ifname, libc::SIOCGIFADDR as _)?;
        let mask = get_ifreq_sockaddr(sock, ifname, libc::SIOCGIFNETMASK as _)?;
        found = Some(format!("{address}/{}", u32::from(mask).leading_ones()));
        Ok(())
    })
    .ok()?;
    found
}

fn with_socket(
    work: impl FnOnce(libc::c_int) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if sock < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let result = work(sock);
    unsafe { libc::close(sock) };
    result
}

/// Write a file. A symlink that leads nowhere is replaced: images often link
/// resolv.conf to a file that a service such as systemd-resolved would create.
fn write_through_dangling_link(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if path.is_symlink() && !path.exists() {
        std::fs::remove_file(path)?;
    }
    std::fs::write(path, content)
}

/// Make localhost resolvable in images without a hosts file. Container
/// runtimes provide it, so images commonly ship none, or an empty one.
fn ensure_hosts(path: &Path) {
    let has_entries = std::fs::read(path).is_ok_and(|c| !c.trim_ascii().is_empty());
    if has_entries {
        return;
    }
    let content = "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n";
    if let Err(e) = write_through_dangling_link(path, content) {
        eprintln!("[init] Warning: Failed to write {}: {e}", path.display());
    }
}

pub fn setup_dns(servers: &[String], search: Option<&str>) {
    let config = format!(
        "# Generated by CHVM init\n{}{}",
        search.map_or(String::new(), |domain| format!("search {domain}\n")),
        servers
            .iter()
            .map(|s| format!("nameserver {s}\n"))
            .collect::<String>()
    );
    match write_through_dangling_link(Path::new("/etc/resolv.conf"), &config) {
        Ok(()) => println!("[init] DNS configured ({})", servers.join(", ")),
        Err(e) => eprintln!("[init] Warning: Failed to configure DNS: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ipv4_cidr_valid() {
        let (ip, netmask) = parse_ipv4_cidr("192.168.200.2/24").unwrap();
        assert_eq!(ip, Ipv4Addr::new(192, 168, 200, 2));
        assert_eq!(netmask, Ipv4Addr::new(255, 255, 255, 0));
    }

    #[test]
    fn parse_ipv4_cidr_rejects_invalid_prefix() {
        assert!(parse_ipv4_cidr("192.168.200.2/33").is_err());
    }

    #[test]
    fn sockaddr_round_trip_ipv4() {
        let addr = Ipv4Addr::new(192, 168, 200, 2);
        let sockaddr = sockaddr_from_ipv4(addr);
        assert_eq!(sockaddr_to_ipv4(sockaddr).unwrap(), addr);
    }

    #[test]
    fn dhcp_client_args_bounds_udhcpc() {
        let args = dhcp_client_args("/sbin/udhcpc");
        assert_eq!(args, ["-i", "eth0", "-n", "-q", "-t", "3", "-T", "3"]);
    }

    #[test]
    fn dhcp_client_args_bounds_dhclient() {
        let args = dhcp_client_args("/usr/sbin/dhclient");
        assert_eq!(args, ["-1", "eth0"]);
    }

    #[test]
    fn dhcp_client_args_detects_client_by_filename() {
        assert_eq!(dhcp_client_args("/bin/udhcpc")[1..3], ["eth0", "-n"]);
        assert_eq!(dhcp_client_args("/sbin/dhclient"), ["-1", "eth0"]);
    }

    #[test]
    fn hosts_and_resolv_conf_are_created_but_not_clobbered() {
        let dir = std::env::temp_dir().join(format!("chvm-init-test-{}", std::process::id()));
        let read = |p: &Path| std::fs::read_to_string(p).unwrap();
        std::fs::create_dir_all(&dir).unwrap();

        // Also creates a missing directory
        let hosts = dir.join("etc/hosts");
        ensure_hosts(&hosts);
        assert!(read(&hosts).starts_with("127.0.0.1\tlocalhost\n"));
        std::fs::write(&hosts, "10.0.0.1 mine\n").unwrap();
        ensure_hosts(&hosts);
        assert_eq!(read(&hosts), "10.0.0.1 mine\n");

        let link = dir.join("resolv.conf");
        std::os::unix::fs::symlink("../run/nowhere/stub.conf", &link).unwrap();
        write_through_dangling_link(&link, "a").unwrap();
        assert!(!link.is_symlink());
        assert_eq!(read(&link), "a");

        // A link that works is followed
        let good = dir.join("good");
        std::os::unix::fs::symlink(&link, &good).unwrap();
        write_through_dangling_link(&good, "b").unwrap();
        assert!(good.is_symlink());
        assert_eq!(read(&link), "b");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
