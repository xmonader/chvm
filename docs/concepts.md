# Concepts

This document explains the core concepts behind chvm and how all the pieces fit together.

## What is chvm?

chvm runs OCI container images inside hardware-isolated virtual machines. Where Docker shares the host kernel with containers, chvm boots a real Linux kernel for each VM. You get a Docker-like CLI (`run`, `exec`, `attach`, `stop`, `rm`) but with full VM isolation.

```
Docker:     Image -> Container (shared kernel, namespaces, cgroups)
chvm:       Image -> MicroVM   (dedicated kernel, hardware isolation via KVM)
```

## Core Concepts

### Images

An **image** is an OCI container image pulled from a registry (Docker Hub, GHCR, etc.). chvm uses the same image format as Docker/Podman. Images are pulled layer-by-layer, extracted into a rootfs directory, and cached locally.

```
chvm pull alpine:latest
  -> downloads and verifies OCI manifest + config + layers
  -> extracts tar layers with whiteout handling
  -> caches at /var/lib/chvm/images/<digest>/rootfs/
```

Everything downloaded is verified against its digest. Private registries work after `chvm login`.

### VMs

A **VM** is an instance of an image running inside a Cloud Hypervisor microVM. Each VM has:

- A unique 12-character hex ID (truncated UUIDv4)
- An optional human-readable name
- Its own Linux kernel, network stack, and filesystem
- A vsock channel for host communication (exec/attach)

VMs go through these states:

```
Created  --(start)-->  Running  --(stop, or the command exits)-->  Stopped
                          |
                          +------(crash)-----------------------------> Failed

Created, Stopped --(start fails)--> Failed
Stopped, Failed  --(start)--------> Running again

Any state  --(rm -f)--> deleted from disk
```

**Stopped** means the VM ended in an orderly way, whatever the exit code of its command. **Failed** means that the hypervisor or the guest crashed or was killed, or that the VM could not start. `chvm events` shows the reason.

There is no "Removed" state -- `chvm rm` deletes the VM directory entirely.

### Kernel

chvm needs a Linux kernel binary (`vmlinux`) to boot VMs. Two options:

| Kernel | Size | VirtioFS | Module injection | Boot speed |
|--------|------|----------|-----------------|------------|
| **Custom** (`vmlinux-chvm-6.12.123`) | ~23MB | Built-in | Not needed | Faster |
| **Host-extracted** (`vmlinux-host`) | ~63MB | Usually missing | Required (vsock, virtiofs) | Slower |

The custom kernel has all drivers compiled in (`CONFIG_MODULES=n`), so no module injection is needed. The host kernel requires vsock/virtiofs `.ko` files to be injected into the rootfs image at boot.

### Storage Backends

The **storage backend** determines how the rootfs is presented to the guest kernel.

**VirtioFS (default):** Creates an overlay filesystem over the cached rootfs and serves it via `virtiofsd`. The kernel mounts it directly as the root filesystem. Requires a kernel with `CONFIG_FUSE_FS` and `CONFIG_VIRTIO_FS` (the custom kernel has these; the host kernel typically does not).

```
OCI rootfs + chvm-init + modules (read-only) -> overlay (writable upper) -> virtiofsd -> virtiofs mount
Kernel cmdline: root=rootfs rootfstype=virtiofs rw
```

**Block:** Boots from an ext4 disk, `/dev/vda`. Every VM has its own qcow2 overlay over a base disk that all VMs of the image share. chvm falls back to it if the host cannot use virtiofs.

```
OCI rootfs + chvm-init + modules -> ext4 base image (read-only) -> qcow2 overlay per VM -> /dev/vda
Kernel cmdline: root=/dev/vda rw
```

**Volumes** (`-v`) are independent of the backend: a `virtiofsd` per volume serves the host directory itself, so guest writes end up on the host.

**Data disks** (`--disk`) are independent of it too. Each is an ext4 image of its own in `disks/`, which outlives VMs, given to the guest as a virtio-blk device after the root disk. The device's serial number is the disk's name, and the guest finds it by that, not by the order of devices. One starting or running VM holds a disk at a time.

### Networking

**TAP (default):** Each VM gets a TAP device attached to a Linux bridge (`chvm0`, subnet `192.168.200.0/24`). The host acts as the gateway at `192.168.200.1`. NAT masquerading provides internet access. DNS is taken from the host.

