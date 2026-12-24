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

# The file alone, then -e over it, however they are ordered.
env_file=$(mktemp "$CHVM_HOME/env.XXXXXX")
on_exit rm -f "$env_file"
printf '# comment\n\nFILE_ONLY="a b" # literal\nBOTH=file\nBARE\n' > "$env_file"
output=$(BARE=from-chvm "$CHVM" exec -e BOTH=option --env-file "$env_file" "$VM" -- env)
assert_line "exec --env-file takes values literally" 'FILE_ONLY="a b" # literal' "$output"
assert_line "-e wins over the env file" "BOTH=option" "$output"
assert_line "A bare name in the file comes from chvm's environment" "BARE=from-chvm" "$output"

output=$(BARE=from-chvm run_fg --rm --env-file "$env_file" -e BOTH=option alpine:latest env)
assert_line "run --env-file takes values literally" 'FILE_ONLY="a b" # literal' "$output"
assert_line "-e wins over the env file of run" "BOTH=option" "$output"

printf 'OK=1\nexport KEY=hunter2\n' > "$env_file"
rc=0
output=$(run_fg --rm --env-file "$env_file" alpine:latest env 2>&1) || rc=$?
assert_eq "run with a bad env file exits 125" 125 "$rc"
assert_contains "The error names the file and the line" "$env_file:2:" "$output"
if [[ "$output" == *hunter2* ]]; then
    fail "The error does not show the value" "$output"
else
    pass "The error does not show the value"
fi

test_end
