//! Grow the root filesystem to the size of its disk.
//!
//! `--disk-size` enlarges only the virtual disk; the ext4 filesystem on it
//! still has the size of the image it was created from. ext4 can grow while
//! mounted, which needs nothing from the guest image.

use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};

/// `_IOW('f', 16, __u64)`: resize a mounted ext4 to this many blocks.
const EXT4_IOC_RESIZE_FS: u64 = 0x4008_6610;
/// `_IOR(0x12, 114, size_t)`: size of a block device in bytes.
const BLKGETSIZE64: u64 = 0x8008_1272;

const SUPERBLOCK_OFFSET: u64 = 1024;
const SUPERBLOCK_LEN: usize = 1024;
const EXT4_MAGIC: u16 = 0xef53;
const FEATURE_INCOMPAT_64BIT: u32 = 0x80;

/// The parts of an ext4 superblock that determine its size.
#[derive(Debug, PartialEq, Eq)]
struct Geometry {
    block_size: u64,
    blocks: u64,
    first_data_block: u64,
    blocks_per_group: u64,
    /// Most blocks that metadata can take up in one block group.
    group_overhead: u64,
}

impl Geometry {
    fn parse(sb: &[u8; SUPERBLOCK_LEN]) -> Option<Self> {
        let u16_at = |o: usize| u16::from_le_bytes([sb[o], sb[o + 1]]);
        let u32_at = |o: usize| u32::from_le_bytes([sb[o], sb[o + 1], sb[o + 2], sb[o + 3]]);

        let log_block_size = u32_at(0x18);
        let blocks_per_group = u64::from(u32_at(0x20));
        if u16_at(0x38) != EXT4_MAGIC || log_block_size > 6 || blocks_per_group == 0 {
            return None;
        }
        let block_size = 1024u64 << log_block_size;
        let is_64bit = u32_at(0x60) & FEATURE_INCOMPAT_64BIT != 0;
        let mut blocks = u64::from(u32_at(0x04));
        if is_64bit {
            blocks |= u64::from(u32_at(0x150)) << 32;
        }

        let inode_table = (u64::from(u32_at(0x28)) * u64::from(u16_at(0x58))).div_ceil(block_size);
        let descriptor_size = if is_64bit {
            u64::from(u16_at(0xfe))
        } else {
            32
        };
        let groups = blocks.div_ceil(blocks_per_group);
        let descriptors = (groups * descriptor_size).div_ceil(block_size);
        let reserved_descriptors = u64::from(u16_at(0xce));

        Some(Self {
            block_size,
            blocks,
            first_data_block: u64::from(u32_at(0x14)),
            blocks_per_group,
            // Two bitmaps, inode table, superblock copy, descriptors.
            group_overhead: 2 + inode_table + 1 + descriptors + reserved_descriptors,
        })
    }

    /// Number of blocks to grow to on a device of this size, or `None` if the
    /// filesystem already fills it.
    fn target_blocks(&self, device_bytes: u64) -> Option<u64> {
        let mut target = device_bytes / self.block_size;
        // A last group too small for its own metadata cannot be created; like
        // resize2fs, leave such a remainder unused.
        let last_group = target.checked_sub(self.first_data_block)? % self.blocks_per_group;
        if last_group < self.group_overhead + 50 {
            target -= last_group;
        }
        (target > self.blocks).then_some(target)
    }
}

/// Path of the block device the root filesystem is on, if it is on one.
fn root_device() -> std::io::Result<Option<String>> {
    let dev = std::fs::metadata("/")?.dev();
    let (major, minor) = (libc::major(dev), libc::minor(dev));
    if major == 0 {
        // Not backed by a block device: virtiofs, tmpfs.
        return Ok(None);
    }
    let uevent = std::fs::read_to_string(format!("/sys/dev/block/{major}:{minor}/uevent"))?;
    Ok(uevent
        .lines()
        .find_map(|l| l.strip_prefix("DEVNAME="))
        .map(|name| format!("/dev/{name}")))
}