```
Internet <-- NAT --> chvm0 bridge (192.168.200.1) <-- TAP --> VM (192.168.200.x)
```

A VM gets the first address that no other active VM has. VMs are isolated: they reach each other only through published ports, and other machines reach only published ports.

**Mycelium (opt-in):** Extends TAP networking with a peer-to-peer IPv6 overlay. The `mycelium` binary is injected into the guest and started by chvm-init. Each VM gets a globally-unique IPv6 address.

**LAN (opt-in):** The TAP device is a port of a bridge that the host already has, and the VM is a machine on that network: it gets its address from the DHCP server there (or `--ip`), and is reachable on all ports. chvm does not manage that bridge.

```
LAN <--> eth0 <-- br0 (yours) --> TAP --> VM (address from the LAN)
```

**Mycelium through the host (opt-in):** TAP networking plus a second, routed NIC with one address of the /64 that the host's mycelium node owns. The node delivers that /64 to the host, which routes single addresses of it to VMs and filters them. No mycelium in the guest.

**None:** No network configuration. vsock (exec/attach) still works.

**Port forwarding:** iptables DNAT rules forward host ports to guest ports. Supports TCP (default) and UDP (`-p 5353:53/udp`).

### vsock

**Vsock** (virtio-socket) is the host-guest communication channel. It bypasses the network entirely -- it works even with `--network none`. Cloud Hypervisor acts as a proxy between a Unix socket on the host and `AF_VSOCK` inside the guest.

It is used to run commands and shells (`exec`, `attach`), to pass input to the VM's command (`run -i`), and to ask the guest to shut down. All of it goes to port 1024: a JSON request, then frames with input, output and the exit code. The output of the VM's own command goes to its log instead.

### chvm-init

**chvm-init** is the guest init process (PID 1). It's a statically-linked musl binary that bootstraps the guest environment:

1. Mount essential filesystems (`/proc`, `/sys`, `/dev`, `/dev/pts`, `/dev/shm`, `/tmp`, `/run`)
2. Create device nodes (`/dev/null`, `/dev/zero`, `/dev/random`, etc.)
3. Parse the kernel cmdline, and grow the root filesystem if its disk has grown
4. Load kernel modules if present (vsock, virtiofs) and start reaping zombies
5. Start the vsock server (port 1024) and the serial rescue shell
6. Configure network (static IP from kernel cmdline, or DHCP fallback)
7. Mount virtiofs volumes
8. Start mycelium daemon if configured
9. Run the user's command, as the user of the image or `--user`
10. When it exits, stop all processes, unmount, report the exit code and power off

### Kernel Cmdline

The kernel command line is the primary config transport from host to guest. Complex data (commands, environment variables) is base64-encoded:

```
console=ttyS0 console=hvc0 root=/dev/vda rw init=/chvm-init panic=1
  chvm.cmd=<base64(echo\0hello)>
  chvm.env=<base64(FOO=bar\0BAZ=qux)>
  chvm.workdir=<base64(/app)>
  chvm.user=app
  chvm.ip=192.168.200.2/24
  chvm.gw=192.168.200.1
  chvm.dns=192.168.1.1
  chvm.mycelium_peer=tcp://188.40.132.242:9651,tcp://136.243.47.186:9651
  chvm.mounts_b64=<base64(mount0=/mnt/data)>
  chvm.mounts_b64=<base64(disk:rw:pgdata=/var/lib/data)>
```

This avoids needing a secondary config file or network-based configuration. The line is limited to 2047 bytes, and it is visible in the host's process list, including the values of environment variables.

---

## How Things Fit Together

### The Full `chvm run` Flow

Here's every interaction when you run `chvm run -d --name myvm -e FOO=bar -p 8080:80 alpine:latest sleep 3600`:

