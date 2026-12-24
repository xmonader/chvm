#!/bin/bash
# soak.sh — Keep VMs coming and going, then look for what was left behind
#
# Usage: bash tests/soak.sh [SECONDS]      default: 600
#
# Six workers each run, exec, stop, start and remove a VM of 256 MB at random.
# Fails if an operation fails, or if processes, TAP devices, firewall rules,
# mounts, loop devices, files or sockets are left once every VM is removed.
#
# Like run_tests.sh it builds as you, elevates itself, and uses a CHVM_HOME of
# its own. CHVM, CHVM_TEST_KERNEL, CHVM_TEST_VIRTIOFSD and CHVM_TEST_TMPDIR mean
# the same. It shares the network, so it wants no other VMs to be running.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SECONDS_TO_RUN="${1:-600}"
WORKERS=6
MUSL_TARGET=x86_64-unknown-linux-musl

die() {
    echo "$*" >&2
    exit 1
}

[[ "$SECONDS_TO_RUN" =~ ^[0-9]+$ ]] || die "Usage: bash tests/soak.sh [SECONDS]"

if [ -z "${CHVM:-}" ]; then
    [ "$(id -u)" -ne 0 ] || die "Run this as your own user, or set CHVM to a binary."
    cd "$SCRIPT_DIR/.."
    cargo build --workspace --release --locked --target "$MUSL_TARGET"
    CHVM="${CARGO_TARGET_DIR:-target}/$MUSL_TARGET/release/chvm"
    chmod go-w "$CHVM" "$(dirname "$CHVM")/chvm-init"
fi
CHVM="$(realpath -e -- "$CHVM")"

if [ "$(id -u)" -ne 0 ]; then
    elevate=sudo
    ! command -v doas >/dev/null || elevate=doas
    exec "$elevate" env \
        CHVM="$CHVM" \
        CHVM_TEST_KERNEL="${CHVM_TEST_KERNEL:-}" \
        CHVM_TEST_TMPDIR="${CHVM_TEST_TMPDIR:-}" \
        CHVM_TEST_VIRTIOFSD="${CHVM_TEST_VIRTIOFSD:-}" \
        bash "$SCRIPT_DIR/soak.sh" "$SECONDS_TO_RUN"
fi

for tool in cloud-hypervisor ip iptables jq losetup ss; do
    command -v "$tool" >/dev/null || die "Required tool not found: $tool"
done
[ -z "$(ip -o link show master chvm0 2>/dev/null)" ] ||
    die "Other chvm VMs are running. Stop them first."

CHVM_HOME="$(mktemp -d "${CHVM_TEST_TMPDIR:-/var/tmp}/chvm-soak.XXXXXX")"
export CHVM CHVM_HOME
WORK="$(mktemp -d "${CHVM_TEST_TMPDIR:-/var/tmp}/chvm-soak-log.XXXXXX")"
VOLUME="$WORK/volume"
mkdir "$VOLUME"

# --- What a VM can leave behind ---

# PIDs of processes that run in the CHVM_HOME or name it. chvm is run from
# there, so that whatever it starts is found, whatever its arguments.
home_processes() {
    {
        find /proc -mindepth 2 -maxdepth 2 -name cwd -lname "$CHVM_HOME*" 2>/dev/null |
            cut -d/ -f3
        pgrep -f -- "$CHVM_HOME/" || true
    } | sort -u
}

home_mounts() {
    awk -v p="$CHVM_HOME/" 'index($5, p) == 1 { print $5 }' /proc/self/mountinfo
}

# Rules of single VMs. Those of the bridge stay by design.
vm_rules() {
    {
        iptables -w 30 -t filter -S
        iptables -w 30 -t nat -S
        ! command -v ebtables >/dev/null || ebtables -t nat -L PREROUTING
    } | grep -E 'chvm:[0-9a-f]{12}|tap-[0-9a-f]{8}' | sort || true
}

home_files() {
    (cd "$CHVM_HOME" && find . | sort)
}

# Print each leftover on a line of its own.
leftovers() {
    local pid id
    for pid in $(home_processes); do
        echo "process $pid: $({ tr '\0' ' ' <"/proc/$pid/cmdline"; } 2>/dev/null)"
    done
    sort -u "$WORK/ids" | while read -r id; do
        ! ip link show "tap-${id:0:8}" >/dev/null 2>&1 || echo "TAP tap-${id:0:8}"
    done
    ip -o link show master chvm0 2>/dev/null | awk -F': ' '{ print "bridge port " $2 }'
    comm -13 "$WORK/rules" <(vm_rules) | sed 's/^/rule /'
    home_mounts | sed 's/^/mount /'
    losetup -ln -O NAME,BACK-FILE | { grep -F "$CHVM_HOME/" || true; } | sed 's/^/loop device /'
    comm -13 "$WORK/files" <(home_files) | sed 's/^/file /'
    ss -xaH | { grep -F "$CHVM_HOME/" || true; } | sed 's/^/socket /'
}

