#!/bin/bash
# 19_console.sh — Serial rescue console tests (needs expect)
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "19 — Serial Console"

if ! command -v expect >/dev/null; then
    skip "Serial console tests" "expect is not installed"
    test_end
fi

VM="${TEST_PREFIX}-console"
require_vm "$VM" alpine:latest sleep 3600

# Drive `chvm console` interactively: connect, run a command through the
# rescue shell, verify the output, detach with Ctrl-Q.
CONSOLE_RESULTS="$CHVM_HOME/console-results"
on_exit rm -f "$CONSOLE_RESULTS"
rc=0
CHVM="$CHVM" VM="$VM" CONSOLE_RESULTS="$CONSOLE_RESULTS" expect <<'EOF' || rc=$?
set timeout 60
set passed 0

proc finish {code} {
    global passed env
    set rf [open $env(CONSOLE_RESULTS) w]
    puts $rf "$passed [expr {$code != 0}]"
    close $rf
    exit $code
}

# Wait for a pattern; anything else ends the session as a failure.
proc step {desc pattern} {
    global passed spawn_id
    expect {
        -re $pattern { puts "\nPASS: $desc"; incr passed }
        timeout { puts "\nFAIL: $desc (timeout)"; finish 1 }
        eof { puts "\nFAIL: $desc (console closed)"; finish 1 }
    }
}

spawn $env(CHVM) console $env(VM)
step "console connected" "Press Ctrl-Q to exit"

# The shell computes the marker, so the echo of the typed line cannot match.
# Typed again until the rescue shell, which starts with the guest, answers.
set answered 0
set timeout 5
for {set i 0} {$i < 12 && !$answered} {incr i} {
    send "\recho CONSOLE_\$((40+2))_OK\r"
    expect {
        "CONSOLE_42_OK" { set answered 1 }
        timeout {}
        eof { puts "\nFAIL: console closed"; finish 1 }
    }
}
if {!$answered} {
    puts "\nFAIL: no command output over the serial console"
    finish 1
}
puts "\nPASS: command output received over the serial console"
incr passed

set timeout 30
send "\021"
step "Ctrl-Q detaches" "Disconnected from serial console"
expect {
    eof { puts "PASS: chvm console exits after detaching"; incr passed }
    timeout { puts "\nFAIL: chvm console still running after detaching"; finish 1 }
}
finish 0
EOF

if [ -s "$CONSOLE_RESULTS" ]; then
    read -r p f < "$CONSOLE_RESULTS"
    PASS=$((PASS + p))
    FAIL=$((FAIL + f))
else
    fail "Serial console session" "expect failed with exit code $rc"
fi

assert_eq "The VM keeps running after detaching" "running" "$(vm_status "$VM")"

test_end
