#!/bin/bash
# 18_stats.sh — Stats command tests
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "18 — VM Stats"

VM="${TEST_PREFIX}-stats"
require_vm "$VM" alpine:latest sleep 3600

for section in CPU MEMORY NETWORK; do
    assert_output "chvm stats shows $section" "$section" "$CHVM" stats "$VM"
done

json=$(RUST_LOG=off "$CHVM" stats "$VM" --json 2>/dev/null) || true
assert_success "chvm stats --json prints valid JSON" jq -e . <<< "$json"
for field in id name vcpu cpu_percent cpu_seconds memory_mb memory_used_bytes network; do
    assert_success "stats JSON contains '$field'" jq -e "has(\"$field\")" <<< "$json"
done

used() { RUST_LOG=off "$CHVM" stats "$VM" --json 2>/dev/null | jq "$1"; }
memory=$(used '.memory_used_bytes / 1048576 | floor') || true
if [ "${memory:-0}" -ge 20 ] && [ "$memory" -lt 512 ]; then
    pass "The memory in use is less than the VM was given (${memory}MB)"
else
    fail "The memory in use is less than the VM was given" "${memory}MB"
fi
assert_success "An idle VM uses little CPU" test "$(used '.cpu_percent < 50')" = true
exec_in "$VM" sh -c 'timeout 20 sh -c "while :; do :; done" >/dev/null 2>&1 &'
# One sample can be low if the host has more to run than it has CPUs.
is_busy() { [ "$(used '.cpu_percent > 50')" = true ]; }
assert_success "A busy VM uses much" retry 10 1 is_busy

assert_success "chvm stop succeeds" "$CHVM" stop "$VM"
assert_failure "chvm stats fails on a stopped VM" "$CHVM" stats "$VM"

test_end
