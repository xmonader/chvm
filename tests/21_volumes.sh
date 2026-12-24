#!/bin/bash
# 21_volumes.sh — Volumes are the host directory itself
#
# Asserts: guest writes to a -v volume land in the host directory; :ro holds
# even against a guest that remounts; volumes come back after stop/start.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "21 — Volumes"
require_virtiofsd "Volume tests"

VM="${TEST_PREFIX}-volrw"
make_volume VOLUME
if start_vm "$VM" -v "$VOLUME:/data" alpine:latest sleep 3600; then
    assert_success "The guest writes to the volume" exec_in "$VM" sh -c 'echo from-guest > /data/out'
    assert_eq "The write is in the host directory" "from-guest" "$(cat "$VOLUME/out" 2>/dev/null)"

    assert_success "chvm stop succeeds" "$CHVM" stop "$VM"
    assert_eq "The file is still on the host after stop" "from-guest" "$(cat "$VOLUME/out" 2>/dev/null)"
    echo from-host > "$VOLUME/in"

    assert_success "chvm start succeeds" "$CHVM" start "$VM"
    assert_success "The VM runs again" wait_vm_running "$VM"
    assert_output "The restarted VM reads what the host wrote" "from-host" exec_in "$VM" cat /data/in
    assert_success "The restarted VM writes to the volume" exec_in "$VM" sh -c 'echo again > /data/out2'
    assert_eq "That write is in the host directory too" "again" "$(cat "$VOLUME/out2" 2>/dev/null)"
fi

virtiofsd_help=$("$(find_virtiofsd)" --help 2>&1) || true
if [[ "$virtiofsd_help" != *--readonly* ]]; then
    skip "Read-only volumes" "The installed virtiofsd has no --readonly option"
    test_end
fi

VM="${TEST_PREFIX}-volro"
make_volume RO_VOLUME
echo original > "$RO_VOLUME/file"
if start_vm "$VM" -v "$RO_VOLUME:/data:ro" alpine:latest sleep 3600; then
    assert_output "The guest reads a :ro volume" "original" exec_in "$VM" cat /data/file
    assert_failure "The guest cannot write to a :ro volume" \
        exec_in "$VM" sh -c 'echo changed > /data/file'
    # The guest is root in its own kernel, so only the host can enforce this.
    exec_in "$VM" sh -c 'mount -o remount,rw /data; echo changed > /data/file; echo new > /data/new' \
        >/dev/null 2>&1 || true
    assert_eq "Remounting does not let the guest change files" "original" "$(cat "$RO_VOLUME/file")"
    assert_failure "Remounting does not let the guest create files" test -e "$RO_VOLUME/new"
fi

test_end
