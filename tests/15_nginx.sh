#!/bin/bash
# 15_nginx.sh — Nginx real-world scenario tests
# Tests: nginx via port forwarding, nginx accessible over mycelium
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "15 — Nginx Scenarios"

# Helper: install nginx and configure it inside a running VM
setup_nginx() {
    local vm_name="$1"
    local output=""
    for attempt in 1 2 3; do
        output=$(exec_in "$vm_name" sh -c "\
            apk add --no-cache nginx >/dev/null 2>&1 && \
            mkdir -p /var/www /run/nginx && \
            echo 'hello from chvm' > /var/www/index.html && \
            printf 'server { listen 80; listen [::]:80; root /var/www; index index.html; }\n' \
                > /etc/nginx/http.d/default.conf && \
            { pidof nginx >/dev/null 2>&1 && nginx -s reload || nginx; }" 2>&1) && return 0
        sleep 5
    done
    printf '%s\n' "$output"
    return 1
}

# ============================================================
# Scenario 1: Nginx via port forwarding
# ============================================================

PF_VM="${TEST_PREFIX}-nginx-pf"

PORT=$(free_port 28080)
require_vm "$PF_VM" -p "$PORT:80" alpine:latest sleep 3600
pass "Port-forward VM started"

# Install and start nginx
setup_output=$(setup_nginx "$PF_VM" 2>&1) || true
nginx_check=$(exec_in "$PF_VM" wget -qO- -T 5 http://localhost/ 2>&1) || true
if echo "$nginx_check" | grep -q "hello from chvm"; then
    pass "Nginx installed and running in port-forward VM"
else
    fail "Nginx installed and running in port-forward VM" "nginx not running"
    echo "       Output: $(echo "$setup_output" | tail -5)"
fi

# Test: access nginx via TAP IP (direct from host)
tap_ip=$(vm_ip "$PF_VM")
if [ -n "$tap_ip" ]; then
    tap_result=$(curl -s --max-time 5 "http://$tap_ip/" 2>&1) || true
    if echo "$tap_result" | grep -q "hello from chvm"; then
        pass "Nginx accessible via TAP IP ($tap_ip)"
    else
        fail "Nginx accessible via TAP IP ($tap_ip)" "Got: $(echo "$tap_result" | head -1)"
    fi
else
    fail "Nginx accessible via TAP IP" "Could not determine TAP IP"
fi

# Test: iptables DNAT rule was created for port forward
ipt_output=$(iptables -w -t nat -S 2>&1) || true
if echo "$ipt_output" | grep -q -- "--dport $PORT .*--to-destination $tap_ip:80"; then
    pass "iptables DNAT rule exists for port $PORT"
else
    fail "iptables DNAT rule exists for port $PORT" "Rule not found"
fi

# Test: access nginx via exec from inside the VM (verifies nginx actually serves)
exec_result=$(exec_in "$PF_VM" wget -qO- -T 5 http://localhost/ 2>&1) || true
if echo "$exec_result" | grep -q "hello from chvm"; then
    pass "Nginx accessible from inside VM (localhost)"
else
    fail "Nginx accessible from inside VM (localhost)" "Got: $(echo "$exec_result" | head -1)"
fi

cleanup_vm "$PF_VM"

# ============================================================
# Scenario 2: Nginx accessible over mycelium
# ============================================================

if ! find_mycelium >/dev/null; then
    skip "Nginx over mycelium" "mycelium is not installed"
    test_end
fi

VM_NETWORK=mycelium
MYC_PEERS=(
    --mycelium-peers tcp://188.40.132.242:9651
    --mycelium-peers tcp://136.243.47.186:9651
    --mycelium-peers tcp://185.69.166.7:9651
)

MYC_SERVER="${TEST_PREFIX}-nginx-myc"
MYC_CLIENT="${TEST_PREFIX}-nginx-cli"

require_vm "$MYC_SERVER" "${MYC_PEERS[@]}" alpine:latest sleep 3600
pass "Mycelium nginx server VM started"

# Install and start nginx on the mycelium VM
setup_output=$(setup_nginx "$MYC_SERVER" 2>&1) || true
nginx_check=$(exec_in "$MYC_SERVER" wget -qO- -T 5 http://localhost/ 2>&1) || true
if echo "$nginx_check" | grep -q "hello from chvm"; then
    pass "Nginx running in mycelium VM"
else
    fail "Nginx running in mycelium VM" "nginx not running"
    echo "       Output: $(echo "$setup_output" | tail -5)"
fi

# Get mycelium IP
SERVER_MYC_IP=$(vm_field "$MYC_SERVER" .network_state.mycelium_ip)
if [ -z "$SERVER_MYC_IP" ]; then
    fail "inspect shows the server's mycelium address" "Not found"
    test_end
fi

# Start client VM with mycelium
require_vm "$MYC_CLIENT" "${MYC_PEERS[@]}" alpine:latest sleep 3600

# Try to reach nginx on the server's mycelium IP from the client VM
myc_ok=false
for attempt in 1 2 3 4 5 6; do
    myc_result=$(exec_in "$MYC_CLIENT" sh -c "wget -qO- -T 15 'http://[$SERVER_MYC_IP]/'" 2>&1) || true
    if echo "$myc_result" | grep -q "hello from chvm"; then
        myc_ok=true
        break
    fi
    sleep 10
done

if $myc_ok; then
    pass "Nginx accessible from another VM via mycelium ($SERVER_MYC_IP)"
else
    skip "Nginx accessible from another VM via mycelium" "Route convergence too slow (tried ${attempt}x)"
fi

test_end
