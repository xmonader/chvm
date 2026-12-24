#!/bin/bash
# 14_rootfs.sh — Rootfs and storage backend tests
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "14 — Rootfs"

assert_success "Pull the image that provides the rootfs" "$CHVM" pull alpine:latest

ROOTFS=""
for dir in "$CHVM_HOME"/images/*/rootfs; do
    if [ -e "$dir/etc/alpine-release" ]; then
        ROOTFS="$dir"
        break
    fi
done

if [ -z "$ROOTFS" ]; then
    fail "The pulled image has an extracted rootfs" "None under $CHVM_HOME/images"
else
    output=$(run_fg --rm --rootfs "$ROOTFS" --name "${TEST_PREFIX}-rootfs1" alpine:latest echo rootfs_test_ok 2>&1) || true
    assert_line "Local rootfs runs a command" "rootfs_test_ok" "$output"
    output=$(run_fg --rm --rootfs "$ROOTFS" --name "${TEST_PREFIX}-rootfs2" alpine:latest cat /etc/alpine-release 2>&1) || true
    assert_line "Local rootfs is what the guest sees" "$(cat "$ROOTFS/etc/alpine-release")" "$output"
fi

if ! find_virtiofsd >/dev/null; then
    skip "VirtioFS storage backend" "virtiofsd is not installed"
else
    output=$(run_fg --rm --storage virtiofs --name "${TEST_PREFIX}-rootfs3" alpine:latest echo virtiofs_ok 2>&1) || true
    if [[ "$output" == *"unavailable for the selected kernel"* ]]; then
        skip "VirtioFS storage backend" "The guest kernel cannot boot from virtiofs"
    else
        assert_line "VirtioFS storage backend runs a command" "virtiofs_ok" "$output"
    fi
fi

if ! command -v mkfs.ext4 >/dev/null; then
    skip "Block storage backend" "mkfs.ext4 is not installed"
else
    output=$(run_fg --rm --storage block --name "${TEST_PREFIX}-rootfs4" alpine:latest echo block_ok 2>&1) || true
    assert_line "Block storage backend runs a command" "block_ok" "$output"
fi

test_end
