# Component Design

Detailed design documentation for each subsystem in chvm.

## VM Manager

**File:** `crates/chvm-lib/src/vm/manager.rs`

The VM Manager is the central orchestrator. It owns the `StateStore` (in-memory map of all VM states), delegates to storage/network backends, and manages the Cloud Hypervisor process lifecycle.

### StateStore

**File:** `crates/chvm-lib/src/vm/store.rs`

An in-memory map from VM IDs to their state, loaded from `/var/lib/chvm/vms/*/state.json`. State files are replaced atomically, and a removed VM is never written back. The manager reconciles with reality: if a VM is marked `Running` but its hypervisor is gone, it becomes `Stopped` if the guest reported an exit code, and `Failed` otherwise.

Operations are serialized with lock files, see [Locking](architecture.md#locking).

### VM Identification

VMs are identified by:

- **ID**: First 12 characters of a UUID v4 (e.g., `a1b2c3d4e5f6`)
- **Name**: User-provided or defaults to the ID

Both `chvm stop myvm` (by name) and `chvm stop a1b2c3d4e5f6` (by ID) work. A unique prefix of the ID works too.

### Lifecycle Operations

| Method     | Description                                                          |
| ---------- | -------------------------------------------------------------------- |
| `create()` | Resolve image, build config, persist state as Created                |
| `start()`  | Prepare storage, setup network, launch CH, update to Running         |
| `stop()`   | Ask the guest, then the VMM, then kill; teardown network+storage, update to Stopped |
| `remove()` | Force stop if requested, teardown, delete VM directory and state     |
| `list()`   | Return all states, optionally filtered by running                    |
| `prune()`  | Remove all Stopped and Failed VMs                                    |
| `exec()`   | Run a command over vsock port 1024, relay its streams                |
| `attach()` | The same with a shell in a terminal                                  |

The stop sequence and its timeouts are described in [Architecture](architecture.md#stop-path).

---

## VM Builder

**File:** `crates/chvm-lib/src/vm/builder.rs`

The builder merges configuration from three sources with clear precedence:

```
CLI arguments > OCI image config > Global defaults
```

### Configuration Merge Rules

| Field       | CLI          | Image Config      | Default                                  |
| ----------- | ------------ | ----------------- | ---------------------------------------- |
| Command     | `cmd` args (replace both) | Entrypoint + Cmd | `/bin/sh`                    |
| User        | `--user`     | Config.User       | root                                     |
| Env vars    | `-e NAME[=VAL]` (per variable) | Config.Env | PATH, HOME, TERM                 |
| Working dir | `--workdir`  | Config.WorkingDir | `/`                                      |
| vCPUs       | `--cpus`     |                   | `config.default_vcpu` (1)                |
| Memory      | `--memory`   |                   | `config.default_memory_mb` (512)         |
| Network     | `--network`  |                   | `config.default_network_mode` (tap)      |
| Storage     | `--storage`  |                   | `config.default_storage_backend` (virtiofs) |

### MAC Address Generation

Random MAC with OUI prefix `52:54:00` (QEMU/KVM convention):

```
52:54:00:XX:XX:XX
```

### Vsock CID Generation

Derived from the VM ID using FNV-1a hash, mapped to range 3..`u32::MAX-1` (CID 0-2 are reserved, `u32::MAX` is `VMADDR_CID_ANY`):

```rust
let mut hash: u32 = 0x811c9dc5; // FNV offset basis
for b in vm_id.bytes() {
    hash ^= b as u32;
    hash = hash.wrapping_mul(0x01000193); // FNV prime
}
let cid = (hash % (u32::MAX - 3)) + 3;
```

---

## OCI Image System

### Registry Client

**File:** `crates/chvm-lib/src/oci/pull.rs`

Uses the `oci-distribution` crate for registry communication. Supports Docker Hub, GHCR, and other OCI-compliant registries. Credentials are resolved from `~/.docker/config.json` (managed via `chvm login`); anonymous access is used when no credentials are found. Layers are downloaded via streaming (not buffered in memory) to keep memory usage low for large images.

**Verification** (`digest.rs`): the manifest, the config, every layer, and layers reused from the cache are checked against their sha256 or sha512 digests; other algorithms are refused. A download stops at the size its descriptor declares.

**Local fallback** (`docker_import.rs`): if the registry does not have the image or denies access, it is imported from the local Docker or Podman, with the same checks.

**Reference normalization** (`registry.rs`):

- `alpine` -> `docker.io/library/alpine:latest`
- `user/repo` -> `docker.io/user/repo:latest`
- `ghcr.io/user/repo:v1` -> unchanged
- `localhost:5000/image` -> `localhost:5000/image:latest` (a first component that is `localhost` or contains `.` or `:` is a registry)

**Multi-architecture resolution**: Configures a platform resolver for `linux/amd64` to handle ImageIndex manifests that contain multiple architectures.

### Image Cache

**File:** `crates/chvm-lib/src/oci/cache.rs`

```
/var/lib/chvm/images/
  index.json                    # CacheIndex: digest -> CachedImage metadata
  <digest>/
    layer-0-<hash>.tar.gz      # Downloaded layer archives
    layer-1-<hash>.tar.gz
    rootfs/                     # Extracted filesystem
      bin/
      etc/
      usr/
      ...
    prepared-rootfs-<base|mycelium>-v3/  # The same with chvm-init etc. (virtiofs backend)
    rootfs-<key>.ext4.img       # Shared base disk (block backend)
```

The `CacheIndex` maps image digests to metadata (refs, size, layer paths, rootfs path, image config). Lookup supports both digest and reference string.

`ensure_rootfs()` extracts layers if the rootfs directory doesn't exist yet. Layers are applied in order, with OCI whiteout file handling for deletions between layers. The tree is built under a lock in a temporary directory and renamed when it is complete.

### Layer Extraction

**File:** `crates/chvm-lib/src/oci/layer.rs`

Extracts OCI layers, detecting compression format by magic bytes (gzip: `0x1f8b`, zstd: `0x28b52ffd`, otherwise plain tar). Handles two types of OCI whiteout files:

- `.wh..wh..opq` -- Opaque whiteout: hide everything that lower layers have in the parent directory
- `.wh.<name>` -- Delete the specific file/directory `<name>` from previous layers

Every path is resolved inside the rootfs (`root_dir.rs`), so neither `..` nor symlinks or hard links lead to host files. Device nodes and fifos are skipped; any other entry that cannot be extracted is an error. The size and number of entries of an image are limited, see `CHVM_MAX_IMAGE_BYTES` and `CHVM_MAX_IMAGE_ENTRIES`.

---

## Hypervisor Integration

### Cloud Hypervisor API

**File:** `crates/chvm-lib/src/hypervisor/api.rs`

Communicates with Cloud Hypervisor via its REST API over a Unix domain socket. Uses hyper 1.x with `tokio::net::UnixStream` for UDS transport.

| Endpoint                  | Method | Purpose                   |
| ------------------------- | ------ | ------------------------- |
| `/api/v1/vmm.ping`        | GET    | Liveness check            |
| `/api/v1/vm.info`         | GET    | VM state, serial PTY path |
| `/api/v1/vm.counters`     | GET    | Counters for `chvm stats` |
| `/api/v1/vmm.shutdown`    | PUT    | End the VMM (forced stop) |

### Process Management

**File:** `crates/chvm-lib/src/hypervisor/process.rs`

**Binary discovery** (in order):

1. `CHVM_CH_BIN` environment variable
2. `cloud_hypervisor_bin` in config.json
3. `cloud-hypervisor` in `PATH`
4. `/usr/local/bin/cloud-hypervisor`
5. `/usr/bin/cloud-hypervisor`

**Launch.** The command line of Cloud Hypervisor, which every user of the host can read, only says where its sockets and logs are:

```
cloud-hypervisor --api-socket <vm_dir>/api.sock --log-file <vm_dir>/cloud-hypervisor.log
```

The VM is then described and booted over the API socket, which only root can use (`PUT /api/v1/vm.create`, then `vm.boot`). The kernel command line, with the command and the environment, is part of that description:

```
payload  { kernel, cmdline }
cpus     { boot_vcpus, max_vcpus }
memory   { size, shared: true }
disks    [ { path, image_type: "Qcow2", backing_files: true } ]   # block backend
fs       [ { tag, socket } ]                                      # virtiofs root and volume mounts
net      [ { tap, mac } ]
console  { mode: "File", file: <vm_dir>/boot/console.log }
serial   { mode: "Pty" }
vsock    { cid, socket: <vm_dir>/vsock.sock }
```

Cloud Hypervisor runs in its own session, so `Ctrl+C` in the terminal does not reach it. Its PID is persisted before anything else, then the launcher waits until `vm.info` reports the state `Running`. If the process exits first, or 30 seconds pass, it is killed and the end of its output is part of the error.

`boot/` is a directory with a symlink to `console.log` that is removed once the VM runs. A guest kernel panic makes the guest reset (`panic=1`), Cloud Hypervisor tries to boot it again, cannot open the console file and exits. A crashed guest thus ends its VM instead of rebooting forever.

### Kernel Command Line

**File:** `crates/chvm-lib/src/hypervisor/cmdline.rs`

Builds the kernel command line string. Uses a fluent builder pattern:

```rust
KernelCmdlineBuilder::new()
    .console("hvc0")
    .root_device("/dev/vda")
    .rw()
    .init("/chvm-init")
    .cmd(&["sleep", "3600"])     // base64-encoded
    .env(&["FOO=bar"])           // base64-encoded
    .working_dir("/app")
    .build()
```

Commands and environment variables are base64-encoded with null-byte separators to survive kernel cmdline tokenization:

```
chvm.cmd=c2xlZXAAMzYwMA==
chvm.env=Rk9PPWJhcg==
```

The whole line must fit into 2047 bytes, which is checked when a VM is created and started. The parameters are listed under [Configuration Parsing](#configuration-parsing). Some are only known at start and appended by the VM manager:

- `chvm.ip=192.168.200.2/24` -- Guest IP
- `chvm.gw=192.168.200.1` -- Gateway
- `chvm.dns=192.168.1.1` -- DNS servers
- `chvm.mycelium_peer=tcp://...,tcp://...` -- Mycelium peers
- `chvm.myc6=<address>,<mac>,<mtu>` -- The second NIC of `mycelium-host`
- `chvm.mounts_b64=...` -- Volume mount mappings

---

## Network Backends

### NetworkBackend Trait

**File:** `crates/chvm-lib/src/network/traits.rs`

```rust
#[async_trait]
pub trait NetworkBackend: Send + Sync {
    fn name(&self) -> &str;
    async fn setup(&self, config: &SetupConfig) -> Result<NetworkResult>;
    async fn setup_with(&self, config: &SetupConfig, options: &SetupOptions) -> Result<NetworkResult>;
    async fn teardown(&self, config: &TeardownConfig) -> Result<()>;
}
```

A setup that fails rolls back what it already did. `NetworkResult` contains a `NetworkOwnership` record (`ownership.rs`) with the TAP device and the exact rules created for the VM. It is saved in the VM's state, and `teardown_owned` removes precisely that. What cannot be removed stays in the record for `chvm doctor --gc`. `teardown` is the fallback for VMs without a record, and goes by the rules' tags.

### TAP Backend

**File:** `crates/chvm-lib/src/network/tap.rs`

Setup:

1. Ensure bridge `chvm0` and the shared rules exist (creates or repairs them)
2. Create TAP device `tap-<first 8 characters of the ID>`
3. Attach TAP to bridge, as an isolated port, and bring it up
4. Pin the VM's MAC and IP address to the TAP (ebtables)
5. Setup port forwarding rules (iptables)

The address is chosen by the VM manager, under a lock: the first one in `192.168.200.2-254` that no other active VM has.

Teardown removes the VM's rules and deletes the TAP device.

### Bridge Setup

**File:** `crates/chvm-lib/src/network/bridge.rs`

Creates and configures the host bridge `chvm0` with the address `192.168.200.1/24`, enables IP forwarding, and installs the rules all VMs share: masquerading for traffic that leaves the subnet, and a `CHVM-FWD-chvm0` chain that decides what is forwarded from and to guests. Fails if the host has a route that overlaps the subnet.

The complete rule set, with every packet path, is documented in `crates/chvm-lib/src/network/mod.rs`; [Security](security.md#network-isolation) has a summary. Rules carry a comment, `chvm-bridge:chvm0` for shared ones and `chvm:<vm-id>` for those of a VM.

### Port Forwarding

For each `-p HOST:GUEST` mapping:

1. **PREROUTING DNAT**: Traffic to the host port on a local address -> guest IP:guest port
2. **OUTPUT DNAT**: The same for connections from the host itself, including to `127.0.0.1`
3. **POSTROUTING MASQUERADE**: For connections from `127.0.0.1` and from other guests, so that replies come back through the host
4. **CHVM-PUB-chvm0 ACCEPT**: Lets the forwarded connection through to the guest

A start is refused if a program of the host listens on the port. While the VM runs, its hypervisor process holds a socket on it, so that no program takes it later.

Connections to `127.0.0.1` need `route_localnet` on the bridge. It is set when the first port is published, together with rules that drop packets with loopback addresses arriving from any other interface.

### Mycelium Backend

**File:** `crates/chvm-lib/src/network/mycelium.rs`

Extends TAP networking by passing mycelium peer addresses to the guest via kernel cmdline (`chvm.mycelium_peer=`). Used only when asked for with `--network mycelium` or by the config. During storage preparation, when the network mode is `mycelium`, the `mycelium` binary is injected into the guest rootfs at `/usr/bin/mycelium`. The guest init starts the mycelium daemon, and restarts it if it exits. It creates a TUN interface with a globally-unique IPv6 address.

`chvm inspect --check-mycelium-health` probes the guest (via vsock exec) for its mycelium IPv6 address and process, and updates `network_state.mycelium_ip` and `network_state.mycelium_health`. Until then, `mycelium_ip` is `null`.

### Mycelium-Host Backend

**File:** `crates/chvm-lib/src/network/mycelium_host.rs`

TAP networking plus a routed TAP `tap6-<id>` for one address of the host node's /64: `ip6tables` and `iptables` rules, a `/128` route, and a policy rule with a routing table of its own that sends the VM's overlay traffic to the chosen node's TUN. The module's comment has the full rule set. `--check-mycelium-health` checks that the host's node still owns the address and that the guest has it.

The binary is searched like [chvm-init](user-guide.md#helper-binaries).

### LanNetwork

**File:** `crates/chvm-lib/src/network/lan.rs`

For `--network lan`: adds the VM's TAP to a bridge that the host already has, with per-VM `ebtables` filters and, where `br_netfilter` is active, rules accepting its frames in `FORWARD`. It changes nothing else about the bridge. In the guest, `chvm-init` gets the address with its own DHCP client (`dhcp.rs`), and tells the host over vsock which one it has. See [Security](security.md#lan-mode).

---

## Storage Backends

### StorageBackend Trait

**File:** `crates/chvm-lib/src/storage/traits.rs`

```rust
#[async_trait]
pub trait StorageBackend: Send + Sync {
    fn name(&self) -> &str;
    async fn prepare(&self, config: &PrepareConfig) -> Result<StorageResult>;
    async fn cleanup(&self, vm_id: &str) -> Result<()>;
}
```

### Block Storage

**Files:** `crates/chvm-lib/src/storage/block.rs`, `overlay.rs`, `base_key.rs`, `image.rs`

The ext4 base is built once per image and shared by its VMs:

1. Calculate size: 1.5 times the content, with room for all inodes, minimum 512MB
2. Create a sparse file, format it with `mkfs.ext4` and mount it
3. Copy the rootfs
4. **Inject chvm-init** as `/chvm-init`, the kernel modules into `/lib/modules/`, and a static `busybox`, if there is one, into `/chvm-bin/`
5. **Inject mycelium** (if network mode is `mycelium`) as `/usr/bin/mycelium`
6. Unmount, make it read-only (`0444`) and rename it into place

It is named `images/<digest>/rootfs-<key>.ext4.img`. The key is a hash of the layout version and the contents of the injected files, so a different `chvm-init` or a mycelium VM gets its own base, and one that is in use never changes. Bases of `--rootfs` directories are in `/var/lib/chvm/base-images/`.

Each VM then gets `rootfs.qcow2`, an overlay on the base (`qemu-img create`). Without `qemu-img`, it gets a full copy, `rootfs.img`. `--disk-size` sets the size of this disk; the guest grows the filesystem to it at boot. A VM keeps its disk, and with it its `chvm-init`, until it is removed.

`chvm-init` and a requested `mycelium` must be found, or the start fails. See [Helper Binaries](user-guide.md#helper-binaries) for the search order. Injected files are written through paths resolved inside the rootfs, never through symlinks of the image.

Kernel modules injected:

- `vsock.ko` -- Core vsock support
- `vmw_vsock_virtio_transport_common.ko` -- Vsock transport commons
- `vmw_vsock_virtio_transport.ko` -- Virtio vsock transport
- `virtiofs.ko` -- VirtioFS filesystem support

Modules are found from `/lib/modules/<kernel-version>/kernel/` and decompressed from `.ko.zst`, `.ko.xz`, or `.ko.gz` as needed. One that is missing or unreadable is skipped, because it may be built into the kernel.

### VirtioFS Storage

**File:** `crates/chvm-lib/src/storage/virtiofs.rs`

Uses an overlay filesystem to provide a writable layer over the read-only cached rootfs:

```
lowerdir = /var/lib/chvm/images/<digest>/prepared-rootfs-base-v3/     (read-only)
upperdir = /var/lib/chvm/vms/<id>/storage/overlay/upper/  (writes go here)
workdir  = /var/lib/chvm/vms/<id>/storage/overlay/work/
merged   = /var/lib/chvm/vms/<id>/storage/overlay/merged/ (presented to virtiofsd)
```

The prepared rootfs is a copy of the image's rootfs with `chvm-init`, the modules and, in the `mycelium` variant, the mycelium binary. It is made once and not refreshed when those files change; removing the image removes it. With `--storage-quota`, `upper` and `work` are on a filesystem image of that size.

After mounting the overlay, virtiofsd is launched on the merged directory. The kernel cmdline is set to `root=rootfs rootfstype=virtiofs` (vs `root=/dev/vda` for block).

Launches virtiofsd:

```
virtiofsd --socket-path=<sock> --shared-dir=<merged> --cache=auto
```

**Volumes** do not use an overlay. Each gets its own virtiofsd with the host directory as `--shared-dir`, and `--readonly` for `:ro`. If the installed virtiofsd does not know that option, a read-only volume is refused.

virtiofsd processes are identified by their `--socket-path` argument when they are stopped, not by a recorded PID.

**Kernel requirement:** The guest kernel must have `CONFIG_FUSE_FS=y` and `CONFIG_VIRTIO_FS=y`. The custom kernel has both built-in. The host-extracted kernel typically lacks these.

Binary search order: `virtiofsd_bin` in config.json, `virtiofsd` in `PATH`, `/usr/libexec/virtiofsd`, `/usr/lib/virtiofsd`, `/usr/lib/qemu/virtiofsd`, `/usr/local/bin/virtiofsd`, `/usr/bin/virtiofsd`.

---

## Vsock Communication

### Architecture

```
Host                          Cloud Hypervisor              Guest VM
                              (vsock proxy)
chvm exec myvm ls /
  |
  +---> Unix socket ---------> vsock.sock ---------> AF_VSOCK port 1024
        "CONNECT 1024\n"                              vsock_server
        "OK <port>\n"                                   |
        JSON request      --------------------------->  exec_handler
        frame: stdout     <---------------------------    |
        frame: stderr     <---------------------------    |
        frame: exit code  <---------------------------  (process exited)
```

Cloud Hypervisor acts as a vsock-to-Unix-socket proxy. The host connects to the Unix socket and sends `CONNECT <port>\n`. CH forwards the connection to the guest's AF_VSOCK listener on that port. The guest accepts connections only from the host (CID 2). The host retries for up to 15 seconds while the guest boots.

### Protocol Details

There is one port, 1024. A connection starts with a request (JSON, one line):

```json
{ "cmd": ["ls", "/"], "env": ["FOO=bar"], "working_dir": "/tmp", "stdin": true, "tty": [24, 80] }
```

`stdin` says that the client will send input; without it the command gets `/dev/null`. `tty`, the window size, gives the command a terminal. `"shell": true` instead of `cmd` runs the first shell the guest has. With `"input": true` no command is started: what follows is the stdin of the VM's own command (`chvm run -i`).

After that, both sides send frames:

```
[1 byte type][4 bytes payload length, big endian][payload]
```

| Type | Payload |
| ---- | ------- |
| 1    | stdout, raw bytes |
| 2    | stderr, raw bytes |
| 3    | Exit code, 4 bytes big endian; the last frame |
| 4    | Error message, if the command could not be run |
| 5    | Shutdown acknowledged; no payload |
| 16   | From the host: stdin, raw bytes; no payload is its end |
| 17   | From the host: new window size, rows and columns, 2 bytes each, big endian |

A payload has at most 16 MiB. The command runs as root. If the client disconnects, the command gets SIGTERM (SIGHUP if it has a terminal), and SIGKILL 2 seconds later. The guest serves up to 64 sessions at a time.

`{"shutdown": true, "grace_ms": 20000}` in place of a command asks the guest to shut down within that time, see the [stop path](architecture.md#stop-path).

The host proxy provides `exec_command` and `interactive_shell` (connect the command to the streams of chvm), `provide_input` for the VM's own command, and `exec_capture` (captures output, used internally for mycelium probing).

### Console Log

**Files:** `crates/chvm-init/src/workload.rs`, `crates/chvm-lib/src/console/records.rs`

Everything the guest writes to hvc0 ends up in `console.log`. What the command wrote is in records of up to 2048 bytes, everything else is text of the kernel and init:

```
0x1e, 8 hex digits of the key, stream, 3 hex digits length, data
```

The stream is `O` for stdout, `E` for stderr and `F` for the reason why the command could not be started. The key is the one `chvm-init` prints at boot for the [exit code](#poweroff-sequence). A record is written in one piece, so a kernel message can only be between two of them. The length tells where a record ends, so output that looks like a record or an exit code is just data. Root in the guest can write to hvc0 itself and so forge its own log, as it could with any other; readers treat it as untrusted and never hold more than one record in memory.

---

## Guest Init (chvm-init)

**File:** `crates/chvm-init/src/main.rs`

The init process runs as PID 1 inside the guest. It bootstraps the entire guest environment.

### Boot Sequence

```
1. Set PATH
2. Mount essential filesystems (proc, sys, dev, devpts, tmpfs)
3. Create device nodes (/dev/null, zero, random, urandom, console, tty, net/tun)
4. Mount rootfs and switch to it, unless the kernel already did
5. Parse the kernel cmdline
6. Grow the ext4 root filesystem if its disk has grown
7. Load kernel modules (vsock, virtiofs via init_module syscall)
8. Start the zombie reaper
9. Start the vsock server (port 1024) and the serial rescue shell
10. Configure network (loopback, eth0, IP, gateway, DNS)
11. Mount volumes (virtiofs with tags from cmdline)
12. Start mycelium (if configured)
13. Set hostname to "chvm"
14. Resolve the user, execute the command, copy its output to the console log and wait for it
15. Power off
```

If the guest cannot run the command, it powers off with exit code 125 (init failed, or the user is unknown), 126 (not executable) or 127 (not found).

### Module Loading

Uses the `init_module` syscall directly (no `modprobe` or `insmod` dependency):

```rust
let data = std::fs::read("/lib/modules/vsock.ko")?;
libc::syscall(libc::SYS_init_module, data.as_ptr(), data.len(), "\0".as_ptr());
```

Modules must be loaded in dependency order: vsock -> transport_common -> transport -> virtiofs.

### Configuration Parsing

**File:** `crates/chvm-init/src/cmdline_parser.rs`

Reads `/proc/cmdline` and extracts `chvm.*` parameters. One that cannot be decoded is fatal.

| Parameter            | Encoding                | Purpose                    |
| -------------------- | ----------------------- | -------------------------- |
| `chvm.cmd`           | base64 (null-separated) | Command to execute         |
| `chvm.env`           | base64 (null-separated) | Environment variables      |
| `chvm.workdir`       | base64                  | Working directory          |
| `chvm.user`          | plain text              | User to run the command as (`USER[:GROUP]`) |
| `chvm.io`            | comma-separated         | `stdin`, `tty`, `client` (one will connect to provide input), `ROWSxCOLS` |
| `chvm.ip`            | CIDR notation           | Guest IP address           |
| `chvm.gw`            | IP address              | Gateway                    |
| `chvm.dns`           | comma-separated         | DNS servers                |
| `chvm.mycelium_peer` | comma-separated URLs    | Mycelium peers             |
| `chvm.mounts_b64`    | base64 (null-separated `tag=path`) | Volume mount mappings |
| `chvm.mounts`        | `tag=path,tag=path`     | The same for older `chvm-init`, left out if a path cannot be written this way |

### Zombie Reaping

The init process reaps child processes using a dedicated thread that waits for SIGCHLD with `sigtimedwait`, and looks every 5 seconds in case a signal was missed. All available zombie children are reaped in a non-blocking `waitpid` loop. The exit status of processes that init itself started through `process.rs` is passed on to whoever waits for them.

### Poweroff Sequence

**File:** `crates/chvm-init/src/signal.rs`

1. SIGTERM to all processes, SIGKILL after 3 seconds
2. Copy what is left of the command's output to the console
3. `sync()`, then unmount volumes and filesystems
4. Write `CHVM_EXIT_CODE=<key>:<n>` as the last line of the console, from which the host reads the command's exit code. It counts only with the random key that `chvm-init` wrote as `CHVM_EXIT_KEY=<key>` before anything else ran, so that output of the command cannot pass for it
5. Power off through sysrq: write `o` to `/proc/sysrq-trigger`
6. Fallback: `reboot(LINUX_REBOOT_CMD_POWER_OFF)` syscall

---

## Kernel Management

**File:** `crates/chvm-lib/src/kernel/manager.rs`

### Kernel Selection

Resolution order:

1. Explicit `--kernel` flag
2. `config.kernel_path`
3. `/var/lib/chvm/kernels/vmlinux` (default symlink), unless it is known to lack what the VM needs
4. For mycelium: `/var/lib/chvm/kernels/vmlinux-mycelium`
5. The newest `/var/lib/chvm/kernels/vmlinux-chvm-*`
6. For mycelium: `/var/lib/chvm/kernels/vmlinux-host`, or extract the running host kernel
7. Any other kernel there

For mycelium, IPv6 and TUN support are required.

### Host Kernel Extraction

Extracts the uncompressed vmlinux ELF binary from `/boot/vmlinuz-<version>`:

1. Check if already ELF (some distros ship uncompressed)
2. Find the compressed kernel through the header of the bzImage and decompress it
3. Scan for the magic bytes of compressed data (gzip, zstd, xz, lz4), decompress, check for ELF
4. Try system `extract-vmlinux` script from linux-headers package

gzip and zstd are decompressed by chvm itself; xz and lz4 need the tools on the host.

### Capability Detection

Searches for embedded kernel config (IKCONFIG), or reads `/proc/config.gz` or `/boot/config-<release>` if they belong to the same release. Checks for key `CONFIG_*` options needed by chvm:

| Config              | Required for                     |
| ------------------- | -------------------------------- |
| `CONFIG_VSOCKETS`   | Vsock exec/attach                |
| `CONFIG_VIRTIO_FS`  | VirtioFS storage + volume mounts |
| `CONFIG_VIRTIO_BLK` | Block device storage             |
| `CONFIG_IPV6`       | Mycelium networking              |
| `CONFIG_TUN`        | Mycelium networking              |

Reports each as `y` (built-in), `m` (module), or `n` (not available).
