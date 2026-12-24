#!/bin/bash
# 28_stdio.sh — Standard streams of `chvm run`, `chvm exec` and `chvm logs`
#
# Asserts: a foreground run writes exactly the command's stdout and stderr;
# stdin reaches the command with -i, whatever its size, and is empty without;
# -t gives a terminal that follows the size of ours and is restored afterwards;
# logs keep the streams and the boot messages apart, and logs -f ends with the
# VM; a slow or vanished client does not hold up the VM.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "28 — Standard Streams"

WORK="$CHVM_HOME/stdio-test"
mkdir "$WORK"
on_exit rm -rf "$WORK"
OUT="$WORK/out"
ERR="$WORK/err"

sum() { sha256sum "$@" | cut -d' ' -f1; }
file_contains() { grep -qF -- "$2" "$1"; }

# --- Output of a foreground run ---

rc=0
run_fg --rm --name "${TEST_PREFIX}-split" alpine:latest \
    sh -c 'printf "o\r\n\001\n"; printf "e\n" >&2; printf last; exit 7' >"$OUT" 2>"$ERR" || rc=$?
assert_eq "run passes on the exit code" 7 "$rc"
assert_eq "stdout is exactly that of the command" "$(printf 'o\r\n\001\nlast' | sum)" "$(sum "$OUT")"
assert_eq "stderr is exactly that of the command" "$(printf 'e\n' | sum)" "$(sum "$ERR")"

run_fg --rm --name "${TEST_PREFIX}-large" alpine:latest \
    sh -c 'head -c 30000000 /dev/zero; printf end' >"$OUT" 2>"$ERR" || true
assert_eq "Large output is complete up to the exit" \
    "$( (head -c 30000000 /dev/zero; printf end) | sum)" "$(sum "$OUT")"

run_fg --rm --show-boot --name "${TEST_PREFIX}-boot" alpine:latest echo hi >"$OUT" 2>"$ERR" || true
assert_eq "--show-boot leaves stdout alone" "hi" "$(cat "$OUT")"
assert_success "--show-boot shows guest init on stderr" file_contains "$ERR" "[init]"

rc=0
run_fg --rm --name "${TEST_PREFIX}-none" alpine:latest nosuchcommand >"$OUT" 2>"$ERR" || rc=$?
assert_eq "A command that does not exist exits with 127" 127 "$rc"
assert_success "The error names it" file_contains "$ERR" nosuchcommand
assert_failure "It does not bring the boot log" file_contains "$ERR" "[init]"

rc=0
run_fg --rm --name "${TEST_PREFIX}-init" -u nosuchuser alpine:latest true >"$OUT" 2>"$ERR" || rc=$?
assert_eq "A failure of guest init exits with 125" 125 "$rc"
assert_success "It brings the boot log" file_contains "$ERR" "[init]"
assert_eq "But not on stdout" "" "$(cat "$OUT")"

rc=0
run_fg --rm --name "${TEST_PREFIX}-pipe" alpine:latest yes 2>/dev/null | head -n 1 >"$OUT" || rc=$?
assert_eq "A closed stdout ends the run with 141" 141 "$rc"
assert_failure "and the VM" vm_exists "${TEST_PREFIX}-pipe"

# --- Input ---

assert_eq "Without -i, stdin is empty" "end" \
    "$(echo data | run_fg --rm --name "${TEST_PREFIX}-noin" busybox:latest sh -c 'cat; echo end' 2>/dev/null)"
assert_exit "A shell without input ends at once" 0 \
    run_fg --rm --name "${TEST_PREFIX}-shell" busybox:latest
assert_eq "run -i passes stdin on" "data" \
    "$(echo data | run_fg --rm -i --name "${TEST_PREFIX}-in" busybox:latest cat 2>/dev/null)"
head -c 30000000 /dev/urandom >"$WORK/random"
run_fg --rm -i --name "${TEST_PREFIX}-bigin" busybox:latest sh -c 'sleep 1; cat' \
    <"$WORK/random" >"$OUT" 2>"$ERR" || true
assert_success "Large binary input arrives unchanged" cmp "$WORK/random" "$OUT"
assert_failure "run -t without a terminal is refused" \
    run_fg --rm -t --name "${TEST_PREFIX}-notty" alpine:latest true

VM="${TEST_PREFIX}-io"
require_vm "$VM" alpine:latest sleep 3600
assert_eq "exec ignores stdin" "end" \
    "$(echo data | "$CHVM" exec "$VM" -- sh -c 'cat; echo end' 2>/dev/null)"
timeout 60 "$CHVM" exec -i "$VM" -- cat <"$WORK/random" >"$OUT" 2>"$ERR" || true
assert_success "exec -i passes large binary input on" cmp "$WORK/random" "$OUT"
rc=0
echo 'echo err >&2; exit 5' | "$CHVM" exec -i "$VM" -- sh >"$OUT" 2>"$ERR" || rc=$?
assert_eq "exec -i returns the exit code" 5 "$rc"
assert_eq "exec keeps stderr apart" "err" "$(cat "$ERR")"
assert_failure "exec -t without a terminal is refused" "$CHVM" exec -t "$VM" -- true

# --- Logs ---

VM="${TEST_PREFIX}-logs"
require_vm "$VM" alpine:latest sh -c \
    'for i in 1 2 3; do echo "out$i"; echo "err$i" >&2; sleep 1; done; printf last'
