#!/bin/bash
# 23_disk_size.sh — --disk-size sets the size of the root filesystem
#
# Asserts: with the block backend, --disk-size 2G gives the guest a root
# filesystem of about 2 GiB that can hold more than the default would leave.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "23 — Disk Size"

if ! command -v mkfs.ext4 >/dev/null; then
    skip "Disk size tests" "mkfs.ext4 is not installed"
    test_end
fi

VM="${TEST_PREFIX}-disk"
require_vm "$VM" --storage block --disk-size 2G alpine:latest sleep 3600

# ext4 keeps some of the device for itself.
size_kb=$(exec_in "$VM" df -Pk / 2>/dev/null | awk '$NF == "/" { print $2 }') || true
size_mb=$((${size_kb:-0} / 1024))
if [ "$size_mb" -ge 1800 ] && [ "$size_mb" -le 2048 ]; then
    pass "The root filesystem is about 2 GiB (${size_mb}MB)"
else
    fail "The root filesystem is about 2 GiB" "It has ${size_mb}MB"
fi

assert_success "The guest can fill 1.5 GiB of it" \
    exec_in "$VM" dd if=/dev/zero of=/fill bs=1M count=1536

test_end
