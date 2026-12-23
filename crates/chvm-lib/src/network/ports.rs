//! Validation of port forwards, free of host access.

use std::collections::HashSet;

use super::rules::protocol_of;
use crate::error::{ChvmError, Result};
use crate::vm::state::PortForward;

/// Check the port forwards of one VM: protocol tcp or udp, ports 1-65535, and
/// no host port published twice for the same protocol.
///
/// Setup checks this again; call it when a VM is created to reject bad input
/// before anything is stored.
pub fn validate_port_forwards(forwards: &[PortForward]) -> Result<()> {
    let mut seen = HashSet::new();
    for pf in forwards {
        let protocol = protocol_of(pf);
        let PortForward {
            host_port: host,
            guest_port: guest,
            ..
        } = pf;
        let problem = if !matches!(protocol.as_str(), "tcp" | "udp") {
            "protocol must be tcp or udp"
        } else if *host == 0 || *guest == 0 {
            "ports must be between 1 and 65535"
        } else if !seen.insert((protocol.clone(), *host)) {
            "host port is published twice"
        } else {
            continue;
        };
        return Err(ChvmError::NetworkError(format!(
            "invalid port forward {host}:{guest}/{protocol}: {problem}"
        )));
    }
    Ok(())
}

/// A host port that is already published by another VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortConflict {
    pub host_port: u16,
    pub protocol: String,
    /// Name of the VM holding the port, as passed by the caller.
    pub vm: String,
}

impl std::fmt::Display for PortConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "host port {}/{} is already published by VM {}",
            self.host_port, self.protocol, self.vm
        )
    }
}

/// Host ports in `wanted` that `others` publish already.
///
/// `others` are the name and forwards of all *other* active VMs. Call this
/// while holding the network allocation lock and with freshly loaded states,
/// or two VMs starting at once can both find the port free.
pub fn find_port_conflicts<'a>(
    wanted: &[PortForward],
    others: impl IntoIterator<Item = (&'a str, &'a [PortForward])>,
) -> Vec<PortConflict> {
    let wanted: HashSet<(String, u16)> = wanted
        .iter()
        .map(|pf| (protocol_of(pf), pf.host_port))
        .collect();
    others
        .into_iter()
        .flat_map(|(vm, forwards)| forwards.iter().map(move |pf| (vm, pf)))
        .filter(|(_, pf)| wanted.contains(&(protocol_of(pf), pf.host_port)))
        .map(|(vm, pf)| PortConflict {
            host_port: pf.host_port,
            protocol: protocol_of(pf),
            vm: vm.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forward(host_port: u16, guest_port: u16, protocol: &str) -> PortForward {
        PortForward {
            host_port,
            guest_port,
            protocol: protocol.into(),
        }
    }

    #[test]
    fn accepts_tcp_udp_and_the_legacy_empty_protocol() {
        validate_port_forwards(&[
            forward(53, 53, "tcp"),
            forward(53, 53, "udp"),
            forward(65535, 1, ""),
            forward(81, 80, "TCP"),
        ])
        .unwrap();
        validate_port_forwards(&[]).unwrap();
    }

    #[test]
    fn rejects_bad_protocols_ports_and_duplicates() {
        let error =
            |forwards: &[PortForward]| validate_port_forwards(forwards).unwrap_err().to_string();
        assert!(error(&[forward(80, 80, "sctp")]).contains("tcp or udp"));
        assert!(error(&[forward(80, 80, "tcp -j ACCEPT")]).contains("tcp or udp"));
        assert!(error(&[forward(0, 80, "tcp")]).contains("between 1 and 65535"));
        assert!(error(&[forward(80, 0, "tcp")]).contains("between 1 and 65535"));
        assert!(error(&[forward(80, 80, "tcp"), forward(80, 81, "")]).contains("twice"));
    }

    #[test]
    fn conflicts_are_per_protocol_and_name_the_holder() {
        let web = [forward(8080, 80, "tcp"), forward(53, 53, "udp")];
        let db = [forward(5432, 5432, "tcp")];
        let others = || [("web", &web[..]), ("db", &db[..])];

        let conflicts =
            find_port_conflicts(&[forward(8080, 3000, ""), forward(53, 53, "tcp")], others());
        assert_eq!(conflicts.len(), 1);
        assert_eq!(
            conflicts[0].to_string(),
            "host port 8080/tcp is already published by VM web"
        );
        assert!(find_port_conflicts(&[forward(80, 80, "tcp")], others()).is_empty());
    }
}