```
                    HOST SIDE                                    GUEST SIDE
                    =========                                    ==========

1. CLI (chvm-cli)
   |
   | parse args via clap
   v
2. VmManager.create()
   |
   | check image cache -> pull if missing
   | normalize reference: alpine:latest -> docker.io/library/alpine:latest
   | download and verify OCI manifest, config, layers (streaming to disk)
   | extract layers to /var/lib/chvm/images/<digest>/rootfs/
   |
   | VmBuilder merges: CLI args + OCI image config + global defaults
   | generate VM ID (UUID), MAC address, vsock CID (FNV-1a hash)
   | build kernel cmdline with base64-encoded cmd/env/workdir
   |
   | write state.json (status: Created)
   v
3. VmManager.start()
   |
   |-- Storage Backend (block or virtiofs)
   |   |
   |   | [virtiofs]: create overlay over the prepared rootfs, start virtiofsd
   |   | [block]: build the image's ext4 base if missing, create qcow2 overlay
   |   v
   |
   |-- Network Backend (tap, mycelium, or none)
   |   |
   |   | create TAP device, attach to chvm0 bridge
   |   | allocate IP from 192.168.200.0/24
   |   | configure NAT, isolation and address pinning
   |   | configure iptables DNAT for port forwards
   |   v
   |
   |-- Volume Mounts
   |   |
   |   | for each -v mount: start a virtiofsd instance with unique tag
   |   v
   |
   |-- Launch Cloud Hypervisor
   |   |
   |   | spawn cloud-hypervisor with its API socket and log file only
   |   | send it the VM (kernel, cmdline, disks, ...) with vm.create, then vm.boot
   |   | save its PID, wait until it reports the VM as running (up to 30s)
   |   v
   |
   | update state.json (status: Running, PID)
   |
   |                                              4. Kernel boots
   |                                                 |
   |                                                 v
   |                                              5. /chvm-init (PID 1)
   |                                                 |
   |                                                 | mount /proc, /sys, /dev
   |                                                 | create device nodes
   |                                                 | parse /proc/cmdline, decode base64
   |                                                 | load kernel modules (if needed)
   |                                                 |
   |                                                 | start vsock server (port 1024)
   |                                                 |
   |                                                 | configure eth0 (IP/gateway/DNS)
   |                                                 | mount virtiofs volumes
   |                                                 | start mycelium (if configured)
   |                                                 |
   |                                                 | resolve the user, exec: sleep 3600
   v                                                 v
   done (detached mode)                           6. User process runs
```

### The `chvm exec` Flow

```
Host                          Cloud Hypervisor              Guest VM
----                          ----------------              --------

chvm exec myvm ls /
  |
  v
connect to /var/lib/chvm/vms/<id>/vsock.sock (Unix socket)
  |
  | send "CONNECT 1024\n"
  | recv "OK <port>\n"            (retried for up to 15s while the guest boots)
  |                           proxy: Unix socket <--> AF_VSOCK
  |
  | send JSON: {"cmd":["ls","/"],"env":[],"working_dir":null}
  |                                                     |
  |                                                     v
  |                                                exec_handler
  |                                                     |
  |                                                  fork+exec: ls /
  |                                                     |
  | recv frame: stdout "bin\ndev\n"  <------ stdout -----|
  | recv frame: stderr "..."        <------ stderr -----|
  | recv frame: exit 0              <---- process exits -|
  |
  v
print output, exit with same code
```

### The `chvm attach` Flow

```
Host                          Cloud Hypervisor              Guest VM
----                          ----------------              --------

chvm attach myvm
  |
  | connect to vsock.sock
  | send "CONNECT 1024\n"
  | recv "OK <port>\n"
  | set terminal to raw mode (cfmakeraw)
  |                           proxy: Unix socket <--> AF_VSOCK
  | send JSON: {"shell":true,"stdin":true,"tty":[24,80]}
  |                                                     |
  |                                                     v
  |                                                exec_handler
  |                                                     |
  |                                                  allocate PTY
  |                                                  spawn bash, ash or sh
  |                                                     |
  | stdin ---> frames ---> PTY master ---> shell        |
  | stdout <-- frames <--- PTY master <--- shell        |
  |                                                     |
  | user types "exit"                                   |
  |                                                     v
  | recv frame: exit code  <----------------------- shell exits
  | restore terminal mode
  v
done
```

### The `chvm stop` + `chvm rm` Flow

```
chvm stop myvm
  |
  v
ask the guest to shut down (vsock port 1024)
  |   guest: SIGTERM to the command, SIGKILL if it takes too long, sync, unmount, power off
  |
  | wait for the hypervisor to exit (--time, 20s)
  | if it does not: shut it down via CH REST API, then SIGTERM, then SIGKILL
  |
  | teardown network:
  |   delete TAP device
  |   remove the VM's iptables and ebtables rules
  |
  | cleanup storage:
  |   kill virtiofsd processes
  |   unmount overlays
  |
  | update state.json (status: Stopped)
  v
done

chvm rm myvm
  |
  v
teardown network (idempotent, safe if already done)
  |
  | cleanup storage
  | delete /var/lib/chvm/vms/<id>/ directory
  | remove from in-memory state map
  v
done
```