/// Grow a mounted ext4 root to its device. Returns the old and new size in
/// bytes, or `None` if there was nothing to do.
fn grow() -> std::io::Result<Option<(u64, u64)>> {
    let Some(path) = root_device()? else {
        return Ok(None);
    };
    let device = File::open(path)?;
    let mut superblock = [0u8; SUPERBLOCK_LEN];
    device.read_exact_at(&mut superblock, SUPERBLOCK_OFFSET)?;
    let Some(geometry) = Geometry::parse(&superblock) else {
        return Ok(None);
    };

    let mut device_bytes = 0u64;
    if unsafe { libc::ioctl(device.as_raw_fd(), BLKGETSIZE64 as _, &mut device_bytes) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let Some(target) = geometry.target_blocks(device_bytes) else {
        return Ok(None);
    };

    let root = File::open("/")?;
    if unsafe { libc::ioctl(root.as_raw_fd(), EXT4_IOC_RESIZE_FS as _, &target) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Some((
        geometry.blocks * geometry.block_size,
        target * geometry.block_size,
    )))
}

/// Grow the root filesystem to its disk. A failure costs disk space, not the
/// boot, so it is only logged.
pub fn grow_root() {
    const MIB: u64 = 1024 * 1024;
    match grow() {
        Ok(None) => {}
        Ok(Some((old, new))) => println!(
            "[init] Grew root filesystem from {} MiB to {} MiB",
            old / MIB,
            new / MIB
        ),
        Err(e) => eprintln!("[init] Warning: Failed to grow root filesystem: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// Superblock as mkfs.ext4 writes it for a 512 MiB image.
    fn superblock() -> [u8; SUPERBLOCK_LEN] {
        let mut sb = [0u8; SUPERBLOCK_LEN];
        let mut put = |offset: usize, bytes: &[u8]| {
            sb[offset..offset + bytes.len()].copy_from_slice(bytes);
        };
        put(0x04, &131_072u32.to_le_bytes()); // blocks
        put(0x18, &2u32.to_le_bytes()); // 4 KiB blocks
        put(0x20, &32_768u32.to_le_bytes()); // blocks per group
        put(0x28, &8_192u32.to_le_bytes()); // inodes per group
        put(0x38, &EXT4_MAGIC.to_le_bytes());
        put(0x58, &256u16.to_le_bytes()); // inode size
        put(0x60, &FEATURE_INCOMPAT_64BIT.to_le_bytes());
        put(0xce, &63u16.to_le_bytes()); // reserved descriptor blocks
        put(0xfe, &64u16.to_le_bytes()); // descriptor size
        sb
    }

    #[test]
    fn parses_superblock() {
        assert_eq!(
            Geometry::parse(&superblock()),
            Some(Geometry {
                block_size: 4096,
                blocks: 131_072,
                first_data_block: 0,
                blocks_per_group: 32_768,
                group_overhead: 2 + 512 + 1 + 1 + 63,
            })
        );
        assert_eq!(Geometry::parse(&[0; SUPERBLOCK_LEN]), None);
    }

    #[test]
    fn grows_only_when_the_device_is_larger() {
        let fs = Geometry::parse(&superblock()).unwrap();
        assert_eq!(fs.target_blocks(GIB / 2), None);
        assert_eq!(fs.target_blocks(GIB / 4), None);
        assert_eq!(fs.target_blocks(10 * GIB), Some(10 * GIB / 4096));
        assert_eq!(fs.target_blocks(0), None);
    }

    #[test]
    fn drops_a_last_group_too_small_to_hold_its_metadata() {
        let fs = Geometry::parse(&superblock()).unwrap();
        assert_eq!(fs.target_blocks(GIB + 100 * 4096), Some(GIB / 4096));
        assert_eq!(fs.target_blocks(GIB + 1000 * 4096), Some(GIB / 4096 + 1000));
        // The remainder alone is no reason to resize.
        assert_eq!(fs.target_blocks(GIB / 2 + 100 * 4096), None);
    }
}
