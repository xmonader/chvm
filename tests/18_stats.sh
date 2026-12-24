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
for field in id name vcpu memory_mb network; do
    assert_success "stats JSON contains '$field'" jq -e "has(\"$field\")" <<< "$json"
done

assert_success "chvm stop succeeds" "$CHVM" stop "$VM"
assert_failure "chvm stats fails on a stopped VM" "$CHVM" stats "$VM"

test_end
