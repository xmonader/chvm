#!/bin/bash
# helpers.sh — Shared test harness, sourced by every suite.
#
# A suite looks like this:
#
#   source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"
#   test_start "NN — Title"
#   ...assertions...
#   test_end
#
# test_start installs the one EXIT trap. Suites must not set their own: they
# register extra cleanup with on_exit. A suite that ends any other way than
# through test_end counts as failed.

set -euo pipefail

TESTS_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "$TESTS_DIR/.." && pwd)"
cd "$PROJECT_DIR"

# These suites create, prune and delete VMs. Only ever let them near a data
# directory that run_tests.sh made for them.
if [ -z "${CHVM:-}" ] || [ -z "${CHVM_HOME:-}" ] || [ ! -f "${CHVM_HOME:-}/.chvm-test-home" ]; then
    echo "Run the suites through tests/run_tests.sh, e.g.: bash tests/run_tests.sh 04" >&2
    exit 2
fi

PASS=0
FAIL=0
SKIP=0

# Prefix of every VM name.
TEST_PREFIX="${TEST_PREFIX:-test_$$}"

# Default timeout for VM operations (seconds)
TIMEOUT="${TIMEOUT:-60}"

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[0;33m'
BLUE='\033[0;34m'
BOLD='\033[1m'
NC='\033[0m' # No Color

# --- Suite lifecycle ---

CLEANUPS=()
SUITE_COMPLETE=false

# on_exit CMD [ARG...]: run when the suite ends, however it ends; last
# registered first, and before the suite's VMs are removed.
on_exit() {
    local quoted
    printf -v quoted '%q ' "$@"
    CLEANUPS+=("$quoted")
}

finish_suite() {
    local rc=$? i
    trap - EXIT
    set +e
    if ! $SUITE_COMPLETE; then
        fail "Suite ran to completion" "Aborted with exit code $rc"
    fi
    for ((i = ${#CLEANUPS[@]} - 1; i >= 0; i--)); do
        eval "${CLEANUPS[$i]}" >/dev/null 2>&1
    done
    cleanup_all

    echo ""
    echo -e "${BOLD}--- Suite Results ---${NC}"
    echo -e "  ${GREEN}PASS: $PASS${NC}  ${RED}FAIL: $FAIL${NC}  ${YELLOW}SKIP: $SKIP${NC}"
    echo ""
    if [ -n "${RESULTS_FILE:-}" ]; then
        echo "$PASS $FAIL $SKIP" > "$RESULTS_FILE"
    fi
    [ "$FAIL" -eq 0 ]
    exit
}

test_start() {
    trap finish_suite EXIT
    echo -e "\n${BOLD}${BLUE}=== $1 ===${NC}\n"
}

# End the suite here. Also the way to leave early after a fail or skip.
test_end() {
    SUITE_COMPLETE=true
    exit 0
}

# --- Reporting ---

pass() {
    PASS=$((PASS + 1))
    echo -e "  ${GREEN}PASS${NC} $1"
}

# fail DESC [DETAIL...]
fail() {
    FAIL=$((FAIL + 1))
    echo -e "  ${RED}FAIL${NC} $1"
    shift
    if [ $# -gt 0 ]; then
        printf '%s\n' "$*" | tail -n 15 | sed 's/^/       /'
    fi
}

# skip DESC REASON: only for something this host genuinely lacks.
skip() {
    SKIP=$((SKIP + 1))
    echo -e "  ${YELLOW}SKIP${NC} $1"
    echo -e "       ${YELLOW}${2:-}${NC}"
}

# --- Assertions ---
#
# Commands are passed as separate words and not re-evaluated by the shell.

# assert_success DESC CMD...
assert_success() {
    local desc="$1" output rc=0
    shift
    output=$("$@" 2>&1) || rc=$?
    if [ "$rc" -eq 0 ]; then
        pass "$desc"
    else
        fail "$desc" "Exit code $rc: $*"$'\n'"$output"
    fi
}

# assert_failure DESC CMD...
assert_failure() {
    local desc="$1" output
    shift
    if output=$("$@" 2>&1); then
        fail "$desc" "Expected a failure but got exit 0: $*"$'\n'"$output"
    else
        pass "$desc"
    fi
}

# assert_output DESC EXPECTED CMD...: CMD succeeds and prints EXPECTED.
assert_output() {
    local desc="$1" expected="$2" output rc=0
    shift 2
    output=$("$@" 2>&1) || rc=$?
    if [ "$rc" -ne 0 ]; then
        fail "$desc" "Exit code $rc: $*"$'\n'"$output"
    else
        assert_contains "$desc" "$expected" "$output"
    fi
}

# assert_exit DESC CODE CMD...
assert_exit() {
    local desc="$1" expected="$2" output rc=0
    shift 2
    output=$("$@" 2>&1) || rc=$?
    if [ "$rc" -eq "$expected" ]; then
        pass "$desc"
    else
        fail "$desc" "Expected exit code $expected, got $rc: $*"$'\n'"$output"
    fi
}

# assert_contains DESC EXPECTED TEXT
assert_contains() {
    if [[ "$3" == *"$2"* ]]; then
        pass "$1"
    else
        fail "$1" "Missing '$2' in:"$'\n'"$3"
    fi
}

# assert_line DESC EXPECTED TEXT: one whole line of TEXT equals EXPECTED.
assert_line() {
    local text
    text=$(clean_output <<< "$3")
    if grep -qxF -- "$2" <<< "$text"; then
        pass "$1"
    else
        fail "$1" "No line '$2' in:"$'\n'"$3"
    fi
}

# assert_eq DESC EXPECTED ACTUAL
assert_eq() {
    if [ "$2" = "$3" ]; then
        pass "$1"
    else
        fail "$1" "Expected '$2', got '$3'"
    fi
}

# Strip carriage returns and terminal escape sequences from console output.
clean_output() {
    tr -d '\r' | sed -E 's/\x1B\[[0-9;?]*[[:alpha:]]//g'
}

# retry ATTEMPTS DELAY CMD...: until CMD succeeds.
retry() {
    local attempts="$1" delay="$2" i
    shift 2
    for ((i = 1; i <= attempts; i++)); do
        if "$@"; then
            return 0
        fi
        [ "$i" -eq "$attempts" ] || sleep "$delay"
    done
    return 1
}

# free_port PORT [PROTOCOL]: the first port from PORT on that nothing on this
# host uses. Print it.
free_port() {
    local port="$1" flag=-t
    [ "${2:-tcp}" = tcp ] || flag=-u
    while [ -n "$(ss -Han "$flag" "sport = :$port")" ]; do
        port=$((port + 1))
    done
    echo "$port"
}

# --- VM helpers ---

# Network mode of the VMs that run_fg and start_vm create. Not chvm's default,
# mycelium, which needs a mycelium binary on the host; suite 13 covers that.
VM_NETWORK=tap

# Run a container in the foreground, but never hang the suite.
run_fg() {
    timeout -k 10 "${RUN_TIMEOUT:-180}" "$CHVM" run --network "$VM_NETWORK" "$@"
}

# State of a VM as JSON. chvm logs to stdout as well, hence RUST_LOG.
vm_json() {
    RUST_LOG=off "$CHVM" inspect "$1" 2>/dev/null
}

# vm_field NAME JQ_FILTER: empty if the VM or the field does not exist.
vm_field() {
    vm_json "$1" | jq -r "$2 // empty" 2>/dev/null || true
}

vm_status() {
    vm_field "$1" .status
}

vm_ip() {
    vm_field "$1" .network_state.ip_address | cut -d/ -f1
}

vm_exists() {
    [ -n "$(vm_status "$1")" ]
}

# vm_listed NAME [--all]: whether `chvm list` shows exactly this name.
vm_listed() {
    local name="$1"
    shift
    "$CHVM" list "$@" 2>/dev/null | awk -v n="$name" '$2 == n { found = 1 } END { exit !found }'
}

# wait_vm_status NAME STATUS [TIMEOUT]
wait_vm_status() {
    local deadline=$((SECONDS + ${3:-$TIMEOUT}))
    while [ "$(vm_status "$1")" != "$2" ]; do
        [ "$SECONDS" -lt "$deadline" ] || return 1
        sleep 1
    done
}

wait_vm_running() {
    wait_vm_status "$1" running "${2:-$TIMEOUT}"
}

wait_vm_stopped() {
    wait_vm_status "$1" stopped "${2:-$TIMEOUT}"
}

# start_vm NAME [RUN_ARG...]: `chvm run -d`, and wait until it runs. Counts a
# failure and returns 1 if that does not work.
start_vm() {
    local name="$1" output
    shift
    if ! output=$("$CHVM" run -d --network "$VM_NETWORK" --name "$name" "$@" 2>&1); then
        fail "Start VM $name" "$output"
        return 1
    fi
    if ! wait_vm_running "$name"; then
        fail "Start VM $name" "Status is '$(vm_status "$name")', not running"
        return 1
    fi
}

# require_vm NAME [RUN_ARG...]: start_vm, or end the suite.
require_vm() {
    start_vm "$@" || test_end
}

# exec_in NAME CMD...
exec_in() {
    local name="$1"
    shift
    timeout -k 10 120 "$CHVM" exec "$name" -- "$@"
}

cleanup_vm() {
    "$CHVM" rm -f "$1" >/dev/null 2>&1 || true
}

# Remove this run's VMs: names that start with exactly "$TEST_PREFIX-".
cleanup_all() {
    local name
    "$CHVM" list --all 2>/dev/null |
        awk -v p="$TEST_PREFIX-" 'index($2, p) == 1 { print $2 }' |
        while read -r name; do
            cleanup_vm "$name"
        done
}

# --- Host prerequisites ---

# Path of the virtiofsd that chvm would use, in its search order.
find_virtiofsd() {
    local candidate
    for candidate in ${CHVM_TEST_VIRTIOFSD:+"$CHVM_TEST_VIRTIOFSD"} \
        virtiofsd /usr/libexec/virtiofsd /usr/lib/virtiofsd \
        /usr/lib/qemu/virtiofsd /usr/local/bin/virtiofsd /usr/bin/virtiofsd; do
        if command -v "$candidate" 2>/dev/null; then
            return 0
        fi
    done
    return 1
}

# Skip the rest of the suite if volumes cannot work here.
require_virtiofsd() {
    if ! find_virtiofsd >/dev/null; then
        skip "$1" "virtiofsd is not installed"
        test_end
    fi
}

# Whether chvm would find a mycelium binary to inject.
find_mycelium() {
    local candidate
    for candidate in ${CHVM_MYCELIUM_BIN:+"$CHVM_MYCELIUM_BIN"} \
        "$(dirname "$CHVM")/mycelium" "$CHVM_HOME/bin/mycelium" \
        /usr/local/lib/chvm/mycelium /usr/local/bin/mycelium /usr/lib/chvm/mycelium \
        /usr/bin/mycelium; do
        if [ -x "$candidate" ]; then
            echo "$candidate"
            return 0
        fi
    done
    return 1
}

# mycelium_ip VM: ask the guest for its mycelium address and print it. mycelium
# starts alongside the workload and needs a moment to get one.
mycelium_ip() {
    local ip
    for _ in {1..15}; do
        ip=$("$CHVM" inspect --check-mycelium-health "$1" 2>/dev/null |
            jq -r '.network_state.mycelium_ip // empty') || true
        if [ -n "$ip" ]; then
            echo "$ip"
            return 0
        fi
        sleep 2
    done
    return 1
}

# make_volume VAR: create an empty host directory, removed when the suite
# ends, and store its path in VAR.
make_volume() {
    local -n volume_ref="$1"
    volume_ref=$(mktemp -d "$CHVM_HOME/volume.XXXXXX")
    on_exit rm -rf "$volume_ref"
}
