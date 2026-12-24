#!/bin/bash
# 22_graceful_stop.sh — `chvm stop` lets the workload shut down
#
# Asserts: stop delivers SIGTERM to the workload and gives it time to act on it;
# the VM is recorded as stopped; an interactive shell ends at once.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "22 — Graceful Stop"
require_virtiofsd "Graceful stop tests"

VM="${TEST_PREFIX}-term"
make_volume VOLUME
# The handler takes a moment, as flushing state would.
require_vm "$VM" -v "$VOLUME:/data" alpine:latest sh -c \
    'trap "sleep 2; echo got-term > /data/term; exit 0" TERM; touch /data/ready; while :; do sleep 1; done'

if ! retry 60 1 test -e "$VOLUME/ready"; then
    fail "The workload installs its signal handler" "/data/ready did not appear within 60s"
    test_end
fi
assert_failure "No SIGTERM before stop" test -e "$VOLUME/term"
assert_success "chvm stop succeeds" "$CHVM" stop "$VM"
assert_eq "The workload's SIGTERM handler ran to its end" "got-term" "$(cat "$VOLUME/term" 2>/dev/null)"
assert_eq "The VM is recorded as stopped" "stopped" "$(vm_status "$VM")"

# Interactive shells ignore SIGTERM, but not the loss of their terminal.
VM="${TEST_PREFIX}-shell"
assert_success "Start a shell on a terminal" \
    "$CHVM" run -dit --network none --name "$VM" alpine:latest
assert_success "The shell starts" retry 30 0.5 sh -c "'$CHVM' logs '$VM' | grep -q '#'"
start=$SECONDS
assert_success "chvm stop ends it" "$CHVM" stop "$VM"
if [ $((SECONDS - start)) -lt 8 ]; then
    pass "That does not take until the timeout"
else
    fail "That does not take until the timeout" "$((SECONDS - start)) s"
fi

test_end
