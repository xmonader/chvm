# Security Model

This document describes chvm's privilege model, sandboxing posture, and the boundaries of guest isolation. chvm targets single-host, operator-managed deployments: one trusted admin (or small team) runs untrusted *workloads* inside microVMs on a trusted host.

## Privilege model

chvm is invoked per-command (there is no long-running chvm daemon):

- **Everything that changes or controls a VM** — `run`, `create`, `start`, `stop`, `rm`, `pull`, `exec`, `attach`, `console`, `stats`, `images rm`/`rmi`, `setup`, `kernel`, `prune`, `doctor --gc` — require **root** (euid 0). They manage `/dev/kvm`, TAP devices, the `chvm0` bridge, and firewall rules.
- **Read-only operations** — `list`/`ps`/`ls`, `inspect`, `logs`, `events`, `images` — are additionally open to members of the **`chvm` group**, see [below](#the-chvm-group).
- `version`, `login`, `logout` and `doctor` without `--gc` work for every user.

### Data directory

All data is in `/var/lib/chvm`, whoever calls chvm. It belongs to root, and nothing in it is ever given to another user.

| Path | Access |
| ---- | ------ |
| `/var/lib/chvm` | `root:chvm` 0750; 0700 if there is no `chvm` group |
| `images/`, `base-images/`, `vms/`, `kernels/`, `disks/` | root only (0700) |
| `vms/<id>/state.json`, API, vsock and console sockets | root only |
| `public/` | `root:chvm` 0750, files 0640 |

chvm sets these permissions again whenever it runs as root.

**Root trusts what is in this directory**: which binaries to run (`config.json`), what to put into guests, which host paths to share. If you set `CHVM_HOME`, chvm therefore refuses a directory that someone other than root or the user calling `sudo`/`doas` owns or can write to, or where that is true of a directory above it. The mode of a `CHVM_HOME` that existed before is left as it is, until `chvm setup` opens it to the group.

The right to run chvm as root is the right to do anything on the host, for example with `-v /:/host`. Treat it like membership in the `docker` group.

### The chvm group

`sudo chvm setup` creates the group. Add users with `sudo usermod -aG chvm <user>`; they have to log in again.

Members can read `public/`, where root keeps a copy of what they may know. They cannot read the state itself, change anything, or connect to a VM. A copy is updated with every change and removed with the VM. It contains

- of each VM: name, image, status and history, size, network, addresses and ports, volume paths, names and mount paths of data disks, kernel and user
- the **names** of environment variables, without values, and the **program** that runs, without its arguments, since both often contain passwords
- the list of cached images
- **the complete log of each VM's last run**: the output of its command, and the messages of the guest's kernel and init (`chvm logs --boot`), which name for example addresses and mounts. If a workload prints secrets, members can read them. With `run -t` the log also has what the terminal echoes, so what you type, except at password prompts. Input and output of `exec` and `attach` are not logged

`stats` needs the socket that controls the hypervisor, so it is only for root. If a VM ends by itself, members see it at once; it is recorded in the history by the next command that root runs.

## Process sandboxing

- **cloud-hypervisor** runs as root, without a jail of its own, and with its seccomp filter enabled (its default; chvm does not turn it off). The VMM's syscall surface is restricted to what it needs; violations kill the offending thread.
- **virtiofsd** runs as root with its own default sandbox and seccomp filter; chvm passes no options that weaken them. Each instance shares one directory: the VM's root filesystem or one volume.
- **Guest init** (`chvm-init`) is a statically linked musl binary running as PID 1 inside the guest; it holds no host privileges (the hypervisor grants it only the devices the VM was configured with). Its vsock server gives root in the guest, and accepts connections only from the host (vsock CID 2), not from processes in the guest. The command of the VM runs as the user of the image or `--user`, `chvm exec` and `chvm attach` run as root.
- **Helper binaries** that are put into guests are never taken from the current directory. As root, chvm refuses files that others can write to, or that do not belong to root. Only next to a chvm that runs from a cargo target directory, or where a `CHVM_*_BIN` variable names one, may a file belong to the user calling `sudo`/`doas`.

## Guest isolation boundaries

Each VM is a hardware-isolated microVM: dedicated kernel, dedicated memory, virtio devices only. From a VM:

- The host is reachable only through virtio devices and the network interface chvm configured. Services on the host that listen on all IPv4 addresses are reachable for guests, at `192.168.200.1` or any other IPv4 address of the host. Over IPv6 they are not.
- With the block backend, the host filesystem is visible only via explicitly requested mounts (`-v`). The default virtiofs backend additionally shares the VM's own root filesystem, an overlay below `/var/lib/chvm/vms/`.
- A guest writes to a volume **as root on the host**, and can create setuid files there. Share only directories made for it, and use `:ro` where the guest need not write. `:ro` is enforced by virtiofsd on the host, so not even a compromised guest kernel gets around it.
- A data disk (`--disk`) is one more virtio-blk device, backed by a file below `/var/lib/chvm/disks/`. The host never mounts or parses its contents; only guests do. What is on it is whatever an earlier guest left there, including setuid programs, symlinks and a filesystem that was crafted or damaged, so **a disk carries trust from one VM to the next**: do not give a disk that an untrusted workload has written to a VM that must not be influenced by it. `:ro` is enforced by cloud-hypervisor, so not even a compromised guest kernel changes the disk. chvm never runs two VMs with the same disk. It does not stop you, or other software on the host, from mounting the image meanwhile.
- TAP networking places the VM on a private bridge with NAT; `-p` port forwards, the mycelium overlay and `--mycelium-expose` are the only inbound paths from other machines, each created explicitly per VM.
- [LAN mode](#lan-mode), chosen explicitly, puts the VM on your network instead, without that protection.

### Network isolation

The rules for the default bridge, in the order a packet meets them. The full table is in `crates/chvm-lib/src/network/mod.rs`.

| Where | Rule |
| ----- | ---- |
| Bridge port | Isolated: guests cannot send to each other directly |
| `net.ipv6.conf.chvm0.disable_ipv6=1` | The host has no IPv6 address on the bridge and drops all IPv6 that arrives on it, to itself or to be routed on |
| `ebtables` nat PREROUTING, per VM | Drops all IPv6 and VLAN-tagged frames, and frames whose MAC address, ARP sender or IPv4 source is not the one assigned to the VM |
| `iptables` raw PREROUTING | Drops packets from or to `127.0.0.0/8` that do not come from the host itself. Added with the first published port, because forwarding `127.0.0.1` needs `route_localnet` on the bridge |
| `iptables` nat | DNAT for published ports; masquerading for traffic from guests that leaves the bridge |
| `iptables` filter `CHVM-FWD-chvm0` | To guests: replies, and connections to published ports (`CHVM-PUB-chvm0`); everything else is dropped. From guests: allowed if the source is in the subnet |

So a guest can reach the internet, the host, and what the host can reach, including your local network. Another machine can reach a guest only through published ports, even if it routes the guest subnet through this host. A guest can reach another one only through its published ports, at the host's address.

A published port listens on all addresses of the host. A port that a program of the host listens on is refused. Each rule is tagged with its VM, and stopping a VM removes exactly its rules.

### Mycelium through the host

`--network mycelium-host` adds a second NIC to the VM, on a TAP of its own (`tap6-…`) that is routed, not bridged. The first NIC and its rules are as above. It opens this:

- The VM can send to everyone on the mycelium network, with an address that identifies this host's node. Whatever it does there looks like it comes from your host's /64.
- What `--mycelium-expose` names can be reached by everyone on that network. Nothing else can.
- The host must have IPv6 forwarding on. chvm does not switch it on, but its effect is not limited to VMs: between other interfaces, only your firewall keeps the host from routing.

| Where, on the VM's second TAP | Rule |
| ----------------------------- | ---- |
| Host side | No address but `fe80::1`; takes no router advertisements or redirects; answers no ARP request |
| `iptables` raw PREROUTING | Drops all IPv4 |
| `ip6tables` raw PREROUTING | Drops what has another MAC or IPv6 source than the VM's. Accepts neighbour discovery for `fe80::1`. Drops what is for any address of the host, outside `400::/7` or inside the host node's own /64 |
| `ip6tables` INPUT | Neighbour discovery for `fe80::1`, nothing else: no service of the host, by any of its addresses |
| `ip6tables` FORWARD | From the VM: only to the node's TUN. To the VM: only from that TUN, replies and exposed ports |

Each rule is tagged with its VM and removed when it stops. The rules are inserted at the top of their chains at start; software that later inserts an `ACCEPT` above them, or a firewall reload that drops them, weakens or breaks this until the VM is started again. A reload that drops them leaves the VM's link filtered by nothing but the host's own rules. Frames other than IPv4 and IPv6 reach no service through the host's IP stack, but programs that read raw frames from all interfaces see them. A mycelium node looks for peers on every link, so the guest can see the host node's discovery messages; it cannot connect to it.

What chvm does **not** provide (and you should not expect):

- No per-VM CPU pinning or cgroup bandwidth caps beyond `--cpus`/`--memory` sizing (see `chvm stats` for observed usage).
- No restriction of outgoing connections of a guest.
- No limit on the disk space a guest uses, unless you set `--storage-quota` (virtiofs) or `--disk-size` (block), and none for volumes. A data disk cannot outgrow its size, but the host can run out of space below it, since it is sparse.
- No multi-tenant scheduling or quota accounting — chvm is one host, one operator model.

### LAN mode

`--network lan` takes the VM out of the isolation described above, on purpose: it is a machine on your network.

- The VM reaches the whole LAN and everything behind its router, the host, and the other VMs on the bridge. Services of the host are reachable at any address it has on that network, over IPv6 too.
- Everyone on the LAN reaches every port of the VM. chvm does not filter incoming traffic, and the host's `FORWARD` rules do not apply to it (where `br_netfilter` is active, chvm accepts the VM's frames ahead of them).
- Run only what you would plug into that network.

chvm filters what the VM sends, on its own TAP device only, with `ebtables`; no rule concerns another port of the bridge:

| Dropped | Against |
| ------- | ------- |
| A source MAC address, or an ARP sender MAC address, that is not the VM's | Impersonating other machines, filling the bridge's address table |
| VLAN-tagged frames | Reaching other VLANs |
| Frames to `01:80:c2:00:00:0x`; BPDU guard and root block on the port | Taking part in spanning tree, LACP, 802.1X, LLDP |
| IPv4 from UDP port 67 | Serving DHCP |
| IPv6 router advertisements and redirects, and from UDP port 547 | Redirecting other machines' IPv6 traffic, serving DHCPv6 |
| With `--ip`: ARP and IPv4 from any other address | Using addresses it was not given |

What it does **not** stop:

- **With DHCP, the VM's IPv4 address is not pinned.** The host does not know the lease, so the VM can claim the address of another machine, including the gateway (ARP spoofing). Use `--ip` where that matters.
- **IPv6 addresses are never pinned**, with DHCP or `--ip`. The VM can use any, and answer neighbor discovery for those of others.
- Floods, and protocols other than these (for example, a rogue PPPoE server, mDNS or LLMNR answers).
- A DHCP client in the guest may ask for many leases with made-up identifiers inside its requests.
- Without `ebtables`, nothing is filtered; the VM starts with a warning.

## Supply chain

- OCI images are pulled from the configured registries over HTTPS. The manifest, the config and every layer, also from the cache, are checked against their sha256 or sha512 digest, and an image named with a digest (`image@sha256:...`) is checked against that. A tag is only as trustworthy as the registry.
- `chvm login` stores registry credentials in `~/.docker/config.json` (Docker-compatible, mode 0600), encoded but not encrypted.
- Layers are extracted as root, but confined to the image's directory: paths, symlinks and hard links are resolved inside it. Device nodes and fifos are skipped. An image may have at most 64 GiB and 5 million files (`CHVM_MAX_IMAGE_BYTES`, `CHVM_MAX_IMAGE_ENTRIES`), and a layer at most the size its manifest declares.
- The prepared ext4 bases are made read-only (`chmod 0444`) once created, and per-VM disks are qcow2 overlays backed by them.
- Kernel images: `chvm kernel extract-host` extracts the running host kernel; `scripts/build-kernel.sh` builds a minimal kernel from source, checked against kernel.org's checksums and, if `gpg` is installed, their signature.

## Known limitations

- **Whoever may run chvm as root is trusted.** See [Data directory](#data-directory).
- **Images are unpacked with their owners and setuid bits.** A setuid-root program of an image is also one on the host. Only the permissions of the data directory keep users from running it: do not open `images/` or `vms/`.
- **Environment variables are not secret in the guest.** Values of `-e`, and the command, are on the guest's kernel command line: every process in the guest can read them in `/proc/cmdline`. Pass what only some of them may know in a file on a volume.
- **What you type is in the host's process list.** Every user of the host can read the command line of a running program. That includes `chvm` itself, which stays alive for a foreground `run` or `exec`, and `sudo`, which also logs it. So do not write a secret as `-e NAME=VALUE` or as an argument of the command: put it in a file that only you can read (mode 0600) and pass `--env-file`. `-e NAME`, which takes the value from chvm's environment, also keeps it off the command line, but `sudo` and `doas` usually remove the variable. The processes chvm starts, among them `cloud-hypervisor`, are told neither the command nor the environment on their command line.
- **There is no IPv6 networking** but the mycelium address of `--network mycelium-host`, and what the network offers in LAN mode. On the bridge, chvm assigns no IPv6 addresses, and blocks IPv6 between guests and the host, including link-local. A mycelium daemon on the host therefore does not discover guests on `chvm0` by itself; they peer over IPv4. A bridge that already existed when you upgraded chvm is closed at the next VM start.
- **The overlay of `--network mycelium` is not filtered** (that of `mycelium-host` is). It is IPv6 that only exists inside the guest and reaches its peers encrypted over IPv4: whatever a VM serves on its mycelium address can be reached by everyone on that network.
- **With `net.bridge.bridge-nf-call-iptables=1`**, which Docker usually sets, guests cannot reach each other's published ports. Isolation is not weakened.
- **Without `ebtables`**, VMs start with a warning, and a guest can use the addresses of others, also in frames tagged with VLAN id 0. The host stays closed to IPv6, which needs no `ebtables`. `chvm doctor` reports a missing `ebtables` and `br_netfilter` setting.
- **Early versions changed the owner of host files.** If you have used a chvm that kept its data in `~/.chvm`, check the host: see [Upgrading](upgrading.md).

## Reporting

Security issues: please open a private advisory on GitHub rather than a public issue.
