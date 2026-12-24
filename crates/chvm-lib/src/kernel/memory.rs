//! How much memory a kernel needs to be loaded.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

const MB: u64 = 1024 * 1024;
/// What a kernel needs beyond its own image to get to the guest init. With 2 MB
/// Ubuntu's 6.8 still mounted its root, and ours still ran a shell with 4 MB.
const HEADROOM_MB: u64 = 8;

/// The least memory in MB with which `kernel` can boot, or `None` if its file
/// does not tell.
///
/// A kernel is loaded at a fixed address, and one of a distribution has more
/// than twice the size of ours. If it does not fit, the hypervisor only says
/// that the kernel is invalid.
pub fn required_memory_mb(kernel: &Path) -> Option<u64> {
    let file = File::open(kernel).ok()?;
    let end = elf_end(&file).or_else(|| bzimage_end(&file))?;
    Some(end.div_ceil(MB).saturating_add(HEADROOM_MB))
}

/// The end of the last segment of an x86-64 vmlinux in memory.
fn elf_end(file: &File) -> Option<u64> {
    const PT_LOAD: u32 = 1;
    let header: [u8; 64] = read(file, 0)?;
    // 64-bit, little-endian
    if !header.starts_with(b"\x7fELF\x02\x01") {
        return None;
    }
    let (table, entry_size) = (u64_at(&header, 32), u16_at(&header, 54));
    (0..u16_at(&header, 56))
        .filter_map(|i| {
            read::<56>(
                file,
                table.checked_add(u64::from(i) * u64::from(entry_size))?,
            )
        })
        .filter(|segment| u32_at(segment, 0) == PT_LOAD)
        .map(|segment| u64_at(&segment, 24).saturating_add(u64_at(&segment, 40)))
        .max()
}

/// The end of the area that a bzImage unpacks itself in, from its boot header
/// (protocol 2.10+).
fn bzimage_end(file: &File) -> Option<u64> {
    let header: [u8; 0x264] = read(file, 0)?;
    if &header[0x202..0x206] != b"HdrS" || u16_at(&header, 0x206) < 0x020a {
        return None;
    }
    let (preferred_address, init_size) = (u64_at(&header, 0x258), u32_at(&header, 0x260));
    preferred_address.checked_add(init_size.into())
}

fn read<const N: usize>(file: &File, offset: u64) -> Option<[u8; N]> {
    let mut data = [0; N];
    file.read_exact_at(&mut data, offset).ok()?;
    Some(data)
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from(u16_at(data, at)) | u32::from(u16_at(data, at + 2)) << 16
}

fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from(u32_at(data, at)) | u64::from(u32_at(data, at + 4)) << 32
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An ELF header with segments of the given type, address and size.
    pub(crate) fn vmlinux(segments: &[(u32, u64, u64)]) -> Vec<u8> {
        let mut elf = vec![0; 64];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[18] = 62;
        elf[32] = 64;
        elf[54] = 56;
        elf[56] = segments.len() as u8;
        for (kind, address, size) in segments {
            let mut segment = [0; 56];
            segment[..4].copy_from_slice(&kind.to_le_bytes());
            segment[24..32].copy_from_slice(&address.to_le_bytes());
            segment[40..48].copy_from_slice(&size.to_le_bytes());
            elf.extend(segment);
        }
        elf
    }

    fn required(kernel: &[u8]) -> Option<u64> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), kernel).unwrap();
        required_memory_mb(file.path())
    }

    #[test]
    fn a_vmlinux_needs_memory_up_to_its_last_segment() {
        let note = (4, 1 << 40, 1);
        let kernel = vmlinux(&[(1, 34 * MB, 2 * MB + 1), (1, 16 * MB, 12 * MB), note]);
        assert_eq!(required(&kernel), Some(37 + HEADROOM_MB));
        assert_eq!(required(&vmlinux(&[(1, u64::MAX, 2)])), Some(1 << 44 | 8));
    }

    #[test]
    fn a_bzimage_needs_the_memory_to_unpack_itself() {
        let mut image = vec![0; 0x264];
        image[0x202..0x206].copy_from_slice(b"HdrS");
        image[0x206..0x208].copy_from_slice(&0x020f_u16.to_le_bytes());
        image[0x258..0x260].copy_from_slice(&(16 * MB).to_le_bytes());
        image[0x260..0x264].copy_from_slice(&(60 * MB as u32).to_le_bytes());
        assert_eq!(required(&image), Some(76 + HEADROOM_MB));
    }

    #[test]
    fn other_files_do_not_tell() {
        assert_eq!(required(b""), None);
        assert_eq!(required(&[0; 4096]), None);
        assert_eq!(required(&vmlinux(&[])), None);
        // The table of segments is cut off.
        assert_eq!(required(&vmlinux(&[(1, 0, 1)])[..100]), None);
        assert_eq!(required_memory_mb(Path::new("/nonexistent")), None);
    }
}
