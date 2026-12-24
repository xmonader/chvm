#!/bin/bash
# 03_image_management.sh — OCI pull & cache tests
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "03 — Image Management"

assert_success "chvm pull busybox:latest succeeds" "$CHVM" pull busybox:latest
assert_success "chvm pull alpine:latest succeeds" "$CHVM" pull alpine:latest

images_output=$("$CHVM" images 2>&1) || true
assert_contains "chvm images lists busybox" "busybox" "$images_output"
assert_contains "chvm images lists alpine" "alpine" "$images_output"

start=$SECONDS
assert_success "Re-pull alpine:latest succeeds" "$CHVM" pull alpine:latest
elapsed=$((SECONDS - start))
if [ "$elapsed" -le 10 ]; then
    pass "Re-pull uses the cache (${elapsed}s)"
else
    fail "Re-pull uses the cache" "Took ${elapsed}s, expected at most 10s"
fi

assert_failure "Pulling a nonexistent image fails" "$CHVM" pull invalid/does-not-exist:fake

test_end
