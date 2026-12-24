#!/bin/bash
# 04_vm_lifecycle.sh — Core VM lifecycle tests
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "04 — VM Lifecycle"

# --- run, stop, rm ---

output=$(run_fg --rm --name "${TEST_PREFIX}-fg" alpine:latest echo hello-from-guest 2>&1) || true
assert_line "Foreground run prints the command's output" "hello-from-guest" "$output"
assert_failure "run --rm removes the VM" vm_exists "${TEST_PREFIX}-fg"

VM="${TEST_PREFIX}-bg"
if start_vm "$VM" alpine:latest sleep 3600; then
    pass "Detached VM is running"
    assert_success "chvm stop succeeds" "$CHVM" stop "$VM"
    assert_eq "A stopped VM is recorded as stopped" "stopped" "$(vm_status "$VM")"
    assert_failure "Stopping a stopped VM fails" "$CHVM" stop "$VM"

    assert_success "chvm start after stop succeeds" "$CHVM" start "$VM"
    assert_success "The restarted VM is running" wait_vm_running "$VM"
    assert_success "The restarted VM executes commands" exec_in "$VM" true
    assert_failure "chvm rm refuses a running VM" "$CHVM" rm "$VM"
    assert_success "chvm stop succeeds again" "$CHVM" stop "$VM"

    assert_success "chvm rm succeeds" "$CHVM" rm "$VM"
    assert_failure "chvm rm removes the VM" vm_exists "$VM"
fi

# --- stdout is for scripts ---

VM="${TEST_PREFIX}-out"
id=$("$CHVM" run -d --network tap --name "$VM" alpine:latest sleep 3600 2>/dev/null) || true
assert_eq "run -d prints only the ID on stdout" "$(vm_field "$VM" .id)" "$id"
cleanup_vm "$VM"
id=$("$CHVM" create --network tap --name "$VM" alpine:latest sleep 3600 2>/dev/null) || true
assert_eq "create prints only the ID on stdout" "$(vm_field "$VM" .id)" "$id"
assert_eq "start prints only the given name on stdout" "$VM" "$("$CHVM" start "$VM" 2>/dev/null)"
cleanup_vm "$VM"

# --- create, start, rm -f ---

VM="${TEST_PREFIX}-cs"
assert_success "chvm create succeeds" \
    "$CHVM" create --network tap --name "$VM" alpine:latest sleep 3600
assert_eq "A created VM is recorded as created" "created" "$(vm_status "$VM")"
assert_failure "A second VM with the same name is refused" \
    "$CHVM" create --network tap --name "$VM" alpine:latest sleep 3600
assert_success "chvm start succeeds" "$CHVM" start "$VM"
assert_success "The started VM is running" wait_vm_running "$VM"
assert_success "chvm rm -f succeeds on a running VM" "$CHVM" rm -f "$VM"
assert_failure "chvm rm -f removes the VM" vm_exists "$VM"

assert_failure "Removing a nonexistent VM fails" "$CHVM" rm "${TEST_PREFIX}-nonexistent"

# --- several VMs at once ---

A="${TEST_PREFIX}-many1" B="${TEST_PREFIX}-many2" NONE="${TEST_PREFIX}-nonexistent"
for vm in "$A" "$B"; do
    assert_success "Create $vm" "$CHVM" create --network none --name "$vm" alpine:latest sleep 3600
done
assert_eq "start prints the VMs it has started" "$A $B" \
    "$("$CHVM" start "$A" "$B" 2>/dev/null | tr '\n' ' ' | sed 's/ $//')"
rc=0
errors=$("$CHVM" stop -t 5 "$A" "$NONE" "$B" 2>&1 >/dev/null) || rc=$?
assert_eq "stop fails if it fails for one of the VMs" 1 "$rc"
assert_contains "It names that VM" "Error: $NONE:" "$errors"
assert_eq "It stops the VM before it" "stopped" "$(vm_status "$A")"
assert_eq "It stops the VM after it" "stopped" "$(vm_status "$B")"
assert_failure "rm fails if it fails for one of the VMs" "$CHVM" rm "$NONE" "$A" "$B"
assert_failure "It removes the others" vm_exists "$B"

# --- prune ---

for vm in prune1 prune2 keep; do
    start_vm "${TEST_PREFIX}-$vm" alpine:latest sleep 3600 || true
done
assert_success "Stop the first VM to prune" "$CHVM" stop "${TEST_PREFIX}-prune1"
assert_success "Stop the second VM to prune" "$CHVM" stop "${TEST_PREFIX}-prune2"
assert_success "chvm prune --yes succeeds" "$CHVM" prune --yes
assert_failure "prune removes the first stopped VM" vm_exists "${TEST_PREFIX}-prune1"
assert_failure "prune removes the second stopped VM" vm_exists "${TEST_PREFIX}-prune2"
assert_eq "prune leaves the running VM alone" "running" "$(vm_status "${TEST_PREFIX}-keep")"

test_end
