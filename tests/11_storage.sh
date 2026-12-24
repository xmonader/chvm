#!/bin/bash
# 11_storage.sh — Reading host directories through volumes
#
# 21_volumes.sh covers writing.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "11 — Storage"
require_virtiofsd "Volume tests"

make_volume VOLUME
echo "chvm_volume_test_content" > "$VOLUME/testfile.txt"
mkdir "$VOLUME/subdir"
echo "nested_content" > "$VOLUME/subdir/nested.txt"

VM="${TEST_PREFIX}-vol"
require_vm "$VM" -v "$VOLUME:/mnt/data" alpine:latest sleep 3600

assert_output "Volume lists the host's files" "testfile.txt" exec_in "$VM" ls /mnt/data
assert_output "Volume file has the host's content" "chvm_volume_test_content" \
    exec_in "$VM" cat /mnt/data/testfile.txt
assert_output "Nested volume directory is readable" "nested_content" \
    exec_in "$VM" cat /mnt/data/subdir/nested.txt
assert_failure "A nonexistent volume source is refused" \
    run_fg --rm --name "${TEST_PREFIX}-novol" -v "$VOLUME/nonexistent:/mnt/data" alpine:latest true

test_end
