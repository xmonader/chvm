//! Pure construction and parsing of firewall rules.
//!
//! Nothing in this file touches the host: it only produces and interprets
//! argument vectors, so add/check/delete symmetry is unit-testable.

use std::collections::BTreeSet;

use crate::vm::state::PortForward;

/// Seconds an `iptables` call waits for the xtables lock, so that concurrent
/// chvm (or Docker) processes do not make each other's updates fail.
const XTABLES_WAIT_SECS: &str = "30";

/// Comment prefix on every per-VM iptables rule: `chvm:<vm-id>`.
pub const VM_TAG_PREFIX: &str = "chvm:";

/// Comment identifying the iptables rules owned by one VM.
pub fn vm_tag(vm_id: &str) -> String {
    format!("{VM_TAG_PREFIX}{vm_id}")
}

/// TAP device name of a VM: at most 12 bytes for any id, of the 15 an
/// interface name may have.
pub fn tap_device_name(vm_id: &str) -> String {
    let prefix: String = vm_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(8)
        .collect();
    format!("tap-{prefix}")
}

/// Strip an optional `/prefix` from an address.
pub fn bare_ip(ip: &str) -> &str {
    ip.split('/').next().unwrap_or(ip)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Program {
    Iptables,
    Ebtables,
}

impl Program {
    pub fn name(self) -> &'static str {
        match self {
            Program::Iptables => "iptables",
            Program::Ebtables => "ebtables",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "iptables" => Some(Program::Iptables),
            "ebtables" => Some(Program::Ebtables),
            _ => None,
        }
    }

    /// Leading arguments that make concurrent invocations wait for each other.
    pub fn lock_args(self) -> &'static [&'static str] {
        match self {
            Program::Iptables => &["-w", XTABLES_WAIT_SECS],
            Program::Ebtables => &["--concurrent"],
        }
    }
}

/// A complete command line for one of the supported firewall programs.
///
/// Its string form (tokens joined by one space) is what gets persisted in
/// `NetworkOwnership::iptables_rules`; no token chvm produces has whitespace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RuleCommand {
    pub program: Program,
    pub args: Vec<String>,
}

impl std::fmt::Display for RuleCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.program.name(), self.args.join(" "))
    }
}

impl RuleCommand {
    fn new(program: Program, table: &str, op: &str, chain: &str, rest: &[String]) -> Self {
        let mut args: Vec<String> = program.lock_args().iter().map(|s| s.to_string()).collect();
        args.extend(["-t", table, op, chain].map(String::from));
        args.extend_from_slice(rest);
        Self { program, args }
    }

    /// Parse a persisted delete command, accepting only what chvm could have
    /// recorded for `vm_id`.
    ///
    /// State files are handed back to the invoking (non-root) user, while
    /// teardown runs as root. A record is therefore untrusted: it must delete
    /// from a table chvm uses, carry this VM's tag (or TAP), and otherwise
    /// consist only of known flags with one value each. That keeps out
    /// `--modprobe=<program>`, which iptables executes, and rule numbers,
    /// which would delete another rule whatever tag the record carries.
    pub fn parse_owned_delete(record: &str, vm_id: &str) -> Option<Self> {
        let mut tokens = record.split_whitespace().map(String::from);
        let program = Program::from_name(&tokens.next()?)?;
        let args: Vec<String> = tokens.collect();

        let rest = strip_all(&args, program.lock_args())?;
        let [t, table, op, chain, spec @ ..] = rest else {
            return None;
        };
        let known_table = matches!(table.as_str(), "nat" | "filter");
        if t != "-t" || !known_table || op != "-D" || chain.starts_with('-') || !is_rule_spec(spec)
        {
            return None;
        }
        let owned = match program {
            Program::Iptables => has_pair(spec, "--comment", &vm_tag(vm_id)),
            Program::Ebtables => has_pair(spec, "-i", &tap_device_name(vm_id)),
        };
        owned.then_some(Self { program, args })
    }
}

fn strip_all<'a>(args: &'a [String], prefix: &[&str]) -> Option<&'a [String]> {
    let (start, rest) = args.split_at_checked(prefix.len())?;
    (start == prefix).then_some(rest)
}

