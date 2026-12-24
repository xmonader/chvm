#!/bin/bash
# 24_published_ports.sh — Published ports carry traffic, and only for one VM
#
# Asserts: a server in the guest answers on the published host port; starting a
# second VM with the same host port fails and does not disturb the first; the
# port is free again once the first VM is gone.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "24 — Published Ports"

PORT=28081
FIRST="${TEST_PREFIX}-web1"
SECOND="${TEST_PREFIX}-web2"

nginx_answers() {
    local page
    page=$(curl -fsS --noproxy '*' --max-time 5 "http://$1:$PORT/" 2>&1) || return 1
    [[ "$page" == *"Welcome to nginx"* ]]
}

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
