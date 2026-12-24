# Upgrading

This page is for hosts that already ran a chvm from before the hardening release. You have such a version if `chvm stop --help` does not list `--time`. New installations need none of this.

## Before You Install

1. **Stop all VMs with the old version.** It is the only one that knows everything it set up for them.

   ```bash
   sudo chvm list
   sudo chvm stop <vm>
   ```

   If you skip this, VMs that are still running lose their published ports when the new version starts its first VM, and stay unreachable through them until they are restarted.

2. **Save what VMs with volumes have written.** The old version put an overlay on top of `-v` directories, so guest writes never reached the host directory. They are in the VM's directory, and `chvm rm` deletes them:

   ```bash
   sudo ls ~/.chvm/vms/<vm-id>/mount-0/storage/overlay/upper    # mount-1 for the second volume, ...
   ```

Then install the new version. `make install` now installs to `/usr/local/bin`, no longer to `~/.cargo/bin`. Remove the old copies, or use `make install-user` to update them in place:

```bash
rm ~/.cargo/bin/chvm
sudo rm ~/.chvm/bin/chvm-init
```

## After You Install

1. **Check file ownership on the host.** See [below](#host-files-with-the-wrong-owner). This matters even if you no longer use chvm.

2. **Clean up** rules and devices of the old version:

   ```bash
   sudo chvm doctor
   sudo chvm doctor --gc --dry-run
   sudo chvm doctor --gc
   ```

   `doctor` also warns if `net.ipv4.conf.all.route_localnet` is still 1. The old version set it for port forwarding, which let other machines on the local network reach services that listen on `127.0.0.1` only. The new version does not reset it, because another tool may need it. It is gone after a reboot, or with `sudo sysctl -w net.ipv4.conf.all.route_localnet=0`.

3. **Recreate VMs that have volumes.** The old version overwrote the host path of a volume in the VM's state on its first start. Such a VM is refused with a request to recreate it: `sudo chvm rm <vm>`, then `chvm run` or `chvm create` again.

   Other VMs can be started again. They keep their network mode and run their command as root as before. VMs with the block backend also keep the old `chvm-init` on their disk, which cannot shut down gracefully: `chvm stop` cuts their power as the old version did. Recreate them to change that.

4. **Remove and re-pull cached images.** The old version did not verify manifests and configs, ignored errors while extracting layers, and could keep an incomplete root filesystem. The new one uses what is in the cache:

   ```bash
   sudo chvm images
   sudo chvm rmi alpine:latest     # refused while a VM uses the image
   sudo chvm pull alpine:latest
   ```

5. **Rebuild a custom kernel** built with an older `scripts/build-kernel.sh`. It uses only one CPU, whatever `--cpus` says.

## Later Upgrades

With the virtiofs backend, `chvm-init`, `mycelium` and the kernel modules are copied into the cached image once. A newer `chvm-init` therefore only reaches VMs of images that are removed and pulled again (step 4 above).

## Changed Behaviour

| | Before | Now |
| --- | --- | --- |
| Default network | `mycelium`, through public peers | `tap`. Use `--network mycelium`, or `"default_network_mode": "mycelium"` in config.json |
| `--mycelium-peers` with another network mode | Ignored | Error |
| `USER` of the image | Ignored, everything ran as root | Honoured. Use `--user root` for the old behaviour |
| `PATH`, `HOME`, `TERM` from the image or `-e` | Overwritten | Honoured |
| Exit code of a foreground `chvm run` | 0 unless the start failed | The command's, or 125 if chvm or the VM failed, 126, 127, 137. See [Exit Codes](user-guide.md#exit-codes) |
| `Ctrl+C` in a foreground `chvm run` | Left the VM running | Stops the VM |
| `chvm stop` | Cut the power | SIGTERM to the command, up to 20 seconds (`--time`) |
| VM whose command exited | `failed` | `stopped`; `failed` is for crashes |
| `chvm prune` | Stopped VMs | Stopped and failed VMs |
| Writes to a `-v` volume | Lost with the VM | Change the host directory |
| `-v ...:ro` | Not enforced | Enforced; refused if `virtiofsd` has no `--readonly` |
| Traffic between VMs, and to unpublished ports from other machines | Allowed | Blocked |
| Log messages | stdout | stderr, only warnings unless `--verbose` or `RUST_LOG` |
| `chvm-init` and other helpers in `./bin` or `./target` of the current directory | Used | Ignored. See [Helper Binaries](user-guide.md#helper-binaries) |

## Host Files With the Wrong Owner

### What happened

When called through `sudo` or `doas`, the old version gave its data directory to the calling user, and followed symlinks while doing so. Images are full of absolute symlinks, such as `/bin/sh -> /bin/busybox`. On the host these point to the host's own files, so files and directories like `/usr/bin/busybox`, `/etc/ssl/certs`, `/run` or `/var/mail` may now belong to that user. Which ones depends on the images you used.

That user, and every program they run, can replace such files. Only the target of a symlink itself was affected, not the contents of a directory.

### Check

`dpkg --verify` does **not** find this: it only compares file contents. Search for files that belong to you in directories where you should own next to nothing. Run this as the user who called `sudo chvm`:

```bash
sudo find /bin /boot /dev /etc /lib /lib64 /opt /root /run /sbin /srv /usr /var -xdev \
  \( -path /run/user -o -path /dev/pts -o -path /var/tmp \
     -o -path /var/lib/docker -o -path /var/lib/containers \) -prune \
  -o -uid "$(id -u)" -ls
```

This covers the listed directories, whether their contents come from a package or not. It does not cover:

- filesystems mounted below them, because of `-xdev`: add for example `/var/lib` to the list if it is a separate one
- other places, such as `/home` or `/mnt`
- whether the content of a file was changed while it had the wrong owner

Not every hit is a problem. Your crontab, your mailbox, your terminal and software you installed there yourself are rightly yours.

On RPM-based distributions, `rpm -Va` also compares owners. `U` and `G` in its output mean that user or group differ from the package. It covers only files that belong to a package.

### Restore

`/run` and `/dev` are recreated at boot, so a reboot restores them.

For **files** that belong to a package, reinstall the package. This also restores the content and a setuid bit, which a change of owner clears:

```bash
# Debian, Ubuntu
dpkg -S /usr/bin/busybox                          # prints the package, here busybox-static
sudo apt-get install --reinstall busybox-static

# Fedora, RHEL, openSUSE
rpm -qf /usr/bin/busybox
sudo rpm --restore <package>                      # owner and mode only; `dnf reinstall` for the content
```

On Debian and Ubuntu, a reinstall does not change the owner of **directories** that exist, nor of **configuration files** below `/etc`. Set those yourself. The package shows what is right:

```bash
apt-get download openssl && dpkg-deb -c openssl_*.deb | grep ssl/certs
sudo chown root:root /etc/ssl/certs
```

Some directories belong to no package or are set up by its scripts, such as `/var/mail`, which is `root:mail` on Debian and Ubuntu:

```bash
sudo chown root:mail /var/mail
```

Run the check again afterwards.
