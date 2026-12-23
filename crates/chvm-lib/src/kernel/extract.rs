//! Recognizing bootable kernels and unpacking vmlinux from a bzImage.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use flate2::read::GzDecoder;
use tracing::{debug, info};

use crate::error::{ChvmError, Result};

const ELF_MAGIC: &[u8] = b"\x7fELF";
const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b, 0x08];
const ZSTD_MAGIC: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];
const XZ_MAGIC: &[u8] = &[0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00];
const LZ4_MAGIC: &[u8] = &[0x02, 0x21, 0x4c, 0x18];

/// A real vmlinux is tens of megabytes.
const MIN_VMLINUX_SIZE: usize = 1_000_000;
/// Bounds what a corrupt compressed stream can expand to.
const MAX_VMLINUX_SIZE: u64 = 1 << 30;

fn is_elf(data: &[u8]) -> bool {
    data.starts_with(ELF_MAGIC)
}

/// x86 boot protocol: 0xAA55 boot flag at 0x1FE and "HdrS" at 0x202.
fn is_bzimage(data: &[u8]) -> bool {
    data.get(0x1fe..0x200) == Some(&[0x55, 0xaa]) && data.get(0x202..0x206) == Some(b"HdrS")
}

/// Check that `path` is something the hypervisor can boot directly (an ELF
/// vmlinux or a bzImage) and return its canonical path.
///
/// Only the file signature is checked, not that the kernel has the drivers a
/// VM needs.
pub fn validate_bootable_kernel(path: &Path) -> Result<PathBuf> {
    let resolved = std::fs::canonicalize(path)
        .map_err(|e| ChvmError::KernelNotFound(format!("{}: {e}", path.display())))?;
    if !std::fs::metadata(&resolved)?.is_file() {
        return Err(ChvmError::KernelNotFound(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut header = Vec::new();
    std::fs::File::open(&resolved)?
        .take(0x206)
        .read_to_end(&mut header)?;
    if !is_elf(&header) && !is_bzimage(&header) {
        return Err(ChvmError::KernelNotFound(format!(
            "{} is not a bootable kernel (neither an ELF vmlinux nor a bzImage)",
            path.display()
        )));
    }
    Ok(resolved)
}

/// Unpack the vmlinux in the kernel image `src` to `dest`. `dest` is replaced
/// atomically, and only once a plausible kernel has been extracted.
pub(super) fn extract_vmlinux(src: &Path, dest: &Path) -> Result<()> {
    let data = std::fs::read(src)?;
    let vmlinux = match unpack_vmlinux(data) {
        Some(vmlinux) => vmlinux,
        None => run_extract_script(src).ok_or_else(|| {
            ChvmError::KernelNotFound(format!(
                "could not extract vmlinux from {}; if it is compressed with xz or lz4, \
                 install that tool",
                src.display()
            ))
        })?,
    };
    if vmlinux.len() < MIN_VMLINUX_SIZE {
        return Err(ChvmError::KernelNotFound(format!(
            "extracted kernel too small ({} bytes)",
            vmlinux.len()
        )));
    }

    let dir = dest.parent().unwrap_or(Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(dir)?;
    staged.write_all(&vmlinux)?;
    staged
        .as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o644))?;
    staged.as_file().sync_all()?;
    staged.persist(dest).map_err(|e| e.error)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn unpack_vmlinux(data: Vec<u8>) -> Option<Vec<u8>> {
    if is_elf(&data) {
        return Some(data);
    }
    if let Some(vmlinux) = unpack_bzimage_payload(&data) {
        info!("Extracted vmlinux from bzImage payload");
        return Some(vmlinux);
    }

    // Not a layout we know: try every place a compressed stream could start.
    for magic in [GZIP_MAGIC, ZSTD_MAGIC, XZ_MAGIC, LZ4_MAGIC] {
        for start in 0..data.len() {
            if data[start..].starts_with(magic) {
                if let Some(vmlinux) = decompress(&data[start..]).filter(|out| is_elf(out)) {
                    info!(offset = start, "Extracted vmlinux by scanning");
                    return Some(vmlinux);
                }
            }
        }
    }
    None
}

/// Locate the compressed kernel through the x86 boot header (protocol 2.08+).
/// The payload ends with the uncompressed size, which detects truncation.
fn unpack_bzimage_payload(data: &[u8]) -> Option<Vec<u8>> {
    if !is_bzimage(data) {
        return None;
    }
    let u32_at = |at: usize| {
        let bytes = data.get(at..at + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    let version = u16::from_le_bytes(data.get(0x206..0x208)?.try_into().ok()?);
    if version < 0x0208 {
        return None;
    }
    let setup_sectors = match data[0x1f1] {
        0 => 4,
        n => n as usize,
    };
    let start = (setup_sectors + 1) * 512 + u32_at(0x248)? as usize;
    let end = start.checked_add(u32_at(0x24c)? as usize)?;
    let payload = data.get(start..end)?;

    let size = u32_at(end.checked_sub(4)?)? as usize;
    decompress(payload).filter(|out| is_elf(out) && out.len() == size)
}

/// Decompress the stream at the start of `data`, ignoring what follows it.
fn decompress(data: &[u8]) -> Option<Vec<u8>> {
    let read = |decoder: &mut dyn Read| {
        let mut out = Vec::new();
        match decoder.take(MAX_VMLINUX_SIZE).read_to_end(&mut out) {
            Ok(_) => Some(out),
            Err(e) => {
                debug!(error = %e, "Not a usable compressed stream");
                None
            }
        }
    };

    if data.starts_with(GZIP_MAGIC) {
        read(&mut GzDecoder::new(data))
    } else if data.starts_with(ZSTD_MAGIC) {
        // One frame only: a bzImage continues with other data after it.
        let mut decoder = zstd::stream::read::Decoder::with_buffer(data)
            .ok()?
            .single_frame();
        // Kernels are packed with `zstd --ultra`, which uses large windows.
        decoder.window_log_max(31).ok()?;
        read(&mut decoder)
    } else if data.starts_with(XZ_MAGIC) {
        decompress_with_tool("xz", data)
    } else if data.starts_with(LZ4_MAGIC) {
        decompress_with_tool("lz4", data)
    } else {
        None
    }
}

/// The exit status is not checked: these tools fail on the data following the
/// stream after having written all of it. Callers check the output.
fn decompress_with_tool(tool: &str, data: &[u8]) -> Option<Vec<u8>> {
    let mut child = Command::new(tool)
        .args(["-d", "-c"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| debug!(tool, error = %e, "Cannot run decompressor"))
        .ok()?;
    let mut stdin = child.stdin.take()?;
    std::thread::scope(|scope| {
        // Written from another thread, since the tool stops reading while its
        // output is not consumed. It may also quit early, which is fine.
        scope.spawn(move || {
            let _ = stdin.write_all(data);
        });
        child.wait_with_output().ok().map(|output| output.stdout)
    })
}

/// Last resort: the kernel's own script, which knows more formats.
fn run_extract_script(src: &Path) -> Option<Vec<u8>> {
    let release = super::manager::running_kernel_release()?;
    let script = format!("/usr/src/linux-headers-{release}/scripts/extract-vmlinux");
    if !Path::new(&script).exists() {
        return None;
    }
    let output = Command::new("bash").arg(&script).arg(src).output().ok()?;
    (output.status.success() && is_elf(&output.stdout)).then_some(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vmlinux(size: usize) -> Vec<u8> {
        let mut data = ELF_MAGIC.to_vec();
        data.extend((0..size - 4).map(|i| (i / 7) as u8));
        data
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    /// A bzImage with one setup sector and the payload 16 bytes into the
    /// protected-mode part, followed by unrelated data.
    fn bzimage(compressed: &[u8], uncompressed_size: usize) -> Vec<u8> {
        let mut image = vec![0u8; 1024 + 16];
        image[0x1f1] = 1;
        image[0x1fe..0x200].copy_from_slice(&[0x55, 0xaa]);
        image[0x202..0x206].copy_from_slice(b"HdrS");
        image[0x206..0x208].copy_from_slice(&0x020fu16.to_le_bytes());
        image[0x248..0x24c].copy_from_slice(&16u32.to_le_bytes());
        image[0x24c..0x250].copy_from_slice(&(compressed.len() as u32 + 4).to_le_bytes());
        image.extend(compressed);
        image.extend((uncompressed_size as u32).to_le_bytes());
        image.extend([0xaa; 512]);
        image
    }

    #[test]
    fn unpacks_gzip_and_zstd_bzimages() {
        let kernel = vmlinux(100_000);
        for compressed in [gzip(&kernel), zstd::encode_all(&kernel[..], 3).unwrap()] {
            let image = bzimage(&compressed, kernel.len());
            assert_eq!(unpack_bzimage_payload(&image).unwrap(), kernel);
        }
    }

    #[test]
    fn bzimage_with_wrong_payload_size_is_rejected() {
        let kernel = vmlinux(100_000);
        let image = bzimage(&gzip(&kernel), kernel.len() + 1);
        assert!(unpack_bzimage_payload(&image).is_none());
    }

    #[test]
    fn unpacks_a_stream_at_an_unknown_offset_with_trailing_data() {
        let kernel = vmlinux(100_000);
        for compressed in [gzip(&kernel), zstd::encode_all(&kernel[..], 3).unwrap()] {
            let mut image = vec![0x11; 333];
            image.extend(&compressed);
            image.extend([0x00; 1024]);
            assert_eq!(unpack_vmlinux(image).unwrap(), kernel);
        }
    }

    #[test]
    fn truncated_and_garbage_streams_yield_nothing() {
        let compressed = zstd::encode_all(&vmlinux(100_000)[..], 3).unwrap();
        assert!(unpack_vmlinux(compressed[..compressed.len() / 2].to_vec()).is_none());
        assert!(unpack_vmlinux([ZSTD_MAGIC, &[1, 2, 3]].concat()).is_none());
        assert!(unpack_vmlinux(vec![0; 4096]).is_none());
    }

    #[test]
    fn unpacks_through_external_tools() {
        for (tool, args) in [("xz", &["-c"][..]), ("lz4", &["-l", "-c"][..])] {
            if which::which(tool).is_err() {
                eprintln!("{tool} not available, skipping");
                continue;
            }
            let dir = tempfile::tempdir().unwrap();
            let plain = dir.path().join("vmlinux");
            let kernel = vmlinux(3_000_000);
            std::fs::write(&plain, &kernel).unwrap();
            let compressed = Command::new(tool).args(args).arg(&plain).output().unwrap();
            let image = bzimage(&compressed.stdout, kernel.len());
            assert!(unpack_bzimage_payload(&image).unwrap() == kernel, "{tool}");
        }
    }

    #[test]
    fn failed_extraction_keeps_the_existing_kernel() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("vmlinuz");
        let dest = dir.path().join("vmlinux-host");
        std::fs::write(&dest, b"working kernel").unwrap();

        std::fs::write(&src, vmlinux(1000)).unwrap();
        assert!(extract_vmlinux(&src, &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"working kernel");

        let kernel = vmlinux(MIN_VMLINUX_SIZE);
        std::fs::write(&src, &kernel).unwrap();
        extract_vmlinux(&src, &dest).unwrap();
        assert!(std::fs::read(&dest).unwrap() == kernel);
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    #[test]
    fn bootable_kernels_are_recognized_by_signature() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, data: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, data).unwrap();
            path
        };
        let elf = write("vmlinux", &vmlinux(64));
        let bz = write("bzImage", &bzimage(b"", 0));
        let text = write("notes.txt", b"not a kernel");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink("vmlinux", &link).unwrap();

        let canonical = elf.canonicalize().unwrap();
        assert_eq!(validate_bootable_kernel(&elf).unwrap(), canonical);
        assert_eq!(validate_bootable_kernel(&link).unwrap(), canonical);
        assert!(validate_bootable_kernel(&bz).is_ok());
        for bad in [&text, dir.path(), &dir.path().join("missing")] {
            assert!(validate_bootable_kernel(bad).is_err(), "{}", bad.display());
        }
    }
}