rc=0
timeout 60 "$CHVM" logs -f "$VM" >"$OUT" 2>"$ERR" || rc=$?
assert_eq "logs -f ends with the VM" 0 "$rc"
assert_eq "logs has all of stdout, and only that" $'out1\nout2\nout3\nlast' "$(cat "$OUT")"
assert_eq "logs has stderr on stderr" $'err1\nerr2\nerr3' "$(cat "$ERR")"
"$CHVM" logs --boot "$VM" >"$OUT" 2>/dev/null
assert_success "logs --boot shows guest init" file_contains "$OUT" "[init]"
assert_failure "logs --boot leaves out the command" file_contains "$OUT" out1

# --- Clients that do not keep up ---

VM="${TEST_PREFIX}-slow"
(run_fg --name "$VM" alpine:latest sh -c 'yes | head -c 5000000' 2>/dev/null |
    (sleep 15; sum >"$WORK/slow")) &
assert_success "A reader that does not read does not hold up the VM" wait_vm_stopped "$VM" 14
wait
assert_eq "It still gets everything" "$(yes | head -c 5000000 | sum)" "$(cat "$WORK/slow")"

VM="${TEST_PREFIX}-gone"
mkfifo "$WORK/fifo"
# Keeps the input open.
sleep 60 >"$WORK/fifo" &
"$CHVM" run -i --network tap --name "$VM" alpine:latest \
    sh -c 'echo start; cat; sleep 1; echo end' <"$WORK/fifo" >"$OUT" 2>&1 &
client=$!
assert_success "The VM of a foreground run starts" wait_vm_running "$VM"
assert_success "Its output appears" retry 30 0.5 file_contains "$OUT" start
kill -KILL "$client"
assert_success "Without its client, the input ends and the command goes on" wait_vm_stopped "$VM" 30
assert_eq "Its log is complete" $'start\nend' "$("$CHVM" logs "$VM")"
kill %% 2>/dev/null || true

# --- Terminals ---

if ! command -v expect >/dev/null; then
    skip "Terminal tests" "expect is not installed"
    test_end
fi

VM="${TEST_PREFIX}-io"
TTY_RESULTS="$WORK/tty-results"
rc=0
CHVM="$CHVM" VM="$VM" RUN_VM="${TEST_PREFIX}-tty" TTY_RESULTS="$TTY_RESULTS" expect <<'EXPECT' || rc=$?
set timeout 60
set passed 0

proc finish {failed} {
    global passed env
    set rf [open $env(TTY_RESULTS) w]
    puts $rf "$passed $failed"
    close $rf
    exit $failed
}

proc pass {desc} {
    global passed
    puts "\nPASS: $desc"
    incr passed
}

proc step {desc pattern} {
    global spawn_id
    expect {
        -re $pattern { pass $desc }
        timeout { puts "\nFAIL: $desc (timeout)"; finish 1 }
        eof { puts "\nFAIL: $desc (ended)"; finish 1 }
    }
}

# The local shell shows whether the terminal works again afterwards. The guest
# computes the markers, so the echo of a typed line cannot match.
proc session {what command} {
    global spawn_id
    spawn sh
    stty rows 31 columns 97 < $spawn_out(slave,name)
    send "$command; echo rc=\$?=; stty -a | tr ' ;' '\\n\\n' | grep -x -e icanon -e echo | tr '\\n' +\r"
    expect -re {[#$] .*[#$] }
    send "stty size; echo A\$((40+2))\r"
    step "$what: the terminal has our size" {31 97\r\n.*A42\r\n}
    stty rows 40 columns 120 < $spawn_out(slave,name)
    sleep 1
    send "stty size; echo B\$((40+2))\r"
    step "$what: it follows a resize" {40 120\r\n.*B42\r\n}
    send "echo C\$((40+2)); sleep 300\r"
    step "$what: a command runs" {C42\r\n}
    sleep 1
    send "\003"
    send "echo D\$?=\r"
    step "$what: Ctrl-C interrupts it" {D130=\r\n}
    send "exit 6\r"
    step "$what: returns the exit code" {rc=6=\r\n}
    step "$what: restores the terminal" {icanon\+echo\+}
    send "exit\r"
    expect eof
    wait
}

session "run -it" "$env(CHVM) run --rm -it --network tap --name $env(RUN_VM) alpine:latest sh"
session "exec -it" "$env(CHVM) exec -it $env(VM) sh"
session "attach" "$env(CHVM) attach $env(VM)"

# Without -t, Ctrl-C stops the VM.
spawn $env(CHVM) run --rm --network tap --name $env(RUN_VM)2 alpine:latest \
    sh -c {trap "echo term; exit 9" TERM; echo ready; while :; do sleep 0.1; done}
step "run shows output on a terminal" {ready\r\n}
send "\003"
step "Ctrl-C without -t stops the command gracefully" {term\r\n}
expect eof
if {[lindex [wait] 3] == 9} { pass "run returns its exit code" } else { finish 1 }
finish 0
EXPECT

if [ -s "$TTY_RESULTS" ]; then
    read -r p f < "$TTY_RESULTS"
    PASS=$((PASS + p))
    FAIL=$((FAIL + f))
else
    fail "Terminal sessions" "expect failed with exit code $rc"
fi

test_end
