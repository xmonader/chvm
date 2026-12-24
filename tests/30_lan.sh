#!/bin/bash
# 30_lan.sh — VMs on a bridge of the host (--network lan)
#
# Asserts: a VM gets an address from the LAN's DHCP server, renews it, and keeps
# MAC and address across stop/start; static addresses work; VM, host and LAN
# reach each other although FORWARD drops; spoofed addresses and a DHCP server
# in a VM are stopped; chvm leaves the bridge as it was.
#
# The "host" and the LAN are network namespaces of this suite's own: chvm runs
# inside the first, so nothing of the real host's network is used.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "30 — LAN mode"

for tool in nsenter ebtables dnsmasq python3; do
    if ! command -v "$tool" >/dev/null; then
        skip "LAN tests" "$tool is not installed"
        test_end
    fi
done

# The namespaces reach no registry.
if ! output=$("$CHVM" pull alpine:latest 2>&1); then
    fail "Pull the image" "$output"
    test_end
fi

HOST_NS="chvmt-lan-h$$"
LAN_NS="chvmt-lan-l$$"
LAN_DIR=$(mktemp -d "$CHVM_HOME/lan.XXXXXX")
BACKGROUND=()

in_host() { ip netns exec "$HOST_NS" "$@"; }
in_lan() { ip netns exec "$LAN_NS" "$@"; }
# Only the network namespace: `ip netns exec` also makes a mount namespace, and
# what chvm mounts there would be gone for the next command.
lchvm() { nsenter --net="/run/netns/$HOST_NS" "$CHVM" "$@"; }

teardown_lan() {
    local pid
    for pid in "${BACKGROUND[@]}"; do
        kill "$pid" 2>/dev/null || true
    done
    ip netns delete "$HOST_NS" 2>/dev/null || true
    ip netns delete "$LAN_NS" 2>/dev/null || true
    rm -rf "$LAN_DIR"
}
on_exit teardown_lan

ip netns add "$HOST_NS"
ip netns add "$LAN_NS"
in_host ip link set lo up
in_host ip link add br0 type bridge
ip link add up0 netns "$HOST_NS" type veth peer name eth0 netns "$LAN_NS"
in_host ip link set up0 master br0
in_host ip link set up0 up
in_host ip addr add 10.77.0.1/24 dev br0
in_host ip link set br0 up
in_lan ip link set lo up
in_lan ip addr add 10.77.0.2/24 dev eth0
in_lan ip link set eth0 up
# As Docker does, where br_netfilter is active.
in_host iptables -P FORWARD DROP

# The LAN's DHCP server. T1 is short, so that renewal can be watched.
ip netns exec "$LAN_NS" dnsmasq --keep-in-foreground --conf-file=/dev/null --user=root --port=0 \
    --interface=eth0 --bind-interfaces --dhcp-authoritative \
    --dhcp-range=10.77.0.100,10.77.0.150,120 \
    --dhcp-option=option:router,10.77.0.2 --dhcp-option=option:dns-server,10.77.0.2 \
    --dhcp-option=option:domain-name,test.lan --dhcp-option-force=option:T1,10 \
    --dhcp-leasefile="$LAN_DIR/leases" --log-dhcp --log-facility="$LAN_DIR/dnsmasq.log" &
BACKGROUND+=($!)
# Services of the LAN: HTTP, and a UDP port that records from where it is sent to.
echo from-the-lan > "$LAN_DIR/index.html"
ip netns exec "$LAN_NS" python3 -I -m http.server 8080 --bind 10.77.0.2 --directory "$LAN_DIR" >/dev/null 2>&1 &
BACKGROUND+=($!)
ip netns exec "$LAN_NS" python3 -I -c '
import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("10.77.0.2", 9999))
while True:
    data, peer = s.recvfrom(100)
    with open(sys.argv[1], "a") as f:
        print(peer[1], file=f)
' "$LAN_DIR/udp" &
BACKGROUND+=($!)

# Everything about the bridge that chvm must leave alone.
bridge_state() {
    in_host ip -d -o link show dev br0 | sed -E 's/[a-z_]+_timer +[0-9.]+//g'
    in_host ip -o addr show dev br0
    in_host ip route
    in_host iptables -S
    in_host ebtables -t nat -L
    in_host cat /proc/sys/net/ipv6/conf/br0/disable_ipv6 /proc/sys/net/ipv4/ip_forward
    in_host ip -o link show master br0 | awk -F': ' '{ print $2 }'
}
# Its address may take a moment to settle.
sleep 2
BEFORE=$(bridge_state)

