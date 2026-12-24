# Security Model

This document describes chvm's privilege model, sandboxing posture, and the boundaries of guest isolation. chvm targets single-host, operator-managed deployments: one trusted admin (or small team) runs untrusted *workloads* inside microVMs on a trusted host.

## Privilege model

chvm is invoked per-command (there is no long-running chvm daemon):

- **Mutating operations** — `run`, `create`, `start`, `stop`, `rm`, `pull`, `exec`, `attach`, `console`, `images rm`/`rmi`, `setup`, `kernel`, `prune`, `doctor --gc` — require **root** (euid 0). They manage `/dev/kvm`, TAP devices, the `chvm0` bridge, and firewall rules.
- **Read-only operations** — `list`/`ps`/`ls`, `inspect`, `logs`, `stats`, `events`, `images` — are additionally allowed for members of the **`chvm` group**, which `chvm setup` creates. This does not work reliably yet, see [Known limitations](#known-limitations).
- `version`, `login`, `logout` and `doctor` without `--gc` work for every user.

Both gates fail closed with a message explaining how to gain access. They are checks in the chvm command, not a protection of the files in the data directory.

### Data directory

Under `sudo` or `doas`, chvm works with the data directory of the calling user, `~/.chvm`, and gives the files it creates there back to that user. It does so without following symlinks, and does not enter the root filesystems of images and guests.

**Root trusts what is in this directory**: which binaries to run (`config.json`), what to put into guests, which host paths to share. Whoever controls the account of a user who may run `sudo chvm` is therefore effectively root on the host. Treat the right to run chvm like membership in the `docker` group.

## Process sandboxing

- **cloud-hypervisor** runs with its seccomp filter enabled (its default; chvm does not turn it off). The VMM's syscall surface is restricted to what it needs; violations kill the offending thread.
- **virtiofsd** runs as root with its own default sandbox and seccomp filter; chvm passes no options that weaken them. Each instance shares one directory: the VM's root filesystem or one volume.
- **Guest init** (`chvm-init`) is a statically linked musl binary running as PID 1 inside the guest; it holds no host privileges (the hypervisor grants it only the devices the VM was configured with). Its exec and shell servers give root in the guest, and accept connections only from the host (vsock CID 2), not from processes in the guest. The command of the VM runs as the user of the image or `--user`, `chvm exec` and `chvm attach` run as root.
- **Helper binaries** that are put into guests are never taken from the current directory. As root, chvm refuses files that belong to someone other than root or the calling user, or that others can write to.

## Guest isolation boundaries

Each VM is a hardware-isolated microVM: dedicated kernel, dedicated memory, virtio devices only. From a VM:

- The host is reachable only through virtio devices and the network interface chvm configured. Services on the host that listen on all addresses are reachable for guests, at `192.168.200.1` or any other address of the host.
- With the block backend, the host filesystem is visible only via explicitly requested mounts (`-v`). The default virtiofs backend additionally shares the VM's own root filesystem, an overlay below `~/.chvm/vms/`.
- A guest writes to a volume **as root on the host**, and can create setuid files there. Share only directories made for it, and use `:ro` where the guest need not write. `:ro` is enforced by virtiofsd on the host, so not even a compromised guest kernel gets around it.
- TAP networking places the VM on a private bridge with NAT; `-p` port forwards and the mycelium overlay are the only inbound paths from other machines, both created explicitly per VM.

### Network isolation

The rules for the default bridge, in the order a packet meets them. The full table is in `crates/chvm-lib/src/network/mod.rs`.

| Where | Rule |
| ----- | ---- |
| Bridge port | Isolated: guests cannot send to each other directly |
| `ebtables` nat PREROUTING, per VM | Drops frames whose MAC address, ARP sender or IPv4 source is not the one assigned to the VM |
| `iptables` raw PREROUTING | Drops packets from or to `127.0.0.0/8` that do not come from the host itself. Added with the first published port, because forwarding `127.0.0.1` needs `route_localnet` on the bridge |
| `iptables` nat | DNAT for published ports; masquerading for traffic from guests that leaves the bridge |
| `iptables` filter `CHVM-FWD-chvm0` | To guests: replies, and connections to published ports (`CHVM-PUB-chvm0`); everything else is dropped. From guests: allowed if the source is in the subnet |

So a guest can reach the internet, the host, and what the host can reach, including your local network. Another machine can reach a guest only through published ports, even if it routes the guest subnet through this host. A guest can reach another one only through its published ports, at the host's address.

A published port listens on all addresses of the host. Each rule is tagged with its VM, and stopping a VM removes exactly its rules.

What chvm does **not** provide (and you should not expect):

- No per-VM CPU pinning or cgroup bandwidth caps beyond `--cpus`/`--memory` sizing (see `chvm stats` for observed usage).
- No restriction of outgoing connections of a guest.
- No limit on the disk space a guest uses, unless you set `--storage-quota` (virtiofs) or `--disk-size` (block), and none for volumes.
- No multi-tenant scheduling or quota accounting — chvm is one host, one operator model.

## Supply chain

- OCI images are pulled from the configured registries over HTTPS. The manifest, the config and every layer, also from the cache, are checked against their sha256 or sha512 digest, and an image named with a digest (`image@sha256:...`) is checked against that. A tag is only as trustworthy as the registry.
- `chvm login` stores registry credentials in `~/.docker/config.json` (Docker-compatible, mode 0600), encoded but not encrypted.
- Layers are extracted as root, but confined to the image's directory: paths, symlinks and hard links are resolved inside it. Device nodes and fifos are skipped. An image may have at most 64 GiB and 5 million files (`CHVM_MAX_IMAGE_BYTES`, `CHVM_MAX_IMAGE_ENTRIES`), and a layer at most the size its manifest declares.
- The prepared ext4 bases are made read-only (`chmod 0444`) once created, and per-VM disks are qcow2 overlays backed by them.
- Kernel images: `chvm kernel extract-host` extracts the running host kernel; `scripts/build-kernel.sh` builds a minimal kernel from source, checked against kernel.org's checksums and, if `gpg` is installed, their signature.

## Known limitations

- **The calling user is trusted.** See [Data directory](#data-directory).
- **The `chvm` group is not reliable.** The data directory belongs to one user. `chvm setup` gives the group access to it, but later calls through `sudo`/`doas` give the directory back to that user, and state files are readable only by their owner. Group members also look in their own `~/.chvm` unless `CHVM_HOME` is set. Do not depend on the group, neither to grant nor to restrict access.
- **Images are unpacked with their owners and setuid bits.** A setuid-root program of an image is also one on the host, for every user who can reach it. Keep others out of the data directory: `chmod 700 ~/.chvm`.
- **Environment variables are not secret.** Values of `-e`, and the command, are on the guest's kernel command line. Every user of the host can see them in the process list, and every process in the guest in `/proc/cmdline`. Pass secrets in a file on a volume.
- **IPv6 is not filtered.** chvm assigns no IPv6 addresses to the bridge or to guests, and its firewall rules cover only IPv4. Guests can use link-local IPv6 to reach the host, but not each other, because their bridge ports are isolated. The mycelium overlay is IPv6: whatever a VM serves on its mycelium address can be reached by everyone on that network.
- **With `net.bridge.bridge-nf-call-iptables=1`**, which Docker usually sets, guests cannot reach each other's published ports. Isolation is not weakened.
- **Without `ebtables`**, VMs start with a warning, and a guest can use the addresses of others. `chvm doctor` reports this and the previous point.
- **Older versions changed the owner of host files.** See [Upgrading](upgrading.md#host-files-with-the-wrong-owner).

## Reporting

Security issues: please open a private advisory on GitHub rather than a public issue.
