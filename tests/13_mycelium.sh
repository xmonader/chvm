#!/bin/bash
# 13_mycelium.sh — Mycelium networking tests (needs a mycelium binary)
# Tests: mycelium interface creation, IPv6 address assignment, VM-to-VM ping,
#        auto-restart on crash, health status reporting
#
# NOTE: VM-to-VM ping via mycelium requires route convergence through a shared
# peer. With a public peer, this takes ~60 seconds. The ping tests use retries
# with backoff to account for this, and skip rather than fail when the public
# peers, which are not ours, do not cooperate.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "13 — Mycelium Networking"

if ! mycelium=$(find_mycelium); then
    skip "Mycelium networking tests" "mycelium is not installed"
    test_end
fi
pass "Mycelium binary available ($mycelium)"

# --- Start two VMs with mycelium pointing to public peers ---

VM_NETWORK=mycelium
VM1_NAME="${TEST_PREFIX}-myc1"
VM2_NAME="${TEST_PREFIX}-myc2"
# Use multiple public peers for faster route convergence
# Full list: https://github.com/threefoldtech/mycelium#hosted-public-nodes
PEER_ARGS=()
for peer in 188.40.132.242 136.243.47.186 185.69.166.7 65.21.231.58 209.159.146.190; do
    PEER_ARGS+=(--mycelium-peers "tcp://$peer:9651")
done

require_vm "$VM1_NAME" "${PEER_ARGS[@]}" alpine:latest sleep 3600
require_vm "$VM2_NAME" "${PEER_ARGS[@]}" alpine:latest sleep 3600
pass "Two VMs started with mycelium networking"

# mycelium starts alongside the workload; give it time to get its address.
has_mycelium_address() {
    [[ "$(exec_in "$1" ip -6 addr show dev mycelium scope global 2>&1)" == *inet6* ]]
}
retry 15 2 has_mycelium_address "$VM1_NAME" || true
retry 15 2 has_mycelium_address "$VM2_NAME" || true

# --- Test: VM1 has mycelium interface ---

vm1_ifaces=$(exec_in "$VM1_NAME" ip link show 2>&1) || true
if echo "$vm1_ifaces" | grep -q "mycelium"; then
    pass "VM1 has mycelium TUN interface"
else
    fail "VM1 has mycelium TUN interface" "No mycelium interface found"
    echo "       Output: $(echo "$vm1_ifaces" | head -10)"
fi

# --- Test: VM2 has mycelium interface ---

vm2_ifaces=$(exec_in "$VM2_NAME" ip link show 2>&1) || true
if echo "$vm2_ifaces" | grep -q "mycelium"; then
    pass "VM2 has mycelium TUN interface"
else
    fail "VM2 has mycelium TUN interface" "No mycelium interface found"
    echo "       Output: $(echo "$vm2_ifaces" | head -10)"
fi

# --- Test: Get VM1 mycelium IPv6 address ---

VM1_IP=""
vm1_addr=$(exec_in "$VM1_NAME" ip -6 addr show dev mycelium scope global 2>&1) || true
if echo "$vm1_addr" | grep -q "inet6"; then
    VM1_IP=$(echo "$vm1_addr" | grep "inet6" | head -1 | awk '{print $2}' | cut -d/ -f1)
    pass "VM1 has mycelium IPv6 address ($VM1_IP)"
else
    fail "VM1 has mycelium IPv6 address" "No global inet6 on mycelium"
    echo "       Output: $(echo "$vm1_addr" | head -5)"
fi

# --- Test: Get VM2 mycelium IPv6 address ---

VM2_IP=""
vm2_addr=$(exec_in "$VM2_NAME" ip -6 addr show dev mycelium scope global 2>&1) || true
if echo "$vm2_addr" | grep -q "inet6"; then
    VM2_IP=$(echo "$vm2_addr" | grep "inet6" | head -1 | awk '{print $2}' | cut -d/ -f1)
    pass "VM2 has mycelium IPv6 address ($VM2_IP)"
else
    fail "VM2 has mycelium IPv6 address" "No global inet6 on mycelium"
    echo "       Output: $(echo "$vm2_addr" | head -5)"
fi

# --- Test: VM1 and VM2 have different addresses ---

if [ -n "$VM1_IP" ] && [ -n "$VM2_IP" ]; then
    if [ "$VM1_IP" != "$VM2_IP" ]; then
        pass "VM1 and VM2 have different mycelium addresses"
    else
        fail "VM1 and VM2 have different mycelium addresses" "Both have $VM1_IP"
    fi
fi

# --- Test: Both VMs connected to public peer ---

vm1_peer=$(exec_in "$VM1_NAME" netstat -tn 2>&1) || true
if echo "$vm1_peer" | grep -q ":9651.*ESTABLISHED"; then
    pass "VM1 connected to public mycelium peer"
else
    skip "VM1 connected to public mycelium peer" "No ESTABLISHED connection to any peer"
fi

vm2_peer=$(exec_in "$VM2_NAME" netstat -tn 2>&1) || true
if echo "$vm2_peer" | grep -q ":9651.*ESTABLISHED"; then
    pass "VM2 connected to public mycelium peer"
else
    skip "VM2 connected to public mycelium peer" "No ESTABLISHED connection to any peer"
fi

# --- Test: VM1 can ping VM2 via mycelium ---
# Mycelium route convergence through public peers takes ~60s.
# We retry with increasing delays to allow for route discovery.