# What the harness knows of VMs, for those of the namespace.
VM_A="${TEST_PREFIX}-lan-a"
VM_B="${TEST_PREFIX}-lan-b"
remove_vms() {
    lchvm rm -f "$VM_A" >/dev/null 2>&1 || true
    lchvm rm -f "$VM_B" >/dev/null 2>&1 || true
}
on_exit remove_vms

field() { RUST_LOG=off lchvm inspect "$1" 2>/dev/null | jq -r "$2 // empty"; }
address_of() { field "$1" .network_state.ip_address | cut -d/ -f1; }
guest() {
    local name="$1"
    shift
    timeout -k 10 60 nsenter --net="/run/netns/$HOST_NS" "$CHVM" exec "$name" -- "$@"
}
has_address() { [ -n "$(address_of "$1")" ]; }
# rules: what is in the "host" that names a TAP or a VM.
vm_rules() {
    in_host ebtables -t nat -L PREROUTING | grep -- tap- || true
    in_host iptables -S | grep -E 'tap-|chvm:' || true
    in_host ip -o link show | grep -o 'tap-[^:@]*' || true
}

# --- What is refused ---

assert_failure "LAN mode needs a bridge" lchvm create --network lan alpine:latest
assert_output "A missing bridge is named" "br9 does not exist" \
    bash -c "nsenter --net=/run/netns/$HOST_NS '$CHVM' create --network lan --bridge br9 alpine:latest 2>&1 || true"
assert_failure "An interface that is no bridge is refused" \
    lchvm create --network lan --bridge up0 alpine:latest
assert_failure "chvm's own bridge is refused" lchvm create --network lan --bridge chvm0 alpine:latest
assert_failure "Published ports are refused" \
    lchvm create --network lan --bridge br0 -p 8080:80 alpine:latest
assert_failure "--ip is refused with other modes" lchvm create --ip 10.0.0.5/24 alpine:latest
assert_failure "An address without prefix is refused" \
    lchvm create --network lan --bridge br0 --ip 10.77.0.9 alpine:latest

# --- DHCP ---

if ! output=$(lchvm run -d --network lan --bridge br0 --name "$VM_A" alpine:latest \
    sh -c 'while true; do echo from-the-vm | nc -l -p 8000; done' 2>&1); then
    fail "Start a VM with DHCP" "$output"
    test_end
fi
assert_success "The VM has an address from the LAN" retry 20 1 has_address "$VM_A"
IP_A=$(address_of "$VM_A")
MAC_A=$(field "$VM_A" .network_state.mac_address)
assert_contains "It is from the DHCP range" "10.77.0.1" "$IP_A"
assert_eq "The MAC address is a local one of LAN mode" "02:" "${MAC_A:0:3}"
assert_output "list shows the address" "$IP_A" lchvm list
assert_output "The route of the lease" "default via 10.77.0.2" guest "$VM_A" ip route
assert_output "The DNS server of the lease" "nameserver 10.77.0.2" guest "$VM_A" cat /etc/resolv.conf
assert_output "The domain of the lease" "search test.lan" guest "$VM_A" cat /etc/resolv.conf
assert_output "The DHCP server knows the VM's name" "${VM_A//_/-}" cat "$LAN_DIR/leases"
assert_success "No chvm0 was created" \
    bash -c "! ip netns exec $HOST_NS ip link show chvm0 2>/dev/null"

reach() { timeout 5 ip netns exec "$1" bash -c "cat < /dev/tcp/$2/8000"; }
assert_output "The LAN reaches a port of the VM" "from-the-vm" retry 5 1 reach "$LAN_NS" "$IP_A"
assert_output "The host reaches a port of the VM" "from-the-vm" retry 5 1 reach "$HOST_NS" "$IP_A"
assert_output "The VM reaches the LAN" "from-the-lan" guest "$VM_A" wget -T 5 -qO- http://10.77.0.2:8080/
assert_success "The VM reaches the host" guest "$VM_A" ping -c 1 -W 3 10.77.0.1

