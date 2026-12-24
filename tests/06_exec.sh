#!/bin/bash
# 06_exec.sh — Command execution via vsock tests
#
# No sleep after starting the VM: exec itself waits for the guest agent.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "06 — Exec"

VM="${TEST_PREFIX}-exec"
require_vm "$VM" alpine:latest sleep 3600

assert_output "exec right after start returns the output" "hello" exec_in "$VM" echo hello

ls_output=$(exec_in "$VM" ls / 2>&1) || true
for dir in bin etc usr; do
    assert_line "exec ls / shows $dir" "$dir" "$ls_output"
done

assert_output "exec -e sets an environment variable" "FOO=bar" \
    "$CHVM" exec -e FOO=bar "$VM" -- env
assert_eq "exec -w sets the working directory" "/tmp" \
    "$("$CHVM" exec -w /tmp "$VM" -- pwd 2>/dev/null | clean_output)"
# There is no command -w in the guest.
assert_exit "Options after the VM name belong to the command" 127 "$CHVM" exec "$VM" -w /tmp pwd
assert_exit "exec returns the exit code of the command" 7 exec_in "$VM" sh -c 'exit 7'
assert_exit "exec false exits with 1" 1 exec_in "$VM" false

test_end
