//! Exact per-VM ownership of host network resources.
//!
//! Setup returns a [`NetworkOwnership`] naming the TAP device and the complete
//! delete command of every rule it installed. Teardown removes exactly those
//! and hands back whatever could not be removed, to be persisted for a retry.
//! Addresses are never used as an ownership criterion: a stopped VM's address
//! is reassigned to other VMs.

use super::exec::{self, Removal};
use super::mycelium_host;
use super::rules::{tap_device_name, Program, RuleCommand};
pub use crate::vm::state::NetworkOwnership;

/// A resource that could not be removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovalFailure {
    pub resource: String,
    pub error: String,
}

/// What a teardown did.
#[derive(Debug, Clone, Default)]
pub struct TeardownOutcome {
    /// Resources that existed and were removed.
    pub removed: Vec<String>,
    pub failures: Vec<RemovalFailure>,
    /// Record to persist in place of the old one: `None` when everything is
    /// gone, otherwise exactly the resources still to be removed.
    pub remaining: Option<NetworkOwnership>,
}

impl TeardownOutcome {
    /// `Err` listing the failures, if there were any.
    pub fn into_result(self) -> anyhow::Result<()> {
        if self.failures.is_empty() {
            return Ok(());
        }
        let list: Vec<String> = self
            .failures
            .iter()
            .map(|f| format!("{}: {}", f.resource, f.error))
            .collect();
        anyhow::bail!("failed to remove {}", list.join("; "))
    }

    fn note(&mut self, resource: String, result: Result<Removal, String>) -> bool {
        match result {
            Ok(Removal::Removed) => self.removed.push(resource),
            Ok(Removal::Absent) => {}
            Err(error) => {
                self.failures.push(RemovalFailure { resource, error });
                return false;
            }
        }
        true
    }
}

/// Remove exactly the resources in `ownership`.
///
/// Persist `outcome.remaining` as the VM's new `network_ownership`.
pub fn teardown_owned(vm_id: &str, ownership: &NetworkOwnership) -> TeardownOutcome {
    teardown_with(
        vm_id,
        ownership,
        &mut |device| {
            if device.starts_with(mycelium_host::TAP_PREFIX) {
                mycelium_host::remove_link(device)
            } else {
                exec::remove_device(device)
            }
        },
        &mut exec::remove_rule,
    )
}

fn teardown_with(
    vm_id: &str,
    ownership: &NetworkOwnership,
    remove_device: &mut dyn FnMut(&str) -> Result<Removal, String>,
    remove_rule: &mut dyn FnMut(&RuleCommand) -> Result<Removal, String>,
) -> TeardownOutcome {
    let mut outcome = TeardownOutcome::default();
    let mut left = NetworkOwnership {
        tap_device: None,
        mycelium_tap: None,
        iptables_rules: Vec::new(),
        ..ownership.clone()
    };

    // The TAP goes first so the filters on it outlive any traffic from it.
    if let Some(tap) = &ownership.tap_device {
        let result = if *tap == tap_device_name(vm_id) {
            remove_device(tap)
        } else {
            Err("refused: not this VM's TAP device".into())
        };
        if !outcome.note(format!("TAP device {tap}"), result) {
            left.tap_device = Some(tap.clone());
        }
    }

    if let Some(tap) = &ownership.mycelium_tap {
        let result = if *tap == mycelium_host::tap_name(vm_id) {
            remove_device(tap)
        } else {
            Err("refused: not this VM's TAP device".into())
        };
        if !outcome.note(format!("TAP device {tap}"), result) {
            left.mycelium_tap = Some(tap.clone());
        }
    }

    for record in &ownership.iptables_rules {
        let result = match RuleCommand::parse_owned_delete(record, vm_id) {
            None => Err("refused: not a delete of a rule owned by this VM".into()),
            Some(c) if c.program == Program::Ebtables && left.tap_device.is_some() => {
                Err("kept: its TAP device still exists".into())
            }
            Some(command)
                if left
                    .mycelium_tap
                    .as_deref()
                    .is_some_and(|tap| command.args.iter().any(|arg| arg == tap)) =>
            {
                Err("kept: its TAP device still exists".into())
            }
            Some(command) => remove_rule(&command),
        };
        if !outcome.note(record.clone(), result) {
            left.iptables_rules.push(record.clone());
        }
    }

    if left.tap_device.is_some() || left.mycelium_tap.is_some() || !left.iptables_rules.is_empty() {
        outcome.remaining = Some(left);
    }
    outcome
}

/// Remove every rule on the host tagged as `vm_id`'s, recorded or not.
///
/// Covers what no record describes: a chvm killed between installing rules and
/// persisting them. Rules of other VMs can never match.
pub fn remove_tagged_rules(vm_id: &str) -> anyhow::Result<TeardownOutcome> {
    let mut outcome = TeardownOutcome::default();
    for rule in exec::list_rules()?
        .iter()
        .filter(|rule| rule.belongs_to(vm_id))
    {
        let command = rule.delete_command();
        outcome.note(command.to_string(), exec::remove_rule(&command));
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::rules::port_forward_rules;
    use crate::vm::state::PortForward;

    const VM: &str = "0123456789ab";

    fn ownership() -> NetworkOwnership {
        let forwards = [PortForward {
            host_port: 8080,
            guest_port: 80,
            protocol: "tcp".into(),
        }];
        NetworkOwnership {
            tap_device: Some("tap-01234567".into()),
            mycelium_tap: None,
            bridge: Some("chvm0".into()),
            ip_address: Some("192.168.200.2/24".into()),
            iptables_rules: port_forward_rules(VM, "chvm0", "192.168.200.2/24", &forwards)
                .iter()
                .map(|r| r.delete_command().to_string())
                .collect(),
        }
    }

    #[test]
    fn removes_exactly_the_recorded_resources() {
        let own = ownership();
        let mut ran = Vec::new();
        let outcome = teardown_with(VM, &own, &mut |_| Ok(Removal::Removed), &mut |c| {
            ran.push(c.to_string());
            Ok(Removal::Absent)
        });
        assert_eq!(ran, own.iptables_rules);
        assert_eq!(outcome.removed, ["TAP device tap-01234567"]);
        assert!(outcome.remaining.is_none());
        assert!(outcome.into_result().is_ok());
    }

    #[test]
    fn failed_removals_stay_recorded() {
        let own = ownership();
        let outcome = teardown_with(VM, &own, &mut |_| Err("busy".into()), &mut |c| {
            if c.args.contains(&"OUTPUT".to_string()) {
                Err("locked".into())
            } else {
                Ok(Removal::Removed)
            }
        });
        let remaining = outcome.remaining.clone().unwrap();
        assert_eq!(remaining.tap_device, own.tap_device);
        assert_eq!(remaining.iptables_rules.len(), 2);
        assert!(remaining
            .iptables_rules
            .iter()
            .all(|r| r.contains("OUTPUT")));
        assert_eq!(outcome.failures.len(), 3);
        assert!(outcome.into_result().is_err());
    }

    #[test]
    fn another_vms_record_is_refused_without_running_anything() {
        let outcome = teardown_with(
            "ffffffffffff",
            &ownership(),
            &mut |_| panic!("must not delete a foreign TAP"),
            &mut |_| panic!("must not delete a foreign rule"),
        );
        assert!(outcome.remaining.is_some());
    }
}
