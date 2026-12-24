# Architecture

## Overview

chvm is a MicroVM manager that bridges the gap between containers and full virtual machines. It provides a Docker-like CLI for running OCI container images inside Cloud Hypervisor microVMs, combining container usability with hardware-level VM isolation.

```
User CLI (chvm run alpine:latest echo hello)
  |
  v
+------------------+
|    chvm-cli      |  Command parsing, output formatting
+--------+---------+
         |
+--------v---------+
|    chvm-lib      |  Core orchestration
|  +-------------+ |
|  | VM Manager  | |  Lifecycle: create, start, stop, rm
|  +-------------+ |
|  | OCI Pull    | |  Image registry, cache, layer extraction
|  +-------------+ |
|  | Network     | |  TAP/bridge, NAT, port forwarding
|  +-------------+ |
|  | Storage     | |  Block device, virtiofs, volume mounts
|  +-------------+ |
|  | Hypervisor  | |  Cloud Hypervisor process + REST API
|  +-------------+ |
|  | Vsock       | |  Host-guest communication proxy
|  +-------------+ |
+--------+---------+
         |
   Cloud Hypervisor (VMM)
         |
+--------v---------+
|   Guest VM       |
|  +-------------+ |
|  | chvm-init   | |  PID 1: boot, network, modules, vsock
|  +-------------+ |
|  | User Process| |  The command the user asked to run
|  +-------------+ |
+------------------+
```

## Workspace Structure

The project is a Cargo workspace with three crates:

```
chvm/
  Cargo.toml              # Workspace root
  crates/
    chvm-cli/             # Binary crate - CLI frontend
    chvm-lib/             # Library crate - all core logic
    chvm-init/            # Binary crate - guest init process
  tests/                  # Integration test suite (shell scripts)
  docs/                   # Documentation
```

### chvm-cli

The CLI binary. Uses clap derive macros for argument parsing, then delegates to `chvm-lib` for all operations. Handles output formatting (tables, JSON, colors) and terminal interaction (attach mode).

```
chvm-cli/src/
  main.rs           # Entry point, dispatch to command handlers
  cli.rs            # Clap definitions for all commands
  commands/
    mod.rs          # Shared utilities
    run.rs          # Create+start, foreground/detached modes
    create.rs       # Create VM without starting
    start.rs        # Start a created/stopped VM
    stop.rs         # Stop a running VM
    rm.rs           # Remove a VM
    exec.rs         # Execute command in running VM
    attach.rs       # Interactive shell in running VM
    pull.rs         # Pull OCI image
    list.rs         # List VMs (aliases: ps, ls)
    logs.rs         # Show the output of a VM
    console_log.rs  # Read a console log while it grows
    console.rs      # Serial rescue console
    stats.rs        # Resource usage
    events.rs       # State transition history
    login.rs        # Registry login and logout
    inspect.rs      # Show VM state as JSON
    images.rs       # List and remove cached images
    member.rs       # The commands of chvm group members, without root
    prune.rs        # Remove all stopped and failed VMs
    doctor.rs       # System requirements check, garbage collection
    setup.rs        # Setup data directory, group, kernel
    kernel.rs       # Kernel management subcommands
    version.rs      # Version info
```

### chvm-lib

The core library. All VM management logic, OCI operations, networking, storage, and hypervisor integration. No CLI concerns -- pure library code.

