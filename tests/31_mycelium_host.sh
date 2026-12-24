#!/bin/bash
# 31_mycelium_host.sh — `--network mycelium-host`: VMs on the host's mycelium node
#
# Everything happens in two network namespaces of its own, joined by a veth:
# "host", where chvm runs next to a mycelium node, and "remote" with a second
# node. No public peers, and nothing of the real network is used or changed.
# A third node in "host", started first, makes the choice of node ambiguous.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "31 — Mycelium of the host"

if ! mycelium=$(find_mycelium); then
    skip "mycelium-host tests" "mycelium is not installed"
    test_end
fi
for tool in ip6tables nsenter python3; do
    if ! command -v "$tool" >/dev/null; then
        skip "mycelium-host tests" "$tool is not installed"
        test_end
    fi
done

HOST="chvm31-$$-host"
REMOTE="chvm31-$$-remote"
WORK=$(mktemp -d "$CHVM_HOME/myc.XXXXXX")
IMAGE=alpine:latest
# Pulled here: the namespaces have no way out.
"$CHVM" pull "$IMAGE" >/dev/null

# Only the network namespace changes: `ip netns exec` would also hide the
# mounts that chvm makes from its next run.
in_host() { nsenter --net="/run/netns/$HOST" "$@"; }
in_remote() { nsenter --net="/run/netns/$REMOTE" "$@"; }
chvm() { in_host "$CHVM" "$@"; }

declare -A PIDS=()

kill_node() {
    local pid=${PIDS[$1]:-}
    [ -n "$pid" ] || return 0
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
    unset "PIDS[$1]"
}

teardown() {
    local name pid
    for name in a b c; do
        chvm rm -f "${TEST_PREFIX}-$name" >/dev/null 2>&1 || true
    done
    for pid in "${PIDS[@]}"; do
        kill "$pid" 2>/dev/null || true
    done
    ip netns delete "$HOST" 2>/dev/null || true
    ip netns delete "$REMOTE" 2>/dev/null || true
    rm -rf "$WORK" "$CHVM_HOME/config.json.31"
}

config="$CHVM_HOME/config.json"
had_config=false
[ ! -f "$config" ] || had_config=true
[ "$had_config" = true ] || echo '{}' >"$config"
cp "$config" "$config.31"
restore_config() {
    if [ "$had_config" = true ]; then
        cp "$config.31" "$config"
    else
        rm -f "$config"
    fi
}
on_exit restore_config
on_exit teardown

ip netns add "$HOST"
ip netns add "$REMOTE"
ip link add up0 netns "$HOST" type veth peer name up0 netns "$REMOTE"
for side in "$HOST 1" "$REMOTE 2"; do
    read -r ns n <<<"$side"
    ip -n "$ns" link set lo up
    ip -n "$ns" link set up0 up
    ip -n "$ns" addr add "10.99.31.$n/24" dev up0
    ip -n "$ns" addr add "fd99:31::$n/64" dev up0 nodad
done
in_host sysctl -qw net.ipv6.conf.all.forwarding=0

# node NAME NETNS TUN PORT API-PORT [PEER]
node() {
    local name=$1 ns=$2 tun=$3 port=$4 api=$5 peers=()
    [ -z "${6:-}" ] || peers=(--peers "tcp://$6")
    # A real process to kill, not a function in a subshell.
    nsenter --net="/run/netns/$ns" "$mycelium" -k "$WORK/$name.key" --tun-name "$tun" \
        --disable-peer-discovery --disable-quic -t "$port" \
        --api-addr "127.0.0.1:$api" --jsonrpc-addr "127.0.0.1:$((api + 100))" \
        "${peers[@]}" >"$WORK/$name.log" 2>&1 </dev/null &
    PIDS[$name]=$!
    retry 50 0.2 has_address "$ns" "$tun" || {
        fail "mycelium node $name starts" "$(cat "$WORK/$name.log")"
        test_end
    }
}
has_address() { ip -n "$1" -6 addr show dev "$2" scope global 2>/dev/null | grep -q inet6; }
node_address() { ip -n "$1" -6 -o addr show dev "$2" scope global | awk '{ print $4 }' | cut -d/ -f1; }

start_host_node() { node hostnode "$HOST" mychost 9651 8989 10.99.31.2:9651; }

nics() { ip -n "$HOST" -o link show | grep -c 'tap6-' || true; }
rules6() { in_host ip6tables -S && in_host ip6tables -t raw -S; }
no_leftovers() {
    [ "$(nics)" = 0 ] && ! rules6 | grep -q 'chvm:' && ! ip -n "$HOST" -6 rule | grep -q tap6- &&
        ! in_host iptables -t raw -S | grep -q 'tap6-'
}

