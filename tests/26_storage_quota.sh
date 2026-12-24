#!/bin/bash
# 26_storage_quota.sh — --storage-quota keeps its data
#
# Asserts: with the virtiofs backend and --storage-quota, what the guest wrote to
# its root filesystem is still there after stop/start.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "26 — Storage Quota"
require_virtiofsd "Storage quota tests"

if ! command -v mkfs.ext4 >/dev/null; then
    skip "Storage quota tests" "mkfs.ext4 is not installed"
    test_end
fi

VM="${TEST_PREFIX}-quota"
if ! output=$("$CHVM" create --network tap --name "$VM" --storage virtiofs --storage-quota 1G \
        alpine:latest sleep 3600 2>&1); then
    if [[ "$output" == *"unavailable for the selected kernel"* ]]; then
        skip "Storage quota tests" "The guest kernel cannot boot from virtiofs"
    else
        fail "Create a VM with a storage quota" "$output"
    fi
    test_end
fi
if ! output=$("$CHVM" start "$VM" 2>&1); then
    if [[ "$output" == *"unavailable for the selected kernel"* ]]; then
        skip "Storage quota tests" "The guest kernel cannot boot from virtiofs"
    else
        fail "Start a VM with a storage quota" "$output"
    fi
    test_end
fi
assert_success "The VM is running" wait_vm_running "$VM"
assert_success "The guest writes to its root filesystem" \
    exec_in "$VM" sh -c 'echo keep-me > /root/data'

for i in 1 2; do
    assert_success "Stop $i succeeds" "$CHVM" stop "$VM"
    assert_success "Start $i succeeds" "$CHVM" start "$VM"
    assert_output "The data survives restart $i" "keep-me" exec_in "$VM" cat /root/data
done

test_end
