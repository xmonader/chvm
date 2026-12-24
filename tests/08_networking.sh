#!/bin/bash
# 08_networking.sh — TAP network tests
#
# Needs a host with internet access, as pulling the image does.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "08 — Networking"

VM="${TEST_PREFIX}-net"
require_vm "$VM" alpine:latest sleep 3600

# The guest configures eth0 alongside the workload, and can use its link-local
# address only once duplicate address detection is over.
assert_success "VM network comes up" retry 30 1 exec_in "$VM" sh -c \
    'ip addr show eth0 | grep -q "inet " &&
     ip -6 addr show eth0 | grep "inet6 fe80:" | grep -qv tentative'

assert_output "VM eth0 has the address chvm assigned" "inet $(vm_ip "$VM")/" \
    exec_in "$VM" ip addr show eth0
assert_success "VM can ping its gateway" exec_in "$VM" ping -c 2 -W 5 192.168.200.1
# TCP, because many networks drop outgoing pings.
assert_success "VM reaches the internet through NAT" exec_in "$VM" nc -z -w 10 1.1.1.1 443
assert_success "VM resolves host names" exec_in "$VM" nslookup dl-cdn.alpinelinux.org

# IPv6: a service of the host on [::] is reachable over IPv4 only.
assert_eq "The bridge has no IPv6 address" "" "$(ip -6 addr show dev chvm0)"

PORT=$(free_port 18080)
python3 -I -c '
import socket, sys
s = socket.create_server(("::", int(sys.argv[1])), family=socket.AF_INET6, dualstack_ipv6=True)
while True:
    s.accept()[0].close()
' "$PORT" &
SERVER=$!
on_exit kill "$SERVER"
retry 20 0.2 bash -c "[ -n \"\$(ss -Hltn 'sport = :$PORT')\" ]" || true
assert_success "VM reaches a host service over IPv4" \
    exec_in "$VM" nc -z -w 5 192.168.200.1 "$PORT"

# The link-local address the bridge would have, derived from its MAC.
IFS=: read -r -a MAC < /sys/class/net/chvm0/address
printf -v HOST_LL 'fe80::%02x%s:%sff:fe%s:%s%s' \
    $((16#${MAC[0]} ^ 2)) "${MAC[1]}" "${MAC[2]}" "${MAC[3]}" "${MAC[4]}" "${MAC[5]}"
assert_failure "VM cannot reach it over link-local IPv6" \
    exec_in "$VM" nc -z -w 5 "$HOST_LL%eth0" "$PORT"

# The guest answers the all-nodes ping itself; nobody else may.
OTHERS=$(exec_in "$VM" sh -c '
    own=$(ip -6 addr show eth0 | sed -n "s/.*inet6 \(fe80[^/]*\).*/\1/p")
    ping -6 -c 3 -W 2 ff02::1%eth0 2>&1 | grep "bytes from" | grep -vF "from $own" || true')
assert_eq "No IPv6 neighbour answers the VM" "" "$OTHERS"

if command -v ebtables >/dev/null; then
    assert_success "IPv6 from the VM's TAP is dropped" bash -c \
        'ebtables -t nat -L PREROUTING | grep -q -- "-p IPv6 -i tap-.* -j DROP"'
else
    skip "IPv6 from the VM's TAP is dropped" "ebtables is not installed"
fi

test_end
