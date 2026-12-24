#!/bin/bash
# 17_gc.sh — Garbage collection tests
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "17 — Garbage Collection"

assert_output "doctor --gc reports no crashed VMs when none exist" "No crashed VMs found" \
    "$CHVM" doctor --gc

# --- Leftovers that belong to a stopped VM are removed ---

VM="${TEST_PREFIX}-gc-owned"
PORT=$(free_port 59000)
if start_vm "$VM" -p "$PORT:80" alpine:latest sleep 3600; then
    tap=$(vm_field "$VM" .network_state.tap_device)
    ip=$(vm_ip "$VM")
    id=$(vm_field "$VM" .id)
    assert_success "chvm stop succeeds" "$CHVM" stop "$VM"

    if [ -z "$tap" ] || [ -z "$ip" ]; then
        fail "inspect shows the TAP device and address" "tap='$tap' ip='$ip'"
    else
        # Recreate what an interrupted stop would leave behind: chvm tags its
        # rules with the ID of the VM.
        rule=(PREROUTING -p tcp --dport "$PORT"
            -m comment --comment "chvm:$id" -j DNAT --to-destination "$ip:80")
        on_exit ip link delete "$tap"
        on_exit iptables -w -t nat -D "${rule[@]}"
        ip tuntap add dev "$tap" mode tap
        iptables -w -t nat -A "${rule[@]}"

        assert_success "doctor --gc succeeds" "$CHVM" doctor --gc
        assert_failure "doctor --gc removes the TAP device of a stopped VM" ip link show "$tap"
        assert_failure "doctor --gc removes the DNAT rule of a stopped VM" \
            iptables -w -t nat -C "${rule[@]}"
    fi
fi

# --- A crashed VMM is noticed and cleaned up after ---

VM="${TEST_PREFIX}-gc-crash"
if start_vm "$VM" alpine:latest sleep 3600; then
    pid=$(vm_field "$VM" .vmm_pid)
    tap=$(vm_field "$VM" .network_state.tap_device)
    if [ "${pid:-0}" -le 1 ] || [ -z "$tap" ]; then
        fail "inspect shows the VMM PID and TAP device" "pid='$pid' tap='$tap'"
    else
        assert_success "The TAP device exists while the VM runs" ip link show "$tap"
        kill -9 "$pid"
        assert_success "A VM whose VMM was killed becomes failed" wait_vm_status "$VM" failed 15
        assert_failure "The TAP device of the crashed VM is removed" ip link show "$tap"
    fi
fi

test_end
