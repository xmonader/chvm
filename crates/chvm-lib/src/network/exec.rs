//! Execution of firewall commands built by [`super::rules`].

use std::path::Path;
use std::process::Command;

use tracing::warn;

use super::rules::{ListedRule, Program, Rule, RuleCommand};

/// Result of asking the host to remove something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removal {
    Removed,
    /// It was not there; as good as removed.
    Absent,
}

/// Debian ships the nft flavour as `ebtables-nft` and links `ebtables` to it
/// only through alternatives.
fn resolve(program: Program) -> Option<&'static str> {
    let candidates: &[&'static str] = match program {
        Program::Iptables => &["iptables"],
        Program::Ip6tables => &["ip6tables"],
        Program::Ebtables => &["ebtables", "ebtables-nft"],
    };
    candidates.iter().copied().find(|c| which::which(c).is_ok())
}

/// Whether `program` is installed.
pub(super) fn installed(program: &str) -> bool {
    which::which(program).is_ok()
}

/// Whether an ebtables binary is installed (needed for anti-spoofing).
pub fn ebtables_available() -> bool {
    resolve(Program::Ebtables).is_some()
}

/// Run a command, returning stdout, or stderr as the error.
pub(super) fn output(cmd: &str, args: &[&str]) -> Result<String, String> {
    match Command::new(cmd).args(args).env("LC_ALL", "C").output() {
        Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if stderr.is_empty() {
                out.status.to_string()
            } else {
                stderr
            })
        }
        Err(e) => Err(format!("{cmd}: {e}")),
    }
}

fn run(command: &RuleCommand) -> Result<String, String> {
    let name = command.program.name();
    let binary = resolve(command.program).ok_or_else(|| format!("{name} is not installed"))?;
    let args: Vec<&str> = command.args.iter().map(String::as_str).collect();
    output(binary, &args)
}

pub(super) fn add_rule(rule: &Rule) -> anyhow::Result<()> {
    let command = rule.add_command();
    run(&command)
        .map(drop)
        .map_err(|e| anyhow::anyhow!("failed to install firewall rule `{command}`: {e}"))
}

/// Add a rule unless an identical one is already present.
pub(super) fn ensure_rule(rule: &Rule) -> anyhow::Result<()> {
    if run(&rule.check_command()).is_ok() {
        return Ok(());
    }
    add_rule(rule)
}

/// Create a filter chain unless it exists.
pub(super) fn ensure_chain(chain: &str) -> anyhow::Result<()> {
    let filter = |op: &str| {
        let mut args = Program::Iptables.lock_args().to_vec();
        args.extend(["-t", "filter", op, chain]);
        output("iptables", &args)
    };
    if filter("-S").is_ok() {
        return Ok(());
    }
    filter("-N")
        .map(drop)
        .map_err(|e| anyhow::anyhow!("failed to create firewall chain {chain}: {e}"))
}

/// Set a sysctl under `/proc/sys` unless it already has that value.
pub(super) fn write_sysctl(key: &str, value: &str) -> anyhow::Result<()> {
    let path = Path::new("/proc/sys").join(key);
    if std::fs::read_to_string(&path).is_ok_and(|current| current.trim() == value) {
        return Ok(());
    }
    std::fs::write(&path, value)
        .map_err(|e| anyhow::anyhow!("failed to set {} to {value}: {e}", path.display()))
}

/// Execute a delete command, distinguishing "already gone" from real failures.
///
/// Without ebtables, its rules count as gone, or a VM started before it was
/// uninstalled could never be removed. They only match frames from the VM's
/// TAP, which goes first and whose name no other VM gets.
pub fn remove_rule(command: &RuleCommand) -> Result<Removal, String> {
    remove_rule_with(command, resolve(command.program).is_some())
}

fn remove_rule_with(command: &RuleCommand, installed: bool) -> Result<Removal, String> {
    if command.program == Program::Ebtables && !installed {
        warn!(rule = %command, "ebtables is no longer installed, leaving a rule without effect");
        return Ok(Removal::Absent);
    }
    match run(command) {
        Ok(_) => Ok(Removal::Removed),
        Err(e) if means_absent(&e) => Ok(Removal::Absent),
        Err(e) => Err(e),
    }
}

fn means_absent(stderr: &str) -> bool {
    [
        "does a matching rule exist",
        "No chain/target/match by that name",
        "rule does not exist",
    ]
    .iter()
    .any(|m| stderr.contains(m))
}

/// Whether a network interface currently exists.
///
/// Asks the kernel instead of looking in /sys/class/net, which shows the
/// network namespace sysfs was mounted in, not necessarily the current one.
pub fn device_exists(name: &str) -> bool {
    nix::net::if_::if_nametoindex(name).is_ok()
}

/// Delete a network interface; a missing one counts as absent.
pub fn remove_device(name: &str) -> Result<Removal, String> {
    if !device_exists(name) {
        return Ok(Removal::Absent);
    }
    match output("ip", &["link", "delete", "dev", name]) {
        Ok(_) => Ok(Removal::Removed),
        Err(_) if !device_exists(name) => Ok(Removal::Absent),
        Err(e) => Err(e),
    }
}

/// Read every table that can hold per-VM rules.
pub fn list_rules() -> anyhow::Result<Vec<ListedRule>> {
    let mut rules = Vec::new();
    for table in ["nat", "filter", "raw"] {
        let mut args = Program::Iptables.lock_args().to_vec();
        args.extend(["-t", table, "-S"]);
        let listing = output("iptables", &args)
            .map_err(|e| anyhow::anyhow!("failed to list iptables {table} rules: {e}"))?;
        rules.extend(ListedRule::parse_iptables(table, &listing));
    }
    // Only `mycelium-host` and LAN VMs have IPv6 rules, so hosts that cannot even list
    // them have none.
    if let Some(ip6tables) = resolve(Program::Ip6tables) {
        for table in ["raw", "filter"] {
            let mut args = Program::Ip6tables.lock_args().to_vec();
            args.extend(["-t", table, "-S"]);
            match output(ip6tables, &args) {
                Ok(listing) => rules.extend(ListedRule::parse_ip6tables(table, &listing)),
                Err(e) => warn!(error = %e, "Failed to list ip6tables rules"),
            }
        }
    }
    if let Some(ebtables) = resolve(Program::Ebtables) {
        let mut args = Program::Ebtables.lock_args().to_vec();
        args.extend(["-t", "nat", "-L", "PREROUTING"]);
        match output(ebtables, &args) {
            Ok(listing) => rules.extend(ListedRule::parse_ebtables("nat", "PREROUTING", &listing)),
            Err(e) => warn!(error = %e, "Failed to list ebtables rules"),
        }
    }
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_rule_messages_are_recognised() {
        assert!(means_absent(
            "iptables: Bad rule (does a matching rule exist in that chain?)."
        ));
        assert!(means_absent(
            "iptables: No chain/target/match by that name."
        ));
        assert!(means_absent("Sorry, rule does not exist."));
        assert!(!means_absent("Permission denied (you must be root)"));
        assert!(!means_absent(
            "Another app is currently holding the xtables lock"
        ));
    }

    #[test]
    fn ebtables_rules_are_not_an_obstacle_once_ebtables_is_uninstalled() {
        let rules = crate::network::rules::anti_spoof_rules("0123456789ab", "192.168.200.2", None);
        for rule in rules {
            let removal = remove_rule_with(&rule.delete_command(), false);
            assert_eq!(removal, Ok(Removal::Absent));
        }
    }

    #[test]
    fn missing_device_is_absent() {
        assert_eq!(remove_device("tap-nonexist"), Ok(Removal::Absent));
    }
}
