#!/bin/bash
# 29_disks.sh — Data disks outlive their VMs and are never shared
#
# Asserts: what a VM writes to a disk is there in the next one, after a stop and
# after a kill; a disk belongs to one running VM at most; :ro is enforced by the
# hypervisor; a disk that cannot be mounted stops the VM; only `chvm disk rm`
# deletes a disk, and only one that no VM has.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "29 — Data Disks"

DISK="t$$-data"
OTHER="t$$-other"
BAD="t$$-bad"

remove_disks() {
    cleanup_all
    "$CHVM" disk rm "$DISK" "$OTHER" "$BAD"
}
on_exit remove_disks

vmm_pid() {
    vm_field "$1" .vmm_pid
}

# disk_line NAME: its line of `chvm disk ls`.
disk_line() {
    "$CHVM" disk ls | awk -v n="$1" '$1 == n'
}

# --- Managing disks ---

assert_success "chvm disk create" "$CHVM" disk create "$DISK" --size 256M
assert_success "A second disk" "$CHVM" disk create "$OTHER" --size 64M
assert_failure "A name is used once" "$CHVM" disk create "$DISK" --size 256M
assert_failure "A name cannot leave the directory" "$CHVM" disk create ../x --size 64M
assert_failure "A name is at most 20 bytes" "$CHVM" disk create aaaaaaaaaaaaaaaaaaaaa --size 64M
assert_failure "A disk is not too small for a journal" "$CHVM" disk create "$BAD" --size 1M
assert_contains "disk ls shows size and no VM" "256.0MB" "$(disk_line "$DISK")"
assert_eq "The image is private" "600 700" \
    "$(stat -c %a "$CHVM_HOME/disks/$DISK.img") $(stat -c %a "$CHVM_HOME/disks")"

output=$("$CHVM" run --rm --network none --disk "t$$-none:/data" alpine:latest true 2>&1) && rc=0 || rc=$?
assert_eq "A missing disk is refused" 125 "$rc"
assert_contains "and the error says how to create it" "chvm disk create t$$-none" "$output"
assert_failure "A disk cannot replace /" "$CHVM" create --disk "$DISK:/" alpine:latest
assert_failure "Two disks cannot share a path" \
    "$CHVM" create --disk "$DISK:/a" --disk "$OTHER:/a/" alpine:latest

# --- Persistence, with either root filesystem ---

STORAGES=(block)
if find_virtiofsd >/dev/null; then
    STORAGES+=(virtiofs)
else
    skip "Disks with a virtiofs root" "virtiofsd is not installed"
fi

for storage in "${STORAGES[@]}"; do
    VM="${TEST_PREFIX}-disk-$storage"
    # Two disks, given in either order, so that device names differ.
    if start_vm "$VM" --storage "$storage" --disk "$OTHER:/mnt/other" --disk "$DISK:/var/lib/data" \
        alpine:latest sleep 3600; then
        assert_output "$storage: the disk is mounted at its path as ext4" " /var/lib/data ext4 rw" \
            exec_in "$VM" cat /proc/mounts
        assert_output "$storage: found by its serial number" "$DISK" \
            exec_in "$VM" sh -c 'd=$(awk "\$2 == \"/var/lib/data\" { print \$1 }" /proc/mounts); cat /sys/block/${d#/dev/}/serial'
        # No sync: the clean stop has to do that.
        assert_success "$storage: the guest writes to it" \
            exec_in "$VM" sh -c "echo from-$storage > /var/lib/data/$storage; echo o > /mnt/other/o"
        assert_contains "$storage: disk ls names the VM" "$VM (running)" "$(disk_line "$DISK")"
        assert_success "$storage: chvm stop" "$CHVM" stop "$VM"
        # Only a filesystem that was unmounted cleanly mounts read-only.
        assert_output "$storage: chvm stop leaves the disk clean" "from-$storage" \
            run_fg --rm --disk "$DISK:/data:ro" alpine:latest cat "/data/$storage"
        assert_success "$storage: chvm start" "$CHVM" start "$VM"
        assert_success "$storage: the VM runs again" wait_vm_running "$VM"
        assert_output "$storage: its data is there after stop and start" "from-$storage" \
            exec_in "$VM" cat "/var/lib/data/$storage"
        assert_success "$storage: chvm rm -f" "$CHVM" rm -f "$VM"
    fi
    assert_output "$storage: the next VM reads it" "from-$storage" \
        run_fg --rm --storage "$storage" --disk "$DISK:/elsewhere" alpine:latest cat "/elsewhere/$storage"
done

# --- One running VM at a time ---

HOLDER="${TEST_PREFIX}-holder"
SECOND="${TEST_PREFIX}-second"
require_vm "$HOLDER" --disk "$DISK:/data" alpine:latest sleep 3600
assert_success "Another VM may be created with the disk" \
    "$CHVM" create --network none --name "$SECOND" --disk "$DISK:/data" alpine:latest sleep 3600
output=$("$CHVM" start "$SECOND" 2>&1) && rc=0 || rc=$?
assert_eq "but not started while the disk is in use" 1 "$rc"
assert_contains "naming the VM that has it" "in use by VM $HOLDER" "$output"

output=$("$CHVM" disk rm "$DISK" 2>&1) && rc=0 || rc=$?
assert_eq "An attached disk is not removed" 1 "$rc"
assert_contains "The error names the running VM" "$HOLDER" "$output"
assert_contains "and the stopped one" "$SECOND" "$output"

assert_success "chvm stop the holder" "$CHVM" stop "$HOLDER"
assert_success "The other VM starts now" "$CHVM" start "$SECOND"
assert_success "and runs" wait_vm_running "$SECOND"
assert_failure "and now the first cannot" "$CHVM" start "$HOLDER"

