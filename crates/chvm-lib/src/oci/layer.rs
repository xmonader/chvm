use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Seek};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use anyhow::Context;
use flate2::read::MultiGzDecoder;
use tar::{Archive, Entry, EntryType};
use tracing::{info, warn};

use crate::oci::limits::{ImageLimits, Meter};
use crate::oci::root_dir::{fd_path, is_dir, Location, RootDir};

const WHITEOUT_PREFIX: &[u8] = b".wh.";
const WHITEOUT_META_PREFIX: &[u8] = b".wh..wh.";
const OPAQUE_WHITEOUT: &[u8] = b".wh..wh..opq";

/// The one extended attribute taken from layers, as in Docker. Others could
/// have a meaning on the host, like those overlayfs keeps in `trusted.*`.
const CAPABILITY_XATTR: &std::ffi::CStr = c"security.capability";
const CAPABILITY_PAX_KEY: &[u8] = b"SCHILY.xattr.security.capability";

/// Extract OCI image layers to a destination directory, handling whiteouts.
///
/// Any entry that cannot be extracted is an error, which leaves a partial tree
/// in `dest_dir`. The image as a whole is subject to [`ImageLimits`].
pub fn extract_layers(layer_paths: &[String], dest_dir: &Path) -> anyhow::Result<()> {
    extract_layers_with_limits(layer_paths, dest_dir, ImageLimits::from_env())
}

fn extract_layers_with_limits(
    layer_paths: &[String],
    dest_dir: &Path,
    limits: ImageLimits,
) -> anyhow::Result<()> {
    fs::create_dir_all(dest_dir)?;
    let root = RootDir::open(dest_dir)?;
    let meter = Meter::new(limits);

    for (i, layer_path) in layer_paths.iter().enumerate() {
        info!(layer = i, path = %layer_path, "Extracting layer");
        extract_layer(layer_path, &root, &meter)
            .with_context(|| format!("layer {i} ({layer_path})"))?;
    }

    info!(dest = %dest_dir.display(), "Rootfs extracted");
    Ok(())
}

fn extract_layer(layer_path: &str, root: &RootDir, meter: &Rc<Meter>) -> anyhow::Result<()> {
    let file = fs::File::open(layer_path)?;

    // Detect compression by reading magic bytes, not file extension.
    // OCI layers may be gzip, zstd, or plain tar regardless of filename.
    let mut buf_reader = io::BufReader::new(file);
    let mut magic = [0u8; 4];
    buf_reader.read_exact(&mut magic)?;
    buf_reader.seek(io::SeekFrom::Start(0))?;

    let reader: Box<dyn Read> = if magic[..2] == [0x1f, 0x8b] {
        // A layer may consist of several gzip members (pigz, estargz).
        Box::new(MultiGzDecoder::new(buf_reader))
    } else if magic == [0x28, 0xb5, 0x2f, 0xfd] {
        Box::new(zstd::stream::Decoder::new(buf_reader)?)
    } else {
        // Assume plain tar
        Box::new(buf_reader)
    };

    let mut archive = Archive::new(meter.reader(reader));
    archive.set_preserve_permissions(true);
    // Only root can give files away.
    archive.set_preserve_ownerships(crate::permissions::is_root());

    let mut layer = Layer {
        root,
        touched: HashSet::new(),
    };
    let mut entries = archive.entries()?;
    while let Some(entry) = meter.metadata(|| entries.next()) {
        let mut entry = entry.context("corrupt layer")?;
        meter.count_entry(entry.size())?;
        layer
            .apply(&mut entry)
            .with_context(|| format!("entry {}", String::from_utf8_lossy(&entry.path_bytes())))?;
        // Consume skipped content here, where it counts as content.
        io::copy(&mut entry, &mut io::sink())?;
    }
    Ok(())
}