remove_all() {
    local state
    for state in "$CHVM_HOME"/vms/*/state.json; do
        [ -e "$state" ] || continue
        timeout 120 "$CHVM" rm -f "$(jq -r .id "$state")" >/dev/null || true
    done
}

# rm leaves flushing what it discarded to a process of its own.
settle() {
    local i
    for ((i = 0; i < 120; i++)); do
        [ -n "$(home_processes)" ] || return 0
        sleep 1
    done
}

cleanup() {
    local rc=$? pids mount
    trap - EXIT
    set +e
    kill "${SAMPLER:-}" "${WORKER_PIDS[@]}" 2>/dev/null
    wait
    remove_all
    pids=$(home_processes)
    # shellcheck disable=SC2086 # one word per PID
    [ -z "$pids" ] || kill -KILL $pids
    home_mounts | sort -r | while read -r mount; do umount "$mount"; done
    if [ -z "$(home_mounts)" ]; then
        rm -rf --one-file-system "$CHVM_HOME"
    else
        echo "Still mounted, not deleting $CHVM_HOME" >&2
    fi
    rm -rf --one-file-system "$WORK"
    exit "$rc"
}
WORKER_PIDS=()
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# --- Operations ---

# op LABEL CHVM_ARGS...: run chvm, recording how long it took and if it failed.
op() {
    local label=$1 start end rc=0 output
    shift
    start=$(date +%s%N)
    output=$(cd "$CHVM_HOME" && timeout 150 "$CHVM" "$@" 2>&1 </dev/null) || rc=$?
    end=$(date +%s%N)
    echo "$label $(((end - start) / 1000000))" >>"$WORK/times"
    if [ "$rc" -ne 0 ]; then
        echo "FAILED ($rc) chvm $*: $output" | tee -a "$WORK/failures"
        return 1
    fi
}

# create_vm NAME SLOT: run one of the variants in the background.
create_vm() {
    local name=$1 slot=$2 variant=${3:-$((RANDOM % 6))}
    local args=(run -d --memory 256 --name "$name")
    local command=(sleep 3600)
    case $variant in
    0) ;;
    1) command=(sh -c 'trap "" TERM INT; while :; do sleep 1; done') ;;
    2) args+=(-v "$VOLUME:/data") ;;
    3) args+=(-p "$((21900 + slot)):80") ;;
    4) args+=(--storage block) ;;
    5) command -v mkfs.ext4 >/dev/null && args+=(--storage-quota 256M) ;;
    esac
    op run "${args[@]}" alpine:latest "${command[@]}"
}

worker() {
    local slot=$1 state=none name n=0
    while ((SECONDS < DEADLINE)); do
        case $state in
        none)
            n=$((n + 1))
            name="soak-$slot-$n"
            if ((RANDOM % 10 == 0)); then
                op run-rm run --rm --memory 256 --name "$name" alpine:latest true || true
            elif create_vm "$name" "$slot"; then
                state=running
            else
                op rm rm -f "$name" || true
            fi
            ;;
        running)
            case $((RANDOM % 6)) in
            0 | 1 | 2) op exec exec "$name" true || true ;;
            3 | 4) op stop stop -t 3 "$name" && state=stopped ;;
            5) op rm rm -f "$name" && state=none ;;
            esac
            ;;
        stopped)
            if ((RANDOM % 2)); then
                if op start start "$name"; then state=running; else op rm rm -f "$name" && state=none; fi
            else
                op rm rm "$name" && state=none
            fi
            ;;
        esac
    done
}

# --- Run ---

mkdir "$CHVM_HOME/kernels"
kernel="${CHVM_TEST_KERNEL:-/var/lib/chvm/kernels/vmlinux}"
if [ -e "$kernel" ]; then
    kernel=$(realpath -e -- "$kernel")
    name=$(basename "$kernel")
    [ "$name" != vmlinux ] || name=vmlinux-test
    cp --reflink=auto -- "$kernel" "$CHVM_HOME/kernels/$name"
    ln -s "$name" "$CHVM_HOME/kernels/vmlinux"
else
    "$CHVM" kernel extract-host
fi
if [ -n "${CHVM_TEST_VIRTIOFSD:-}" ]; then
    jq -n --arg path "$(realpath -e -- "$CHVM_TEST_VIRTIOFSD")" \
        '{ virtiofsd_bin: $path }' >"$CHVM_HOME/config.json"
fi

: >"$WORK/ids"
vm_rules >"$WORK/rules"

# Fill the caches and create what stays, so that only leftovers are new later.
echo "Warming up in $CHVM_HOME"
for variant in 0 1 2 3 4 5; do
    create_vm "warm-$variant" 0 "$variant" || die "Cannot run a VM"
    ls "$CHVM_HOME/vms" >>"$WORK/ids"
    op rm rm -f "warm-$variant" || die "Cannot remove a VM"
done
settle
home_files >"$WORK/files"
: >"$WORK/times"

echo "Soaking for $SECONDS_TO_RUN s with $WORKERS workers"
DEADLINE=$((SECONDS + SECONDS_TO_RUN))
while :; do
    ls "$CHVM_HOME/vms" >>"$WORK/ids" 2>/dev/null
    sleep 1
done &
SAMPLER=$!
for ((slot = 1; slot <= WORKERS; slot++)); do
    worker "$slot" &
    WORKER_PIDS+=("$!")
done
wait "${WORKER_PIDS[@]}"
kill "$SAMPLER"
wait "$SAMPLER" 2>/dev/null || true
WORKER_PIDS=() SAMPLER=

remove_all
settle

echo
echo "operation   count  mean ms   max ms"
awk '{ n[$1]++; sum[$1] += $2; if ($2 > max[$1]) max[$1] = $2 }
    END { for (k in n) printf "%-10s %6d %8d %8d\n", k, n[k], sum[k] / n[k], max[k] }' \
    "$WORK/times" | sort

leftovers >"$WORK/leftovers"
failures=0
[ ! -e "$WORK/failures" ] || failures=$(grep -c '^FAILED' "$WORK/failures")
echo
sed 's/^/LEFTOVER /' "$WORK/leftovers"
echo "VMs: $(sort -u "$WORK/ids" | grep -cE '^[0-9a-f]{12}$'), failed operations: $failures, leftovers: $(wc -l <"$WORK/leftovers")"
[ "$failures" -eq 0 ] && [ ! -s "$WORK/leftovers" ]
