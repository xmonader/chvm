#!/bin/bash
# 01_build.sh — The binaries under test are usable
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "01 — Build Verification"

INIT="$(dirname "$CHVM")/chvm-init"
VERSION=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)

for binary in "$CHVM" "$INIT"; do
    if [ -x "$binary" ]; then
        pass "$binary exists and is executable"
    else
        fail "$binary exists and is executable"
    fi
done

# chvm-init runs in guests that have no libc of ours.
assert_failure "chvm-init has no dynamic loader" \
    grep -q "ld-linux-x86-64\|ld-musl-x86_64" "$INIT"

assert_output "chvm --help mentions Cloud Hypervisor" "Cloud Hypervisor" "$CHVM" --help
assert_output "chvm version shows the workspace version $VERSION" "$VERSION" "$CHVM" version

test_end
