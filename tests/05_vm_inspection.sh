#!/bin/bash
# 05_vm_inspection.sh — List, logs, inspect tests
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "05 — VM Inspection"

VM="${TEST_PREFIX}-inspect"
require_vm "$VM" alpine:latest sh -c 'echo log-marker; sleep 3600'

assert_success "chvm list shows the running VM" vm_listed "$VM"
assert_success "chvm list --all shows the running VM" vm_listed "$VM" --all

assert_eq "inspect reports the name" "$VM" "$(vm_field "$VM" .name)"
assert_eq "inspect reports the image" "alpine:latest" "$(vm_field "$VM" .image_ref)"
assert_eq "inspect reports the network mode" "tap" "$(vm_field "$VM" .vm_config.network.mode)"

# The workload may need a moment to get to its first line.
logs_have_marker() {
    local logs
    logs=$("$CHVM" logs "$VM" 2>/dev/null | clean_output) || return 1
    grep -qx "log-marker" <<< "$logs"
}
assert_success "chvm logs shows the workload's output" retry 30 1 logs_have_marker

assert_success "chvm stop succeeds" "$CHVM" stop "$VM"
assert_failure "A stopped VM is not in 'chvm list'" vm_listed "$VM"
assert_success "A stopped VM is in 'chvm list --all'" vm_listed "$VM" --all
assert_eq "A stopped VM is reported as stopped" "stopped" "$(vm_status "$VM")"

test_end
