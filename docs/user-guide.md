# User Guide

## CLI Reference

### Global Options

```
chvm [--verbose] <command>
```

| Option          | Description                           |
| --------------- | ------------------------------------- |
| `--verbose`     | Enable verbose output (debug logging) |
| `-h, --help`    | Print help                            |
| `-V, --version` | Print version                         |

Logs go to stderr and show only warnings and errors by default. `RUST_LOG` selects a different level.

### Privileges

| Who | Commands |
| --- | -------- |
| Any user | `version`, `login`, `logout`, `doctor` (without `--gc`) |
| Root, or members of the `chvm` group | `list`, `logs`, `inspect`, `events`, `images` |
| Root only | everything else, including `pull`, `exec`, `attach`, `console`, `stats`, `kernel`, `images rm` and `doctor --gc --dry-run` |

Use `sudo` or `doas`. All users see the same VMs. `sudo chvm setup` creates the `chvm` group; add a user with `sudo usermod -aG chvm <user>`, who then has to log in again. See [what the group can see](security.md#the-chvm-group). The examples below leave out `sudo` for brevity.

---

### VM Name/ID Resolution

All commands that accept a `<CONTAINER>` argument resolve it in this order:

1. **Exact ID** -- `chvm stop a1b2c3d4e5f6`
2. **Exact name** -- `chvm stop myvm`
3. **Unique ID prefix** -- `chvm stop a1b` (must match exactly one VM)

If a prefix matches multiple VMs, you'll get an error listing the ambiguous matches.

Names have up to 63 letters, digits, `_`, `.` and `-`, start with a letter or digit, and must not be a prefix of an existing VM's ID.

### Shell Completions

Tab completion for commands, flags, and VM names/IDs is installed by `make install`. Names and IDs of VMs are completed only for root and members of the `chvm` group, also after `sudo`. To activate in your current session:

```bash
source <(COMPLETE=bash chvm)
```

For zsh or fish, generate completions manually:

```bash
source <(COMPLETE=zsh chvm)    # zsh
source <(COMPLETE=fish chvm)   # fish
```

---

### chvm pull

Pull an OCI image from a container registry.

```
chvm pull <IMAGE>
```

Images are pulled from Docker Hub by default. Other OCI-compatible registries work too. Both public and private images are supported.

```bash
chvm pull alpine:latest                        # Docker Hub library image
chvm pull busybox:1.36                         # Specific tag
chvm pull ubuntu:22.04                         # Ubuntu
chvm pull ghcr.io/user/repo:v1                 # GitHub Container Registry
```

Registry selection is automatic based on the image reference format:

- `alpine:latest` -- defaults to `docker.io/library/alpine:latest`
- `myuser/myimage` -- defaults to `docker.io/myuser/myimage:latest`
- `ghcr.io/user/repo:v1` -- uses GitHub Container Registry as-is
- `localhost/image`, `localhost:5000/image` -- the first component is a registry if it is `localhost` or contains a `.` or `:`

Credentials are resolved from `~/.docker/config.json` (see `chvm login`). If no credentials are found, anonymous access is used.

Images are cached in `/var/lib/chvm/images/`. `chvm pull` always asks the registry for the current image and downloads only layers that are not cached yet; `run` and `create` use a cached image without asking.

The manifest, the config and every layer are verified against their sha256 or sha512 digests. Only `linux/amd64` images are supported. If the registry does not have the image or denies access, chvm looks for it in the local Docker or Podman.

---

### chvm run

Create and start a VM in one step.

```
chvm run [OPTIONS] <IMAGE> [CMD...]
```

All options of chvm must come **before** the image. Everything after the image is the guest's command, including its flags: `chvm run --rm alpine:latest ls -la /`. A command replaces both the entrypoint and the default command of the image.

| Option                               | Default        | Description                                          |
| ------------------------------------ | -------------- | ---------------------------------------------------- |
| `--name <NAME>`                      | auto-generated | VM name                                              |
| `--cpus <N>`                         | 1              | Number of vCPUs, at most the CPUs of the host        |
| `--memory <SIZE>`                    | 512            | Memory in MB, or with a suffix: `512m`, `1g`         |
| `--storage <TYPE>`                   | virtiofs       | Storage backend: `block` or `virtiofs`               |
| `--disk-size <SIZE>`                 |                | Root disk size, `block` only (`2G`, `1536M`)         |
| `--storage-quota <SIZE>`             |                | Limit on what the guest can write to its root filesystem, `virtiofs` only |
| `--network <MODE>`                   | tap            | Network mode: `tap`, `mycelium`, `mycelium-host`, `lan`, or `none` |
| `--bridge <NAME>`                    | from config    | Bridge of the host to join, only with `--network lan` |
| `--ip <ADDRESS/PREFIX>`              | from DHCP      | Static address, only with `--network lan`            |
| `--gateway <ADDRESS>`                |                | Default gateway of `--ip`                            |
| `-p, --publish <HOST:GUEST[/PROTO]>` |                | Port forward, optional `/tcp` or `/udp` (repeatable); not without a network |
| `-e, --env <NAME[=VALUE]>`           |                | Environment variable (repeatable), see [below](#environment-of-the-command) |
| `--env-file <FILE>`                  |                | File of environment variables (repeatable), see [below](#environment-of-the-command) |
| `-u, --user <USER[:GROUP]>`          | image's user   | User to run the command as, by name or ID            |
| `-w, --workdir <DIR>`                | image's        | Directory to run the command in; must exist in the guest |
| `-v, --volume <HOST:GUEST[:ro]>`     |                | Volume mount (repeatable)                            |
| `--disk <NAME:PATH[:ro]>`            |                | Attach a [data disk](#data-disks) (repeatable)       |
| `--kernel <PATH>`                    |                | Custom kernel path                                   |
| `-d, --detach`                       | false          | Run in background                                    |
| `-i, --interactive`                  | false          | Pass stdin to the command                            |
| `-t, --tty`                          | false          | Run the command in a terminal                        |
| `--show-boot`                        | false          | Also print the messages of the guest's kernel and init, on stderr; not with `-d` |
| `--rm`                               | false          | Remove VM when it exits                              |
| `--rootfs <DIR>`                     |                | Use local rootfs directory; `<IMAGE>` is still required, but ignored |
| `--mycelium-peers <ADDR>`            | from config    | Mycelium peer addresses (repeatable), only with `--network mycelium` |
| `--mycelium-expose <PORT>`           | none           | What the overlay may connect to: `PORT`, `PORT/udp` or `all` (repeatable), only with `--network mycelium-host` |

`--memory` must have room for the guest's kernel: at least 45 MB for the custom kernel, and about 82 MB for one extracted from an Ubuntu host. Less is refused with the exact minimum. The workload needs memory on top of that.

Suffixes of sizes are `k`, `m`, `g` and `t`, in upper or lower case, for powers of 1024. Without one, `--memory` is in MB, and `--disk-size` and `--storage-quota` are in bytes.

Defaults for `--cpus`, `--memory`, `--storage`, `--disk-size`, `--storage-quota`, `--network` and `--kernel` can be set in [config.json](#configjson). The command, environment and settings are passed on the kernel command line, which is limited to 2047 bytes; a VM that exceeds it is refused.

```bash
# Foreground (blocks until exit)
chvm run --rm alpine:latest echo "hello world"

# Interactive shell
chvm run --rm -it alpine:latest sh

# In a pipe
tar c src | chvm run --rm -i alpine:latest sh -c 'tar x && ls -R' > listing

# Detached
chvm run -d --name myvm alpine:latest sleep 3600

# Full example
chvm run -d \
  --name web \
  --cpus 2 \
  --memory 1024 \
  -e APP_ENV=production \
  -p 8080:80 \
  -v /data/app:/app \
  alpine:latest /app/server
```

With `-d`, `chvm run` prints only the VM ID, once the VM runs.

#### Environment of the Command

`-e NAME=VALUE` sets a variable. `-e NAME` passes on the value it has in chvm's own environment, and does nothing if it is not set there. Values set with `-e` override those of the image.

`--env-file FILE`, for `run`, `create` and `exec`, takes a variable from each line of a file:

```
# A comment, on a line of its own
API_URL=http://192.168.200.1:9000
GREETING="quotes and # are part of the value"
API_TOKEN
```

`NAME=VALUE` is taken literally: there is no quoting, escaping or expansion, and the value is everything after the first `=`. A bare `NAME` is like `-e NAME`. Blank lines and lines that start with `#` are skipped. A later file wins over an earlier one, and `-e` wins over all of them, wherever it stands on the command line. A name must not be empty or contain spaces, so write neither `export NAME=VALUE` nor `NAME = VALUE`.

**For secrets, use a file that only you can read.** What is written as `-e NAME=VALUE` is in the process list and the log of `sudo`; the content of a file is not:

```bash
(umask 077 && echo "API_TOKEN=$(cat token)" > app.env)
sudo chvm run --rm --env-file app.env alpine:latest env
```

`sudo` and `doas` also remove most variables before chvm sees them, so `-e NAME`, or a bare `NAME` in a file, often finds nothing. If you want to pass on a variable of your shell, keep it explicitly:

```bash
export API_URL=http://192.168.200.1:9000
sudo --preserve-env=API_URL chvm run --rm -e API_URL alpine:latest env
```

None of this makes a value secret in the guest, see [Known limitations](security.md#known-limitations).

#### Input and Output

In the foreground, `chvm run` writes exactly what the command writes, stdout to stdout and stderr to stderr. Messages of chvm go to stderr. The messages of the guest's kernel and init are shown, on stderr, with `--show-boot` or if the VM or guest init fails.

| Options | stdin of the command | stdout and stderr | `Ctrl+C` |
| ------- | -------------------- | ----------------- | -------- |
| none    | Empty                | Separate          | Stops the VM gracefully, the second one forces it |
| `-i`    | stdin of chvm, up to its end | Separate  | As above |
| `-it`   | Your terminal        | One terminal      | Goes to the command |

- `-t` needs a terminal on stdin, unless you also use `-d`. For piped input use `-i` alone.
- With `-it`, `Ctrl+P, Ctrl+Q` leaves the VM running in the background, and so does closing the terminal. You cannot connect to the command again, but `chvm exec -it` opens a shell and `chvm logs` shows its output.
- Without `-i`, a shell has nothing to read and ends at once. `chvm run -d alpine:latest` therefore stops right away; `-dit` keeps its shell running.
- Without `-t`, output goes to a pipe. Many programs then write it in blocks, so it appears late; Python for example needs `-u` or `PYTHONUNBUFFERED=1`.
- If the reader of the output goes away, as in `chvm run alpine:latest yes | head -1`, the VM is stopped and the exit code is 141.
- If chvm itself is killed, the VM keeps running, and its output is in the logs. With `-i` its input ends.
- SIGTERM to chvm stops the VM like `Ctrl+C`.

#### Exit Codes

A foreground `chvm run` exits with the code of the guest's command. Other codes:

| Code | Meaning |
| ---- | ------- |
| 125  | chvm, the VM or the guest init failed, for example because the image or `--user` does not exist, or `-p` is used without a network (also from `chvm create`) |
| 126  | The command cannot be executed |
| 127  | The command was not found |
| 128+n | The command was killed by signal n |
| 137  | The VM was killed before the command reported a code |

With `-d`, `chvm run` exits with 0 as soon as the VM runs. How the command ends is shown by `chvm list --all`. The exception is a command that does not exist in the image: `chvm run -d` then exits with 127 and leaves no VM. This is not checked if the VM has volumes, which may contain the command.

A VM that fails to start is removed, with or without `--rm`, and the end of its logs is printed. If the command cannot be started, the reason is on stderr.

---

### chvm create

Create a VM without starting it.

```
chvm create [OPTIONS] <IMAGE> [CMD...]
```

Takes the same options as `chvm run` except `-d`, `--rm` and `--show-boot`. Prints only the ID of the VM, which is created in `Created` state and can be started later with `chvm start`.

```bash
chvm create --name worker alpine:latest /usr/bin/worker
chvm start worker
```

---

### chvm start

Start created, stopped or failed VMs.

```
chvm start <CONTAINER>...
```

`<CONTAINER>` can be the VM name, full ID, or a unique ID prefix.

`start`, `stop` and `rm` accept several VMs and handle them one after the other. They print each one that is done, go on after a failure, and exit with 1 if there was any.

---

### chvm stop

Stop running VMs.

```
chvm stop [-t SECONDS] <CONTAINER>...
```

| Option                 | Default | Description                                                   |
| ---------------------- | ------- | ------------------------------------------------------------- |
| `-t, --time <SECONDS>` | 20      | How long each guest may take to shut down; `0` forces it at once |

The guest is asked to shut down: the command gets SIGTERM (also SIGHUP if it has a terminal and ignores SIGTERM, as an interactive shell does), and SIGKILL if it is still running after three quarters of `--time` (or 5 seconds before its end, if that is later). The rest of the time is for ending other processes, syncing the filesystems and powering off. If the VM is still running 2 seconds after `--time`, or the guest does not answer, the hypervisor is shut down, which is like cutting the power.

---

### chvm rm

Remove VMs.

```
chvm rm [-f] <CONTAINER>...
```

| Option        | Description                          |
| ------------- | ------------------------------------ |
| `-f, --force` | Remove even if running, without a graceful shutdown |

```bash
chvm rm myvm           # Remove stopped VM
chvm rm -f myvm        # Force remove running VM
chvm rm web db         # Remove several
```

---

### chvm exec

Execute a command inside a running VM.

```
chvm exec [OPTIONS] <CONTAINER> <CMD...>
```

| Option                  | Description                           |
| ----------------------- | ------------------------------------- |
| `-e, --env <NAME[=VALUE]>` | Set environment variable (repeatable). Without a value, pass on [that of chvm](#environment-of-the-command) |
| `--env-file <FILE>` | Take variables from a [file](#environment-of-the-command) (repeatable) |
| `-w, --workdir <DIR>`   | Set working directory                 |
| `-i, --interactive`     | Pass stdin to the command             |
| `-t, --tty`             | Run the command in a terminal         |

```bash
chvm exec myvm echo hello
chvm exec myvm ls -la /
chvm exec myvm ping -c 4 8.8.8.8
chvm exec -e DB=prod myvm env
chvm exec -w /tmp myvm pwd
chvm exec -it myvm sh
chvm exec -i myvm sh -c 'cat > /tmp/file' < file
```

Options like `-e` and `-i` must come before the container name. Everything after the container name is the command. A `--` separator before the command is optional.

The command runs as root, whatever `--user` the VM has. Without `-i` its stdin is empty. `-t` needs a terminal on stdin; every key then goes to the command, so end a shell with `exit`. `chvm exec` returns the command's exit code, 126 if it cannot be executed or 127 if it is not found. If you interrupt it, the command in the guest is ended too.

Right after a start, `exec` and `attach` wait up to 15 seconds for the guest to be ready.

---

### chvm attach

Attach an interactive shell to a running VM.

```
chvm attach <CONTAINER>
```

Like `chvm exec -it`, but takes the first shell the guest has of `bash`, `ash` and `sh`, and `Ctrl+P, Ctrl+Q` ends the session. It is a new shell, not a connection to the command of the VM. It returns the exit code of the shell, and needs a terminal on stdin.

```bash
chvm attach myvm
# You're now inside the VM
# Ctrl+P, Ctrl+Q or 'exit' to leave (VM keeps running)
```

---

### chvm console

Open the serial rescue console of a running VM.

```
chvm console <CONTAINER>
```

Attaches your terminal to the VM's serial port (ttyS0). The kernel is booted with `console=ttyS0 console=hvc0`, so kernel messages and early panics appear here even when guest init or the vsock path (used by `exec`/`attach`) is broken, and chvm-init keeps a rescue `/bin/sh` running on the serial port.

Detach with `Ctrl+Q` (minicom-style; the VM keeps running). The console also exits by itself when the VM shuts down. Only one `chvm console` can be connected to a VM at a time.

```bash
chvm console myvm
# Connected to serial console. Press Ctrl-Q to exit.
# ...kernel messages and a root shell on /dev/ttyS0...
# Ctrl-Q to detach
```

Use this as the first diagnostic step when a VM won't boot, when `chvm attach` can't connect, or when `chvm logs --boot` stops early — everything the kernel printed before init died is visible here.

---

### chvm list

List VMs.

```
chvm list [-a] [-q]
```

Aliases: `chvm ps`, `chvm ls`

| Option        | Description                          |
| ------------- | ------------------------------------ |
| `-a, --all`   | Show all VMs (default: running only) |
| `-q, --quiet` | Print only the IDs                   |

A VM that ended by itself or was stopped is `stopped`, followed by the exit code of its command, if it reported one: `stopped (3)`. A VM that crashed or could not start is `failed`. `PORTS` shows the published ports of running VMs, as `HOST->GUEST/PROTOCOL`, and for a VM in [LAN mode](#lan-networking) its address.

```bash
chvm list              # Running VMs only
chvm list --all        # All VMs including stopped
chvm ps                # Alias
chvm ls -a             # Alias with --all
chvm rm -f $(chvm list -aq)   # Remove all VMs
```

---

### chvm logs

Show the output of a VM's command.

```
chvm logs [-f] [--boot] <CONTAINER>
```

| Option         | Description       |
| -------------- | ----------------- |
| `-f, --follow` | Print new output until the VM stops |
| `--boot`       | Show the messages of the guest's kernel and init instead |

Shows the output since the last start of the VM, stdout on stdout and stderr on stderr. To see only errors, use `chvm logs myvm 2>&1 >/dev/null`. A command with a terminal (`-t`) has only stdout. The output of `chvm exec` and `chvm attach` is not logged.

`-f` ends when the VM stops or is removed; it does not go on with the next start.

Both kinds of output are in `console.log` in the VM's directory, which grows as long as the VM runs. The log of the run before is kept as `console.log.1`. The file marks what the command wrote with control characters, so read it with `chvm logs`.

---

### chvm inspect

Show detailed VM information as JSON.

```
chvm inspect <CONTAINER> [--check-mycelium-health]
```

Returns the full `RuntimeState` including VM config, network state, storage state, timestamps, and process IDs. It contains the values of environment variables. Members of the `chvm` group get a summary without secrets, with `vm_config.init.program` and `vm_config.init.env_names` instead of `cmd` and `env`; `--check-mycelium-health` has no effect for them.

For VMs using mycelium networking, `--check-mycelium-health` asks the guest for its address and health, and updates `network_state.mycelium_ip` and `network_state.mycelium_health` before displaying. Without this flag, inspect returns instantly using the last known state; `mycelium_ip` is `null` until the first check.

```bash
# Show full state
chvm inspect myvm

# Include a live mycelium health check
chvm inspect myvm --check-mycelium-health

# Extract just the mycelium IP
chvm inspect myvm --check-mycelium-health | jq -r '.network_state.mycelium_ip'
```

---

### chvm stats

Show resource usage of a running VM: CPU, memory, network and block I/O.

```
chvm stats [--json] <CONTAINER>
```

CPU and memory are those of the VM's hypervisor process, measured over half a second. 100% CPU is one CPU of the host, so a VM with 2 vCPUs can use 200%. The memory is what the VM really takes on the host, including the page cache of the guest, which rarely gives back what it has used once. For the view from inside, run `chvm exec <CONTAINER> free -m`. The `virtiofsd` processes of the VM are not included.

`--json` prints the same as `cpu_percent`, `cpu_seconds`, `memory_used_bytes` and `counters`.

Needs root, because it asks the hypervisor.

---

### chvm events

Show the state transitions of a VM with their times (UTC) and reasons. The last 32 are kept.

```
chvm events <CONTAINER>
```

---

### chvm images

List or remove cached OCI images.

```
chvm images
chvm images rm <IMAGE>
chvm rmi <IMAGE>
```

`chvm images` shows reference, digest, size, and pull date for all cached images. `chvm rmi` is short for `chvm images rm`; both accept a reference or a digest and refuse to remove an image that a VM uses.

---

### chvm login

Log in to a container registry.

```
chvm login [-u USERNAME] [-p PASSWORD | --password-stdin] [SERVER]
chvm logout [SERVER]
```

`SERVER` defaults to `docker.io`. What is not given is asked for. Prefer `--password-stdin` in scripts: a password in `-p` is visible in the process list.

```bash
echo "$TOKEN" | chvm login -u myuser --password-stdin ghcr.io
```

Credentials are stored base64-encoded, **not encrypted**, in `~/.docker/config.json`, readable only by you. Docker's credential helpers (`credsStore`, `credHelpers`) are left alone but not used.

---

### chvm prune

Remove all stopped and failed VMs.

```
chvm prune [-y]
```

| Option      | Description                                                           |
| ----------- | --------------------------------------------------------------------- |
| `-y, --yes` | Skip the confirmation prompt, which is only shown on a terminal anyway |

---

### chvm disk

Manage [data disks](#data-disks).

```
chvm disk create <NAME> --size <SIZE>
chvm disk list                          # or ls
chvm disk rm <NAME>...                  # or remove
```

`list` shows each disk's capacity, the space it takes up on the host, and the VMs it is attached to, with those that are running marked. All of these need root.

---

### chvm doctor

Check system requirements and optionally clean up leaked resources.

```
chvm doctor [--gc [--dry-run]]
```

Checks for:

- The configuration file
- Cloud Hypervisor and `chvm-init`
- virtiofsd
- Kernel availability
- mkfs.ext4 and qemu-img
- ip (iproute2), iptables, ebtables and settings that affect guest networking
- /dev/net/tun and /dev/kvm access
- Data directory

Exits with 1 if a required check fails.

**Garbage collection (`--gc`):**

When passed `--gc`, doctor also cleans up leaked host resources left behind by crashed or killed VM processes:

- Marks VMs recorded as running whose process has died as Failed (or Stopped, if their command had finished), and releases their network and storage
- Removes TAP devices and firewall rules recorded for, or tagged with the ID of, VMs that are not running
- Kills `virtiofsd` processes of VMs that are not running
- Removes shared base disks that no VM uses

VMs that another chvm is working on are skipped, and so are rules of VMs it does not know, which may belong to another `CHVM_HOME`. `--dry-run` prints what would be removed and changes nothing.

```bash
sudo chvm doctor --gc --dry-run
sudo chvm doctor --gc
```

> **Note:** The `--gc` flag requires root privileges, also with `--dry-run`.

---

### chvm setup

Setup system dependencies.

```
chvm setup [COMPONENT]
```

Components: `all` (default), `kernel`, `network`

- `all`: Creates the `chvm` group and the data directory, gives the group access to it, extracts the host kernel, and sets a default kernel if there is none
- `kernel`: Only extracts the host kernel; choose the default with `chvm kernel set-default`
- `network`: Nothing to do; the bridge and the firewall rules are created when the first VM starts

It can be repeated at any time.

---

### chvm kernel

Manage kernels.

```
chvm kernel <SUBCOMMAND>
```

| Subcommand           | Description                                            |
| -------------------- | ------------------------------------------------------ |
| `list`               | List available kernels in `/var/lib/chvm/kernels/`           |
| `set-default <NAME>` | Set the default kernel (creates vmlinux symlink)       |
| `extract-host`       | Extract vmlinux from the running host kernel           |
| `check [PATH]`       | Check kernel capabilities (vsock, virtiofs, IPv6, TUN) |

```bash
chvm kernel list
chvm kernel extract-host
chvm kernel set-default vmlinux-host
chvm kernel check
```

---

### chvm version

Show version information.

```
chvm version
```

Displays chvm version and the detected Cloud Hypervisor version.

---

## Networking

### TAP Networking (Default)

chvm creates a Linux bridge (`chvm0`) with subnet `192.168.200.0/24`. Each VM gets a TAP device attached to this bridge and the first address in the range `192.168.200.2-254` that no active VM has. A VM may get another address on its next start.

```
Host (192.168.200.1)
  |
  +-- chvm0 bridge
       |
       +-- tap-<vm1> --- VM1 (192.168.200.2)
       |
       +-- tap-<vm2> --- VM2 (192.168.200.3)
```

NAT masquerading is configured so VMs can access the internet through the host's default route. The guest uses the host's DNS servers, or 8.8.8.8, 8.8.4.4 and 1.1.1.1 if the host has none that a guest can reach.

VMs cannot connect to each other directly, and ports that are not published are not reachable from other machines. The host itself can reach a VM at its address, and VMs can reach services that listen on the host. See the [firewall rules](security.md#network-isolation).

Starting fails if the host already has a route that overlaps `192.168.200.0/24`.

If no static IP is passed via the kernel cmdline, the guest init falls back to a DHCP client of the image. (LAN mode uses its own.)

### Port Forwarding

Use `-p HOST:GUEST` to forward host ports to guest ports. An optional `/tcp` or `/udp` suffix specifies the protocol (default: tcp). Ports need a network: `-p` with `--network none`, or with no `--network` while `default_network_mode` is `none`, is refused with exit code 125.

```bash
chvm run -d --name web -p 8080:80 -p 8443:443 alpine:latest sleep 3600

# UDP port forwarding
chvm run -d --name dns -p 5353:53/udp alpine:latest sleep 3600
```

This creates iptables DNAT rules that forward traffic from the host port to the VM's assigned IP and guest port. The port is reachable from other machines, from the host (including `127.0.0.1`, but not IPv6 `::1`), and from other VMs through the host's address. Rules are automatically cleaned up when the VM is stopped or removed.

A VM does not start if a host port is taken, by another active VM or by any program that listens on it, because the rules would take over its traffic. It does not matter which IPv4 address the program listens on, except that addresses in `127.0.0.0/8` other than `127.0.0.1` are left alone: the resolver on `127.0.0.53:53` does not get in the way of `-p 53:53/udp`. A program that listens only on IPv6 does not either.

While the VM runs, its `cloud-hypervisor` process holds the port, so a program that wants to listen on it later fails with "Address already in use". This is not possible if something like that resolver or an outgoing connection uses the same port number; then a program started later gets no traffic on the published port.

> **Docker hosts:** if `net.bridge.bridge-nf-call-iptables` is 1, as Docker usually sets it, VMs cannot reach each other's published ports. Access from the host and from other machines is not affected. `chvm doctor` reports this.

### Mycelium Networking

[Mycelium](https://github.com/threefoldtech/mycelium) provides a peer-to-peer IPv6 overlay network. With `--network mycelium`, described here, every VM runs a node of its own; to use the node of the host instead, see [Mycelium Through the Host](#mycelium-through-the-host). Each VM gets a globally-unique IPv6 address derived from a generated key pair. It is only used with `--network mycelium`, or if the config makes it the default.

> **Note:** With the default public peers, every service that listens on the VM's mycelium address can be reached by anyone on that network. chvm does not filter it.

#### Setup

Download the mycelium binary (one-time step):

```bash
sudo install -d -m 755 /usr/local/lib/chvm
curl -sL https://github.com/threefoldtech/mycelium/releases/download/v0.7.3/mycelium-x86_64-unknown-linux-musl.tar.gz \
  | sudo tar xz --no-same-owner -C /usr/local/lib/chvm
sudo chmod 755 /usr/local/lib/chvm/mycelium
```

The mycelium binary is automatically injected into the guest rootfs when `--network mycelium` is used. See [Helper Binaries](#helper-binaries) for where it is searched.

#### Running

```bash
chvm run -d --name myc1 --network mycelium \
  --mycelium-peers tcp://188.40.132.242:9651 \
  --mycelium-peers tcp://136.243.47.186:9651 \
  alpine:latest sleep 3600
```

After boot, the guest will have both a TAP interface (`eth0`) for local/internet access and a mycelium TUN interface with a global IPv6 address.

#### Inspecting the Mycelium Address

Mycelium starts next to the guest's command and needs a moment to get its address. Ask for it, and for the health of the mycelium process, with:

```bash
chvm inspect myc1 --check-mycelium-health | jq '.network_state | {mycelium_ip, mycelium_health}'
```

You can also query it from inside the guest:

```bash
chvm exec myc1 ip -6 addr show dev mycelium scope global
chvm exec myc1 mycelium inspect --json --key-file /etc/mycelium/priv_key.bin
```

#### VM-to-VM Communication

Two VMs on the mycelium network can reach each other via their IPv6 addresses:

```bash
# Start two VMs
chvm run -d --name myc1 --network mycelium \
  --mycelium-peers tcp://188.40.132.242:9651 \
  --mycelium-peers tcp://136.243.47.186:9651 \
  alpine:latest sleep 3600
chvm run -d --name myc2 --network mycelium \
  --mycelium-peers tcp://188.40.132.242:9651 \
  --mycelium-peers tcp://136.243.47.186:9651 \
  alpine:latest sleep 3600

# Get myc2's address
MYC2_IP=$(chvm inspect myc2 --check-mycelium-health | jq -r '.network_state.mycelium_ip')

# Ping from myc1 to myc2
chvm exec myc1 ping -6 -c 4 "$MYC2_IP"
```

### LAN Networking

With `--network lan` a VM is a machine of its own on a network of your host: it gets an address there, and every machine on that network reaches all its ports. Nothing is translated or forwarded.

```bash
chvm run -d --name web --network lan --bridge br0 alpine:latest sleep 3600
chvm list                      # PORTS shows the address of the VM
chvm run -d --name db --network lan --bridge br0 \
  --ip 192.168.1.50/24 --gateway 192.168.1.1 alpine:latest sleep 3600
```

`lan_bridge` in [config.json](#configjson) saves the `--bridge`; with `default_network_mode` set to `lan` as well, plain `chvm run` puts VMs on the LAN. These settings are fixed when the VM is created.

#### The bridge is yours

chvm needs a Linux bridge that already exists and is up. It never creates, configures or deletes it, its addresses or routes; it only adds and removes its own TAP device. `chvm0`, the bridge of TAP mode, is refused.

To put VMs on your wired network, the Ethernet interface has to be a port of the bridge, and the host's address has to move to the bridge. Set this up with the tool that manages your network, and keep another way into a remote machine while you do. With netplan, for example:

```yaml
network:
  version: 2
  ethernets:
    eno1: {}
  bridges:
    br0:
      interfaces: [eno1]
      dhcp4: true
      macaddress: "aa:bb:cc:dd:ee:ff"   # that of eno1, to keep the host's address
      parameters:
        stp: false
```

- A Wi-Fi interface cannot be bridged like this: an access point only accepts frames from the MAC address that signed on.
- Many hosting providers and hypervisors drop frames with MAC addresses they do not know. There a VM gets no answer unless they are allowed.
- With spanning tree on, a new port passes nothing for a while (30 seconds by default), and the VM gets its address only after that.

#### Addresses

- **DHCP** (default): chvm's guest init has a DHCP client of its own, so the image needs none. It renews the lease as long as the VM runs, sends the VM's name as host name, and uses the DNS servers and search domain of the lease (those of the host if it has none). Booting waits up to 10 seconds for a lease before the command starts; the client keeps trying after that. The client asks the server to answer by broadcast, and a server that ignores this is not heard.
- **Static**: `--ip 192.168.1.50/24`, with `--gateway` for a default route. DNS servers are those of the host, as in TAP mode. Nothing checks that the address is free.

`chvm inspect` and `chvm list` ask a running DHCP VM for its address over vsock and record it in `network_state.ip_address`; the `chvm` group sees the last one recorded.

The MAC address is random, locally administered (`02:...`), and stays with the VM, so a DHCP server gives it the same address again. See `network_state.mac_address` to make a reservation for it.

IPv6 is left to the network: the guest configures itself from router advertisements of your routers, as any Linux machine does.

#### Docker and other firewalls

With `net.bridge.bridge-nf-call-iptables=1`, which Docker sets, frames that a bridge forwards pass the host's `FORWARD` chain, and Docker's policy there drops them. chvm then adds rules that accept the frames of the VM's own TAP device, and removes them with the VM. They come first, so rules of yours in `FORWARD` do not filter this VM's traffic. If you start Docker, or reload a firewall, while a LAN VM runs and it loses its network, stop and start the VM.

#### What differs from TAP mode

- `-p` is refused: every port of the VM is reachable at its address.
- VMs on the bridge reach each other directly.
- `exec`, `attach` and `logs` work as always: they use vsock, not the network.

See [Security](security.md#lan-mode) for what this opens.

### Mycelium Through the Host

If the host already runs a mycelium node, a VM can use it instead of running its own: `--network mycelium-host`. The VM gets the usual network (`eth0`, NAT, `-p`) and a second NIC, `eth1`, with one address out of the /64 that the host's node owns. The guest needs no mycelium binary, no key and no peers.

```bash
sudo chvm run -d --name web --network mycelium-host --mycelium-expose 80 nginx:alpine
sudo chvm inspect web | jq -r .network_state.mycelium_ip
```

#### What the host needs

- A running mycelium node with a TUN device (not `--no-tun`). chvm finds it by the address the TUN holds, a /7 in `400::/7`. With several such nodes, name the one to use in `config.json`: `"mycelium_interface": "mycelium"`.
- `ip6tables`. Without it, VMs of this mode do not start.
- IPv6 forwarding, `net.ipv6.conf.all.forwarding=1`. **chvm does not switch it on.** It changes the whole host: the host stops accepting router advertisements, and so can lose its IPv6 address and default route, unless `accept_ra` is 2 on the uplink; and it routes between all its interfaces unless a firewall says otherwise. To switch it on (replace `eth0` with the interface of your IPv6 default route, `ip -6 route show default`):

  ```bash
  sudo sysctl -w net.ipv6.conf.eth0.accept_ra=2
  sudo sysctl -w net.ipv6.conf.all.forwarding=1
  ```

  Put both into a file in `/etc/sysctl.d/` to keep them after a reboot.

`chvm doctor` says whether the mode is usable, and why not.

#### Who can reach whom

From the VM, everything in `400::/7` except the host itself can be reached through `eth1`. From the overlay, **nothing can reach the VM** unless you say so, apart from replies to connections it made:

| Option | The overlay can connect to |
| ------ | -------------------------- |
| (none) | nothing, not even ping |
| `--mycelium-expose 80 --mycelium-expose 53/udp` | TCP port 80 and UDP port 53 |
| `--mycelium-expose all` | every port, and ping |

`-p` stays IPv4 only. The host cannot connect to a VM's mycelium address, and VMs of one host cannot reach each other over mycelium, not even exposed ports.

#### Address

The address is derived from the VM's ID and the node's /64, so it stays the same over stop and start. If the host's node gets another key, its /64 changes: a running VM keeps the old address, which no longer works (`chvm inspect --check-mycelium-health` says `unhealthy`), and gets one in the new /64 when it is started again.

The guest reaches `400::/7` only; this mode does not give it IPv6 access to anything else.

#### Checksums

`eth1` takes packets whose checksum is not finished, as virtio network devices usually can. It has to: mycelium (seen with 0.7.9) merges what it receives into large packets with a wrong partial checksum, which does no harm as long as nobody computes the rest. So a capture in the guest shows wrong checksums, and a guest that forwards what arrives on `eth1` on to another machine or network may pass on corrupt packets.

### No Networking

```bash
chvm run -d --network none alpine:latest sleep 3600
```

Disables all network configuration. The VM has no external connectivity but vsock (exec/attach) still works.

---

## Storage

### VirtioFS Backend (Default)

The `virtiofs` backend uses virtiofsd to share the rootfs:

```bash
chvm run -d --storage virtiofs --name myvm alpine:latest sleep 3600
```

Creates an overlay filesystem on the host, so that writes do not modify the cached rootfs, and launches virtiofsd on it. The kernel boots with `root=rootfs rootfstype=virtiofs` and mounts the virtiofs share directly as the root filesystem.

What the guest writes takes space on the host without a limit, unless `--storage-quota` sets one. The quota is a filesystem image of that size, which keeps its data across restarts.

**Requirements:**

- `virtiofsd` installed (typically at `/usr/libexec/virtiofsd` or `/usr/lib/qemu/virtiofsd` — check with `chvm doctor`)
- A kernel with `CONFIG_FUSE_FS=y` and `CONFIG_VIRTIO_FS=y`

The custom kernel built by `scripts/build-kernel.sh` has both drivers compiled in. The host-extracted kernel (`vmlinux-host`) typically has not. If a requirement is missing, chvm uses the block backend, which `chvm doctor` reports; with an explicit `--storage virtiofs`, it fails instead.

### Block Device

The `block` backend boots from an ext4 disk (`/dev/vda`):

1. Once per image, a base disk is built from the rootfs with `chvm-init` and the kernel modules in it. It is never changed afterwards.
2. Each VM gets a qcow2 overlay on that base, which is instant and holds only what the VM writes. Without `qemu-img`, it gets a full copy.

```bash
chvm run -d --storage block --disk-size 4G --name myvm alpine:latest sleep 3600
```

The base has room for 1.5 times the image's content and is at least 512MB. `--disk-size` makes the VM's disk bigger; the guest grows the filesystem at boot. A size below the base is an error.

### Volume Mounts

Share host directories with the guest:

```bash
chvm run -d -v /host/path:/guest/path alpine:latest sleep 3600
chvm run -d -v /data:/mnt/data:ro alpine:latest sleep 3600    # read-only
```

The host path must be an existing directory, and the guest path must be absolute. Each volume mount runs its own virtiofsd instance on the host directory itself: **what the guest writes changes the files on the host**, and it writes as root. The guest init mounts the volumes at the specified paths using virtiofs.

`:ro` is enforced on the host, by virtiofsd's `--readonly` option. If the installed virtiofsd does not have it (1.10.0 does not), read-only volumes are refused. A volume that cannot be set up makes the start fail.

### Data Disks

A data disk is block storage that is not part of any VM and outlives all of them. Unlike a volume, it is a filesystem of the guest's own, which the host never mounts.

```bash
chvm disk create pgdata --size 10G
chvm run -d --name db --disk pgdata:/var/lib/data alpine:latest sleep infinity
chvm rm -f db
chvm run --rm --disk pgdata:/mnt alpine:latest ls /mnt   # the data is still there
```

The disk is a sparse file, `/var/lib/chvm/disks/<name>.img`, with an ext4 filesystem: it takes up only what has been written. It works with both storage backends, and `--disk` can be repeated for up to 8 disks. Names are up to 20 letters, digits, `_`, `.` and `-`; the minimum size is 16M.

- The disk must exist before a VM is created with it. The guest mounts it at the path before the command starts, creating the directory if needed. If it cannot be mounted, the VM ends with exit code 125 without running the command, and `chvm logs` or the output of `run` says why. As with volumes, `run -d` and `start` have already returned by then.
- The path must be absolute, and not `/` or anything in `/proc`, `/sys` or `/dev`. Two disks, or a disk and a volume, cannot have the same path; one may be inside the other.
- **A disk is used by one VM at a time.** Several stopped VMs may have it attached; starting one while another is running is refused.
- A new disk belongs to root, as does its `lost+found` directory. For a command that runs as another user (`-u`, or the image's), run `chown` on the mount point once.
- With `:ro` the hypervisor refuses writes, whatever the guest does.
- `chvm stop`, and the end of the command, unmount the disk cleanly. If a VM is killed (`stop --time 0`, `rm -f`, a crash of the host), what had not been synced is lost, and ext4 replays its journal at the next mount. A `:ro` disk cannot be recovered that way: attach it once without `:ro`.
- Removing a VM never deletes its disks, and neither do `prune` and `doctor --gc`. Only `chvm disk rm` does, and it refuses while any VM, running or not, has the disk attached.

There is no resizing, no attaching to a running VM, and no sharing between running VMs. To get at the data from the host, mount the image (`mount -o loop`) while no VM uses it.

---

## Configuration

### Data Directory

Default: `/var/lib/chvm`, for every user.

Override with the `CHVM_HOME` environment variable. The directory, and those above it, must not be writable by users other than root and the one calling `sudo`/`doas`; see [Security](security.md#data-directory). VMs in different data directories do not know of each other, but share the network.

### config.json

Location: `/var/lib/chvm/config.json`

```json
{
  "default_vcpu": 2,
  "default_memory_mb": 1024,
  "default_storage_backend": "block"
}
```

All fields are optional. Command-line options take precedence over them. A file with an unknown field or an invalid value is an error.

| Field | Default | Description |
| ----- | ------- | ----------- |
| `default_vcpu` | `1` | Number of vCPUs |
| `default_memory_mb` | `512` | Memory in MB |
| `default_network_mode` | `"tap"` | `tap`, `mycelium`, `mycelium-host`, `lan` or `none` |
| `lan_bridge` | none | Bridge of the host that VMs in [LAN mode](#lan-networking) join |
| `default_storage_backend` | `"virtiofs"` | `virtiofs` or `block` |
| `default_block_disk_size_mb` | `null` | Default for `--disk-size`, in MB |
| `default_virtiofs_quota_mb` | `null` | Default for `--storage-quota`, in MB |
| `default_bridge` | `"chvm0"` | Name of the bridge, up to 15 characters |
| `default_mycelium_peers` | two public peers | Peers for `--network mycelium` without `--mycelium-peers` |
| `mycelium_interface` | `null` | TUN device of the host's mycelium node, for `mycelium-host` on a host with several |
| `kernel_path` | `null` | Kernel to boot instead of the default one |
| `virtiofsd_bin` | `null` | virtiofsd to use instead of the one found |
| `cloud_hypervisor_bin` | `null` | Cloud Hypervisor to use instead of the one found; `CHVM_CH_BIN` takes precedence |

### Environment Variables

| Variable                 | Description                                                             |
| ------------------------ | ----------------------------------------------------------------------- |
| `CHVM_HOME`              | Data directory (default: `/var/lib/chvm`)                               |
| `CHVM_CH_BIN`            | Cloud Hypervisor binary                                                 |
| `CHVM_INIT_BIN`          | `chvm-init` binary to put into guests (absolute path)                   |
| `CHVM_MYCELIUM_BIN`      | `mycelium` binary to put into guests (absolute path)                    |
| `CHVM_BUSYBOX_BIN`       | Static `busybox` binary to put into guests (absolute path)              |
| `CHVM_QEMU_IMG`          | `qemu-img` binary                                                       |
| `CHVM_MAX_IMAGE_BYTES`   | Limit on the size of an image, in bytes (default: 64 GiB)               |
| `CHVM_MAX_IMAGE_ENTRIES` | Limit on the number of files in an image (default: 5000000)             |
| `DOCKER_CONFIG`          | Directory of Docker's `config.json` (default: `~/.docker`)              |
| `RUST_LOG`               | Log level, for example `debug`                                          |

`sudo` and `doas` do not pass these on by default. Set them on the command line: `sudo CHVM_HOME=/srv/chvm chvm list`.

### Helper Binaries

chvm puts `chvm-init` into every guest, `mycelium` into guests that use it, and `busybox`, if there is one, to provide `ip` in guests that lack it. It uses the first one found in:

1. The path in `CHVM_INIT_BIN`, `CHVM_MYCELIUM_BIN` or `CHVM_BUSYBOX_BIN`
2. The build output next to it, if chvm runs from a cargo target directory
3. The directory of the `chvm` executable
4. `bin/` in the data directory
5. `/usr/local/lib/chvm`, `/usr/local/bin`, `/usr/lib/chvm`
6. `/usr/bin` for mycelium, `/usr/bin` and `/bin` for busybox

When running as root, chvm ignores files that are not owned by root, or that others can write to. In the first two places, they may also belong to the user who called `sudo`/`doas`.

---

## Building a Custom Kernel

For best performance, build a minimal kernel with all drivers built-in (no modules):

```bash
bash scripts/build-kernel.sh
```

This builds a ~23MB kernel with vsock, virtiofs, TUN, IPv6, and PVH support all built-in. Compared to using the host kernel (~64MB with separate modules), a custom kernel:

- Is 3x smaller (23MB vs 64MB)
- Boots faster
- Eliminates module injection into the rootfs image
- Has no modules to load in the guest init

The script downloads the kernel source from kernel.org, checks it against the published checksums (and their signature, if `gpg` is installed), applies a minimal config, and builds a stripped `vmlinux`. Output: `/var/lib/chvm/kernels/vmlinux-chvm-6.12.123`.

```bash
# Build with defaults (kernel 6.12.123)
bash scripts/build-kernel.sh

# Build a specific version
bash scripts/build-kernel.sh --version 6.12.100

# Set as default
sudo chvm kernel set-default vmlinux-chvm-6.12.123
```

### Build Requirements

- `curl`, `gcc`, `make`, `flex`, `bison`, `bc`
- `libelf-dev`, `libssl-dev`

On Ubuntu/Debian: `sudo apt install curl gcc make flex bison bc libelf-dev libssl-dev`

---

## Troubleshooting

### "Permission denied" or KVM errors

chvm requires root privileges for VM operations. Use `sudo` or `doas`:

```bash
sudo chvm run --rm alpine:latest echo hello
```

Ensure `/dev/kvm` is accessible:

```bash
ls -la /dev/kvm
# Should show: crw-rw---- root kvm /dev/kvm
```

### "Kernel not found"

Extract a kernel from your running host:

```bash
sudo chvm kernel extract-host
sudo chvm kernel list
```

### "virtiofsd not found"

Install virtiofsd. On Ubuntu/Debian:

```bash
sudo apt install virtiofsd
```

Or build from source: <https://gitlab.com/virtio-fs/virtiofsd>

### VM won't start

Run `chvm doctor` to check all dependencies:

```bash
chvm doctor
```

If a start fails, chvm prints the end of the guest's and the hypervisor's logs. The full logs are in the VM's directory; those of the previous run have `.1` appended:

```bash
sudo cat /var/lib/chvm/vms/<vm-id>/console.log
sudo cat /var/lib/chvm/vms/<vm-id>/cloud-hypervisor.log
sudo cat /var/lib/chvm/vms/<vm-id>/cloud-hypervisor.stderr.log
```

### exec/attach times out

Both wait up to 15 seconds for the guest to boot, so there is no need to sleep after `chvm run -d`. If they still time out, look at `chvm logs --boot` and connect with `chvm console`.

### Network connectivity issues

Verify the bridge exists and NAT is configured:

```bash
ip link show chvm0
sudo iptables -t nat -S | grep chvm
sudo chvm doctor
```

The bridge and the rules shared by all VMs are checked and repaired whenever a VM starts.

---

## Known Limitations

### Kernel

**Kernel module injection uses the host kernel version.** chvm injects vsock/virtiofs modules from `/lib/modules/$(uname -r)/`. If you boot the VM with a different kernel version (e.g., a custom-built kernel), these modules will fail to load due to version mismatch, and the guest init warns about those whose driver is missing. This does not affect custom kernels, which have all drivers built in.

**`chvm kernel check` needs the kernel's config.** It is read from the kernel itself (`CONFIG_IKCONFIG=y`), or from `/proc/config.gz` or `/boot/config-<release>` if they belong to the same release. Otherwise the capabilities are unknown, even if the kernel is functional.

### Custom Kernel Build

**x86_64 only.** The build script and kernel config target x86_64 / amd64 only. ARM64 / aarch64 is not currently supported.

**Build requires ~5GB disk space.** The kernel source download (~120MB), extraction (~900MB), and build artifacts (~3GB) need approximately 5GB of free space in the build directory (a new one below `$TMPDIR` or `/tmp`, deleted afterwards; `--build-dir` names one to keep). The script warns if disk space is low but does not abort.

**Dependency hints are best-effort.** The build script detects your package manager (apt, dnf, pacman, apk, zypper) and suggests appropriate install commands. If your system uses a different package manager, you'll need to install the equivalent packages manually: `gcc`, `make`, `flex`, `bison`, `bc`, `libelf-dev`, `libssl-dev`.

**GCC 15+ compatibility patch is fragile.** Kernel versions older than ~6.8 need a patch for GCC 15's C23 `bool`/`true`/`false` keywords. The script applies this automatically, but the patch uses pattern matching on kernel source files and may break with unusual kernel versions or significant source changes.

### Module Injection

**Module decompression is best-effort.** `.ko.zst` and `.ko.gz` modules are decompressed by chvm itself, `.ko.xz` needs the `xz` tool on the host. A module that cannot be read is skipped with a warning.

**No `depmod` is run.** Injected modules are copied flat into `/lib/modules/` without running `depmod` to build dependency metadata. The guest init loads modules in a hardcoded dependency order, which works for the specific vsock/virtiofs modules but may not generalize to other module sets.

### Security

See [Known Limitations](security.md#known-limitations) in the security model.

---

## Real-World Examples

### Web Server Accessible Over Mycelium

Run an nginx web server in a VM and access it from any other mycelium node — no port forwarding or firewall rules needed:

```bash
# Start a VM with mycelium networking
sudo chvm run -d --name web --network mycelium \
  --mycelium-peers tcp://188.40.132.242:9651 \
  --mycelium-peers tcp://136.243.47.186:9651 \
  alpine:latest sh -c "\
    apk add --no-cache nginx && \
    mkdir -p /var/www /run/nginx && \
    echo 'hello from chvm' > /var/www/index.html && \
    cat > /etc/nginx/http.d/default.conf << 'EOF'
server {
    listen 80;
    listen [::]:80;
    root /var/www;
    index index.html;
    location / { try_files \$uri \$uri/ =404; }
}
EOF
    nginx -g 'daemon off;'"

# Get the VM's mycelium IPv6 address (null until mycelium is up in the guest)
WEB_IP=$(sudo chvm inspect web --check-mycelium-health | jq -r '.network_state.mycelium_ip')
echo "Web server at: http://[$WEB_IP]/"

# Access it from another VM on the same mycelium network
sudo chvm run --rm --network mycelium \
  --mycelium-peers tcp://188.40.132.242:9651 \
  --mycelium-peers tcp://136.243.47.186:9651 \
  alpine:latest sh -c "apk add --no-cache curl && curl -s http://[$WEB_IP]/"
# Output: hello from chvm
```

Any machine running mycelium (not just chvm VMs) can reach this server using the IPv6 address — across networks, without DNS or public IPs.

### Dev Environment with Mounted Source Code

Mount your source code into a VM for isolated builds:

```bash
# Build inside a VM with your code mounted read-only
sudo chvm run --rm \
  -v /home/user/myproject:/src:ro \
  -v /tmp/build-output:/out \
  alpine:latest sh -c "\
    apk add --no-cache gcc musl-dev make && \
    cd /src && make && cp build/myapp /out/"

# Output is on the host at /tmp/build-output/myapp
ls -la /tmp/build-output/myapp
```

### Multi-Service Setup with Mycelium

Run multiple services that discover each other via mycelium IPv6 — no port mapping or service mesh required:

```bash
PEERS="--mycelium-peers tcp://188.40.132.242:9651 --mycelium-peers tcp://136.243.47.186:9651"

# Start a Redis-like key-value store
sudo chvm run -d --name kv --network mycelium $PEERS \
  alpine:latest sh -c "apk add --no-cache redis && redis-server --bind :: --protected-mode no"

# Start an app server that connects to the KV store
KV_IP=$(sudo chvm inspect kv --check-mycelium-health | jq -r '.network_state.mycelium_ip')
sudo chvm run -d --name app --network mycelium $PEERS \
  -e REDIS_HOST="$KV_IP" \
  alpine:latest sh -c "\
    apk add --no-cache redis && \
    redis-cli -h $KV_IP SET greeting 'hello from chvm' && \
    redis-cli -h $KV_IP GET greeting"

# Check the logs
sudo chvm logs app
```

### Isolated Testing with Port Forwarding

Run a service in an isolated VM but expose it on the host for local development:

```bash
# Run a Python HTTP server, forward host:8080 -> VM:8000
sudo chvm run -d --name devserver \
  -p 8080:8000 \
  -v /home/user/site:/srv:ro \
  alpine:latest sh -c "\
    apk add --no-cache python3 && \
    cd /srv && python3 -m http.server 8000"

# Access from host browser
curl http://localhost:8080/

# Clean up
sudo chvm rm -f devserver
```

### Disposable Shell for Untrusted Commands

Use `--rm` to run one-off commands in a fully isolated VM that cleans up after itself:

```bash
# Run an untrusted script in an isolated VM
sudo chvm run --rm alpine:latest sh -c "\
    wget -qO- https://example.com/script.sh | sh"

# Compile and test something without polluting the host
sudo chvm run --rm --cpus 2 --memory 1024 \
  alpine:latest sh -c "\
    apk add --no-cache gcc musl-dev && \
    echo '#include <stdio.h>
    int main() { printf(\"hello from VM\\n\"); return 0; }' > test.c && \
    gcc -o test test.c && ./test"
```