```
chvm-lib/src/
  lib.rs            # Module declarations
  config.rs         # Global Config (from /var/lib/chvm/config.json)
  error.rs          # ChvmError enum with thiserror
  disk.rs           # Data disks: names, mount paths, creation and listing
  paths.rs          # Directory layout (/var/lib/chvm/*), its permissions and safety
  permissions.rs    # Root and `chvm` group: checks, file access
  public.rs         # Summaries of VMs and images for the `chvm` group
  utils.rs          # Shared utilities (user home, atomic writes, file locks, processes)
  vm/
    state.rs        # All state/config structs (VmConfig, RuntimeState, NetworkMode enum, etc.)
    fsm.rs          # Allowed state transitions
    store.rs        # State files on disk and their locks
    lan.rs          # LAN mode: options, guest parameters, asking for the address
    builder.rs      # VmBuilder: merges CLI args + image config + defaults
    manager.rs      # VmManager: create, start, stop, rm, list, exec, attach
    manager/disks.rs # Which VM holds which data disk
    command.rs      # Whether the command of a new VM exists in its image
    cleanup.rs      # Release virtiofsd processes and mounts of a VM
  hypervisor/
    api.rs          # Cloud Hypervisor REST API client (Unix socket)
    cmdline.rs      # Kernel command line builder with base64 encoding
    process.rs      # CH process launch, discovery, lifecycle
    usage.rs        # CPU and memory use of the CH process
  kernel/
    manager.rs      # Kernel selection, capability detection
    extract.rs      # Extraction of vmlinux from the host's kernel image
    memory.rs       # How much memory a kernel needs
  network/
    mod.rs          # Documentation of the complete firewall rule set
    traits.rs       # NetworkBackend trait
    bridge.rs       # Linux bridge + shared rules
    tap.rs          # TAP device backend
    mycelium.rs     # Mycelium overlay network backend
    lan.rs          # LAN mode: a TAP on a bridge of the host, and its filters
    mycelium_host.rs # A second NIC on the host's mycelium node (mycelium-host)
    rules.rs        # iptables and ebtables rules
    ports.rs        # Port forward validation and conflicts between VMs
    host_ports.rs   # Ports used by other programs, and holding published ones
    ownership.rs    # Record of what a VM owns, and its removal
    gc.rs           # Garbage collection for `doctor --gc`
    exec.rs         # Running ip, iptables and ebtables
  oci/
    pull.rs         # OCI image pull from registry
    docker_import.rs # Import from the local Docker or Podman
    auth.rs         # Credentials in Docker's config.json
    cache.rs        # Image cache with index
    registry.rs     # Reference normalization
    digest.rs       # sha256/sha512 verification
    limits.rs       # Limits on image size and entries
    layer.rs        # Tar layer extraction with whiteout handling
    root_dir.rs     # File access confined to a rootfs
    image_config.rs # OCI image config parsing
  storage/
    traits.rs       # StorageBackend trait
    block.rs        # Virtio-block backend
    overlay.rs      # Per-VM qcow2 overlays
    base_key.rs     # Key in the name of shared base images
    publish.rs      # Atomic publishing of finished images
    virtiofs.rs     # Virtio-FS backend and volumes with virtiofsd
    image.rs        # ext4 image creation, init/module injection
  vsock/
    protocol.rs     # Vsock protocol constants and message types
    proxy.rs        # Host-side vsock proxy for exec/attach/shutdown
  console/
    mod.rs          # Serial console client
    exit_code.rs    # Exit code marker in the console log
    records.rs      # Tell output of the command from boot messages
  terminal.rs       # Raw mode and size of the local terminal
```

### chvm-init

The guest init process. Compiled statically with musl (`x86_64-unknown-linux-musl`) so it works inside any Linux guest regardless of libc. Runs as PID 1 and bootstraps the guest environment.

```
chvm-init/src/
  main.rs            # Boot sequence orchestration
  cmdline_parser.rs  # Parse base64-encoded config from /proc/cmdline
  disks.rs           # Mount data disks and volumes in order, unmount the disks
  devices.rs         # Create /dev nodes (null, zero, random, etc.)
  exec_handler.rs    # Handle requests over vsock: exec, shell, input, shutdown
  helpers.rs         # Shared utilities (binary lookup, env setup, modules)
  mounts.rs          # Mount proc, sys, dev, tmpfs, virtiofs volumes
  mycelium.rs        # Start and restart mycelium daemon in guest
  dhcp.rs            # DHCP client of LAN mode
  mycelium_link.rs   # The second NIC of mycelium-host
  network.rs         # Configure eth0, IP, gateway, DNS
  process.rs         # Spawn processes and collect their exit status
  pty.rs             # Pseudo-terminals
  root_resize.rs     # Grow the ext4 root to the size of its disk
  rootfs.rs          # Mount virtiofs rootfs + switch root
  serial_console.rs  # Rescue shell on /dev/ttyS0
  signal.rs          # Zombie reaping, poweroff
  user.rs            # Resolve the workload's user in the guest
  vsock_server.rs    # AF_VSOCK listener on port 1024
  workload.rs        # Standard streams of the command, its output in the console log
```

## Data Flow

### VM Creation

```
chvm run -d --name myvm -e FOO=bar -p 8080:80 alpine:latest sleep 3600
```

1. **Image resolution**: Check `ImageCache` for "alpine:latest". If not cached, pull from Docker Hub -- normalize reference, resolve multi-arch manifest (linux/amd64), stream layers to disk (avoiding buffering entire layers in memory). Manifest, config and layers are verified against their digests.

