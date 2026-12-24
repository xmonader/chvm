#!/bin/bash
# 25_restart_resources.sh — Restarting a VM does not leak host resources
#
# Asserts: after several stop/start cycles a running VM has as many TAP devices,
# firewall rules and helper processes as after its first start, and a stopped
# one as many as before that.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "25 — Restart Resources"

VM="${TEST_PREFIX}-cycle"
CYCLES=3

# "<TAP devices> <iptables rules> <ebtables rules> <processes>"
count_resources() {
    local taps rules bridge_rules=0 processes
    taps=$(ip -o link show | grep -c ': tap-') || true
    # chvm tags its rules; anything else on the host may change meanwhile.
    rules=$(iptables-save 2>/dev/null | grep -c '^-A .*chvm') || true
    if command -v ebtables >/dev/null; then
        bridge_rules=$(for table in filter nat; do ebtables -t "$table" -L; done 2>/dev/null | grep -c 'tap-') || true
    fi
    processes=$(pgrep -fc -- "$CHVM_HOME/") || true
    echo "$taps $rules $bridge_rules $processes"
}

if ! command -v iptables-save >/dev/null; then
    skip "Restart resource tests" "iptables-save is not installed"
    test_end
fi

ARGS=(-p "$(free_port 28082):80")
if find_virtiofsd >/dev/null; then
    make_volume VOLUME
    ARGS+=(-v "$VOLUME:/data")
fi
require_vm "$VM" "${ARGS[@]}" alpine:latest sleep 3600
running=$(count_resources)
# Taken after the first stop: the bridge and its own rules stay, by design.
assert_success "First stop succeeds" "$CHVM" stop "$VM"
stopped=$(count_resources)
if [ "$running" != "$stopped" ]; then
    pass "The VM's resources are counted (running: $running, stopped: $stopped)"
else
    fail "The VM's resources are counted" "Same when running and stopped: $running"
fi

for ((i = 1; i <= CYCLES; i++)); do
    assert_success "Start $i succeeds" "$CHVM" start "$VM"
    assert_success "The VM executes commands after start $i" exec_in "$VM" true
    assert_eq "Resources while running, after start $i" "$running" "$(count_resources)"
    assert_success "Stop $i succeeds" "$CHVM" stop "$VM"
    assert_eq "Resources while stopped, after stop $i" "$stopped" "$(count_resources)"
done

test_end