# --- Static address ---

if ! output=$(lchvm run -d --network lan --bridge br0 --ip 10.77.0.50/24 --gateway 10.77.0.2 \
    --name "$VM_B" alpine:latest sleep 3600 2>&1); then
    fail "Start a VM with a static address" "$output"
    test_end
fi
# The exec server is up before the network.
retry 10 1 guest "$VM_B" ping -c 1 -W 1 10.77.0.2 >/dev/null 2>&1 || true
assert_eq "The static address is on record" "10.77.0.50" "$(address_of "$VM_B")"
assert_output "Its gateway is the route" "default via 10.77.0.2" guest "$VM_B" ip route
assert_success "It reaches the LAN" guest "$VM_B" ping -c 1 -W 3 10.77.0.2
assert_success "Two VMs on the bridge reach each other" guest "$VM_B" ping -c 1 -W 3 "$IP_A"
assert_output "And their ports" "from-the-vm" guest "$VM_B" nc -w 3 "$IP_A" 8000

# --- Filters ---

send_udp() {
    guest "$VM_B" sh -c "echo x | nc -u -w 1 -p $1 10.77.0.2 9999" >/dev/null 2>&1 || true
}
send_udp 1067
send_udp 67
sleep 1
assert_eq "A VM cannot send as a DHCP server" "1067" "$(cat "$LAN_DIR/udp" 2>/dev/null)"

assert_success "Add an address the VM was not given" guest "$VM_B" ip addr add 10.77.0.60/24 dev eth0
assert_failure "A VM cannot use another source address" \
    guest "$VM_B" ping -c 1 -W 2 -I 10.77.0.60 10.77.0.2
assert_success "Its own still works" guest "$VM_B" ping -c 1 -W 3 -I 10.77.0.50 10.77.0.2

assert_success "Change the MAC address in the VM" \
    guest "$VM_B" ip link set eth0 address 02:de:ad:be:ef:01
assert_failure "A VM cannot use another MAC address" guest "$VM_B" ping -c 1 -W 2 10.77.0.2
assert_success "Change it back" \
    guest "$VM_B" ip link set eth0 address "$(field "$VM_B" .network_state.mac_address)"
assert_success "With its own MAC address it is heard again" \
    guest "$VM_B" ping -c 3 -W 3 10.77.0.2

# --- Renewal, restart ---

acks() { grep -c "DHCPACK(eth0) $IP_A $MAC_A" "$LAN_DIR/dnsmasq.log" || true; }
renewed() { [ "$(acks)" -ge 2 ]; }
assert_success "The lease is renewed (T1 is 10s)" retry 30 1 renewed

assert_success "Stop the DHCP VM" lchvm stop "$VM_A"
assert_success "Its rules and TAP are gone" \
    bash -c "! ip netns exec $HOST_NS ebtables -t nat -L PREROUTING | grep -q -- 'tap-$(field "$VM_A" .id | cut -c1-8)'"
assert_success "Start it again" lchvm start "$VM_A"
assert_success "It has an address again" retry 20 1 has_address "$VM_A"
assert_eq "The MAC address is kept" "$MAC_A" "$(field "$VM_A" .network_state.mac_address)"
assert_eq "So is the address" "$IP_A" "$(address_of "$VM_A")"

# --- Cleanup: a crash, doctor --gc, removal ---

VMM_PID=$(field "$VM_B" .vmm_pid)
kill -KILL "$VMM_PID"
sleep 1
assert_success "doctor --gc runs after a VM crashed" \
    bash -c "nsenter --net=/run/netns/$HOST_NS '$CHVM' doctor --gc >/dev/null 2>&1 || true"
assert_eq "The crashed VM is failed" "failed" "$(field "$VM_B" .status)"
assert_success "Start the crashed VM again" lchvm start "$VM_B"
# The guest may still be configuring its network.
assert_success "It reaches the LAN as before" retry 10 1 guest "$VM_B" ping -c 1 -W 3 10.77.0.2

assert_success "rm -f removes a running VM" lchvm rm -f "$VM_A"
assert_success "rm -f removes the other" lchvm rm -f "$VM_B"
assert_eq "No TAP or rule is left" "" "$(vm_rules)"
assert_eq "The bridge is as before" "$BEFORE" "$(bridge_state)"

test_end