2. **Rootfs extraction**: Extract OCI layers in order to `/var/lib/chvm/images/<digest>/rootfs/`, handling whiteout files for layer deletions. The directory is built under a temporary name and renamed when complete.

3. **VM configuration**: `VmBuilder` merges CLI arguments with OCI image config (entrypoint, cmd, env, workdir, user) and global defaults. Generates a UUID-based VM ID, random MAC address, and vsock CID (FNV-1a hash of VM ID across the full 32-bit CID space).

4. **Kernel cmdline**: Encode the command (`sleep 3600`), environment (`FOO=bar`), and working directory as base64 in the kernel command line parameters, readable by `chvm-init` inside the guest.

5. **State persistence**: Write `RuntimeState` as JSON to `/var/lib/chvm/vms/<id>/state.json` with status `Created`.

### VM Start

0. **Lock and clean**: Take the VM's operation lock, end a hypervisor and release storage and network that a crashed run may have left.

1. **Storage preparation**: For virtiofs, mount an overlay over the image's prepared rootfs and launch `virtiofsd` on it. For block, build the image's ext4 base if it does not exist yet, and create the VM's qcow2 overlay on its first start. `chvm-init`, the kernel modules (vsock, virtiofs) and, for mycelium, the `mycelium` binary are part of the prepared rootfs and the base.

2. **Network setup**: Create a TAP device, attach to the `chvm0` bridge, allocate an address from 192.168.200.0/24 that no active VM has, pin the guest to it, enable NAT and configure iptables DNAT rules for port forwards. Everything created is recorded in the VM's state, and on teardown exactly that is removed.

3. **Volume preparation**: For each `-v` mount, launch a separate `virtiofsd` instance with a unique tag on the host directory. A volume that fails makes the start fail.

4. **Cloud Hypervisor launch**: Spawn the process in its own session, with only its API socket and log file as arguments, and describe the VM over that socket (`vm.create`, `vm.boot`). Its PID is saved at once, so that an interrupted start can be cleaned up. The start succeeds when `vm.info` reports the VM as running; if the process exits or 30 seconds pass, it is killed, everything is released, and the VM is `Failed`.

5. **State update**: Update status to `Running`.

### Inside the Guest (chvm-init boot)

1. Mount essential filesystems (proc, sys, dev, tmpfs)
2. Create device nodes (/dev/null, /dev/zero, etc.)
3. Mount rootfs, unless the kernel already did
4. Parse the kernel cmdline, grow the ext4 root if its disk has grown
5. Load kernel modules (vsock, virtiofs) via `init_module` syscall
6. Start the zombie reaper
7. Start the vsock server (port 1024) and the serial rescue shell on /dev/ttyS0 -- before networking, so that they work even if it hangs or fails
8. Configure network (bring up eth0, set IP/gateway, write resolv.conf)
9. Mount any virtiofs volumes
10. Start mycelium daemon if configured
11. Execute the user's command as the requested user, on pipes or a PTY, and copy its output to the console log
12. On exit, end all processes, unmount, report the exit code on the console and power off

### Exec Path

```
chvm exec myvm ls /
  |
  v
Host proxy connects to VM's vsock Unix socket
  |
  v
Sends "CONNECT 1024\n" to CH vsock proxy
  |
  v
CH forwards to guest AF_VSOCK port 1024
  |
  v
Guest exec_handler accepts only the host (CID 2), receives a JSON request
  |
  v
Spawns process, watches its output, its exit and the connection together
  |
  v
Streams stdout and stderr back as binary frames, then a frame with the exit code.
With -i, frames with stdin and changes of the window size come the other way
```

### Attach Path

The same as `chvm exec -it`, except that the guest chooses the shell (bash, ash or sh) and the host watches the input for `Ctrl+P, Ctrl+Q`.

### Output and Input of the Command

```
command --pipes or PTY--> chvm-init --records--> hvc0 --> console.log --> chvm run, chvm logs
command <--pipe or PTY--- chvm-init <--vsock port 1024--- chvm run -i
```

