#!/bin/bash
# 27_group_access.sh — What the chvm group and other users can see
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "27 — Group Access"

VM="${TEST_PREFIX}-group"
SECRET="s3cret-$$"
PORT=$(free_port 18027)
require_vm "$VM" -p "$PORT:80" -e "TOKEN=$SECRET" alpine:latest \
    sh -c 'echo log-marker; sleep 3600' "$SECRET"
id=$(vm_field "$VM" .id)
# The VM counts as running before its command does.
has_marker() { "$CHVM" logs "$VM" 2>/dev/null | grep -q log-marker; }
assert_success "The command has written its output" retry 30 1 has_marker
vm_dir="$CHVM_HOME/vms/$id"
summary="$CHVM_HOME/public/vms/$id.json"

mode() { stat -c %a "$1"; }

for dir in images base-images vms kernels "vms/$id"; do
    assert_eq "$dir is closed to others" 700 "$(mode "$CHVM_HOME/$dir")"
done
# Every user of the host can read the command lines of its processes.
processes=$(ps -ww -eo args= | grep -F -- "$CHVM_HOME/" || true)
assert_contains "cloud-hypervisor is in the process list" "--api-socket $vm_dir/api.sock" "$processes"
assert_failure "No process shows the command or the environment" \
    grep -qE -- "--cmdline|chvm\.(env|cmd)=|$SECRET" <<< "$processes"

assert_eq "The state is only for root" 600 "$(mode "$vm_dir/state.json")"
for socket in api.sock vsock.sock; do
    if [ -S "$vm_dir/$socket" ]; then
        assert_eq "$socket is only for root" 700 "$(mode "$vm_dir/$socket")"
    fi
done
assert_success "The state has the secret" grep -q "$SECRET" "$vm_dir/state.json"
assert_failure "The summary does not" grep -q "$SECRET" "$summary"
assert_failure "Neither does the log" grep -q "$SECRET" "$CHVM_HOME/public/logs/$id.log"
assert_success "The summary says that the VM runs" jq -e '.status == "running"' "$summary"

# Creating the group is up to the owner of the host.
if ! getent group chvm >/dev/null; then
    skip "Commands of a group member" "There is no chvm group (sudo chvm setup creates it)"
    test_end
fi
if ! command -v setpriv >/dev/null; then
    skip "Commands of a group member" "setpriv not installed"
    test_end
fi

assert_success "chvm setup opens the data directory to the group" "$CHVM" setup
assert_eq "It belongs to root and the group" "root:chvm 750" "$(stat -c '%U:%G %a' "$CHVM_HOME")"
assert_eq "The state is still only for root" "root 600" "$(stat -c '%U %a' "$vm_dir/state.json")"

# The binary under test may be in a home directory that nobody can enter.
bindir=$(mktemp -d /var/tmp/chvm-test-bin.XXXXXX)
on_exit rm -rf "$bindir"
chmod 755 "$bindir"
install -m 755 "$CHVM" "$bindir/chvm"

as_member() { setpriv --reuid=65534 --regid=65534 --groups="$(getent group chvm | cut -d: -f3)" "$@"; }
as_stranger() { setpriv --reuid=65534 --regid=65534 --clear-groups "$@"; }

assert_output "A member can list VMs" "$VM" as_member "$bindir/chvm" list
assert_output "A member can list IDs" "$id" as_member "$bindir/chvm" list -q
assert_output "A member sees published ports" "$PORT->80/tcp" as_member "$bindir/chvm" list
assert_output "A member can list images" "alpine" as_member "$bindir/chvm" images
assert_output "A member can see events" "running" as_member "$bindir/chvm" events "$VM"
assert_output "A member can read logs" "log-marker" as_member "$bindir/chvm" logs "$VM"
assert_output "A member can read the boot log" "[init]" as_member "$bindir/chvm" logs --boot "$VM"
assert_output "A member can inspect a VM" "$id" as_member "$bindir/chvm" inspect "$VM"
assert_failure "A member cannot read the state" as_member cat "$vm_dir/state.json"
assert_failure "A member cannot write a summary" as_member test -w "$summary"
assert_failure "A member cannot see stats" as_member "$bindir/chvm" stats "$VM"
assert_failure "A member cannot stop a VM" as_member "$bindir/chvm" stop "$VM"
assert_failure "Others cannot list VMs" as_stranger "$bindir/chvm" list
denied=$(as_stranger "$bindir/chvm" list 2>&1) || true
assert_success "They are told about the group" grep -q "usermod -aG chvm" <<< "$denied"

assert_success "chvm stop succeeds" "$CHVM" stop "$VM"
assert_output "A member sees that the VM has stopped" "stopped" as_member "$bindir/chvm" list --all
assert_success "chvm rm succeeds" "$CHVM" rm "$VM"
assert_failure "The summary is gone" test -e "$summary"
assert_failure "The log is gone" test -e "$CHVM_HOME/public/logs/$id.log"

test_end
