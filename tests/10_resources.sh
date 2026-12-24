#!/bin/bash
# 10_resources.sh — Resource configuration tests
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "10 — Resources"

VM="${TEST_PREFIX}-res"
require_vm "$VM" --cpus 2 --memory 256 -e A=1 -e B=hello123 alpine:latest sleep 3600

assert_eq "inspect shows 2 vCPUs" "2" "$(vm_field "$VM" .vm_config.vcpu)"
assert_eq "The guest has 2 CPUs" "2" "$(exec_in "$VM" nproc 2>/dev/null | clean_output)"

mem_kb=$(exec_in "$VM" cat /proc/meminfo 2>/dev/null | awk '$1 == "MemTotal:" { print $2 }') || true
mem_mb=$((${mem_kb:-0} / 1024))
if [ "$mem_mb" -ge 180 ] && [ "$mem_mb" -le 256 ]; then
    pass "The guest has about 256MB of memory (${mem_mb}MB usable)"
else
    fail "The guest has about 256MB of memory" "MemTotal is ${mem_mb}MB"
fi

env_output=$(run_fg --rm -e A=1 -e B=hello123 --name "${TEST_PREFIX}-env" alpine:latest env 2>&1) || true
assert_line "First -e reaches the workload" "A=1" "$env_output"
assert_line "Second -e reaches the workload" "B=hello123" "$env_output"

test_end