ping_ok=false
if [ -n "$VM2_IP" ]; then
    for attempt in 1 2 3 4 5 6; do
        ping_output=$(exec_in "$VM1_NAME" ping -6 -c 3 -W 15 "$VM2_IP" 2>&1) || true
        if echo "$ping_output" | grep -q "bytes from"; then
            ping_ok=true
            break
        fi
        # Wait for routes to propagate through the public peer
        sleep 15
    done
    if $ping_ok; then
        pass "VM1 can ping VM2 via mycelium ($VM2_IP)"
    else
        skip "VM1 can ping VM2 via mycelium" "Route convergence too slow (tried ${attempt}x, ~90s)"
    fi
else
    skip "VM1 can ping VM2 via mycelium" "VM2 address not available"
fi

# --- Test: VM2 can ping VM1 via mycelium ---

if [ -n "$VM1_IP" ] && $ping_ok; then
    ping_output=$(exec_in "$VM2_NAME" ping -6 -c 3 -W 15 "$VM1_IP" 2>&1) || true
    if echo "$ping_output" | grep -q "bytes from"; then
        pass "VM2 can ping VM1 via mycelium ($VM1_IP)"
    else
        skip "VM2 can ping VM1 via mycelium" "Reverse route not yet converged"
    fi
elif [ -n "$VM1_IP" ]; then
    skip "VM2 can ping VM1 via mycelium" "Skipped (forward ping didn't succeed)"
else
    skip "VM2 can ping VM1 via mycelium" "VM1 address not available"
fi

# --- Test: Mycelium address visible via inspect ---

vm1_inspect_ip=$("$CHVM" inspect "$VM1_NAME" --check-mycelium-health 2>&1) || true
if echo "$vm1_inspect_ip" | grep -q "mycelium_ip"; then
    pass "Mycelium IP visible in chvm inspect"
else
    fail "Mycelium IP visible in chvm inspect" "mycelium_ip not found in inspect output"
fi

# --- Test: Mycelium health status is healthy via inspect ---

if echo "$vm1_inspect_ip" | grep -q '"mycelium_health": "healthy"'; then
    pass "Mycelium health is 'healthy' in initial inspect"
elif echo "$vm1_inspect_ip" | grep -q "mycelium_health"; then
    fail "Mycelium health is 'healthy' in initial inspect" "$(echo "$vm1_inspect_ip" | grep mycelium_health)"
else
    fail "Mycelium health is 'healthy' in initial inspect" "mycelium_health field not found in inspect output"
fi

# === Mycelium Auto-Restart Tests ===
# These tests verify that chvm-init supervises the mycelium process
# and restarts it automatically if it crashes.

# --- Test: Record original mycelium PID ---

original_pid=$(exec_in "$VM1_NAME" pidof mycelium 2>&1) || true
if [ -n "$original_pid" ]; then
    pass "Mycelium process running (PID $original_pid)"
else
    fail "Mycelium process running" "pgrep returned empty"
fi

# --- Test: Kill mycelium and verify auto-restart ---

if [ -n "$original_pid" ]; then
    # Kill the mycelium process inside the guest
    exec_in "$VM1_NAME" kill -9 "$original_pid" >/dev/null 2>&1 || true

    # Verify it's dead
    sleep 1
    dead_check=$(exec_in "$VM1_NAME" pidof mycelium 2>&1) || true
    if [ -z "$dead_check" ] || [ "$dead_check" != "$original_pid" ]; then
        pass "Mycelium process killed successfully"
    else
        fail "Mycelium process killed successfully" "PID $original_pid still running"
    fi

    # --- Test: Health status shows unhealthy while mycelium is dead ---

    if [ -z "$dead_check" ]; then
        killed_health=$("$CHVM" inspect "$VM1_NAME" --check-mycelium-health 2>&1) || true
        if echo "$killed_health" | grep -q '"mycelium_health": "unhealthy"'; then
            pass "Mycelium health is 'unhealthy' after kill"
        else
            skip "Mycelium health is 'unhealthy' after kill" "$(echo "$killed_health" | grep mycelium_health || echo 'field not found')"
        fi
    fi

    # Wait for the supervisor to restart it (2s delay + spawn time)
    restart_ok=false
    for attempt in 1 2 3 4 5; do
        sleep 2
        new_pid=$(exec_in "$VM1_NAME" pidof mycelium 2>&1) || true
        if [ -n "$new_pid" ] && [ "$new_pid" != "$original_pid" ]; then
            restart_ok=true
            break
        fi
    done

    if $restart_ok; then
        pass "Mycelium auto-restarted after crash (new PID $new_pid)"
    else
        fail "Mycelium auto-restarted after crash" "Process not found after 10s"
    fi

    # --- Test: Mycelium interface recovers after restart ---

    if $restart_ok; then
        iface_recovered=false
        for attempt in 1 2 3 4 5; do
            sleep 2
            recovered_addr=$(exec_in "$VM1_NAME" ip -6 addr show dev mycelium scope global 2>&1) || true
            if echo "$recovered_addr" | grep -q "inet6"; then
                iface_recovered=true
                RECOVERED_IP=$(echo "$recovered_addr" | grep "inet6" | head -1 | awk '{print $2}' | cut -d/ -f1)
                break
            fi
        done

        if $iface_recovered; then
            pass "Mycelium IPv6 address recovered after restart ($RECOVERED_IP)"
        else
            fail "Mycelium IPv6 address recovered after restart" "No global inet6 after 10s"
        fi

        # --- Test: Health status shows healthy after restart ---

        health_inspect=$("$CHVM" inspect "$VM1_NAME" --check-mycelium-health 2>&1) || true
        if echo "$health_inspect" | grep -q '"mycelium_health": "healthy"'; then
            pass "Mycelium health is 'healthy' after restart"
        else
            fail "Mycelium health is 'healthy' after restart" "$(echo "$health_inspect" | grep mycelium_health || echo 'field not found')"
        fi
    fi
else
    skip "Mycelium auto-restart tests" "Mycelium process not running, cannot test restart"
fi

test_end
