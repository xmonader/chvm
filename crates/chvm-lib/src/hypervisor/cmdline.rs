use base64::Engine;

use crate::error::{ChvmError, Result};

/// Builder for constructing kernel command line strings.
///
/// Passes configuration to guest init via `chvm.*` kernel parameters.
/// Complex data (cmd, env) is base64-encoded with null-byte separators.
pub struct KernelCmdlineBuilder {
    parts: Vec<String>,
}

impl KernelCmdlineBuilder {
    pub fn new() -> Self {
        Self { parts: Vec::new() }
    }

    /// Set the primary console device (e.g. "hvc0").
    ///
    /// Kernel messages and panics are additionally mirrored to the serial
    /// port (ttyS0, backed by the hypervisor's `--serial pty`) so
    /// `chvm console` works as a rescue console when guest init or the
    /// vsock path is broken. The kernel opens the *last* console= parameter
    /// as /dev/console, so the serial console is inserted *before* the
    /// primary one to keep /dev/console (guest init stdio) on `device`.
    pub fn console(mut self, device: &str) -> Self {
        if device != "ttyS0" && !self.parts.iter().any(|p| p == "console=ttyS0") {
            self.parts.push("console=ttyS0".into());
        }
        self.parts.push(format!("console={device}"));
        self
    }

    pub fn root(mut self, device: &str) -> Self {
        self.parts.push(format!("root={device}"));
        self
    }

    pub fn rw(mut self, rw: bool) -> Self {
        if rw {
            self.parts.push("rw".into());
        } else {
            self.parts.push("ro".into());
        }
        self
    }

    pub fn init(mut self, path: &str) -> Self {
        self.parts.push(format!("init={path}"));
        self
    }

    /// Encode command as base64 with null-byte separated args.
    pub fn cmd(mut self, cmd: &[String]) -> Self {
        if !cmd.is_empty() {
            let joined = cmd.join("\0");
            let encoded = base64::engine::general_purpose::STANDARD.encode(joined.as_bytes());
            self.parts.push(format!("chvm.cmd={encoded}"));
        }
        self
    }

    /// Encode environment variables as base64 with null-byte separators.
    pub fn env(mut self, env: &[String]) -> Self {
        if !env.is_empty() {
            let joined = env.join("\0");
            let encoded = base64::engine::general_purpose::STANDARD.encode(joined.as_bytes());
            self.parts.push(format!("chvm.env={encoded}"));
        }
        self
    }

    pub fn workdir(mut self, dir: &str) -> Self {
        if !dir.is_empty() {
            let encoded = base64::engine::general_purpose::STANDARD.encode(dir.as_bytes());
            self.parts.push(format!("chvm.workdir={encoded}"));
        }
        self
    }

    /// Run the command as `user[:group]`, given by names or numbers.
    pub fn user(mut self, user: &str) -> Self {
        if !user.is_empty() {
            self.parts.push(format!("chvm.user={user}"));
        }
        self
    }

    pub fn raw(mut self, param: &str) -> Self {
        self.parts.push(param.to_string());
        self
    }

    pub fn build(self) -> String {
        self.parts.join(" ")
    }
}

/// The most the kernel takes: COMMAND_LINE_SIZE is 2048 on x86 and arm64,
/// with the terminating NUL. It silently ignores the rest.
pub const MAX_LEN: usize = 2047;

/// Fail if the kernel would cut `cmdline` off.
pub fn check_length(cmdline: &str) -> Result<()> {
    if cmdline.len() <= MAX_LEN {
        return Ok(());
    }
    let size_of = |name: &str| {
        cmdline
            .split_whitespace()
            .find(|param| param.starts_with(name))
            .map_or(0, str::len)
    };
    Err(ChvmError::ConfigError(format!(
        "the configuration of the VM takes {} bytes, but the kernel command line is limited to \
         {MAX_LEN}: shorten the command ({} bytes encoded) or environment ({} bytes encoded), \
         for example by moving them to a file in a volume",
        cmdline.len(),
        size_of("chvm.cmd="),
        size_of("chvm.env="),
    )))
}

/// Parameters telling guest init where to mount volumes, given as
/// (tag, target) pairs.
///
/// An init that predates `chvm.mounts_b64` only knows `chvm.mounts`, which
/// cannot express every path; it is added when it can.
pub fn mount_params(mounts: &[(String, String)]) -> Vec<String> {
    if mounts.is_empty() {
        return Vec::new();
    }
    let records: Vec<String> = mounts
        .iter()
        .map(|(tag, target)| format!("{tag}={target}"))
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(records.join("\0"));
    let mut params = vec![format!("chvm.mounts_b64={encoded}")];
    let is_plain = |(_, target): &(String, String)| {
        !target.contains(|c: char| c.is_whitespace() || matches!(c, ',' | '"'))
    };
    if mounts.iter().all(is_plain) {
        params.push(format!("chvm.mounts={}", records.join(",")));
    }
    params
}

