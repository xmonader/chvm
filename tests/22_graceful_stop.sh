#!/bin/bash
# 22_graceful_stop.sh — `chvm stop` lets the workload shut down
#
# Asserts: stop delivers SIGTERM to the workload and gives it time to act on it;
# the VM is recorded as stopped.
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

test_end
