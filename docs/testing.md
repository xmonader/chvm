# Testing

## Overview

chvm has Rust unit tests and a shell-based integration test suite. The integration suite exercises the full CLI and VM lifecycle end-to-end, against real Cloud Hypervisor VMs using real OCI images. It uses a lightweight bash test harness with no external test framework dependencies.

| Command | What it runs | Needs |
| ------- | ------------ | ----- |
| `make unit-test` | Unit tests of all crates | |
| `make integration-test` | Integration suite | Root, KVM, internet |
| `make test` | Both | |
| `make lint` | Format check and clippy | |
| `make ci` | Lint, unit tests, release build: what has to pass before a merge | |
| `make shellcheck`, `make audit`, `make deny` | Shell scripts; known vulnerabilities; licenses and sources of dependencies | `shellcheck`, `cargo-audit`, `cargo-deny` |

## Running Integration Tests

### Full Suite

```bash
# As your own user: it builds first, then elevates itself with doas or sudo
bash tests/run_tests.sh
```

The runner:
1. Builds the workspace in release mode with the musl target, unless `CHVM` names a binary
2. Re-runs itself as root
3. Creates a private `CHVM_HOME` below `/var/tmp` and copies a guest kernel into it. The VMs, images and kernels in `/var/lib/chvm` are not touched
4. Runs each numbered suite in order
5. Looks for VMs, processes and mounts that the suites left behind. Each counts as a failure
6. Deletes the private `CHVM_HOME` and displays the results. The exit code is 1 if anything failed

It refuses to start while other chvm VMs are running, because all of them share one network.

Required tools: `cloud-hypervisor`, `curl`, `ip`, `iptables`, `jq`. Tests that need something else, such as `virtiofsd`, `expect` or a mycelium binary, are skipped with the reason if it is missing.

### Individual Suites

Name them by number or the beginning of the file name:

```bash
bash tests/run_tests.sh 04
bash tests/run_tests.sh 04 21_volumes
make integration-test SUITES="04 21"
```

The suites cannot be run directly, only through the runner.

### Environment

| Variable           | Description |
| ------------------ | ----------- |
| `CHVM`             | Test this binary, with the `chvm-init` next to it, instead of building one |
| `CHVM_TEST_KERNEL` | Guest kernel. Default: that of `/var/lib/chvm`, or else the host's |
| `CHVM_TEST_VIRTIOFSD` | Use this `virtiofsd` instead of the installed one |
| `CHVM_MYCELIUM_BIN` | Put this `mycelium` into guests instead of the installed one |
| `CHVM_TEST_TMPDIR` | Where to create the private `CHVM_HOME` (default: `/var/tmp`) |
| `TIMEOUT`          | Seconds to wait for a VM to change its state (default: 60) |

With the custom kernel, all storage tests can run. The host-extracted kernel usually cannot boot from virtiofs, so the tests that need that are skipped.

## Soak Test

`tests/soak.sh` looks for what only shows after many VMs have come and gone. The runner does not pick it up.

```bash
bash tests/soak.sh          # 10 minutes
bash tests/soak.sh 3600     # seconds
```

Six workers each run, exec, stop, start and remove a VM of 256 MB at random, over plain, volume, published port, block and storage quota VMs. Afterwards every VM is removed, and it fails if an operation failed or if any of these are left compared with before: processes, TAP devices, `iptables` and `ebtables` rules of single VMs, mounts, loop devices, files in `CHVM_HOME` and sockets. It prints how long each operation took.

It builds, elevates itself, uses a private `CHVM_HOME` and reads `CHVM`, `CHVM_TEST_KERNEL`, `CHVM_TEST_VIRTIOFSD` and `CHVM_TEST_TMPDIR` like the runner. No other chvm VMs may be running. It also needs `losetup` and `ss`.

## Test Structure

```
tests/
  run_tests.sh             # Main test runner
  helpers.sh               # Shared test harness
  01_build.sh              # The binaries under test are usable
  02_cli_basics.sh         # Help, aliases, invalid commands
  03_image_management.sh   # OCI pull & cache
  04_vm_lifecycle.sh       # run, create, start, stop, rm
  05_vm_inspection.sh      # list, logs, inspect
  06_exec.sh               # Exec via vsock
  07_attach.expect         # Interactive attach (expect)
  08_networking.sh         # TAP networking, NAT, DNS
  09_port_forwarding.sh    # Port forward configuration
  10_resources.sh          # CPU, memory, env, working directory
  11_storage.sh            # Reading host directories through volumes
  12_kernel.sh             # Kernel management
  13_mycelium.sh           # Mycelium networking (mycelium binary)
  14_rootfs.sh             # Local rootfs, both storage backends
  15_nginx.sh              # Nginx through port forwards and mycelium
  16_redis.sh              # Redis through port forwards and mycelium
  17_gc.sh                 # doctor --gc, crashed VMs
  18_stats.sh              # stats, stats --json
  19_console.sh            # Serial rescue console (expect)
  20_exit_codes.sh         # Exit codes of run, options of the guest command
  21_volumes.sh            # Volume writes, :ro, volumes after a restart
  22_graceful_stop.sh      # The workload gets SIGTERM on stop
  23_disk_size.sh          # --disk-size
  24_published_ports.sh    # Traffic through ports, conflicts with VMs and programs
  25_restart_resources.sh  # Restarts leak no TAPs, rules or processes
  26_storage_quota.sh      # --storage-quota keeps its data
  27_group_access.sh       # permissions, and what the chvm group and others can see
  28_stdio.sh              # stdin, stdout, stderr and terminals of run and exec, logs
  29_disks.sh              # Data disks: persistence, one VM at a time, :ro, removal
  30_lan.sh                # --network lan, in network namespaces with a DHCP server
  31_mycelium_host.sh      # --network mycelium-host, in network namespaces of its own
```