impl Default for KernelCmdlineBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_cmdline() {
        let cmdline = KernelCmdlineBuilder::new()
            .console("hvc0")
            .root("/dev/vda")
            .rw(true)
            .init("/chvm-init")
            .build();
        assert_eq!(
            cmdline,
            "console=ttyS0 console=hvc0 root=/dev/vda rw init=/chvm-init"
        );
    }

    #[test]
    fn test_console_mirrors_kernel_messages_to_serial() {
        let cmdline = KernelCmdlineBuilder::new().console("hvc0").build();

        // Kernel messages/panics also go to the serial PTY...
        assert!(cmdline.contains("console=ttyS0"));
        // ...but the primary console (which the kernel uses for
        // /dev/console) stays hvc0, so it must come last.
        let hvc0_pos = cmdline.find("console=hvc0").unwrap();
        let ttys0_pos = cmdline.find("console=ttyS0").unwrap();
        assert!(ttys0_pos < hvc0_pos, "hvc0 must stay the primary console");
    }

    #[test]
    fn test_cmd_encoding() {
        let cmdline = KernelCmdlineBuilder::new()
            .cmd(&["echo".into(), "hello".into()])
            .build();
        assert!(cmdline.starts_with("chvm.cmd="));
        // Decode and verify
        let encoded = cmdline.strip_prefix("chvm.cmd=").unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        assert_eq!(String::from_utf8(decoded).unwrap(), "echo\0hello");
    }

    #[test]
    fn test_env_encoding() {
        let cmdline = KernelCmdlineBuilder::new()
            .env(&["VAR1=value1".into(), "VAR2=value2".into()])
            .build();
        assert!(cmdline.starts_with("chvm.env="));
        let encoded = cmdline.strip_prefix("chvm.env=").unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            "VAR1=value1\0VAR2=value2"
        );
    }

    #[test]
    fn test_workdir() {
        let cmdline = KernelCmdlineBuilder::new().workdir("/app").build();
        assert_eq!(cmdline, "chvm.workdir=L2FwcA==");
    }

    #[test]
    fn test_workdir_empty() {
        let cmdline = KernelCmdlineBuilder::new().workdir("").build();
        assert_eq!(cmdline, "");
    }

    #[test]
    fn test_workdir_encoding_preserves_spaces() {
        let cmdline = KernelCmdlineBuilder::new()
            .workdir("/app with spaces")
            .build();
        assert_eq!(cmdline, "chvm.workdir=L2FwcCB3aXRoIHNwYWNlcw==");
    }

    #[test]
    fn test_raw_parameter() {
        let cmdline = KernelCmdlineBuilder::new()
            .raw("custom.param=value")
            .build();
        assert_eq!(cmdline, "custom.param=value");
    }

    #[test]
    fn test_rw_false() {
        let cmdline = KernelCmdlineBuilder::new().rw(false).build();
        assert_eq!(cmdline, "ro");
    }

    #[test]
    fn test_combined_cmdline() {
        let cmdline = KernelCmdlineBuilder::new()
            .console("hvc0")
            .root("/dev/vda")
            .rw(true)
            .init("/chvm-init")
            .cmd(&["/bin/sh".into()])
            .env(&["PATH=/usr/bin".into()])
            .workdir("/app")
            .raw("quiet")
            .build();

        assert!(cmdline.contains("console=hvc0"));
        assert!(cmdline.contains("root=/dev/vda"));
        assert!(cmdline.contains("rw"));
        assert!(cmdline.contains("init=/chvm-init"));
        assert!(cmdline.contains("chvm.cmd="));
        assert!(cmdline.contains("chvm.env="));
        assert!(cmdline.contains("chvm.workdir=L2FwcA=="));
        assert!(cmdline.contains("quiet"));
    }

    #[test]
    fn test_empty_cmd() {
        let cmdline = KernelCmdlineBuilder::new().cmd(&[]).build();
        assert_eq!(cmdline, "");
    }

    #[test]
    fn test_empty_env() {
        let cmdline = KernelCmdlineBuilder::new().env(&[]).build();
        assert_eq!(cmdline, "");
    }

    #[test]
    fn mounts_are_encoded_and_also_plain_if_possible() {
        let mount = |tag: &str, target: &str| (tag.to_string(), target.to_string());
        assert!(mount_params(&[]).is_empty());
        assert_eq!(
            mount_params(&[mount("mount0", "/a"), mount("mount1", "/b")]),
            [
                // "mount0=/a\0mount1=/b"
                "chvm.mounts_b64=bW91bnQwPS9hAG1vdW50MT0vYg==",
                "chvm.mounts=mount0=/a,mount1=/b"
            ]
        );
        for target in ["/my data", "/a,b", "/a\tb"] {
            let params = mount_params(&[mount("mount0", "/a"), mount("mount1", target)]);
            assert_eq!(params.len(), 1, "{target:?}");
            assert!(!params[0].contains(char::is_whitespace));
        }
    }

    #[test]
    fn test_default_builder() {
        let builder = KernelCmdlineBuilder::default();
        assert_eq!(builder.build(), "");
    }

    #[test]
    fn a_cmdline_the_kernel_would_cut_off_is_an_error() {
        check_length(&"x".repeat(2047)).unwrap();
        let err = check_length(&format!("chvm.env={}", "x".repeat(2039))).unwrap_err();
        let err = err.to_string();
        assert!(err.contains("takes 2048 bytes"), "{err}");
        assert!(err.contains("limited to 2047"), "{err}");
    }
}
