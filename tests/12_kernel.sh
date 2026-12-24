#!/bin/bash
# 12_kernel.sh — Kernel management tests
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "12 — Kernel Management"

DEFAULT_KERNEL=$(readlink "$CHVM_HOME/kernels/vmlinux")
# Later suites boot the default kernel.
on_exit "$CHVM" kernel set-default "$DEFAULT_KERNEL"

assert_output "chvm kernel list shows the default kernel" "$DEFAULT_KERNEL" "$CHVM" kernel list
assert_success "chvm kernel check succeeds on the default kernel" "$CHVM" kernel check

RELEASE=$(uname -r)
if [ -e "/boot/vmlinuz-$RELEASE" ] || [ -e "/lib/modules/$RELEASE/vmlinuz" ]; then
    assert_success "chvm kernel extract-host succeeds" "$CHVM" kernel extract-host
    assert_success "chvm kernel set-default succeeds" "$CHVM" kernel set-default vmlinux-host
    assert_eq "set-default changes the default kernel" "vmlinux-host" \
        "$(readlink "$CHVM_HOME/kernels/vmlinux")"
else
    skip "chvm kernel extract-host" "This host has no kernel image for $RELEASE"
fi

assert_failure "set-default refuses a nonexistent kernel" \
    "$CHVM" kernel set-default vmlinux-nonexistent

test_end
