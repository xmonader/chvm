#!/bin/bash
# 09_port_forwarding.sh — Port forward configuration tests
#
# 24_published_ports.sh covers the traffic.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "09 — Port Forwarding"

VM="${TEST_PREFIX}-pf"
require_vm "$VM" -p 18080:8080 alpine:latest sleep 3600

dnat_rule_exists() {
    local rules
    rules=$(iptables -w -t nat -S) || return 1
    grep -q -- "--dport 18080 .*--to-destination $1:8080" <<< "$rules"
}

ip=$(vm_ip "$VM")
assert_success "A DNAT rule forwards port 18080 to $ip:8080" dnat_rule_exists "$ip"
assert_eq "inspect shows the port forward" "18080:8080/tcp" \
    "$(vm_field "$VM" '.vm_config.network.port_forwards[0] | "\(.host_port):\(.guest_port)/\(.protocol)"')"
assert_output "list shows the port forward" "18080->8080/tcp" "$CHVM" list

assert_success "chvm stop succeeds" "$CHVM" stop "$VM"
assert_failure "The DNAT rule is gone after stop" dnat_rule_exists "$ip"
assert_failure "list does not show ports of a stopped VM" grep -q 18080 <<< "$("$CHVM" list --all)"

test_end
