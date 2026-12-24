#!/bin/bash
# 08_networking.sh — TAP network tests
#
# Needs a host with internet access, as pulling the image does.
# shellcheck source=tests/helpers.sh
source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

test_start "08 — Networking"

VM="${TEST_PREFIX}-net"
require_vm "$VM" alpine:latest sleep 3600

assert_output "VM eth0 has the address chvm assigned" "inet $(vm_ip "$VM")/" \
    exec_in "$VM" ip addr show eth0
assert_success "VM can ping its gateway" exec_in "$VM" ping -c 2 -W 5 192.168.200.1
# TCP, because many networks drop outgoing pings.
assert_success "VM reaches the internet through NAT" exec_in "$VM" nc -z -w 10 1.1.1.1 443
assert_success "VM resolves host names" exec_in "$VM" nslookup dl-cdn.alpinelinux.org

test_end
