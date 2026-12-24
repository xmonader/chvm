# Upgrading

chvm keeps its data in `/var/lib/chvm`. It neither reads nor changes a `~/.chvm` of early versions, and there is no migration. Before you replace such a version, stop and remove its VMs with it, and save what you need from them.

This page is about what those versions may have done to the host. Check it even if you no longer use chvm.

## Host Files With the Wrong Owner

When called through `sudo` or `doas`, early versions gave their data directory to the calling user, and followed symlinks while doing so. Images are full of absolute symlinks, such as `/bin/sh -> /bin/busybox`. On the host these point to the host's own files, so files and directories like `/usr/bin/busybox`, `/etc/ssl/certs`, `/run` or `/var/mail` may now belong to that user. Which ones depends on the images you used.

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