# refused DESC EXPECTED: a run fails, says why, and leaves nothing behind.
refused() {
    local desc=$1 output rc=0
    output=$(chvm run -d --network mycelium-host --name "${TEST_PREFIX}-c" "$IMAGE" sleep 60 2>&1) || rc=$?
    if [ "$rc" -eq 0 ]; then
        fail "$desc" "chvm run succeeded: $output"
    else
        assert_contains "$desc" "$2" "$output"
    fi
    assert_success "  and leaves nothing on the host" no_leftovers
    chvm rm -f "${TEST_PREFIX}-c" >/dev/null 2>&1 || true
}

# --- What has to be there ---

refused "Without a node, the start is refused" "no mycelium node is running"
assert_output "doctor says so and still passes" "NOT USABLE (only --network mycelium-host" chvm doctor

# The decoy comes first, so that the main routing table sends 400::/7 to it.
node decoy "$HOST" mydecoy 9661 8999
node remote "$REMOTE" mycremote 9651 8989 10.99.31.1:9651
start_host_node

refused "With two nodes, the start is refused" "set mycelium_interface"
jq '.mycelium_interface = "mychost"' "$config.31" >"$config"
refused "With forwarding off, the start is refused" "net.ipv6.conf.all.forwarding=1"
assert_eq "chvm did not switch forwarding on" 0 "$(in_host sysctl -n net.ipv6.conf.all.forwarding)"
in_host sysctl -qw net.ipv6.conf.all.forwarding=1
assert_output "doctor finds the mode usable" "mycelium-host: OK (node on mychost" chvm doctor

assert_exit "--mycelium-expose needs the mode" 125 \
    chvm run --mycelium-expose 80 --name "${TEST_PREFIX}-c" "$IMAGE" true

# --- Two VMs: one closed, one exposing port 80 ---

REMOTE_IP=$(node_address "$REMOTE" mycremote)
HOST_IP=$(node_address "$HOST" mychost)
DECOY_IP=$(node_address "$HOST" mydecoy)

start() { # name [run options...]
    local name=$1 output
    shift
    if ! output=$(chvm run -d --network mycelium-host --name "$name" "$@" "$IMAGE" sleep 3600 2>&1); then
        fail "Start VM $name" "$output"
        test_end
    fi
}
A="${TEST_PREFIX}-a"
B="${TEST_PREFIX}-b"
start "$A"
start "$B" --mycelium-expose 80
pass "Two VMs started"

field() { RUST_LOG=off chvm inspect "$1" 2>/dev/null | jq -r "$2 // empty"; }
address() { field "$1" .network_state.mycelium_ip; }
A_IP=$(address "$A")
B_IP=$(address "$B")
prefix() { cut -d: -f1-4 <<<"$1"; }
assert_eq "A's address is in the /64 of the host's node" "$(prefix "$HOST_IP")" "$(prefix "$A_IP")"
assert_failure "The VMs have different addresses, not the node's" \
    test "$A_IP" = "$B_IP" -o "$A_IP" = "$HOST_IP" -o "$B_IP" = "$HOST_IP"

guest() { exec_in "$@"; }
assert_output "The guest has the address on eth1" "$A_IP/128" guest "$A" ip -6 addr show dev eth1
assert_output "eth1 has the MTU of the node" "mtu 1400" guest "$A" ip link show eth1
assert_output "400::/7 goes through the host" "400::/7 via fe80::1" guest "$A" ip -6 route
assert_failure "The guest has no mycelium" guest "$A" pidof mycelium
assert_output "The health check passes" "healthy" \
    bash -c "nsenter --net=/run/netns/$HOST '$CHVM' inspect --check-mycelium-health '$A' | jq -r .network_state.mycelium_health"

# --- Traffic ---

# Serve $WORK/www on every address of the namespace.
mkdir "$WORK/www"
echo "from-remote" >"$WORK/www/index.html"
head -c 3000000 /dev/urandom >"$WORK/www/big"
nsenter --net="/run/netns/$REMOTE" python3 -I -m http.server --bind :: --directory "$WORK/www" 8000 \
    >"$WORK/remote-http.log" 2>&1 </dev/null &
PIDS[remote-http]=$!
nsenter --net="/run/netns/$HOST" python3 -I -m http.server --bind :: --directory "$WORK/www" 8001 \
    >"$WORK/host-http.log" 2>&1 </dev/null &