/// One layer being applied on top of the layers below it.
struct Layer<'a> {
    root: &'a RootDir,
    /// Resolved paths this layer created or passed through. Whiteouts only
    /// hide content of lower layers, so these survive them. A path is only
    /// present together with its ancestors.
    touched: HashSet<PathBuf>,
}

impl Layer<'_> {
    fn apply(&mut self, entry: &mut Entry<impl Read>) -> anyhow::Result<()> {
        let path = sanitize_archive_path(&entry.path()?).context("unsafe path")?;
        let Some(name) = path.file_name() else {
            // The root directory itself.
            return Ok(());
        };

        if name.as_bytes() == OPAQUE_WHITEOUT {
            return self.apply_opaque_whiteout(path.parent().unwrap_or(Path::new("")));
        }
        if name.as_bytes().starts_with(WHITEOUT_META_PREFIX) {
            // aufs bookkeeping, not content.
            return Ok(());
        }
        if let Some(hidden) = name.as_bytes().strip_prefix(WHITEOUT_PREFIX) {
            // ".wh..." would otherwise name the parent directory.
            anyhow::ensure!(
                !matches!(hidden, b"" | b"." | b"..") && !hidden.contains(&b'/'),
                "invalid whiteout"
            );
            return self.apply_whiteout(&path.with_file_name(std::ffi::OsStr::from_bytes(hidden)));
        }

        match entry.header().entry_type() {
            EntryType::Regular
            | EntryType::Continuous
            | EntryType::GNUSparse
            | EntryType::Directory
            | EntryType::Symlink
            | EntryType::Link => self.unpack(entry, &path),
            // Archive-wide metadata, not a file.
            EntryType::XGlobalHeader => Ok(()),
            // A layer must not plant device nodes (e.g. /dev/mem) into the
            // root-owned rootfs. The guest populates /dev itself.
            kind @ (EntryType::Block | EntryType::Char | EntryType::Fifo) => {
                warn!(path = %path.display(), kind = ?kind, "Skipping special file in layer");
                Ok(())
            }
            kind => anyhow::bail!("unsupported tar entry type {kind:?}"),
        }
    }

    fn unpack(&mut self, entry: &mut Entry<impl Read>, path: &Path) -> anyhow::Result<()> {
        let at = self.root.locate(path)?;
        self.touch(fs::read_link(fd_path(&at.parent))?.join(&at.name));

        let kind = entry.header().entry_type();
        // Before ustar, directories were files with a trailing slash.
        let is_dir_entry = kind.is_dir()
            || (entry.header().as_ustar().is_none() && entry.path_bytes().ends_with(b"/"));
        let existing = at.stat()?;

        if kind.is_hard_link() {
            let target = entry.link_name()?.context("hard link without target")?;
            let target = sanitize_archive_path(&target).context("unsafe hard link target")?;
            let source = self
                .root
                .locate_existing(&target)?
                .context("hard link target does not exist")?;
            let stat = source.stat()?.context("hard link target does not exist")?;
            if existing.is_some_and(|e| (e.st_dev, e.st_ino) == (stat.st_dev, stat.st_ino)) {
                return Ok(());
            }
            at.remove()?;
            // Links the source itself, even when it is a symlink.
            nix::unistd::linkat(
                Some(source.parent.as_raw_fd()),
                source.name.as_os_str(),
                Some(at.parent.as_raw_fd()),
                at.name.as_os_str(),
                nix::fcntl::AtFlags::empty(),
            )?;
            return Ok(());
        }

        // An upper layer replaces what is there, except that directories merge.
        if existing.is_some_and(|stat| !(is_dir_entry && is_dir(&stat))) {
            at.remove()?;
        }
        // The parent is resolved and the name is free or a real directory, so
        // unpacking to this path cannot follow a symlink.
        let capability = file_capability(entry)?.filter(|_| kind.is_file());
        entry.unpack(at.proc_path())?;
        // Last, because a change of owner clears it. Only root may set it.
        if let Some(value) = capability.filter(|_| crate::permissions::is_root()) {
            set_capability(&at, &value).context("failed to set file capabilities")?;
        }
        Ok(())
    }

    fn touch(&mut self, path: PathBuf) {
        let mut next = Some(path);
        while let Some(path) = next {
            next = path.parent().map(Path::to_path_buf);
            if !self.touched.insert(path) {
                break;
            }
        }
    }

    /// Hide everything lower layers put into `dir`.
    fn apply_opaque_whiteout(&self, dir: &Path) -> anyhow::Result<()> {
        // Resolve through a child so that a missing directory is not an error.
        let Some(at) = self.root.locate_existing(&dir.join("child"))? else {
            return Ok(());
        };
        self.remove_lower_children(&at.parent)
    }

    /// Hide what lower layers have at `path`.
    fn apply_whiteout(&self, path: &Path) -> anyhow::Result<()> {
        match self.root.locate_existing(path)? {
            Some(at) => self.remove_lower(&at),
            None => Ok(()),
        }
    }

    fn remove_lower(&self, at: &Location) -> anyhow::Result<()> {
        let path = fs::read_link(fd_path(&at.parent))?.join(&at.name);
        if !self.touched.contains(&path) {
            return Ok(at.remove()?);
        }
        match at.stat()? {
            Some(stat) if is_dir(&stat) => {
                let dir = RootDir::open(&at.proc_path())?.open_dir(Path::new(""))?;
                self.remove_lower_children(&dir)
            }
            _ => Ok(()),
        }
    }

    fn remove_lower_children(&self, dir: &OwnedFd) -> anyhow::Result<()> {
        for child in fs::read_dir(fd_path(dir))? {
            self.remove_lower(&Location {
                parent: dir.try_clone()?,
                name: child?.file_name(),
            })?;
        }
        Ok(())
    }
}

