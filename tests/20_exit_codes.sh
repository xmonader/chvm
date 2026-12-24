#!/bin/bash
# 20_exit_codes.sh — `chvm run` behaves like the command it runs
#
# Asserts: a foreground run exits with the workload's exit code; a workload that
# exits by itself leaves the VM recorded as stopped, not failed; options after
# the image belong to the guest command.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "20 — Exit Codes and Guest Arguments"

assert_exit "run exits 0 when the workload does" 0 \
    run_fg --rm --name "${TEST_PREFIX}-exit0" alpine:latest true
assert_exit "run passes on exit code 7" 7 \
    run_fg --rm --name "${TEST_PREFIX}-exit7" alpine:latest sh -c 'exit 7'
assert_failure "run --rm removes the VM after a failing workload too" vm_exists "${TEST_PREFIX}-exit7"

VM="${TEST_PREFIX}-ends"
assert_exit "run without --rm exits 0 when the workload does" 0 \
    run_fg --name "$VM" alpine:latest true
assert_eq "A VM whose workload ended is recorded as stopped" "stopped" "$(vm_status "$VM")"

rc=0
output=$(run_fg --rm --name "${TEST_PREFIX}-flags" alpine:latest ls -la / 2>&1) || rc=$?
assert_eq "A guest command with options exits 0" "0" "$rc"
if clean_output <<< "$output" | awk '/^drwx/ && $NF == "etc" { found = 1 } END { exit !found }'; then
    pass "Options reach the guest command (ls -la prints a long listing)"
else
    fail "Options reach the guest command (ls -la prints a long listing)" "$output"
fi
assert_exit "So do options that chvm has too, right after the image" 127 \
    run_fg --rm --name "${TEST_PREFIX}-own" alpine:latest --name x

# Known without a boot.
assert_exit "run -d of a command that does not exist exits with 127" 127 \
    "$CHVM" run -d --network none --name "${TEST_PREFIX}-none" alpine:latest nosuchcommand
assert_failure "It leaves no VM" vm_exists "${TEST_PREFIX}-none"

test_end