/// Whether `spec` is a sequence of `[!] <flag> [!] <value>` with only flags,
/// extensions and targets that chvm uses in per-VM rules.
fn is_rule_spec(mut spec: &[String]) -> bool {
    let skip_negation = |spec: &mut &[String]| {
        if let Some(rest) = spec.strip_prefix(&["!".to_string()]) {
            *spec = rest;
        }
    };
    while !spec.is_empty() {
        skip_negation(&mut spec);
        let Some((flag, rest)) = spec.split_first() else {
            return false;
        };
        spec = rest;
        skip_negation(&mut spec);
        let Some((value, rest)) = spec.split_first() else {
            return false;
        };
        spec = rest;
        let known = match flag.as_str() {
            "-m" => matches!(value.as_str(), "comment" | "addrtype" | "conntrack"),
            "-j" => matches!(value.as_str(), "ACCEPT" | "DROP" | "DNAT" | "MASQUERADE"),
            "-p" => matches!(value.as_str(), "tcp" | "udp" | "ARP" | "IPv4"),
            "-s" | "-d" | "-i" | "-o" | "--dport" | "--dst-type" | "--ctstate" | "--comment"
            | "--to-destination" | "--ip-src" | "--ip-proto" | "--ip-dport" | "--arp-ip-src" => {
                !value.starts_with(['-', '!'])
            }
            _ => false,
        };
        if !known {
            return false;
        }
    }
    true
}

fn value_of<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let pos = args.iter().position(|a| a == flag)?;
    args.get(pos + 1).map(String::as_str)
}

fn has_pair(args: &[String], flag: &str, value: &str) -> bool {
    value_of(args, flag) == Some(value)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Append,
    /// Insert at this 1-based position.
    Insert(usize),
}

/// One firewall rule, from which add, check and delete commands derive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub program: Program,
    pub table: &'static str,
    pub chain: String,
    pub placement: Placement,
    pub spec: Vec<String>,
}

impl Rule {
    /// Build an iptables rule from a whitespace-separated match/target spec.
    pub fn iptables(table: &'static str, chain: &str, placement: Placement, spec: &str) -> Self {
        Self {
            program: Program::Iptables,
            table,
            chain: chain.to_string(),
            placement,
            spec: spec.split_whitespace().map(String::from).collect(),
        }
    }

    pub fn add_command(&self) -> RuleCommand {
        match self.placement {
            Placement::Append => {
                RuleCommand::new(self.program, self.table, "-A", &self.chain, &self.spec)
            }
            Placement::Insert(pos) => {
                let mut rest = vec![pos.to_string()];
                rest.extend_from_slice(&self.spec);
                RuleCommand::new(self.program, self.table, "-I", &self.chain, &rest)
            }
        }
    }

    /// `-C` command (iptables only; ebtables has no portable equivalent).
    pub fn check_command(&self) -> RuleCommand {
        RuleCommand::new(self.program, self.table, "-C", &self.chain, &self.spec)
    }

    pub fn delete_command(&self) -> RuleCommand {
        RuleCommand::new(self.program, self.table, "-D", &self.chain, &self.spec)
    }
}

/// Lower-cased protocol of a forward; state files may carry an empty string,
/// which has always meant tcp.
pub fn protocol_of(pf: &PortForward) -> String {
    if pf.protocol.is_empty() {
        "tcp".into()
    } else {
        pf.protocol.to_ascii_lowercase()
    }
}

/// Comment identifying the rules shared by all VMs on `bridge`.
fn bridge_tag(bridge: &str) -> String {
    format!("chvm-bridge:{bridge}")
}

/// Chain deciding about all forwarded traffic of `bridge`.
fn forward_chain(bridge: &str) -> String {
    format!("CHVM-FWD-{bridge}")
}

/// Chain holding the per-VM exceptions for traffic towards guests on `bridge`.
fn published_chain(bridge: &str) -> String {
    format!("CHVM-PUB-{bridge}")
}

/// Filter chains that must exist before [`bridge_rules`] are installed.
///
/// They are per bridge so that rule positions in them are predictable. Names
/// stay within the 28 characters iptables allows (a bridge name has <= 15).
pub fn bridge_chains(bridge: &str) -> [String; 2] {
    [published_chain(bridge), forward_chain(bridge)]
}