# Killing the hypervisor frees the disk, and the journal is recovered.
assert_success "Write and sync" exec_in "$SECOND" sh -c 'echo before-kill > /data/killed; sync'
kill -KILL "$(vmm_pid "$SECOND")"
assert_success "The first VM gets the disk after a kill" retry 20 0.5 "$CHVM" start "$HOLDER"
assert_success "and runs" wait_vm_running "$HOLDER"
assert_output "Synced data survives the kill" "before-kill" exec_in "$HOLDER" cat /data/killed
assert_success "Remove both" "$CHVM" rm -f "$HOLDER" "$SECOND"

# Two starts at once: exactly one may win.
for vm in "$HOLDER" "$SECOND"; do
    "$CHVM" create --network none --name "$vm" --disk "$DISK:/data" alpine:latest sleep 3600 >/dev/null
done
rc_a=0 rc_b=0
"$CHVM" start "$HOLDER" >"$CHVM_HOME/start-a" 2>&1 &
a=$!
"$CHVM" start "$SECOND" >"$CHVM_HOME/start-b" 2>&1 &
b=$!
wait "$a" || rc_a=$?
wait "$b" || rc_b=$?
assert_eq "Of two concurrent starts, one fails" 1 "$((rc_a + rc_b))"
assert_contains "because the disk is in use" "is in use by VM" \
    "$(cat "$CHVM_HOME/start-a" "$CHVM_HOME/start-b")"
"$CHVM" rm -f "$HOLDER" "$SECOND" >/dev/null

# --- Read-only ---

# A killed VM leaves a journal to replay, which needs a writable disk.
require_vm "$HOLDER" --disk "$DISK:/data" alpine:latest sleep 3600
assert_success "Write before a kill" exec_in "$HOLDER" sh -c 'echo more > /data/more; sync'
"$CHVM" rm -f "$HOLDER" >/dev/null
output=$(run_fg --rm --disk "$DISK:/data:ro" alpine:latest true 2>&1) && rc=0 || rc=$?
assert_eq "A :ro disk that needs recovery fails the run" 125 "$rc"
assert_contains "and the error says what to do" "attach it once without :ro" "$output"
assert_output "Attached without :ro it recovers" "more" \
    run_fg --rm --disk "$DISK:/data" alpine:latest cat /data/more

VM="${TEST_PREFIX}-ro"
if start_vm "$VM" --disk "$DISK:/data:ro" alpine:latest sleep 3600; then
    assert_output "A :ro disk is readable" "before-kill" exec_in "$VM" cat /data/killed
    assert_output "The device itself is read-only" "1" \
        exec_in "$VM" sh -c 'cat /sys/block/$(awk "\$2 == \"/data\" { print substr(\$1, 6) }" /proc/mounts)/ro'
    # The guest is root in its own kernel, so only the host can enforce this.
    exec_in "$VM" sh -c 'mount -o remount,rw /data; echo changed > /data/killed; sync' >/dev/null 2>&1 || true
    "$CHVM" rm -f "$VM" >/dev/null
    assert_output "Remounting does not let the guest change it" "before-kill" \
        run_fg --rm --disk "$DISK:/data" alpine:latest cat /data/killed
fi

# --- Volumes and symlinks ---

if find_virtiofsd >/dev/null; then
    make_volume VOLUME
    echo from-host > "$VOLUME/file"
    assert_output "A volume inside a disk is not hidden by it" "from-host" \
        run_fg --rm -v "$VOLUME:/data/volume" --disk "$DISK:/data" alpine:latest cat /data/volume/file
fi

# A disk with symlinks leading to where no disk may be.
assert_success "Put symlinks on a disk" \
    run_fg --rm --disk "$DISK:/data" alpine:latest sh -c 'ln -s /proc /data/proc; ln -s / /data/top'
for link in proc top; do
    output=$(run_fg --rm --disk "$DISK:/data" --disk "$OTHER:/data/$link" alpine:latest true 2>&1) &&
        rc=0 || rc=$?
    assert_eq "A symlink to /$link does not redirect a disk" 125 "$rc"
    assert_contains "and the error says why" "data disk $OTHER" "$output"
done

# --- A disk that cannot be mounted ---

assert_success "Create a disk to damage" "$CHVM" disk create "$BAD" --size 32M
dd if=/dev/zero of="$CHVM_HOME/disks/$BAD.img" bs=4096 count=16 conv=notrunc status=none
output=$(run_fg --rm --disk "$BAD:/data" alpine:latest sh -c 'echo workload-ran' 2>&1) && rc=0 || rc=$?
assert_eq "A damaged disk fails the run" 125 "$rc"
assert_contains "saying so" "Failed to mount data disk $BAD" "$output"
if [[ "$output" == *workload-ran* ]]; then
    fail "The workload does not run without its disk" "$output"
else
    pass "The workload does not run without its disk"
fi

# --- Nothing but disk rm deletes a disk ---

VM="${TEST_PREFIX}-gone"
assert_success "A VM that has ended" \
    run_fg --name "$VM" --disk "$DISK:/data" --disk "$OTHER:/other" alpine:latest true
assert_success "chvm prune" "$CHVM" prune --yes
assert_success "chvm doctor --gc" "$CHVM" doctor --gc
assert_eq "The disks are still there" "$DISK $OTHER" \
    "$("$CHVM" disk ls | awk -v a="$DISK" -v b="$OTHER" '$1 == a || $1 == b { print $1 }' | paste -sd' ')"
assert_success "chvm disk rm, several at once" "$CHVM" disk rm "$DISK" "$OTHER" "$BAD"
assert_eq "They are gone" "" "$(ls "$CHVM_HOME/disks/"*.img 2>/dev/null || true)"

test_end
