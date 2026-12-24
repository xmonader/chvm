#!/bin/bash
# run_tests.sh — Main test runner for CHVM automation test suite
#
# Usage: bash tests/run_tests.sh [SUITE...]      e.g. run_tests.sh 04 21_volumes
#
# Run it as your own user: it builds first, then re-runs itself through
# sudo/doas, because the suites need root and KVM. When the invoking user is
# root there is nothing to elevate.
#
# The suites run in a CHVM_HOME of their own, which is deleted at the end; the
# VMs, images and kernels in /var/lib/chvm are never touched. The network is
# shared, though, so the runner refuses to start while other VMs are running.
#
# Environment:
#   CHVM              test this chvm binary (chvm-init next to it) instead of
#                     building one
#   CHVM_TEST_KERNEL  guest kernel; default: your default chvm kernel, else one
#                     extracted from the host
#   CHVM_TEST_VIRTIOFSD  virtiofsd to use instead of the installed one
#   CHVM_MYCELIUM_BIN  mycelium binary to put into guests, as for chvm itself
#   CHVM_TEST_TMPDIR  where to create the CHVM_HOME (default: /var/tmp)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$PROJECT_DIR"

MUSL_TARGET=x86_64-unknown-linux-musl

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[0;33m'
BLUE='\033[0;34m'
BOLD='\033[1m'
NC='\033[0m'

die() {
    echo -e "${RED}$*${NC}" >&2
    exit 1
}

# --- As the invoking user: build, then elevate ---

if [ -z "${CHVM:-}" ]; then
    if [ "$(id -u)" -eq 0 ] && [ -n "${SUDO_USER:-}${DOAS_USER:-}" ]; then
        die "Run this as your own user, without sudo/doas: it builds as you and then elevates itself."
    fi
    command -v cargo >/dev/null || die "cargo not found. Install Rust, or set CHVM to a binary to test."
    echo -e "${BOLD}Building chvm and chvm-init...${NC}"
    cargo build --workspace --release --locked --target "$MUSL_TARGET"
    CHVM="${CARGO_TARGET_DIR:-target}/$MUSL_TARGET/release/chvm"
    # With umask 002 cargo's output is group-writable, and chvm refuses to put
    # such a chvm-init into guests.
    chmod go-w "$CHVM" "$(dirname "$CHVM")/chvm-init"
fi
CHVM="$(realpath -- "$CHVM")"
[ -x "$CHVM" ] || die "$CHVM is not an executable"

if [ "$(id -u)" -ne 0 ]; then
    if command -v doas >/dev/null; then
        elevate=doas
    elif command -v sudo >/dev/null; then
        elevate=sudo
    else
        die "The suites need root, and neither doas nor sudo is installed."
    fi
    # Neither passes the environment on, so name every variable. CHVM_HOME is
    # not among them: it is created below, on the far side of the elevation.
    exec "$elevate" env \
        CHVM="$CHVM" \
        CHVM_TEST_KERNEL="${CHVM_TEST_KERNEL:-}" \
        CHVM_TEST_TMPDIR="${CHVM_TEST_TMPDIR:-}" \
        CHVM_TEST_VIRTIOFSD="${CHVM_TEST_VIRTIOFSD:-}" \
        ${CHVM_MYCELIUM_BIN:+CHVM_MYCELIUM_BIN="$CHVM_MYCELIUM_BIN"} \
        TIMEOUT="${TIMEOUT:-60}" \
        bash "$SCRIPT_DIR/run_tests.sh" "$@"
fi

# --- As root ---

export CHVM
export TEST_PREFIX="test_$$"

SUITES=()
for suite in "$SCRIPT_DIR"/[0-9]*.sh "$SCRIPT_DIR"/[0-9]*.expect; do
    if [ $# -eq 0 ]; then
        SUITES+=("$suite")
        continue
    fi
    for wanted in "$@"; do
        if [[ "$(basename "$suite")" == "$wanted"* ]]; then
            SUITES+=("$suite")
            break
        fi
    done
done
[ "${#SUITES[@]}" -gt 0 ] || die "No suite matches: $*"

for tool in cloud-hypervisor curl ip iptables jq; do
    command -v "$tool" >/dev/null || die "Required tool not found: $tool"
done
[ -e /dev/kvm ] || die "/dev/kvm not found: the suites boot real VMs."

# Every CHVM_HOME hands out addresses from the same subnet without knowing of
# the others, so a test VM could take over the address of a running one.
others=$(ip -o link show master chvm0 2>/dev/null | awk -F': ' '{ print $2 }' || true)
if [ -n "$others" ]; then
    die "Other chvm VMs are running (interfaces: ${others//$'\n'/ }). Stop them first."
fi

CHVM_HOME="$(mktemp -d "${CHVM_TEST_TMPDIR:-/var/tmp}/chvm-test.XXXXXX")"
export CHVM_HOME
touch "$CHVM_HOME/.chvm-test-home"
if [ -n "${CHVM_TEST_VIRTIOFSD:-}" ]; then
    jq -n --arg path "$(realpath -e -- "$CHVM_TEST_VIRTIOFSD")" \
        '{ virtiofsd_bin: $path }' > "$CHVM_HOME/config.json"
fi

LEFTOVERS=0

leftover() {
    LEFTOVERS=$((LEFTOVERS + 1))
    echo -e "${RED}LEFTOVER${NC} $1"
}

# Remove what is left in the test CHVM_HOME, then the directory. Everything in
# it is ours, whatever its name.
cleanup_home() {
    local rc=$? state mount pids
    trap - EXIT
    set +e
    for state in "$CHVM_HOME"/vms/*/state.json; do
        [ -e "$state" ] || continue
        leftover "VM $(jq -r .name "$state")"
        "$CHVM" rm -f "$(jq -r .id "$state")" >/dev/null 2>&1
    done
    # The path is unique to this run, so this matches only its helpers.
    pids=$(pgrep -f -- "$CHVM_HOME/")
    if [ -n "$pids" ]; then
        leftover "processes: $(ps -o pid=,args= -p "${pids//$'\n'/,}")"
        # shellcheck disable=SC2086 # one word per PID
        kill -KILL $pids
        sleep 1
    fi
    while read -r mount; do
        leftover "mount $mount"
        umount "$mount"
    done < <(awk -v p="$CHVM_HOME/" 'index($5, p) == 1 { print $5 }' /proc/self/mountinfo | sort -r)

    # Never delete through a mount.
    if awk -v p="$CHVM_HOME/" 'index($5, p) == 1 { found = 1 } END { exit !found }' /proc/self/mountinfo; then
        echo -e "${RED}Still mounted, not deleting $CHVM_HOME${NC}" >&2
    else
        rm -rf --one-file-system "$CHVM_HOME"
    fi
    return "$rc"
}
# An EXIT trap keeps the exit status the shell had, unless it exits itself.
trap cleanup_home EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Copy a kernel in, so that nothing here can modify the original.
provide_kernel() {
    local kernels="$CHVM_HOME/kernels" source="${CHVM_TEST_KERNEL:-}" name
    mkdir -p "$kernels"
    if [ -z "$source" ]; then
        source=/var/lib/chvm/kernels/vmlinux
        if [ ! -e "$source" ]; then
            echo "No default kernel in /var/lib/chvm, extracting the host's"
            "$CHVM" kernel extract-host
            return
        fi
    fi
    source=$(realpath -e -- "$source") || return 1
    # chvm derives capabilities from the name of kernels it built.
    name=$(basename "$source")
    [ "$name" != vmlinux ] || name=vmlinux-test
    cp --reflink=auto -- "$source" "$kernels/$name" || return 1
    ln -s "$name" "$kernels/vmlinux"
}

echo -e "${BOLD}${BLUE}===============================${NC}"
echo -e "${BOLD}${BLUE}  CHVM Automation Test Suite${NC}"
echo -e "${BOLD}${BLUE}===============================${NC}"
echo ""
provide_kernel || die "No guest kernel available. Set CHVM_TEST_KERNEL."
echo "Binary:      $CHVM"
echo "Version:     $("$CHVM" version | sed -n 1p)"
echo "Kernel:      $(readlink "$CHVM_HOME/kernels/vmlinux")"
echo "CHVM_HOME:   $CHVM_HOME"
echo "Test prefix: $TEST_PREFIX"
echo "Date:        $(date)"
echo ""

TOTAL_PASS=0
TOTAL_FAIL=0
TOTAL_SKIP=0
SUITE_RESULTS=()
export RESULTS_FILE="$CHVM_HOME/results"

for suite in "${SUITES[@]}"; do
    suite_name="$(basename "$suite")"
    echo -e "${BOLD}${BLUE}>>> Running $suite_name${NC}"
    rm -f "$RESULTS_FILE"
    suite_rc=0

    # No terminal on stdin: nothing may wait for an answer.
    if [[ "$suite" == *.expect ]]; then
        if command -v expect >/dev/null; then
            expect "$suite" "${TEST_PREFIX}-attach" </dev/null || suite_rc=$?
        else
            echo -e "  ${YELLOW}SKIP${NC} expect not installed"
            echo "0 0 1" > "$RESULTS_FILE"
        fi
    else
        bash "$suite" </dev/null || suite_rc=$?
    fi

    p=0 f=0 s=0
    if [ -s "$RESULTS_FILE" ]; then
        read -r p f s < "$RESULTS_FILE"
    fi
    # No results, or an error exit that its results do not explain.
    if [ "$f" -eq 0 ] && { [ ! -s "$RESULTS_FILE" ] || [ "$suite_rc" -ne 0 ]; }; then
        echo -e "  ${RED}FAIL${NC} $suite_name exited with $suite_rc without reporting a failure"
        f=1
    fi
    TOTAL_PASS=$((TOTAL_PASS + p))
    TOTAL_FAIL=$((TOTAL_FAIL + f))
    TOTAL_SKIP=$((TOTAL_SKIP + s))
    SUITE_RESULTS+=("$suite_name: ${GREEN}$p pass${NC} ${RED}$f fail${NC} ${YELLOW}$s skip${NC}")
    echo ""
done

# Every suite has cleaned up after itself; whatever is left was leaked.
cleanup_home
TOTAL_FAIL=$((TOTAL_FAIL + LEFTOVERS))

echo -e "${BOLD}${BLUE}===============================${NC}"
echo -e "${BOLD}${BLUE}  FINAL RESULTS${NC}"
echo -e "${BOLD}${BLUE}===============================${NC}"
echo ""
for result in "${SUITE_RESULTS[@]}"; do
    echo -e "  $result"
done
echo ""
TOTAL=$((TOTAL_PASS + TOTAL_FAIL + TOTAL_SKIP))
echo -e "${BOLD}Total: $TOTAL tests — ${GREEN}$TOTAL_PASS pass${NC}, ${RED}$TOTAL_FAIL fail${NC}, ${YELLOW}$TOTAL_SKIP skip${NC}"
echo ""

if [ "$TOTAL_FAIL" -gt 0 ]; then
    echo -e "${RED}${BOLD}SOME TESTS FAILED${NC}"
    exit 1
fi
echo -e "${GREEN}${BOLD}ALL TESTS PASSED${NC}"