PIDS[host-http]=$!

# The route of the remote node needs a moment.
retry 30 1 in_remote ping -6 -c 1 -W 1 "$B_IP" >/dev/null 2>&1 || true

fetch() { guest "$1" wget -q -T 3 -O - "http://[$2]:$3/"; }
assert_output "VM to remote node and back" "from-remote" retry 20 1 fetch "$A" "$REMOTE_IP" 8000
assert_success "VM pings the remote node" guest "$A" ping -6 -c 1 -W 3 "$REMOTE_IP"
big=$(sha256sum "$WORK/www/big" | cut -d' ' -f1)
# mycelium merges what it receives into packets far larger than the MTU.
assert_output "3 MB arrive in the VM whole" "$big" \
    guest "$A" sh -c "wget -q -T 5 -O - 'http://[$REMOTE_IP]:8000/big' | sha256sum"

# A web server in the guest; alpine has no more than nc for one.
handler='#!/bin/sh
read -r _ path _
while read -r line && [ "${#line}" -gt 1 ]; do :; done
printf "HTTP/1.0 200 OK\r\n\r\n"
if [ "$path" = /big ]; then cat /tmp/big; else echo "from-${0##*-}"; fi'
serve() { # vm port
    guest "$1" sh -c "printf '%s\n' \"\$0\" >/tmp/www-$2 && chmod +x /tmp/www-$2 &&
        { [ -e /tmp/big ] || head -c 3000000 /dev/urandom >/tmp/big; } &&
        { nc -lk -p $2 -e /tmp/www-$2 </dev/null >/dev/null 2>&1 & }" "$handler"
}
for vm in "$A" "$B"; do
    serve "$vm" 80
    serve "$vm" 81
done
from_remote() { in_remote curl -g -s -m 3 "http://[$1]:$2/${3:-}"; }

assert_output "An exposed port is reachable from the overlay" "from-80" retry 10 1 from_remote "$B_IP" 80
assert_failure "Another port of that VM is not" from_remote "$B_IP" 81
assert_failure "Nothing of a VM that exposes nothing is" from_remote "$A_IP" 80
assert_failure "Nor does it answer pings" in_remote ping -6 -c 1 -W 2 "$A_IP"
assert_eq "3 MB leave the VM whole" \
    "$(guest "$B" sha256sum /tmp/big | cut -d' ' -f1)" \
    "$(from_remote "$B_IP" 80 big | sha256sum | cut -d' ' -f1)"
# Larger than the MTU, so fragmented or refused: what is sent must arrive.
assert_success "Large pings get through" guest "$A" ping -6 -c 2 -W 3 -s 3000 "$REMOTE_IP"

# --- Isolation ---

assert_failure "A VM cannot reach another VM's exposed port" fetch "$A" "$B_IP" 80
assert_failure "Nor the other way round" fetch "$B" "$A_IP" 80

assert_output "The host's own service works" "from-remote" \
    in_host curl -g -s -m 3 "http://[fd99:31::1]:8001/"
for target in "$HOST_IP" "$DECOY_IP" "fd99:31::1" "fe80::1%eth1"; do
    # Routes a guest may add for itself.
    guest "$A" sh -c "ip -6 route add '${target%\%*}/128' via fe80::1 dev eth1 2>/dev/null" || true
    assert_failure "No host service at $target" fetch "$A" "$target" 8001
done
# IPv4 over the second NIC, to an address of the host that eth0 does not lead to.
# No ARP is answered there, so the guest is told the MAC address.
tap=$(field "$A" .vm_config.network.mycelium_host.link.tap_device)
mac=$(ip -n "$HOST" -o link show dev "$tap" |
    awk '{ for (i = 1; i < NF; i++) if ($i == "link/ether") print $(i + 1) }')
dropped_v4() {
    in_host iptables -t raw -L PREROUTING -v -x -n | awk -v tap="$tap" '$6 == tap { print $1 }'
}
assert_success "The guest sends IPv4 over the second NIC" guest "$A" sh -c \
    "ip addr add 10.98.31.2/32 dev eth1 && ip route add 10.99.31.1/32 dev eth1 &&
    arp -i eth1 -s 10.99.31.1 $mac"
assert_failure "No host service by IPv4 over it" guest "$A" wget -q -T 3 -O - http://10.99.31.1:8001/
assert_success "The host dropped those packets" test "$(dropped_v4)" -gt 0
guest "$A" sh -c "ip route del 10.99.31.1/32 dev eth1; ip addr del 10.98.31.2/32 dev eth1" || true