/// Rules shared by all VMs on `bridge`, in installation order.
pub fn bridge_rules(bridge: &str) -> Vec<Rule> {
    let subnet = super::bridge::DEFAULT_SUBNET;
    let comment = format!("-m comment --comment {}", bridge_tag(bridge));
    let (forward, published) = (forward_chain(bridge), published_chain(bridge));

    let mut rules = vec![Rule::iptables(
        "nat",
        "POSTROUTING",
        Placement::Append,
        &format!("-s {subnet} ! -o {bridge} {comment} -j MASQUERADE"),
    )];
    // Order matters in this chain. Inserting each rule at its own position
    // restores the order even if only some of them are missing.
    let policy = [
        format!("-o {bridge} -m conntrack --ctstate RELATED,ESTABLISHED {comment} -j ACCEPT"),
        format!("-i {bridge} ! -s {subnet} {comment} -j DROP"),
        format!("-o {bridge} {comment} -j {published}"),
        format!("-o {bridge} {comment} -j DROP"),
        format!("-i {bridge} {comment} -j ACCEPT"),
    ];
    for (index, spec) in policy.iter().enumerate() {
        rules.push(Rule::iptables(
            "filter",
            &forward,
            Placement::Insert(index + 1),
            spec,
        ));
    }
    // Hooked up last, once complete; on top for priority over Docker's chains.
    rules.push(Rule::iptables(
        "filter",
        "FORWARD",
        Placement::Insert(1),
        &format!("{comment} -j {forward}"),
    ));
    rules
}

