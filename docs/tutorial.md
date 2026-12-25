# Tutorial: Getting Started with chvm

This tutorial walks you through setting up chvm and running your first microVMs.

## Prerequisites

You need a Linux system with:

- KVM support (check with `ls /dev/kvm`)
- Rust toolchain and a C compiler for musl, such as `musl-tools` on Debian/Ubuntu (only for building from source)
- Root access (via `sudo` or `doas`)

## Step 1: Build chvm

To use a release instead, follow [From a release](#from-a-release) and go on with Step 2.

Clone and build the project:

```bash
git clone https://github.com/xmonader/chvm.git
cd chvm

# Build everything (host CLI + statically-linked guest init)
make build
```

With `rustup`, the pinned toolchain and its musl target are installed on the first build.

Install the binaries and shell completions. Run this as your own user; it asks for root only to copy files:

```bash
make install
```

This places `chvm` and `chvm-init` in `/usr/local/bin/` and bash tab completions in `/usr/local/share/bash-completion/`. After installation, restart your shell or run:

```bash
source <(COMPLETE=bash chvm)
```

You can now tab-complete commands, flags, and VM names/IDs.

### From a release

On x86_64 Linux, this downloads the release, verifies its checksum and installs it:

```bash
V=chvm-0.2.0-x86_64-linux-musl
U=https://github.com/xmonader/chvm/releases/download/v0.2.0
curl -fLO $U/$V.tar.gz -O $U/SHA256SUMS &&
sha256sum -c SHA256SUMS && tar xzf $V.tar.gz &&
sudo install -m 0755 $V/chvm $V/chvm-init /usr/local/bin/
```

Both binaries must belong to root, which `sudo install` sees to. The tarball also has bash, zsh and fish completions in `completions/`; for bash:

```bash
sudo install -D -m 0644 $V/completions/chvm.bash /usr/local/share/bash-completion/completions/chvm
```

## Step 2: Check System Requirements

Run the doctor command to verify everything is in place:

```bash
sudo chvm doctor
```

Once the next step is done, the output looks like this, here on a Docker host:

```
CHVM Doctor - System Check

Configuration: OK (defaults)
Cloud Hypervisor: OK (/usr/local/bin/cloud-hypervisor) - cloud-hypervisor v54.0
chvm-init: OK (/usr/local/bin/chvm-init)
virtiofsd: OK (/usr/local/bin/virtiofsd)
Kernel: OK (/var/lib/chvm/kernels/vmlinux) - 63MB
    It cannot boot from virtiofs, so VMs get block storage by default.
mkfs.ext4: OK
qemu-img: OK (/usr/bin/qemu-img)
ip command: OK
iptables: OK
ebtables: OK
/dev/net/tun: OK
/dev/kvm: OK
Data directory: OK (/var/lib/chvm)
bridge-nf-call-iptables: NOTE - enabled (usually by Docker)
  VMs cannot reach each other's published ports through the host.

All checks passed! CHVM is ready to use.
```

The kernel is missing at first; that is the next step. If Cloud Hypervisor is missing, install version 52 or later:

```bash
# Download the latest release
wget https://github.com/cloud-hypervisor/cloud-hypervisor/releases/latest/download/cloud-hypervisor-static
sudo install -m 0755 cloud-hypervisor-static /usr/local/bin/cloud-hypervisor
```

## Step 3: Setup Kernel

chvm needs a Linux kernel binary to boot VMs. The easiest way is to extract one from your running host:

```bash
sudo chvm setup
```

This also creates the data directory `/var/lib/chvm` and makes the kernel the default one.

Verify it's available:

```bash
sudo chvm kernel list
```

You should see `vmlinux-host` listed. Check its capabilities:

```bash
sudo chvm kernel check
```

## Step 4: Pull an Image

Pull an Alpine Linux image from Docker Hub:

```bash
sudo chvm pull alpine:latest
```

This downloads the OCI image layers and caches them locally. Verify:

```bash
sudo chvm images
```

## Step 5: Run Your First VM

Run a simple foreground command:

```bash
sudo chvm run --rm alpine:latest echo "Hello from a microVM!"
```

The `--rm` flag removes the VM after it exits. You should see:

```
Hello from a microVM!
```

`chvm run` exits with the exit code of the command, here 0. Options of chvm go before the image name; everything after it belongs to the command.

That command:
1. Created a VM from the Alpine image
2. Booted a Linux kernel
3. Started the chvm-init process inside the guest
4. Ran `echo "Hello from a microVM!"`
5. Shut down the VM and cleaned up

## Step 6: Run a Detached VM

Run a long-lived VM in the background:

```bash
sudo chvm run -d --name tutorial-vm alpine:latest sleep 3600
```

Check it's running:

```bash
sudo chvm list
```

You should see your VM with status `running`. There is no need to wait before the next step: `exec` and `attach` wait for the guest to finish booting.

## Step 7: Execute Commands

Run commands inside the running VM:

```bash
# Check the OS
sudo chvm exec tutorial-vm cat /etc/os-release

# List files
sudo chvm exec tutorial-vm ls /

# Check memory
sudo chvm exec tutorial-vm free -m

# Check network connectivity
sudo chvm exec tutorial-vm ping -c 4 8.8.8.8

# Set environment variables
sudo chvm exec -e GREETING=hello tutorial-vm env

# Work in a specific directory
sudo chvm exec -w /tmp tutorial-vm pwd
```

## Step 8: Attach an Interactive Shell

Get a shell inside the VM:

```bash
sudo chvm attach tutorial-vm
```

You're now inside the VM. Try some commands:

```
/ # uname -a
Linux chvm 6.17.0-12-generic #1 SMP ...
/ # hostname
chvm
/ # ip addr show eth0
...
/ # exit
```

Type `exit` to return to the host.

## Step 9: Inspect the VM

View detailed VM information:

```bash
sudo chvm inspect tutorial-vm
```

This outputs the full VM state as JSON, including configuration, network state, storage state, and timestamps.

View the output of its command, here none, and the messages of the guest's kernel and init:

```bash
sudo chvm logs tutorial-vm
sudo chvm logs --boot tutorial-vm
```

## Step 10: Stop and Clean Up

Stop the VM. The command in the guest gets SIGTERM and a chance to finish:

```bash
sudo chvm stop tutorial-vm
```

Verify it stopped:

```bash
sudo chvm list --all
```

The VM should show status `stopped`, with the exit code of its command. Remove it:

```bash
sudo chvm rm tutorial-vm
```

## Next Steps: Advanced Features

### Port Forwarding

Run a VM with port forwards:

```bash
sudo chvm run -d --name web -p 8080:80 alpine:latest sleep 3600
```

Port 8080 on the host, on all its addresses, now forwards to port 80 in the VM. If you start a web server inside the VM, it's accessible at `http://localhost:8080`.

### Volume Mounts

Share files between host and guest:

```bash
# Create a test directory
mkdir -p /tmp/shared
echo "hello from host" > /tmp/shared/greeting.txt

# Run with a volume mount
sudo chvm run --rm -v /tmp/shared:/mnt/data alpine:latest cat /mnt/data/greeting.txt
```

Output: `hello from host`

What the guest writes to `/mnt/data` changes the files on the host. Append `:ro` to the volume to prevent that.

### Custom Resources

Configure CPU and memory:

```bash
sudo chvm run --rm --cpus 2 --memory 1024 alpine:latest free -m
```

### Environment Variables

Pass configuration to the guest:

```bash
sudo chvm run --rm \
  -e DATABASE_URL=postgres://db:5432/app \
  -e APP_ENV=production \
  alpine:latest env
```

### Multiple VMs

Run multiple VMs simultaneously:

```bash
sudo chvm run -d --name vm1 alpine:latest sleep 3600
sudo chvm run -d --name vm2 alpine:latest sleep 3600
sudo chvm run -d --name vm3 alpine:latest sleep 3600

sudo chvm list

# Each VM has its own isolated network, filesystem, and resources
sudo chvm exec vm1 hostname
sudo chvm exec vm2 hostname

# Clean up all at once
sudo chvm stop vm1 vm2 vm3
sudo chvm prune    # removes all stopped and failed VMs, after asking
```

### Using a Local Rootfs

You can use a local directory as the rootfs instead of pulling an OCI image:

```bash
# Use a debootstrap rootfs, a custom Alpine rootfs, etc.
sudo chvm run --rm --rootfs /path/to/my/rootfs alpine:latest /bin/sh -c "echo custom rootfs"
```

An image name is still required, but ignored.

The directory must contain standard Linux filesystem structure (`/bin`, `/usr`, `/lib`, `/etc`).