The beginning of each file says what it covers.

## Test Harness

### helpers.sh

Commands are passed to the assertions as separate words, not as a string.

**Assertion functions:**

| Function | Purpose |
|----------|---------|
| `assert_success DESC CMD...` | Run command, expect exit 0 |
| `assert_failure DESC CMD...` | Run command, expect non-zero exit |
| `assert_output DESC EXPECTED CMD...` | Run command, expect exit 0 and output that contains a substring |
| `assert_exit DESC CODE CMD...` | Run command, check specific exit code |
| `assert_contains DESC EXPECTED TEXT` | Text contains a substring |
| `assert_line DESC EXPECTED TEXT` | One whole line of the text equals the expected one |
| `assert_eq DESC EXPECTED ACTUAL` | Two values are equal |
| `pass DESC`, `fail DESC [DETAIL...]` | Record a result |
| `skip DESC REASON` | Record a skipped test, only for something the host lacks |

**VM helpers:**

| Function | Purpose |
|----------|---------|
| `start_vm NAME [RUN_ARG...]` | `chvm run -d` and wait until it runs; records a failure if it does not |
| `require_vm NAME [RUN_ARG...]` | The same, but ends the suite on failure |
| `run_fg [RUN_ARG...]` | `chvm run` in the foreground, with a time limit |
| `exec_in NAME CMD...` | `chvm exec`, with a time limit |
| `vm_status NAME`, `vm_ip NAME`, `vm_field NAME JQ_FILTER` | Read the VM's state |
| `wait_vm_running NAME [TIMEOUT]`, `wait_vm_stopped`, `wait_vm_status NAME STATUS` | Wait for a state |
| `retry ATTEMPTS DELAY CMD...` | Repeat a command until it succeeds |
| `make_volume VAR` | Create a host directory that is removed when the suite ends |
| `require_virtiofsd` | Skip the rest of the suite if volumes cannot work |

### Test naming

Names of test VMs start with `$TEST_PREFIX-`, where the prefix is `test_<PID of the runner>`.

### Cleanup

When a suite ends, for whatever reason, the harness runs the commands registered with `on_exit`, removes the suite's VMs, and reports the results. A suite that ends early without a result counts as a failure.

## Unit Tests

Unit tests are inline in the modules of all three crates. Run them with:

```bash
cargo test --workspace
```

They need neither root nor KVM. The firewall test in `network/netns_tests.rs`, which checks the packet paths in unprivileged network namespaces, is ignored by default because it needs iptables, ebtables and unprivileged user namespaces. `network/lan_netns_tests.rs` does the same for LAN mode, and `network/mycelium_host_netns_tests.rs` for the filters of `mycelium-host`, which needs ip6tables. Run them with `cargo test -p chvm-lib netns -- --ignored`.

## Continuous Integration

GitHub Actions runs on every pull request and on `main` (`.github/workflows/ci.yml`): format check, clippy, unit tests, the static release build, `cargo audit` and `cargo deny`, and shellcheck. A job that boots VMs with a part of the integration suite is experimental and cannot fail the workflow.

A tag `v<version>`, which must match the version in `Cargo.toml`, makes `.github/workflows/release.yml` publish a GitHub release with `chvm-<version>-x86_64-linux-musl.tar.gz` and `SHA256SUMS`. `make dist` builds the same files in `dist/`.

## Writing New Tests

To add a new test suite:

1. Create `tests/NN_name.sh` with the next number
2. Source the helpers, start the suite, and end it with `test_end`:
   ```bash
   #!/bin/bash
   # NN_name.sh — What this covers
   # shellcheck source=tests/helpers.sh
   source "$(dirname "${BASH_SOURCE[0]}")/helpers.sh"

   test_start "NN — Suite Name"

   VM="${TEST_PREFIX}-name"
   require_vm "$VM" alpine:latest sleep 3600
   assert_output "exec prints hello" "hello" exec_in "$VM" echo hello

   test_end
   ```
3. Run it with `bash tests/run_tests.sh NN`

The runner automatically picks up new `[0-9]*.sh` and `[0-9]*.expect` files.