**Output** takes the way through the log, also for a foreground `chvm run`, which reads the file as it grows. The log is thus complete whether or not anyone reads, and a slow or killed client cannot hold up the command. `chvm-init` marks what the command writes as records, see [components](components.md#console-log), so that `run` and `logs` can tell stdout, stderr and boot messages apart. At the end it copies what is left in the pipes before it powers off. A background process that keeps them open does not delay that.

**Input** needs a live connection. `chvm run -i` opens a vsock session for it, with flow control: if the command does not read, chvm stops reading its own stdin. When the client goes away the command sees the end of its input; with `-t` its terminal stays open.

### Stop Path

`chvm stop` gets less gentle step by step, and moves on as soon as the hypervisor has exited:

1. Ask the guest over vsock port 1024 to shut down (up to 3 seconds for the acknowledgement). `chvm-init` sends SIGTERM to the command (also SIGHUP if it has a terminal and ignores SIGTERM, as an interactive shell does), and SIGKILL when most of the `--time` is used up, then powers off as usual.
2. Wait for the hypervisor to exit, for `--time` seconds (default 20).
3. `vmm.shutdown` through the API (5 seconds). The guest gets no more notice, but the hypervisor closes its disk images.
4. SIGTERM to the hypervisor (3 seconds), then SIGKILL (5 seconds).

`--time 0` and `chvm rm -f` start at step 3. Network, `virtiofsd` processes and mounts are released only when the hypervisor is gone. If it survives even SIGKILL, the VM is `Failed` and keeps them.

### Serial Rescue Console Path

The vsock paths above depend on guest init having booted far enough to accept vsock connections. For the case where it hasn't, every VM also gets a serial rescue console:

1. chvm configures the serial port of every VM as a PTY. CH allocates a PTY and reports the slave path through its API socket (`vm.info` → `config.serial.file`).
2. The kernel cmdline carries `console=ttyS0 console=hvc0`: kernel messages and panics go to both consoles, while `/dev/console` (output of guest init and the command, and therefore `chvm logs`) stays on the virtio console (hvc0), because the kernel opens the *last* `console=` parameter as `/dev/console`.
3. chvm-init spawns a `/bin/sh` session leader with its stdio on `/dev/ttyS0`, right after the vsock server and before networking. It is pure best-effort: if `/dev/ttyS0` is missing or the spawn fails, boot continues with a warning.
4. `chvm console <vm>` resolves the VM's `api.sock`, asks the VMM for the PTY path, puts the local terminal in raw mode, and splices stdin ↔ PTY. A lock on the PTY allows one client per VM. `Ctrl+Q` detaches; a PTY read returning EIO (VM shut down) exits cleanly and restores the terminal.

So even with broken guest init, broken networking, or a dead vsock server, `chvm console` yields kernel logs up to the failure point plus a root shell for repair.

## State Machine

```
        create
          |
          v
      +---------+   start fails
      | Created | -------------------------+
      +----+----+                          |
           |                               |
         start                             |
           |                               v
           v            crash         +---------+
      +---------+ ------------------> | Failed  |
      | Running |                     |         |
      |         | <------------------ |         |
      +---------+       start         +---------+
        |     ^                            ^
   stop |     | start                      |
   exit v     |                            |
      +---------+      start fails         |
      | Stopped | -------------------------+
      +---------+

      rm (not running) or rm -f (any state) -> deleted from disk
```

States (from `VmState` enum):
- `Created` -- VM config written, not yet started
- `Running` -- Cloud Hypervisor process is alive
- `Stopped` -- The VM was stopped, or its command exited, with any exit code
- `Failed` -- The VM could not start, or it ended without a requested stop or a reported exit code: the hypervisor crashed or was killed, or the guest kernel or init failed

Transitions (`vm/fsm.rs` rejects all others):
- `Created`, `Stopped`, `Failed` `-> Running`: `chvm start` or `chvm run`
- `Created`, `Stopped` `-> Failed`: the start failed
- `Running -> Stopped`: `chvm stop`, or the command exited
- `Running -> Failed`: crash, noticed by the next chvm command that looks at the VM
- Any state -> deleted: `chvm rm` (not running) or `chvm rm -f` (force, any state)

The last 32 transitions are kept with their reasons; see `chvm events`.

There is no "Removed" state -- `chvm rm` deletes the VM's state directory from disk entirely.

## State Persistence

Each VM's state is stored as a JSON file:

```
/var/lib/chvm/vms/<vm-id>/
  state.json          # RuntimeState (config, status, PIDs, timestamps, transitions)
  rootfs.qcow2        # Block backend: overlay on the image's base
                      #   (rootfs.img, a full copy, without qemu-img)
  storage/            # Virtiofs backend: overlay, socket, virtiofsd.log
  mount-N/            # Volumes: socket of each virtiofsd
  api.sock            # Cloud Hypervisor API socket
  vsock.sock          # Cloud Hypervisor vsock proxy socket
  console.log         # Guest output (virtio console)
  cloud-hypervisor.log
  cloud-hypervisor.stderr.log
  *.log.1             # Logs of the previous run
```

The `StateStore` in `VmManager` scans all VM directories on startup, loads their `state.json` files, and reconciles with actual process state. A hypervisor is recognised by its `--api-socket` argument, not just by its PID, which another process may have by then. A state file that cannot be read is shown as `unreadable` by `chvm list`.

### Locking

There is no daemon, so chvm processes coordinate through files:

- `vms/.locks/<id>.lock` is held for a whole start, stop or remove. A second operation on the VM waits up to 30 seconds (stop and rm: 90), then fails.
- `vms/.locks/state-<id>.lock` is held while the state file is written or deleted.
- `vms/.global.lock` is held while a VM is created or an image removed, `vms/.network-allocation.lock` while an address and host ports are handed out.

A data disk has no lock of its own. Before a VM with disks is started, chvm takes `.global.lock`, checks that no VM which shares one has a cloud-hypervisor or is being started (its op lock is held), and writes `start_in_progress` to its own state: that record is the reservation. `disk rm` and `create` hold the same lock, so a disk cannot disappear from under a new VM.

Reading needs no lock: `state.json` is replaced atomically. The lock files stay in place.

### Public Copies

Members of the `chvm` group cannot read `vms/` and `images/`. Whenever root writes a state file or the image index, it also writes, under the same lock, what the group may know:

```
/var/lib/chvm/public/
  vms/<id>.json       # VmSummary: RuntimeState without secrets
  logs/<id>.log       # Hard link to vms/<id>/console.log
  images.json         # The cached images
```

Without root, `list`, `inspect`, `logs`, `events` and `images` use only these files and never create a `VmManager`. Root never reads them to decide anything; it only compares them at startup, to write again what an interrupted command left outdated. A summary may say `running` after the hypervisor is gone, as only root can record that. Readers check the process and the end of the log, and show the actual status.

## Key Design Decisions

### Kernel cmdline as config transport

Guest configuration (command, environment, working directory, network config, mount info) is encoded in the kernel command line, as base64 where it is free text. This avoids needing a secondary config channel -- the guest init reads `/proc/cmdline` immediately on boot. The price is a limit of 2047 bytes, and that every process in the guest can read the values. They are not visible on the host: cloud-hypervisor gets its configuration, the kernel command line included, over its API socket, which only root can use.

### vsock for host-guest communication

Instead of network-based protocols, chvm uses virtio-vsock (a VM-to-host socket transport) for exec and attach operations. This works regardless of network configuration and provides a direct, low-latency channel.

### Custom kernel with built-in drivers

chvm includes a build script (`scripts/build-kernel.sh`) that produces a minimal ~23MB kernel with `CONFIG_MODULES=n`. All required drivers (vsock, virtiofs, TUN, IPv6, virtio-PCI) are compiled directly into the kernel. This eliminates the need to inject kernel modules into the rootfs image and leaves no modules to load during guest boot, resulting in faster startup and a simpler boot path.

### VirtioFS as default storage

The virtiofs backend creates an overlay filesystem over the cached rootfs and serves it via virtiofsd. The kernel boots with `root=rootfs rootfstype=virtiofs`, mounting the virtiofs share directly as root. There is no disk image to build or size. This requires a kernel with `CONFIG_FUSE_FS=y` and `CONFIG_VIRTIO_FS=y` — the custom kernel has these built-in, while the host-extracted kernel typically does not. If the kernel or `virtiofsd` is missing, chvm falls back to the block backend, which `chvm doctor` reports, unless virtiofs was asked for explicitly.

### Block device as alternative storage

The block backend boots from an ext4 disk with `root=/dev/vda`. It needs no daemon, exposes no host filesystem to the guest, and works with any kernel that has virtio-blk and ext4. VMs of the same image share a read-only base disk, and each has a qcow2 overlay on it. The name of the base contains a hash of everything injected into it, so a changed `chvm-init` leads to a new base for new VMs instead of altering one that existing overlays depend on.

### Static musl init binary

The `chvm-init` binary is compiled with the `x86_64-unknown-linux-musl` target for static linking. This ensures it works inside any Linux guest rootfs, regardless of whether the guest uses glibc, musl, or has no libc at all.

### Trait-based backends

Network and storage use trait-based backends (`NetworkBackend`, `StorageBackend`), allowing clean separation between TAP/mycelium networking and block/virtiofs storage.
