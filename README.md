# chvm

A Docker-like CLI for managing lightweight microVMs powered by [Cloud Hypervisor](https://www.cloudhypervisor.org/).

chvm lets you pull OCI container images and run them as hardware-isolated virtual machines with a familiar Docker-style workflow. Each VM boots a real Linux kernel with its own network stack, achieving stronger isolation than containers while maintaining a simple user experience.

## Features

- **Docker-like CLI** -- `chvm run`, `chvm exec`, `chvm attach`, `chvm console`, `chvm stop`, `chvm rm`
- **OCI image support** -- Pull images from Docker Hub and other OCI-compatible registries
- **Registry authentication** -- `chvm login`/`chvm logout` with credentials stored in `~/.docker/config.json`
- **Copy-on-write disks** -- Per-VM qcow2 overlays over an immutable per-image base: instant disk creation, grow-only resize
- **TAP networking** -- Bridge-based networking with NAT, port forwarding, and DNS
- **LAN networking** -- Opt-in: a VM on an existing bridge of the host, with its own address from DHCP or `--ip`
- **Mycelium networking** -- Opt-in peer-to-peer IPv6 overlay network with automatic binary injection
- **Mycelium through the host** -- `--network mycelium-host` gives a VM one address of the host's mycelium node, closed to the overlay until a port is exposed
- **Volume mounts** -- Share host directories with VMs via virtiofs, read-write or read-only
- **Data disks** -- Named ext4 disks that outlive their VMs: `chvm disk create`, then `--disk NAME:/path`
- **Exec & attach** -- Execute commands or get an interactive shell via vsock
- **Serial rescue console** -- `chvm console` opens an interactive shell on the VM's serial port even if networking or vsock is broken
- **Faithful exit codes** -- `chvm run` exits with the workload's exit code, and `chvm stop` lets the workload shut down first
- **Lifecycle audit trail** -- `chvm events` shows the validated state-transition history with reasons; crashed VMs are marked Failed (not Stopped)
- **Kernel management** -- Extract, select, and check host kernels automatically
- **Resource cleanup** -- `chvm doctor --gc` removes TAP devices, firewall rules and processes left behind by crashed VMs
- **Resource control** -- Configure vCPUs, memory, environment variables per VM
- **Security model** -- Root-only mutations, verified image digests, guests isolated from each other and from the network (see [docs/security.md](docs/security.md) for the boundaries and known limits)
- **Short ID resolution** -- Reference VMs by name, full ID, or unique ID prefix (e.g., `chvm stop a1b`)
- **Tab completion** -- Dynamic shell completions for commands, flags, and VM names/IDs

## Requirements

- Linux with KVM support (`/dev/kvm`)
- [Cloud Hypervisor](https://github.com/cloud-hypervisor/cloud-hypervisor) v52+ (older releases reject the explicit `--disk image_type=raw` chvm passes)
- [virtiofsd](https://gitlab.com/virtio-fs/virtiofsd) (for volume mounts and virtiofs storage; `:ro` volumes need a version with `--readonly`)
- Root privileges (or `doas`/`sudo`) for VM operations
- `mkfs.ext4`, `iptables`, `ip` (iproute2)
- Recommended: `ebtables` (pins each guest to its own address), `qemu-img` (copy-on-write disks for the block backend)

## Installation

### From a Release

For x86_64 Linux. Download, verify and install the latest release:

```bash
V=chvm-0.1.1-x86_64-linux-musl
U=https://github.com/xmonader/chvm/releases/download/v0.1.1
curl -fLO $U/$V.tar.gz -O $U/SHA256SUMS &&
sha256sum -c SHA256SUMS && tar xzf $V.tar.gz &&
sudo install -m 0755 $V/chvm $V/chvm-init /usr/local/bin/
```

Both binaries must belong to root, which `sudo install` sees to. The tarball also has bash, zsh and fish completions in `completions/`; for bash:

```bash
sudo install -D -m 0644 $V/completions/chvm.bash /usr/local/share/bash-completion/completions/chvm
```

Then go on with [System Setup](#system-setup).

### From Source

```bash
git clone https://github.com/xmonader/chvm.git
cd chvm

# Build everything as your own user (host CLI + statically-linked guest init)
make build

# Install chvm, chvm-init and bash completions under /usr/local
# (run make itself without sudo: it elevates only to copy files)
make install
```

With `rustup`, the pinned toolchain and its musl target are installed on the first build. A C compiler for musl is needed too (`musl-tools` on Debian/Ubuntu).

| Target | Installs to |
| ------ | ----------- |
| `make install` | `$(PREFIX)/bin` and `$(PREFIX)/share/bash-completion`, with `PREFIX=/usr/local` by default; `DESTDIR` stages the same layout elsewhere |
| `make install-doas-completion` | Completions for `doas chvm ...` |

`make uninstall` removes what `make install` put there. If you have run a chvm that kept its data in `~/.chvm`, read [docs/upgrading.md](docs/upgrading.md).

### System Setup

```bash
# Check what's needed
chvm doctor

# Create the data directory and extract a kernel from the running host
sudo chvm setup

# Clean up leaked resources from crashed VMs (--dry-run only lists them)
sudo chvm doctor --gc
```

## Quick Start

```bash
# Check system readiness
chvm doctor

# Extract a kernel from the running host
sudo chvm setup

# Pull an image and run a VM
sudo chvm run --rm alpine:latest echo "Hello from a microVM!"

# Run a detached VM
sudo chvm run -d --name myvm alpine:latest sleep 3600

# Execute a command inside the VM
sudo chvm exec myvm cat /etc/os-release

# Get an interactive shell
sudo chvm exec -it myvm sh

# Stop and remove
sudo chvm stop myvm
sudo chvm rm myvm
```

## Usage

Options of chvm go **before** the image name. Everything after it is the guest's command, including its own flags:

```bash
sudo chvm run --rm -e FOO=bar alpine:latest ls -la /
```

`version`, `login`, `logout` and `doctor` (without `--gc`) run as any user. All other commands need root; members of the `chvm` group may also run `list`, `inspect`, `logs`, `events` and `images`, see [The chvm group](docs/security.md#the-chvm-group).

### Images

```bash
# Pull from Docker Hub
sudo chvm pull alpine:latest
sudo chvm pull ubuntu:22.04

# Pull from other registries
sudo chvm pull ghcr.io/user/repo:v1

# List cached images
sudo chvm images

# Remove a cached image (refused while a VM uses it)
sudo chvm rmi alpine:latest

# Log in to a registry (credentials stored in ~/.docker/config.json)
chvm login docker.io
chvm login ghcr.io

# Log out
chvm logout docker.io
```

> **Note:** Credentials are stored as base64-encoded tokens in `~/.docker/config.json`

### VM Lifecycle

```bash
# Run foreground (blocks until VM exits, returns the command's exit code)
sudo chvm run --rm alpine:latest echo hello

# Interactive shell in a new VM (Ctrl+P, Ctrl+Q leaves it running in the background)
sudo chvm run --rm -it alpine:latest sh

# Pipe data through a command
echo data | sudo chvm run --rm -i busybox:latest cat

# Run detached
sudo chvm run -d --name web alpine:latest sleep 3600

# Create without starting
sudo chvm create --name worker alpine:latest sleep 3600
sudo chvm start worker

# Stop (the workload gets SIGTERM; forced after 20 seconds, or --time), remove
sudo chvm stop web
sudo chvm rm web

# Force remove a running VM; start, stop and rm accept several VMs
sudo chvm rm -f worker

# Remove all stopped and failed VMs (--yes skips the prompt)
sudo chvm prune
```

### Inspecting VMs

```bash
# List running VMs
sudo chvm list

# List all VMs (including stopped, with their exit codes)
sudo chvm list --all

# Only the IDs, for scripts
sudo chvm list -q

# Show detailed VM info as JSON
sudo chvm inspect myvm

# Show the output of the command (-f follows it until the VM stops)
sudo chvm logs myvm

# Show the messages of the guest's kernel and init
sudo chvm logs --boot myvm

# Show state transitions with their reasons
sudo chvm events myvm

# Show live resource stats (CPU, memory, network, block I/O)
sudo chvm stats myvm

# JSON output for scripting
sudo chvm stats myvm --json
```

The `stats` command shows the CPU and memory that the VM uses on the host, next to what it was given, network info (mode, IP address, gateway, mycelium IP, RX/TX traffic), and block I/O counters for a running VM.

### Executing Commands

```bash
# Run a command
sudo chvm exec myvm cat /etc/os-release

# Commands with flags work naturally
sudo chvm exec myvm ping -c 4 8.8.8.8

# With environment variables (flags before the container name)
sudo chvm exec -e FOO=bar myvm env

# With working directory
sudo chvm exec -w /tmp myvm pwd

# With input
sudo chvm exec -i myvm sh -c 'cat > /tmp/config' < config

# Interactive shell (detach with Ctrl+P, Ctrl+Q)
sudo chvm attach myvm
```

### Networking

```bash
# Default: TAP networking with bridge (192.168.200.0/24)
sudo chvm run -d --name net-demo alpine:latest sleep 3600

# Port forwarding (tcp by default, or specify /udp)
sudo chvm run -d --name web -p 8080:80 -p 5353:53/udp alpine:latest sleep 3600

# Mycelium peer-to-peer networking
sudo chvm run -d --name myc1 --network mycelium \
  --mycelium-peers tcp://188.40.132.242:9651 \
  --mycelium-peers tcp://136.243.47.186:9651 \
  alpine:latest sleep 3600

# Ask the guest for its mycelium IPv6 address and health
sudo chvm inspect myc1 --check-mycelium-health \
  | jq '.network_state | {mycelium_ip, mycelium_health}'

# On your own network, through a bridge of the host that you set up
sudo chvm run -d --name lan1 --network lan --bridge br0 alpine:latest sleep 3600

# No networking
sudo chvm run -d --network none alpine:latest sleep 3600
```

### Resources

```bash
# Custom CPU and memory
sudo chvm run --rm --cpus 2 --memory 1g alpine:latest free -m

# Environment variables
sudo chvm run --rm -e DB_HOST=localhost -e DB_PORT=5432 alpine:latest env

# From a file, NAME=VALUE per line. Keep secrets out of the process list this way
sudo chvm run --rm --env-file app.env alpine:latest env

# The value DB_HOST has in the environment of chvm, which sudo filters
sudo --preserve-env=DB_HOST chvm run --rm -e DB_HOST alpine:latest env

# Another user than the image's
sudo chvm run --rm --user nobody alpine:latest id

# In another directory than the image's
sudo chvm run --rm -w /etc alpine:latest ls
```

### Storage

```bash
# Mount a host directory into the VM (guest writes land in it)
sudo chvm run --rm -v /path/on/host:/mnt/data alpine:latest ls /mnt/data

# Read-only mount (enforced on the host)
sudo chvm run --rm -v /path/on/host:/mnt/data:ro alpine:latest cat /mnt/data/file.txt

# Choose the storage backend, and limit or size what the guest can write
sudo chvm run --rm --storage virtiofs --storage-quota 4G alpine:latest df -h /
sudo chvm run --rm --storage block --disk-size 4G alpine:latest df -h /

# A disk that outlives the VM; one running VM at a time can have it
sudo chvm disk create pgdata --size 10G
sudo chvm run -d --name db --disk pgdata:/var/lib/data alpine:latest sleep infinity
sudo chvm disk list
sudo chvm rm -f db          # the disk and its data stay
sudo chvm disk rm pgdata    # deletes them

# Use a local rootfs directory instead of an OCI image (an image name is still required, but ignored)
sudo chvm run --rm --rootfs /path/to/rootfs alpine:latest /bin/sh -c "echo custom rootfs"
```

**Storage backends:**

| Backend              | Flag                 | Description |
| -------------------- | -------------------- | ----------- |
| `virtiofs` (default) | `--storage virtiofs` | Uses overlay + virtiofsd. Requires `virtiofsd` and a kernel with `CONFIG_FUSE_FS` + `CONFIG_VIRTIO_FS` built in, such as the custom kernel; the host-extracted kernel typically does not have them. |
| `block`              | `--storage block`    | Uses an ext4 disk: a qcow2 overlay per VM over a shared base image. Works with any kernel that has virtio-blk and ext4. No extra daemons. |

If no backend is named and the host cannot use virtiofs, chvm uses `block`; `chvm doctor` says when that is so.

See [Kernel Management](#kernel-management) for building a custom kernel.

### Kernel Management

```bash
# List available kernels
sudo chvm kernel list

# Extract kernel from running host
sudo chvm kernel extract-host

# Build a custom minimal kernel (recommended for best performance)
bash scripts/build-kernel.sh
sudo chvm kernel set-default vmlinux-chvm-6.12.123

# Check kernel capabilities
sudo chvm kernel check
```

## Configuration

chvm stores its data in `/var/lib/chvm`, which belongs to root and is the same for every user. `CHVM_HOME` selects another directory:

```
/var/lib/chvm/
  config.json       # Global configuration
  bin/              # Optional helper binaries (chvm-init, mycelium, busybox)
  kernels/          # Kernel binaries
  images/           # OCI image cache
  vms/              # Per-VM state and data
  public/           # What the chvm group can read
```

### config.json

```json
{
  "default_vcpu": 1,
  "default_memory_mb": 512,
  "default_network_mode": "tap",
  "default_storage_backend": "virtiofs",
  "default_bridge": "chvm0",
  "kernel_path": null,
  "virtiofsd_bin": null,
  "cloud_hypervisor_bin": null
}
```

All fields are optional. The [user guide](docs/user-guide.md#configuration) lists every field and environment variable.

## Examples

### Web Server Over Mycelium

Run nginx in a VM and access it from anywhere on the mycelium network — no port forwarding needed:

```bash
# Start nginx with mycelium networking
sudo chvm run -d --name web --network mycelium \
  --mycelium-peers tcp://188.40.132.242:9651 \
  --mycelium-peers tcp://136.243.47.186:9651 \
  alpine:latest sh -c "\
    apk add --no-cache nginx && mkdir -p /var/www /run/nginx && \
    echo 'hello from chvm' > /var/www/index.html && \
    printf 'server { listen 80; listen [::]:80; root /var/www; }\n' \
      > /etc/nginx/http.d/default.conf && \
    nginx -g 'daemon off;'"

# Get the mycelium IPv6 address (null until mycelium is up in the guest)
WEB_IP=$(sudo chvm inspect web --check-mycelium-health | jq -r '.network_state.mycelium_ip')

# Access from another VM on the mycelium network
sudo chvm run --rm --network mycelium \
  --mycelium-peers tcp://188.40.132.242:9651 \
  alpine:latest sh -c "apk add --no-cache curl && curl -s http://[$WEB_IP]/"
# Output: hello from chvm
```

### Isolated Build Environment

Mount source code into a VM for sandboxed compilation:

```bash
sudo chvm run --rm --cpus 2 --memory 1024 \
  -v /home/user/project:/src:ro \
  -v /tmp/output:/out \
  alpine:latest sh -c "\
    apk add --no-cache gcc musl-dev make && \
    cd /src && make && cp build/app /out/"
```

### Disposable Shell

Run untrusted code in a VM that auto-cleans on exit:

```bash
sudo chvm run --rm alpine:latest sh -c "wget -qO- https://example.com/script.sh | sh"
```

See [docs/user-guide.md](docs/user-guide.md) for more examples.

## Architecture

chvm is structured as a Rust workspace with three crates:

| Crate       | Purpose                                                               |
| ----------- | --------------------------------------------------------------------- |
| `chvm-cli`  | CLI binary with clap-based command parsing                            |
| `chvm-lib`  | Core library: VM management, OCI, networking, storage, hypervisor API |
| `chvm-init` | Guest init binary (PID 1 inside VMs), statically linked with musl     |

See [docs/architecture.md](docs/architecture.md) for detailed design documentation.

## Documentation

- [Concepts](docs/concepts.md) -- Core concepts, how components interact, end-to-end flows
- [Architecture](docs/architecture.md) -- System design, crate structure, data flow
- [Components](docs/components.md) -- Detailed component design for each subsystem
- [User Guide](docs/user-guide.md) -- Complete CLI reference and configuration
- [Tutorial](docs/tutorial.md) -- Step-by-step getting started guide
- [Security](docs/security.md) -- Privilege model, isolation boundaries and known limits
- [Upgrading](docs/upgrading.md) -- Checking the host after using an early version
- [Testing](docs/testing.md) -- Test suite structure and how to run tests

## License

MIT