fn file_capability(entry: &mut Entry<impl Read>) -> anyhow::Result<Option<Vec<u8>>> {
    for extension in entry.pax_extensions()?.into_iter().flatten() {
        let extension = extension?;
        if extension.key_bytes() == CAPABILITY_PAX_KEY {
            return Ok(Some(extension.value_bytes().to_vec()));
        }
    }
    Ok(None)
}

fn set_capability(at: &Location, value: &[u8]) -> io::Result<()> {
    let path = std::ffi::CString::new(at.proc_path().into_os_string().into_encoded_bytes())?;
    // SAFETY: both strings are NUL-terminated and `value` is valid for its
    // length during the call, which does not follow a final symlink.
    let result = unsafe {
        libc::lsetxattr(
            path.as_ptr(),
            CAPABILITY_XATTR.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    match nix::errno::Errno::result(result) {
        Ok(_) => Ok(()),
        Err(nix::errno::Errno::ENOTSUP) => {
            warn!(name = ?at.name, "Filesystem cannot store file capabilities");
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Path of an entry relative to the rootfs. As in Docker, an absolute path
/// starts at the root of the image; some image builders write such paths.
fn sanitize_archive_path(path: &Path) -> Option<PathBuf> {
    let mut sanitized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => sanitized.push(part),
            Component::CurDir | Component::RootDir => {}
            Component::Prefix(_) | Component::ParentDir => return None,
        }
    }
    Some(sanitized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    #[test]
    fn sanitize_archive_path_rejects_parent_components() {
        assert!(sanitize_archive_path(Path::new("../etc/passwd")).is_none());
        assert!(sanitize_archive_path(Path::new("root/../../etc/passwd")).is_none());
    }

    #[test]
    fn sanitize_archive_path_puts_absolute_paths_below_the_root() {
        assert_eq!(
            sanitize_archive_path(Path::new("//etc/passwd")),
            Some(PathBuf::from("etc/passwd"))
        );
        assert!(sanitize_archive_path(Path::new("/../etc/passwd")).is_none());
    }

    #[test]
    fn sanitize_archive_path_keeps_safe_relative_path() {
        assert_eq!(
            sanitize_archive_path(Path::new("./usr/bin/sh")),
            Some(PathBuf::from("usr/bin/sh"))
        );
    }

    /// Builds a layer entry by entry, without the path checks of tar::Builder.
    struct Tar(tar::Builder<Vec<u8>>);

    impl Tar {
        fn new() -> Self {
            Self(tar::Builder::new(Vec::new()))
        }

        fn entry(
            mut self,
            kind: EntryType,
            path: &str,
            link: &str,
            mode: u32,
            data: &[u8],
        ) -> Self {
            let mut header = tar::Header::new_ustar();
            header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
            header.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
            header.set_entry_type(kind);
            header.set_mode(mode);
            header.set_uid(0);
            header.set_gid(0);
            header.set_mtime(1);
            header.set_size(data.len() as u64);
            header.set_cksum();
            self.0.append(&header, data).unwrap();
            self
        }

        fn file(self, path: &str, data: &str) -> Self {
            self.entry(EntryType::Regular, path, "", 0o644, data.as_bytes())
        }

        fn dir(self, path: &str, mode: u32) -> Self {
            self.entry(EntryType::Directory, path, "", mode, b"")
        }

        fn symlink(self, path: &str, target: &str) -> Self {
            self.entry(EntryType::Symlink, path, target, 0o777, b"")
        }

        fn hard_link(self, path: &str, target: &str) -> Self {
            self.entry(EntryType::Link, path, target, 0o644, b"")
        }

        fn bytes(self) -> Vec<u8> {
            self.0.into_inner().unwrap()
        }
    }

    struct Fixture {
        tmp: tempfile::TempDir,
        rootfs: PathBuf,
        outside: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let outside = tmp.path().join("outside");
            fs::create_dir(&outside).unwrap();
            fs::write(outside.join("secret"), b"host").unwrap();
            fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
            Self {
                rootfs: tmp.path().join("image/rootfs"),
                outside,
                tmp,
            }
        }

        fn extract(&self, layers: Vec<Vec<u8>>) -> anyhow::Result<()> {
            self.extract_limited(layers, ImageLimits::default())
        }

        fn extract_limited(&self, layers: Vec<Vec<u8>>, limits: ImageLimits) -> anyhow::Result<()> {
            let paths: Vec<String> = layers
                .into_iter()
                .enumerate()
                .map(|(i, data)| {
                    let path = self.tmp.path().join(format!("layer-{i}"));
                    fs::write(&path, data).unwrap();
                    path.to_string_lossy().into_owned()
                })
                .collect();
            let result = extract_layers_with_limits(&paths, &self.rootfs, limits);
            // Whatever a layer does, the host stays as it was.
            assert_eq!(fs::read(self.outside.join("secret")).unwrap(), b"host");
            assert_eq!(fs::read_dir(&self.outside).unwrap().count(), 1);
            let meta = fs::metadata(&self.outside).unwrap();
            assert_eq!(meta.permissions().mode() & 0o7777, 0o700);
            assert_eq!(
                fs::metadata(self.outside.join("secret")).unwrap().nlink(),
                1
            );
            result
        }

        fn read(&self, path: &str) -> String {
            fs::read_to_string(self.rootfs.join(path)).unwrap()
        }

        fn exists(&self, path: &str) -> bool {
            fs::symlink_metadata(self.rootfs.join(path)).is_ok()
        }
    }

    #[test]
    fn directory_entry_over_a_symlink_does_not_touch_the_target() {
        let f = Fixture::new();
        let outside = f.outside.to_str().unwrap().to_string();
        f.extract(vec![Tar::new()
            .symlink("d", &outside)
            .dir("d", 0o777)
            .bytes()])
            .unwrap();
        assert!(fs::symlink_metadata(f.rootfs.join("d")).unwrap().is_dir());
    }

    /// The same attack against the tar crate alone, to notice a downgrade.
    #[test]
    fn tar_crate_does_not_chmod_through_a_symlink() {
        let f = Fixture::new();
        let data = Tar::new().dir("d", 0o777).bytes();
        fs::create_dir_all(&f.rootfs).unwrap();
        symlink(&f.outside, f.rootfs.join("d")).unwrap();
        let mut archive = Archive::new(data.as_slice());
        for entry in archive.entries().unwrap() {
            let _ = entry.unwrap().unpack_in(&f.rootfs);
        }
        let mode = fs::metadata(&f.outside).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o700);
    }

    #[test]
    fn absolute_paths_start_at_the_root_of_the_image() {
        let f = Fixture::new();
        let secret = f.outside.join("secret").to_str().unwrap().to_string();
        f.extract(vec![
            Tar::new().file("/app/a", "x").file("/app/b", "x").bytes(),
            Tar::new()
                .file("/app/.wh.a", "")
                .hard_link("/c", "/app/b")
                .file(&secret, "guest")
                .bytes(),
        ])
        .unwrap();
        assert!(!f.exists("app/a"));
        assert_eq!(f.read("c"), "x");
        assert_eq!(f.read(secret.trim_start_matches('/')), "guest");
    }

    #[test]
    fn traversal_fails() {
        for path in ["../evil", "a/../../evil", "/../evil"] {
            let f = Fixture::new();
            assert!(f.extract(vec![Tar::new().file(path, "x").bytes()]).is_err());
            assert!(!f.tmp.path().join("image/evil").exists());
        }
    }

    #[test]
    fn writes_through_symlinks_stay_in_the_rootfs() {
        let f = Fixture::new();
        let outside = f.outside.to_str().unwrap().to_string();
        f.extract(vec![Tar::new()
            .symlink("abs", &outside)
            .symlink("rel", "../../outside")
            .symlink("file", &format!("{outside}/secret"))
            .file("abs/secret", "guest")
            .file("rel/secret", "guest")
            .file("file", "guest")
            .bytes()])
            .unwrap();
        assert_eq!(f.read("file"), "guest");
        assert_eq!(f.read("outside/secret"), "guest");
    }

    #[test]
    fn absolute_symlinks_resolve_inside_the_rootfs() {
        let f = Fixture::new();
        f.extract(vec![
            Tar::new()
                .dir("run", 0o755)
                .dir("var", 0o755)
                .symlink("var/run", "/run")
                .bytes(),
            Tar::new().file("var/run/app.pid", "1").bytes(),
        ])
        .unwrap();
        assert_eq!(f.read("run/app.pid"), "1");
    }

    #[test]
    fn hard_links_cannot_reach_the_host() {
        let f = Fixture::new();
        let outside = f.outside.to_str().unwrap().to_string();
        for target in [
            "../../outside/secret",
            &format!("{outside}/secret"),
            "esc/secret",
        ] {
            let layer = Tar::new()
                .symlink("esc", &outside)
                .hard_link("link", target)
                .bytes();
            assert!(f.extract(vec![layer]).is_err(), "{target}");
            assert!(!f.exists("link"));
        }
    }

    #[test]
    fn hard_links_replace_existing_files() {
        let f = Fixture::new();
        f.extract(vec![
            Tar::new().file("a", "old").file("b", "old").bytes(),
            Tar::new()
                .file("a", "new")
                .hard_link("b", "a")
                .hard_link("b", "a")
                .bytes(),
        ])
        .unwrap();
        assert_eq!(f.read("b"), "new");
        assert_eq!(fs::metadata(f.rootfs.join("a")).unwrap().nlink(), 2);
    }

    #[test]
    fn upper_layers_replace_entries_of_another_type() {
        let f = Fixture::new();
        f.extract(vec![
            Tar::new()
                .file("was-dir/child", "x")
                .file("was-file", "x")
                .dir("merged", 0o755)
                .file("merged/lower", "x")
                .bytes(),
            Tar::new()
                .file("was-dir", "file")
                .dir("was-file", 0o755)
                .dir("merged", 0o700)
                .bytes(),
        ])
        .unwrap();
        assert_eq!(f.read("was-dir"), "file");
        assert!(f.rootfs.join("was-file").is_dir());
        assert_eq!(f.read("merged/lower"), "x");
        let mode = fs::metadata(f.rootfs.join("merged")).unwrap().mode();
        assert_eq!(mode & 0o7777, 0o700);
    }

    #[test]
    fn whiteout_removes_a_lower_entry() {
        let f = Fixture::new();
        f.extract(vec![
            Tar::new()
                .file("d/gone", "x")
                .file("d/tree/deep", "x")
                .file("d/kept", "x")
                .bytes(),
            Tar::new()
                .file("d/.wh.gone", "")
                .file("d/.wh.tree", "")
                .file("d/.wh.never-existed", "")
                .file("missing/.wh.x", "")
                .bytes(),
        ])
        .unwrap();
        assert!(!f.exists("d/gone"));
        assert!(!f.exists("d/tree"));
        assert!(f.exists("d/kept"));
        assert!(!f.exists("d/.wh.gone"));
    }

    #[test]
    fn whiteouts_do_not_remove_entries_of_their_own_layer() {
        let f = Fixture::new();
        f.extract(vec![
            Tar::new()
                .file("d/lower", "x")
                .file("d/sub/lower", "x")
                .file("e/lower", "x")
                .bytes(),
            Tar::new()
                .file("d/before", "x")
                .file("d/sub/before", "x")
                .file("d/.wh..wh..opq", "")
                .file("d/after", "x")
                .file("e/new", "x")
                .file(".wh.e", "")
                .bytes(),
        ])
        .unwrap();
        for path in ["d/before", "d/sub/before", "d/after", "e/new"] {
            assert!(f.exists(path), "{path}");
        }
        for path in ["d/lower", "d/sub/lower", "e/lower"] {
            assert!(!f.exists(path), "{path}");
        }
    }

    #[test]
    fn whiteouts_do_not_follow_symlinks_out_of_the_rootfs() {
        let f = Fixture::new();
        let outside = f.outside.to_str().unwrap().to_string();
        f.extract(vec![
            Tar::new()
                .symlink("esc", &outside)
                .symlink("link", &outside)
                .bytes(),
            Tar::new()
                .file("esc/.wh.secret", "")
                .file("esc/.wh..wh..opq", "")
                .file(".wh.link", "")
                .bytes(),
        ])
        .unwrap();
        assert!(!f.exists("link"));
    }

    #[test]
    fn whiteout_names_cannot_point_at_a_directory_itself() {
        for name in [".wh.", ".wh..", ".wh...", "d/.wh..."] {
            let f = Fixture::new();
            let result = f.extract(vec![
                Tar::new().file("kept", "x").file("d/kept", "x").bytes(),
                Tar::new().file(name, "").bytes(),
            ]);
            assert!(result.is_err(), "{name}");
            assert!(f.exists("kept") && f.exists("d/kept"), "{name}");
        }
    }

    #[test]
    fn special_files_are_skipped() {
        let f = Fixture::new();
        f.extract(vec![Tar::new()
            .entry(EntryType::Char, "dev/mem", "", 0o666, b"")
            .entry(EntryType::Fifo, "fifo", "", 0o666, b"")
            .file("ok", "x")
            .bytes()])
            .unwrap();
        assert!(!f.exists("dev/mem") && !f.exists("fifo") && f.exists("ok"));
    }

    #[test]
    fn corrupt_and_truncated_layers_fail() {
        let good = Tar::new()
            .file("a", &"x".repeat(5000))
            .file("b", "x")
            .bytes();

        let mut corrupt = good.clone();
        let second_header = 512 + 5120;
        corrupt[second_header + 10] ^= 0xff;
        assert!(Fixture::new().extract(vec![corrupt]).is_err());

        assert!(Fixture::new().extract(vec![good[..2000].to_vec()]).is_err());

        let gz = gzip(&good);
        assert!(Fixture::new().extract(vec![gz.clone()]).is_ok());
        assert!(Fixture::new()
            .extract(vec![gz[..gz.len() / 2].to_vec()])
            .is_err());
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        io::Write::write_all(&mut gz, data).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn all_members_of_a_gzip_layer_are_read() {
        let f = Fixture::new();
        let data = Tar::new().file("a", "1").file("b", "2").bytes();
        let mut gz = gzip(&data[..1024]);
        gz.extend(gzip(&data[1024..]));
        f.extract(vec![gz]).unwrap();
        assert_eq!(f.read("b"), "2");
    }

    #[test]
    fn limits_apply_to_the_whole_image() {
        let layer = |name: &str| gzip(&Tar::new().file(name, &"0".repeat(100_000)).bytes());
        let layers = || vec![layer("a"), layer("b")];
        let limits = |max_bytes, max_entries| ImageLimits {
            max_bytes,
            max_entries,
        };
        let f = Fixture::new();
        f.extract_limited(layers(), limits(300_000, 2)).unwrap();
        let err = f.extract_limited(layers(), limits(150_000, 2)).unwrap_err();
        assert!(format!("{err:#}").contains("CHVM_MAX_IMAGE_BYTES"));
        let err = f.extract_limited(layers(), limits(300_000, 1)).unwrap_err();
        assert!(format!("{err:#}").contains("CHVM_MAX_IMAGE_ENTRIES"));
    }

    #[test]
    fn oversized_entry_metadata_fails() {
        let f = Fixture::new();
        let name = vec![b'n'; 17 * 1024 * 1024];
        let layer = Tar::new()
            .entry(EntryType::GNULongName, "././@LongLink", "", 0o644, &name)
            .file("a", "x")
            .bytes();
        let err = f.extract(vec![layer]).unwrap_err();
        assert!(format!("{err:#}").contains("metadata is too large"));
    }

    /// Runs itself in a new user namespace to be root there.
    #[test]
    #[ignore = "needs unprivileged user namespaces"]
    fn file_capabilities_are_kept_and_other_attributes_are_not() {
        const CHILD_MARKER: &str = "CHVM_XATTR_TEST_CHILD";
        if std::env::var_os(CHILD_MARKER).is_none() {
            let status = std::process::Command::new("unshare")
                .arg("-Ur")
                .arg(std::env::current_exe().unwrap())
                .args(["file_capabilities_are_kept", "--ignored"])
                .env(CHILD_MARKER, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        // cap_net_bind_service=ep, version 2.
        let mut value = vec![0; 20];
        value[..6].copy_from_slice(&[1, 0, 0, 2, 0, 4]);
        let mut pax = Vec::new();
        for (key, value) in [
            ("SCHILY.xattr.user.other", &b"x"[..]),
            ("SCHILY.xattr.security.capability", &value),
        ] {
            let len = 3 + key.len() + 1 + value.len() + 1;
            assert!((10..100).contains(&len));
            pax.extend(format!("{len} {key}=").bytes());
            pax.extend(value);
            pax.push(b'\n');
        }
        let f = Fixture::new();
        f.extract(vec![Tar::new()
            .entry(EntryType::XHeader, "pax", "", 0o644, &pax)
            .file("server", "x")
            .bytes()])
            .unwrap();

        let path = f.rootfs.join("server").into_os_string();
        let path = std::ffi::CString::new(path.into_encoded_bytes()).unwrap();
        let get = |name: &std::ffi::CStr| {
            let mut buf = [0u8; 64];
            // SAFETY: the strings are NUL-terminated and the size is right.
            let n = unsafe {
                libc::getxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            usize::try_from(n).ok().map(|n| buf[..n].to_vec())
        };
        // The permitted set; the namespace may turn the version into 3.
        assert_eq!(get(CAPABILITY_XATTR).unwrap()[4..8], [0, 4, 0, 0]);
        assert_eq!(get(c"user.other"), None);
    }
}