### Component Interaction Map

```
+-------------------+
|    chvm-cli       |  User-facing. Parses args, formats output.
+--------+----------+
         |
         | calls library functions
         v
+-------------------+
|    VmManager      |  Central orchestrator. Owns StateStore + ImageCache.
+--------+----------+
         |
    +----+----+----+----+----+
    |    |    |    |    |    |
    v    v    v    v    v    v

 State  OCI   Network  Storage  Hypervisor  Vsock
 Store  Pull  Backend  Backend  Process     Proxy
  |      |      |        |        |           |
  |      |      |        |        |           |
  v      v      v        v        v           v

state   Docker  TAP     Block    Cloud       Unix
.json   Hub     device  image    Hypervisor  socket
        GHCR    Bridge  VirtioFS process     to
        ...     iptables overlay  REST API   AF_VSOCK
                                              |
                                              v
                                        +-----------+
                                        | chvm-init |  Guest PID 1
                                        +-----+-----+
                                              |
                                    +---------+---------+
                                    |                   |
                                    v                   v
                                  vsock               user
                                  server              process
                                  (1024)
```

### State Persistence

All VM state is on disk as JSON + files:

```
/var/lib/chvm/
  config.json                    # Global config (defaults, paths)
  kernels/
    vmlinux -> vmlinux-chvm-6.12.123   # Default kernel (symlink)
    vmlinux-chvm-6.12.123              # Custom kernel (all drivers built-in)
    vmlinux-host                     # Host-extracted kernel
  images/
    index.json                   # Image cache index (ref -> digest mapping)
    <digest>/
      rootfs/                    # Extracted OCI layers (the filesystem tree)
      prepared-rootfs-base-v3/   # rootfs + chvm-init and modules (virtiofs backend)
      rootfs-<key>.ext4.img      # Immutable ext4 base (chmod 0444); backing for per-VM qcow2 overlays
      layer-0-<hash>.tar.gz     # Raw downloaded layers
      layer-1-<hash>.tar.gz
  base-images/                   # ext4 bases of --rootfs directories
  disks/                         # Data disks: <name>.img
  bin/                           # Optional: chvm-init, mycelium, busybox
  public/                        # Copies for the chvm group, see security.md
  vms/
    .locks/                      # One lock per VM and per state file
    <vm-id>/
      state.json                 # RuntimeState (config, status, transitions, schema_version)
      rootfs.qcow2               # Per-VM qcow2 overlay over the image base (block backend)
      storage/                   # virtiofs overlay + socket (virtiofs backend)
        overlay/
          upper/                 # Writable layer
          work/
          merged/                # Union of lower + upper (served by virtiofsd)
        virtiofsd.sock
      api.sock                   # Cloud Hypervisor REST API socket
      vsock.sock                 # Cloud Hypervisor vsock proxy socket
      console.log                # Output of the command, init and kernel (hvc0)
      cloud-hypervisor.log       # CH process log
      cloud-hypervisor.stderr.log
      *.log.1                    # Logs of the previous run
      mount-N/                   # Volume mount virtiofsd instances
        storage/
          virtiofsd.sock
```

### Config Resolution Order

When creating a VM, configuration is merged from multiple sources (later overrides earlier):

```
1. Global defaults (hardcoded: 1 vCPU, 512MB, tap, virtiofs)
2. config.json (/var/lib/chvm/config.json)
3. OCI image config (entrypoint, cmd, env, workdir)
4. CLI arguments (--cpus, --memory, -e, -v, etc.)
```

For the command to execute:
```
1. CLI cmd args       -> used if provided; replaces entrypoint and cmd
2. Image entrypoint + cmd -> used if no CLI cmd
3. /bin/sh            -> fallback if nothing else
```

For environment variables:
```
1. Standard env       -> PATH, HOME, TERM (set by chvm-init)
2. Image env          -> overrides the standard ones
3. CLI -e flags       -> overrides both
```
