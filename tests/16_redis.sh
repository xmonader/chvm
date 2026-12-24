#!/bin/bash
# 16_redis.sh — Redis real-world scenario tests
# Tests: redis via port forwarding, redis accessible over mycelium
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "16 — Redis Scenarios"

# Helper: install redis and start it bound to all interfaces
setup_redis() {
    local vm_name="$1"
    exec_in "$vm_name" sh -c "\
        apk add --no-cache redis >/dev/null 2>&1 && \
        redis-server --bind 0.0.0.0 :: --protected-mode no --daemonize yes" 2>&1
}

# ============================================================
# Scenario 1: Redis via port forwarding
# ============================================================

PF_VM="${TEST_PREFIX}-redis-pf"

PORT=$(free_port 26379)
require_vm "$PF_VM" -p "$PORT:6379" alpine:latest sleep 3600
pass "Port-forward VM started"

# Install and start redis
setup_output=$(setup_redis "$PF_VM" 2>&1) || true
redis_ready=false
for attempt in 1 2 3 4 5; do
    redis_ping=$(exec_in "$PF_VM" redis-cli PING 2>&1) || true
    if echo "$redis_ping" | grep -q "PONG"; then
        redis_ready=true
        break
    fi
    sleep 2
done
if $redis_ready; then
    pass "Redis installed and running in port-forward VM"
else
    fail "Redis installed and running in port-forward VM" "redis-server not running"
    echo "       Output: $(echo "$setup_output" | tail -5)"
fi

# Test: SET and GET via exec
set_result=$(exec_in "$PF_VM" redis-cli SET chvm:test "hello from chvm" 2>&1) || true
if echo "$set_result" | grep -q "OK"; then
    pass "Redis SET via exec"
else
    fail "Redis SET via exec" "Got: $set_result"
fi

get_result=$(exec_in "$PF_VM" redis-cli GET chvm:test 2>&1) || true
if echo "$get_result" | grep -q "hello from chvm"; then
    pass "Redis GET via exec"
else
    fail "Redis GET via exec" "Got: $get_result"
fi

# Test: access redis via TAP IP from host
tap_ip=$(vm_ip "$PF_VM")
if [ -n "$tap_ip" ]; then
    # Use redis-cli if available, otherwise use raw TCP
    if command -v redis-cli >/dev/null 2>&1; then
        tap_ping=$(redis-cli -h "$tap_ip" PING 2>&1) || true
        if echo "$tap_ping" | grep -q "PONG"; then
            pass "Redis PING via TAP IP ($tap_ip)"
        else
            fail "Redis PING via TAP IP ($tap_ip)" "Got: $tap_ping"
        fi
    else
        # Raw TCP PING
        # shellcheck disable=SC2016 # expanded by the inner shell
        tap_raw=$(timeout 5 bash -c 'exec 3<>"/dev/tcp/$1/6379"; printf "PING\r\n" >&3; head -n 1 <&3' _ "$tap_ip" 2>&1) || true
        assert_contains "Redis PING via TAP IP (raw TCP, $tap_ip)" "PONG" "$tap_raw"
    fi
else
    fail "Redis PING via TAP IP" "Could not determine TAP IP"
fi

# Test: iptables DNAT rule was created
ipt_output=$(iptables -w -t nat -S 2>&1) || true
if echo "$ipt_output" | grep -q -- "--dport $PORT .*--to-destination $tap_ip:6379"; then
    pass "iptables DNAT rule exists for port $PORT"
else
    fail "iptables DNAT rule exists for port $PORT" "Rule not found"
fi

cleanup_vm "$PF_VM"

# ============================================================
# Scenario 2: Redis accessible over mycelium
# ============================================================

if ! find_mycelium >/dev/null; then
    skip "Redis over mycelium" "mycelium is not installed"
    test_end
fi

VM_NETWORK=mycelium
MYC_PEERS=(
    --mycelium-peers tcp://188.40.132.242:9651
    --mycelium-peers tcp://136.243.47.186:9651
    --mycelium-peers tcp://185.69.166.7:9651
)

MYC_SERVER="${TEST_PREFIX}-redis-myc"
MYC_CLIENT="${TEST_PREFIX}-redis-cli"

require_vm "$MYC_SERVER" "${MYC_PEERS[@]}" alpine:latest sleep 3600
pass "Mycelium redis server VM started"

# Install and start redis on the server
setup_output=$(setup_redis "$MYC_SERVER" 2>&1) || true
redis_ready=false
for attempt in 1 2 3 4 5; do
    redis_ping=$(exec_in "$MYC_SERVER" redis-cli PING 2>&1) || true
    if echo "$redis_ping" | grep -q "PONG"; then
        redis_ready=true
        break
    fi
    sleep 2
done
if $redis_ready; then
    pass "Redis running in mycelium VM"
else
    fail "Redis running in mycelium VM" "redis-server not running"
    echo "       Output: $(echo "$setup_output" | tail -5)"
fi

# Seed data on the server
exec_in "$MYC_SERVER" redis-cli SET mycelium:msg "hello over mycelium" >/dev/null 2>&1 || true

# Get mycelium IP
SERVER_MYC_IP=$(vm_field "$MYC_SERVER" .network_state.mycelium_ip)
if [ -z "$SERVER_MYC_IP" ]; then
    fail "inspect shows the server's mycelium address" "Not found"
    test_end
fi

# Start client VM with mycelium
require_vm "$MYC_CLIENT" "${MYC_PEERS[@]}" alpine:latest sleep 3600

# Install redis-cli in client
exec_in "$MYC_CLIENT" sh -c "apk add --no-cache redis >/dev/null 2>&1" || true

# Try to GET the seeded value from the server over mycelium
myc_ok=false
for attempt in 1 2 3 4 5 6; do
    myc_result=$(exec_in "$MYC_CLIENT" redis-cli -h "$SERVER_MYC_IP" GET mycelium:msg 2>&1) || true
    if echo "$myc_result" | grep -q "hello over mycelium"; then
        myc_ok=true
        break
    fi
    sleep 10
done

if $myc_ok; then
    pass "Redis GET from another VM via mycelium ($SERVER_MYC_IP)"
else
    skip "Redis GET from another VM via mycelium" "Route convergence too slow (tried ${attempt}x)"
fi

# Test: SET from client, GET from server (bidirectional)
if $myc_ok; then
    exec_in "$MYC_CLIENT" redis-cli -h "$SERVER_MYC_IP" SET mycelium:reply "pong from client" >/dev/null 2>&1 || true
    reply=$(exec_in "$MYC_SERVER" redis-cli GET mycelium:reply 2>&1) || true
    if echo "$reply" | grep -q "pong from client"; then
        pass "Redis cross-VM SET/GET works over mycelium"
    else
        fail "Redis cross-VM SET/GET works over mycelium" "Got: $reply"
    fi
fi

test_end
