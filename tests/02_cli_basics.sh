#!/bin/bash
# 02_cli_basics.sh — CLI parsing tests
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "02 — CLI Basics"

help_output=$("$CHVM" --help 2>&1)
missing=()
for subcmd in pull run create start stop rm exec attach console list logs inspect stats events images prune doctor setup kernel version; do
    grep -qw -- "$subcmd" <<< "$help_output" || missing+=("$subcmd")
done
assert_eq "--help lists all expected subcommands" "" "${missing[*]}"

run_help=$("$CHVM" run --help 2>&1)
missing=()
for flag in --name --cpus --memory --detach --rm --publish --env --volume --interactive --tty --show-boot; do
    grep -qF -- "$flag" <<< "$run_help" || missing+=("$flag")
done
assert_eq "run --help shows all expected flags" "" "${missing[*]}"

assert_success "chvm doctor exits 0" "$CHVM" doctor
assert_success "chvm list exits 0" "$CHVM" list
assert_success "chvm ps alias works" "$CHVM" ps
assert_success "chvm ls alias works" "$CHVM" ls
assert_success "chvm images exits 0" "$CHVM" images
assert_failure "Invalid subcommand exits non-zero" "$CHVM" notarealcommand

test_end
