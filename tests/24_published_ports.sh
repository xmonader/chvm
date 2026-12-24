#!/bin/bash
# 24_published_ports.sh — Published ports carry traffic, and only for one VM
#
# Asserts: a port that a program of the host listens on is refused, and held
# while the VM runs; a server in the guest answers on the published host port; starting a
# second VM with the same host port fails and does not disturb the first; the
# port is free again once the first VM is gone.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "24 — Published Ports"

PORT=$(free_port 28081)
FIRST="${TEST_PREFIX}-web1"
SECOND="${TEST_PREFIX}-web2"

nginx_answers() {
    local page
    page=$(curl -fsS --noproxy '*' --max-time 5 "http://$1:$PORT/" 2>&1) || return 1
    [[ "$page" == *"Welcome to nginx"* ]]
}

# --- a program of the host has the port ---

# listen ADDRESS [tcp|udp]: a program that holds PORT until stop_listener.
LISTENER=
listen() {
    rm -f "$CHVM_HOME/listener"
    python3 -c '
import socket, sys, time
address, kind = sys.argv[1], sys.argv[3]
family = socket.AF_INET6 if ":" in address else socket.AF_INET
s = socket.socket(family, socket.SOCK_DGRAM if kind == "udp" else socket.SOCK_STREAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
if family == socket.AF_INET6:
    s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, kind == "only6")
s.bind((address, int(sys.argv[2])))
if kind != "udp":
    s.listen()
print("ready", flush=True)
time.sleep(600)' "$1" "$PORT" "${2:-tcp}" > "$CHVM_HOME/listener" 2>&1 &
    LISTENER=$!
    retry 20 0.2 grep -qsx ready "$CHVM_HOME/listener"
}
stop_listener() {
    [ -z "$LISTENER" ] || kill "$LISTENER" 2>/dev/null || true
    wait "$LISTENER" 2>/dev/null || true
    LISTENER=
}
on_exit stop_listener

if command -v python3 >/dev/null; then
    VM="${TEST_PREFIX}-taken"
    assert_success "Create a VM that publishes port $PORT" \
        "$CHVM" create --network tap --name "$VM" -p "$PORT:80" -p "$PORT:80/udp" alpine:latest sleep 3600
    for taken in 0.0.0.0 127.0.0.1 :: "0.0.0.0 udp"; do
        # shellcheck disable=SC2086 # an address and a protocol
        if ! listen $taken; then
            skip "A port taken on $taken" "Cannot listen there: $(tail -n 1 "$CHVM_HOME/listener")"
        elif output=$("$CHVM" start "$VM" 2>&1); then
            fail "A port taken on $taken is refused" "It started"
            "$CHVM" stop -t 0 "$VM" >/dev/null 2>&1 || true
        else
            assert_contains "A port taken on $taken is refused" "host port $PORT/" "$output"
        fi
        stop_listener
    done
    for free in 127.0.0.53 ":: only6"; do
        # shellcheck disable=SC2086
        if listen $free; then
            assert_success "A listener on $free is no problem" "$CHVM" start "$VM"
            "$CHVM" stop -t 0 "$VM" >/dev/null 2>&1 || true
        fi
        stop_listener
    done
    assert_success "The VM starts once the port is free" "$CHVM" start "$VM"
    if listen 0.0.0.0; then
        fail "A program cannot take the port of a running VM" "It listens"
    else
        assert_contains "A program cannot take the port of a running VM" \
            "Address already in use" "$(cat "$CHVM_HOME/listener")"
    fi
    stop_listener
    assert_success "Stop the VM" "$CHVM" stop -t 5 "$VM"
    if listen 0.0.0.0; then
        pass "Then it can"
    else
        fail "Then it can" "$(cat "$CHVM_HOME/listener")"
    fi
    stop_listener
    cleanup_vm "$VM"
else
    skip "Ports taken by programs of the host" "python3 is not installed"
fi

# --- traffic ---

require_vm "$FIRST" -p "$PORT:80" nginx:alpine
assert_success "nginx answers on 127.0.0.1:$PORT" retry 30 1 nginx_answers 127.0.0.1

host_ip=$(ip -4 route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p') || true
if [ -n "$host_ip" ]; then
    assert_success "nginx answers on the host's own address" nginx_answers "$host_ip"
else
    fail "nginx answers on the host's own address" "The host has no default route"
fi

# The conflict may be reported when the VM is created or when it is started.
if output=$("$CHVM" create --network tap --name "$SECOND" -p "$PORT:80" nginx:alpine 2>&1); then
    if output=$("$CHVM" start "$SECOND" 2>&1); then
        fail "A second VM with the same host port is refused" "It started"
        test_end
    fi
fi
pass "A second VM with the same host port is refused"
assert_contains "The error names the port" "$PORT" "$output"
assert_success "The first VM still answers" nginx_answers 127.0.0.1

assert_success "Remove the first VM" "$CHVM" rm -f "$FIRST"
assert_failure "The port is closed once its VM is gone" nginx_answers 127.0.0.1
cleanup_vm "$SECOND"
if start_vm "$SECOND" -p "$PORT:80" nginx:alpine; then
    assert_success "Another VM can publish the port now" retry 30 1 nginx_answers 127.0.0.1
fi

test_end