/// Rules pinning a TAP to the addresses assigned to its VM.
///
/// They sit in the bridge layer because that is the only place where the
/// ingress port is known: routed packets reach iptables as coming from the
/// bridge, and `-m physdev` sees the port only if `br_netfilter` is loaded and
/// enabled. PREROUTING rather than FORWARD, because only it precedes both the
/// bridge's MAC learning and the split into bridged and host-bound frames.
///
/// IPv6 is not filtered: chvm assigns no IPv6 address to compare with.
pub fn anti_spoof_rules(vm_id: &str, vm_ip: &str, mac: Option<&str>) -> Vec<Rule> {
    let (tap, ip) = (tap_device_name(vm_id), bare_ip(vm_ip));
    let mut specs = Vec::new();
    if let Some(mac) = mac {
        specs.push(format!("-i {tap} -s ! {mac} -j DROP"));
    }
    specs.extend([
        format!("-p ARP -i {tap} --arp-ip-src ! {ip} -j DROP"),
        // A DHCP client has no address yet.
        format!("-p IPv4 -i {tap} --ip-src 0.0.0.0 --ip-proto udp --ip-dport 67 -j ACCEPT"),
        format!("-p IPv4 -i {tap} --ip-src ! {ip} -j DROP"),
    ]);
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

/// Rules letting a VM that is not isolated exchange traffic with other guests.
///
/// Needed even though such traffic is bridged: with `br_netfilter` enabled (as
/// Docker does) bridged packets traverse the FORWARD chain as well.
pub fn peer_access_rules(vm_id: &str, bridge: &str, vm_ip: &str) -> Vec<Rule> {
    let (ip, tag) = (bare_ip(vm_ip), vm_tag(vm_id));
    ["-s", "-d"]
        .iter()
        .map(|side| {
            Rule::iptables(
                "filter",
                &published_chain(bridge),
                Placement::Append,
                &format!(
                    "-i {bridge} -o {bridge} {side} {ip} -m comment --comment {tag} -j ACCEPT"
                ),
            )
        })
        .collect()
}

/// Untagged bridge rules of older versions. Only ever deleted.
pub fn legacy_bridge_rules(bridge: &str) -> Vec<Rule> {
    let subnet = super::bridge::DEFAULT_SUBNET;
    vec![
        Rule::iptables(
            "nat",
            "POSTROUTING",
            Placement::Append,
            &format!("-s {subnet} ! -o {bridge} -j MASQUERADE"),
        ),
        Rule::iptables(
            "filter",
            "FORWARD",
            Placement::Append,
            &format!("-i {bridge} -j ACCEPT"),
        ),
        Rule::iptables(
            "filter",
            "FORWARD",
            Placement::Append,
            &format!("-o {bridge} -j ACCEPT"),
        ),
    ]
}

/// Host-wide rules that must be in place before any interface gets
/// `route_localnet`: loopback addresses never legitimately appear on a wire.
///
/// The raw table is traversed before conntrack, so it sees the addresses of
/// the packet as received. Replies to a forwarded 127.0.0.1 connection arrive
/// addressed to the gateway and only become 127.0.0.1 afterwards, when
/// conntrack reverses the NAT; hence no exception for them is needed.
pub fn loopback_guard_rules() -> Vec<Rule> {
    ["-d", "-s"]
        .iter()
        .map(|side| {
            Rule::iptables(
                "raw",
                "PREROUTING",
                Placement::Insert(1),
                &format!(
                    "! -i lo {side} 127.0.0.0/8 -m comment --comment chvm-loopback-guard -j DROP"
                ),
            )
        })
        .collect()
}

/// All rules publishing `forwards` of one VM behind `bridge`.
pub fn port_forward_rules(
    vm_id: &str,
    bridge: &str,
    vm_ip: &str,
    forwards: &[PortForward],
) -> Vec<Rule> {
    let ip = bare_ip(vm_ip);
    let comment = format!("-m comment --comment {}", vm_tag(vm_id));
    let mut rules = Vec::new();
    for pf in forwards {
        let (proto, host, guest) = (protocol_of(pf), pf.host_port, pf.guest_port);
        let dnat = format!("{comment} -j DNAT --to-destination {ip}:{guest}");
        let to_guest = format!("-p {proto} -d {ip} -o {bridge} --dport {guest}");

        // From other machines and guests: only traffic addressed to this host,
        // not connections to the same port elsewhere that are routed through.
        rules.push(Rule::iptables(
            "nat",
            "PREROUTING",
            Placement::Insert(1),
            &format!("-p {proto} --dport {host} -m addrtype --dst-type LOCAL {dnat}"),
        ));
        // From the host via one of its own addresses. The rest of 127/8 is
        // left out: resolvers listen on 127.0.0.53:53, for example.
        rules.push(Rule::iptables(
            "nat",
            "OUTPUT",
            Placement::Append,
            &format!(
                "-p {proto} ! -d 127.0.0.0/8 --dport {host} -m addrtype --dst-type LOCAL {dnat}"
            ),
        ));
        rules.push(Rule::iptables(
            "nat",
            "OUTPUT",
            Placement::Append,
            &format!("-p {proto} -d 127.0.0.1 --dport {host} {dnat}"),
        ));
        // Masquerade only sources the guest could not reply to: 127.0.0.1, and
        // other guests, whose replies would bypass the host and its NAT. All
        // other clients keep their address.
        rules.push(Rule::iptables(
            "nat",
            "POSTROUTING",
            Placement::Append,
            &format!("{to_guest} -s 127.0.0.0/8 {comment} -j MASQUERADE"),
        ));
        rules.push(Rule::iptables(
            "nat",
            "POSTROUTING",
            Placement::Append,
            &format!(
                "{to_guest} -s {} -m conntrack --ctstate DNAT {comment} -j MASQUERADE",
                super::bridge::DEFAULT_SUBNET
            ),
        ));
        // DNAT only: the guest port is not reachable by routing to it directly.
        rules.push(Rule::iptables(
            "filter",
            &published_chain(bridge),
            Placement::Append,
            &format!("{to_guest} -m conntrack --ctstate DNAT {comment} -j ACCEPT"),
        ));
    }
    rules
}

/// The untagged rules chvm installed before ownership tracking existed. Only
/// ever deleted, never added.
pub fn legacy_port_forward_rules(vm_ip: &str, forwards: &[PortForward]) -> Vec<Rule> {
    let ip = bare_ip(vm_ip);
    forwards
        .iter()
        .flat_map(|pf| {
            let (proto, host, guest) = (protocol_of(pf), pf.host_port, pf.guest_port);
            [
                (
                    "PREROUTING",
                    format!("-p {proto} --dport {host} -j DNAT --to-destination {ip}:{guest}"),
                ),
                (
                    "OUTPUT",
                    format!(
                        "-p {proto} -d 127.0.0.1 --dport {host} -j DNAT --to-destination {ip}:{guest}"
                    ),
                ),
                (
                    "POSTROUTING",
                    format!("-p {proto} -d {ip} --dport {guest} -j MASQUERADE"),
                ),
            ]
        })
        .map(|(chain, spec)| Rule::iptables("nat", chain, Placement::Append, &spec))
        .collect()
}

/// Split one `iptables -S` line into tokens, honouring its double quotes
/// (comments are printed as `"chvm:<id>"`).
pub fn tokenize(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let (mut quoted, mut started) = (false, false);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '\\' if quoted => current.extend(chars.next()),
            c if c.is_whitespace() && !quoted => {
                if started {
                    tokens.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        tokens.push(current);
    }
    tokens
}

/// A rule read back from the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedRule {
    program: Program,
    table: String,
    chain: String,
    spec: Vec<String>,
}

impl ListedRule {
    /// Parse the output of `iptables -t <table> -S`.
    pub fn parse_iptables(table: &str, listing: &str) -> Vec<Self> {
        listing
            .lines()
            .map(tokenize)
            .filter(|t| t.len() > 2 && t[0] == "-A")
            .map(|t| Self {
                program: Program::Iptables,
                table: table.to_string(),
                chain: t[1].clone(),
                spec: t[2..].to_vec(),
            })
            .collect()
    }

    /// Parse the output of `ebtables -t <table> -L <chain>`.
    pub fn parse_ebtables(table: &str, chain: &str, listing: &str) -> Vec<Self> {
        listing
            .lines()
            .map(tokenize)
            .filter(|t| t.first().is_some_and(|f| f.starts_with('-')))
            .map(|spec| Self {
                program: Program::Ebtables,
                table: table.to_string(),
                chain: chain.to_string(),
                spec,
            })
            .collect()
    }

    pub fn delete_command(&self) -> RuleCommand {
        RuleCommand::new(self.program, &self.table, "-D", &self.chain, &self.spec)
    }

    /// VM id in this rule's chvm comment, if it has one.
    pub fn tagged_vm_id(&self) -> Option<&str> {
        value_of(&self.spec, "--comment")?.strip_prefix(VM_TAG_PREFIX)
    }

    pub fn belongs_to(&self, vm_id: &str) -> bool {
        match self.program {
            Program::Iptables => self.tagged_vm_id() == Some(vm_id),
            Program::Ebtables => has_pair(&self.spec, "-i", &tap_device_name(vm_id)),
        }
    }

    /// Guest address if this rule is exactly like an untagged one from a chvm
    /// that predates ownership tracking. Any further condition means that
    /// somebody else wrote it, for example to publish a VM's port themselves.
    pub fn legacy_guest_ip(&self) -> Option<&str> {
        if self.program != Program::Iptables || self.table != "nat" {
            return None;
        }
        let mut flags: Vec<&str> = self
            .spec
            .iter()
            .map(String::as_str)
            .filter(|t| t.starts_with(['-', '!']))
            .collect();
        flags.sort_unstable();
        // `iptables -S` prints host addresses with an explicit /32.
        let dest = value_of(&self.spec, "-d").map(|d| d.strip_suffix("/32").unwrap_or(d));
        let target = value_of(&self.spec, "-j")?;
        match (self.chain.as_str(), target, flags.as_slice()) {
            ("PREROUTING", "DNAT", ["--dport", "--to-destination", "-j", "-m", "-p"]) => {}
            ("OUTPUT", "DNAT", ["--dport", "--to-destination", "-d", "-j", "-m", "-p"])
                if dest == Some("127.0.0.1") => {}
            ("POSTROUTING", "MASQUERADE", ["--dport", "-d", "-j", "-m", "-p"]) => {
                return dest.filter(|ip| !ip.contains('/'));
            }
            _ => return None,
        }
        value_of(&self.spec, "--to-destination").and_then(|d| d.split(':').next())
    }
}

/// IPs whose legacy rules may be collected: those of idle VMs, minus every
/// address in use by a live VM (a stopped VM's address gets reassigned).
pub fn stale_ips<'a>(
    idle: impl IntoIterator<Item = &'a str>,
    live: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<String> {
    let live: BTreeSet<&str> = live.into_iter().map(bare_ip).collect();
    idle.into_iter()
        .map(bare_ip)
        .filter(|ip| !live.contains(ip))
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const VM: &str = "0123456789ab";

    fn forward(host: u16, guest: u16, protocol: &str) -> PortForward {
        PortForward {
            host_port: host,
            guest_port: guest,
            protocol: protocol.into(),
        }
    }

    fn all_vm_rules() -> Vec<Rule> {
        let mut rules = anti_spoof_rules(VM, "192.168.200.2/24", Some("52:54:00:00:00:01"));
        rules.extend(peer_access_rules(VM, "chvm0", "192.168.200.2/24"));
        rules.extend(port_forward_rules(
            VM,
            "chvm0",
            "192.168.200.2/24",
            &[forward(8080, 80, "tcp"), forward(5353, 53, "udp")],
        ));
        rules
    }

    #[test]
    fn delete_mirrors_add_for_every_rule() {
        for rule in all_vm_rules() {
            let mut add = rule.add_command().args;
            let op = add.iter().position(|a| a == "-A" || a == "-I").unwrap();
            if add[op] == "-I" {
                add.remove(op + 2);
            }
            add[op] = "-D".into();
            assert_eq!(add, rule.delete_command().args);
            add[op] = "-C".into();
            assert_eq!(add, rule.check_command().args);
        }
    }

    #[test]
    fn published_ports_only_capture_traffic_to_this_host() {
        let dnat: Vec<String> = all_vm_rules()
            .iter()
            .map(|r| r.add_command().to_string())
            .filter(|c| c.contains("DNAT --to"))
            .collect();
        assert_eq!(dnat.len(), 6);
        assert!(dnat
            .iter()
            .all(|c| c.contains("--dst-type LOCAL") || c.contains("-d 127.0.0.1 ")));
    }

    #[test]
    fn only_loopback_and_guest_clients_are_masqueraded() {
        let sources: BTreeSet<String> = all_vm_rules()
            .iter()
            .filter(|r| value_of(&r.spec, "-j") == Some("MASQUERADE"))
            .map(|r| value_of(&r.spec, "-s").unwrap().to_string())
            .collect();
        assert_eq!(
            sources.into_iter().collect::<Vec<_>>(),
            ["127.0.0.0/8", "192.168.200.0/24"]
        );
    }

    #[test]
    fn recorded_deletes_round_trip_and_are_bound_to_the_vm() {
        for rule in all_vm_rules() {
            let cmd = rule.delete_command();
            let record = cmd.to_string();
            assert_eq!(
                RuleCommand::parse_owned_delete(&record, VM),
                Some(cmd),
                "{record}"
            );
            assert_eq!(
                RuleCommand::parse_owned_delete(&record, "ffffffffffff"),
                None
            );
        }
    }

    #[test]
    fn tampered_records_are_refused() {
        for record in [
            "sh -c id",
            "iptables -w 30 -t nat -F",
            "iptables -w 30 -t nat -A OUTPUT -m comment --comment chvm:0123456789ab -j DROP",
            "iptables -w 30 -t nat -D OUTPUT -j DROP",
            "iptables -w 30 -t nat -D OUTPUT --modprobe=/tmp/x -m comment --comment chvm:0123456789ab",
            // iptables would delete rule 1, whatever that is.
            "iptables -w 30 -t nat -D PREROUTING 1 -m comment --comment chvm:0123456789ab",
            "iptables -w 30 -t nat -D PREROUTING -m comment --comment chvm:0123456789ab 1",
            "iptables -w 30 -t raw -D PREROUTING -m comment --comment chvm:0123456789ab -j DROP",
            "iptables -w 30 -t nat -D PREROUTING -m ../x -m comment --comment chvm:0123456789ab",
            "iptables -t nat -D PREROUTING -m comment --comment chvm:0123456789ab -j DROP",
            "ebtables --concurrent -t nat -D PREROUTING 1:9 -i tap-01234567",
            "iptables",
            "",
        ] {
            assert_eq!(RuleCommand::parse_owned_delete(record, VM), None, "{record}");
        }
    }

    #[test]
    fn every_iptables_command_waits_for_the_lock() {
        for rule in all_vm_rules() {
            let expected: &[&str] = match rule.program {
                Program::Iptables => &["-w", "30"],
                Program::Ebtables => &["--concurrent"],
            };
            assert_eq!(rule.add_command().args[..expected.len()], *expected);
        }
    }

    #[test]
    fn bridge_policy_admits_only_replies_and_published_ports() {
        let specs: Vec<String> = bridge_rules("chvm0")
            .iter()
            .filter(|r| r.chain == "CHVM-FWD-chvm0")
            .map(|r| {
                r.spec
                    .join(" ")
                    .replace("-m comment --comment chvm-bridge:chvm0 ", "")
            })
            .collect();
        assert_eq!(
            specs,
            [
                "-o chvm0 -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT",
                "-i chvm0 ! -s 192.168.200.0/24 -j DROP",
                "-o chvm0 -j CHVM-PUB-chvm0",
                "-o chvm0 -j DROP",
                "-i chvm0 -j ACCEPT",
            ]
        );
    }

    #[test]
    fn chain_names_fit_iptables_for_the_longest_bridge_name() {
        assert!(bridge_chains("123456789012345")
            .iter()
            .all(|c| c.len() <= 28));
    }

    #[test]
    fn anti_spoofing_pins_mac_arp_and_ip_but_lets_dhcp_through() {
        let specs: Vec<String> =
            anti_spoof_rules(VM, "192.168.200.2/24", Some("52:54:00:00:00:01"))
                .iter()
                .map(|r| r.spec.join(" "))
                .collect();
        assert_eq!(
            specs,
            [
                "-i tap-01234567 -s ! 52:54:00:00:00:01 -j DROP",
                "-p ARP -i tap-01234567 --arp-ip-src ! 192.168.200.2 -j DROP",
                "-p IPv4 -i tap-01234567 --ip-src 0.0.0.0 --ip-proto udp --ip-dport 67 -j ACCEPT",
                "-p IPv4 -i tap-01234567 --ip-src ! 192.168.200.2 -j DROP",
            ]
        );
        assert_eq!(anti_spoof_rules(VM, "192.168.200.2", None).len(), 3);
    }

    #[test]
    fn listing_matches_tag_exactly_and_unquotes_it() {
        let listing = "-P PREROUTING ACCEPT\n\
            -A PREROUTING -p tcp -m tcp --dport 80 -m comment --comment \"chvm:0123456789ab\" -j DNAT --to-destination 192.168.200.2:80\n\
            -A PREROUTING -p tcp -m comment --comment \"chvm:0123456789abc\" -j ACCEPT\n\
            -A PREROUTING -m comment --comment \"some one's rule\" -j ACCEPT\n";
        let rules = ListedRule::parse_iptables("nat", listing);
        assert_eq!(rules.len(), 3);
        let mine: Vec<_> = rules.iter().filter(|r| r.belongs_to(VM)).collect();
        assert_eq!(mine.len(), 1);
        assert_eq!(
            mine[0].delete_command().to_string(),
            "iptables -w 30 -t nat -D PREROUTING -p tcp -m tcp --dport 80 -m comment --comment chvm:0123456789ab -j DNAT --to-destination 192.168.200.2:80"
        );
        assert_eq!(mine[0].legacy_guest_ip(), None, "tagged is never legacy");
    }

    #[test]
    fn legacy_ips_are_extracted_including_slash_32() {
        let ip_of = |line: &str| {
            ListedRule::parse_iptables("nat", line)
                .first()
                .and_then(|r| r.legacy_guest_ip().map(String::from))
        };
        let expected = Some("192.168.200.3".to_string());
        assert_eq!(ip_of("-A PREROUTING -p tcp -m tcp --dport 8080 -j DNAT --to-destination 192.168.200.3:80"), expected);
        assert_eq!(ip_of("-A OUTPUT -d 127.0.0.1/32 -p tcp -m tcp --dport 8080 -j DNAT --to-destination 192.168.200.3:80"), expected);
        assert_eq!(
            ip_of("-A POSTROUTING -d 192.168.200.3/32 -p tcp -m tcp --dport 80 -j MASQUERADE"),
            expected
        );
        // Somebody's own forwards to a VM, more specific than chvm's were.
        for foreign in [
            "-A PREROUTING -i eth0 -p tcp -m tcp --dport 80 -j DNAT --to-destination 192.168.200.3:80",
            "-A PREROUTING -d 10.0.0.1/32 -p tcp -m tcp --dport 80 -j DNAT --to-destination 192.168.200.3:80",
            "-A PREROUTING -p tcp -m tcp ! --dport 80 -j DNAT --to-destination 192.168.200.3:80",
            "-A OUTPUT -d 10.0.0.1/32 -p tcp -m tcp --dport 80 -j DNAT --to-destination 192.168.200.3:80",
            "-A POSTROUTING -s 10.0.0.0/8 -d 192.168.200.3/32 -p tcp -m tcp --dport 80 -j MASQUERADE",
            "-A POSTROUTING -d 192.168.200.3/32 -j MASQUERADE",
        ] {
            assert_eq!(ip_of(foreign), None, "{foreign}");
        }
        // The subnet-wide rule and foreign rules are not per-VM rules.
        assert_eq!(
            ip_of("-A POSTROUTING -s 192.168.200.0/24 ! -o chvm0 -j MASQUERADE"),
            None
        );
        assert_eq!(
            ip_of("-A POSTROUTING -d 192.168.200.0/24 -j MASQUERADE"),
            None
        );
        assert_eq!(ip_of("-A PREROUTING -d 192.168.200.3/32 -j ACCEPT"), None);
        assert_eq!(ip_of(""), None);
    }

    #[test]
    fn stale_ips_never_contain_a_live_vms_address() {
        let stale = stale_ips(
            ["192.168.200.2/24", "192.168.200.3"],
            ["192.168.200.2", "192.168.200.9/24"],
        );
        assert_eq!(stale.into_iter().collect::<Vec<_>>(), ["192.168.200.3"]);
    }

    #[test]
    fn ebtables_listing_is_matched_by_tap() {
        let listing = "Bridge table: nat\n\nBridge chain: PREROUTING, entries: 2, policy: ACCEPT\n\
            -p IPv4 -i tap-01234567 --ip-src ! 192.168.200.2 -j DROP \n\
            -p IPv4 -i tap-ffffffff --ip-src ! 192.168.200.3 -j DROP \n";
        let rules = ListedRule::parse_ebtables("nat", "PREROUTING", listing);
        assert_eq!(rules.len(), 2);
        assert!(rules[0].belongs_to(VM) && !rules[1].belongs_to(VM));
        assert_eq!(
            rules[0].delete_command().to_string(),
            "ebtables --concurrent -t nat -D PREROUTING -p IPv4 -i tap-01234567 --ip-src ! 192.168.200.2 -j DROP"
        );
    }

    #[test]
    fn loopback_guard_covers_both_directions_on_all_wires() {
        let commands: Vec<String> = loopback_guard_rules()
            .iter()
            .map(|r| r.add_command().to_string())
            .collect();
        assert_eq!(
            commands,
            [
                "iptables -w 30 -t raw -I PREROUTING 1 ! -i lo -d 127.0.0.0/8 -m comment --comment chvm-loopback-guard -j DROP",
                "iptables -w 30 -t raw -I PREROUTING 1 ! -i lo -s 127.0.0.0/8 -m comment --comment chvm-loopback-guard -j DROP",
            ]
        );
    }

    #[test]
    fn tap_names() {
        assert_eq!(tap_device_name(VM), "tap-01234567");
        assert_eq!(tap_device_name("short"), "tap-short");
        for id in ["", "ééééééééééé", "a/b c\u{1F600}defghijklmnop"] {
            assert!(tap_device_name(id).len() <= 15, "{id}");
        }
    }
}