# A source address other than its own.
spoof="$(prefix "$A_IP"):dead:beef:0:1"
guest "$A" ip -6 addr add "$spoof/128" dev eth1
assert_failure "A spoofed source address is dropped" \
    guest "$A" ping -6 -c 1 -W 2 -I "$spoof" "$REMOTE_IP"
guest "$A" ip -6 addr del "$spoof/128" dev eth1
assert_success "Its own address still works" retry 3 1 guest "$A" ping -6 -c 1 -W 3 "$REMOTE_IP"

# --- Stop, start, and another key of the host's node ---

assert_success "chvm stop" chvm stop "$A"
assert_success "chvm stop" chvm stop "$B"
assert_success "Stopped VMs leave nothing on the host" no_leftovers
assert_success "chvm start" chvm start "$A"
assert_eq "The address is the same after stop and start" "$A_IP" "$(address "$A")"
assert_output "And works" "from-remote" retry 20 1 fetch "$A" "$REMOTE_IP" 8000

kill_node hostnode
assert_output "With the node gone, the VM is unhealthy" "unhealthy" \
    bash -c "nsenter --net=/run/netns/$HOST '$CHVM' inspect --check-mycelium-health '$A' | jq -r .network_state.mycelium_health"
rm -f "$WORK/hostnode.key"
start_host_node
NEW_HOST_IP=$(node_address "$HOST" mychost)
assert_failure "The node has another prefix now" test "$(prefix "$NEW_HOST_IP")" = "$(prefix "$HOST_IP")"
assert_output "A running VM with the old one is unhealthy" "unhealthy" \
    bash -c "nsenter --net=/run/netns/$HOST '$CHVM' inspect --check-mycelium-health '$A' | jq -r .network_state.mycelium_health"
chvm stop "$A" >/dev/null
assert_success "chvm start under the new key" chvm start "$A"
NEW_A_IP=$(address "$A")
assert_eq "The VM takes the new prefix" "$(prefix "$NEW_HOST_IP")" "$(prefix "$NEW_A_IP")"
assert_eq "with the same host part" "${A_IP#*:*:*:*:}" "${NEW_A_IP#*:*:*:*:}"
assert_output "and reaches the remote node" "from-remote" retry 30 1 fetch "$A" "$REMOTE_IP" 8000

# --- all, a crash, doctor --gc and rm -f ---

chvm rm -f "$B" >/dev/null
start "$B" --mycelium-expose all
serve "$B" 81
B_IP=$(address "$B")
assert_output "With all, any port is reachable" "from-81" retry 30 1 from_remote "$B_IP" 81
assert_success "and it answers pings" in_remote ping -6 -c 1 -W 3 "$B_IP"

pid=$(field "$B" .vmm_pid)
if [ "${pid:-0}" -gt 1 ]; then
    kill -9 "$pid"
    sleep 1
    assert_success "doctor --gc succeeds after a crash" chvm doctor --gc
    assert_eq "Only A's second TAP is left" 1 "$(nics)"
    assert_failure "No rules of the crashed VM are left" \
        bash -c "nsenter --net=/run/netns/$HOST ip6tables -S | grep -q 'chvm:$(field "$B" .id)'"
else
    fail "inspect shows the VMM PID" "$pid"
fi

# What a chvm killed while starting would leave.
chvm stop "$A" >/dev/null
id=$(field "$A" .id)
tap="tap6-${id:0:8}"
ip -n "$HOST" tuntap add dev "$tap" mode tap
in_host ip6tables -A FORWARD -o "$tap" -m comment --comment "chvm:$id" -j DROP
assert_success "doctor --gc removes leftovers of a stopped VM" chvm doctor --gc
assert_success "None are left" no_leftovers

assert_success "chvm start again" chvm start "$A"
assert_success "rm -f of a running VM" chvm rm -f "$A"
assert_success "rm -f of a crashed VM" chvm rm -f "$B"
assert_success "Nothing of the VMs is left" no_leftovers

# --- Other modes are as before ---

if chvm run -d --name "${TEST_PREFIX}-c" "$IMAGE" sleep 60 >/dev/null 2>&1; then
    assert_failure "A tap VM has no second NIC" guest "${TEST_PREFIX}-c" ip link show eth1
    assert_success "and no IPv6 rules" no_leftovers
else
    fail "Start a tap VM" "chvm run failed"
fi

test_end
