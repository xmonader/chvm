//! Configuration the host passes on the kernel command line.
//!
//! | parameter         | value                                                |
//! |-------------------|------------------------------------------------------|
//! | `chvm.cmd`        | base64 of the arguments, joined by NUL               |
//! | `chvm.env`        | base64 of `KEY=VALUE` entries, joined by NUL         |
//! | `chvm.workdir`    | base64 of the path                                   |
//! | `chvm.user`       | `user[:group]`, each a name or a number, in plain    |
//! |                   | text; root if absent or empty                        |
//! | `chvm.mounts_b64` | base64 of `tag=target` records, joined by NUL        |
//! |                   | a tag `disk:ro:SERIAL` or `disk:rw:SERIAL` is a data |
//! |                   | disk; the parameter may be there more than once      |
//! | `chvm.io`         | standard streams of the command, joined by commas:   |
//! |                   | `stdin` to keep it open for input, `tty` for a       |
//! |                   | terminal and `ROWSxCOLS` for its size, `client` if   |
//! |                   | the input comes from a client about to connect       |
//!
//! Base64 is the standard alphabet with padding. A value that is present but
//! cannot be decoded is an error: running something else than asked for, or
//! without its environment or volumes, is worse than not starting.

use base64::Engine;

#[derive(Debug, PartialEq, Eq)]
pub struct InitConfig {
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub working_dir: String,
    pub user: Option<String>,
    pub mounts: Vec<VolumeMount>,
    pub disks: Vec<DiskMount>,
    pub stdio: StdioConfig,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StdioConfig {
    pub stdin: bool,
    pub terminal: bool,
    pub client: bool,
    /// Rows and columns of the terminal.
    pub size: Option<(u16, u16)>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct VolumeMount {
    pub tag: String,
    pub target: String,
}

/// A data disk, found by the serial number of its virtio-blk device.
#[derive(Debug, PartialEq, Eq)]
pub struct DiskMount {
    pub serial: String,
    pub target: String,
    pub read_only: bool,
}

/// Longest command line an x86 kernel keeps (COMMAND_LINE_SIZE, less the NUL).
/// It silently drops the rest.
const KERNEL_CMDLINE_MAX: usize = 2047;

pub fn load_config() -> Result<InitConfig, String> {
    let cmdline = std::fs::read_to_string("/proc/cmdline")
        .map_err(|e| format!("cannot read /proc/cmdline: {e}"))?;
    parse(&cmdline)
}

fn parse(cmdline: &str) -> Result<InitConfig, String> {
    let mut config = InitConfig {
        cmd: vec!["/bin/sh".into()],
        env: Vec::new(),
        working_dir: "/".into(),
        user: None,
        mounts: Vec::new(),
        disks: Vec::new(),
        stdio: StdioConfig::default(),
    };

    let decode = |name: &str, value: &str| {
        decode_base64(value).ok_or_else(|| {
            let mut msg = format!("cannot decode kernel parameter {name}");
            if cmdline.trim_end().len() >= KERNEL_CMDLINE_MAX {
                msg.push_str(
                    ": the kernel command line was cut off; \
                     shorten the command or the environment",
                );
            }
            msg
        })
    };

    for part in cmdline.split_whitespace() {
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        match name {
            // Empty arguments are kept: `grep '' file` is not `grep file`
            "chvm.cmd" => config.cmd = split_nul(&decode(name, value)?),
            "chvm.env" => {
                let entries = split_nul(&decode(name, value)?);
                config
                    .env
                    .extend(entries.into_iter().filter(|e| !e.is_empty()));
            }
            "chvm.workdir" => config.working_dir = decode(name, value)?,
            "chvm.user" => config.user = (!value.is_empty()).then(|| value.to_string()),
            "chvm.mounts_b64" => {
                let records = split_nul(&decode(name, value)?);
                for mount in parse_mounts(&records)? {
                    match mount.tag.strip_prefix("disk:") {
                        Some(disk) => config.disks.push(parse_disk(disk, mount.target)?),
                        None => config.mounts.push(mount),
                    }
                }
            }
            "chvm.io" => config.stdio = parse_stdio(value)?,
            _ => {}
        }
    }
    Ok(config)
}

fn parse_stdio(value: &str) -> Result<StdioConfig, String> {
    let mut stdio = StdioConfig::default();
    for word in value.split(',') {
        match word {
            "stdin" => stdio.stdin = true,
            "tty" => stdio.terminal = true,
            "client" => stdio.client = true,
            size => {
                let size = size.split_once('x');
                stdio.size = size.and_then(|(r, c)| Some((r.parse().ok()?, c.parse().ok()?)));
                if stdio.size.is_none() {
                    return Err(format!("invalid kernel parameter chvm.io={value}"));
                }
            }
        }
    }
    Ok(stdio)
}

fn decode_base64(value: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(value)
        .ok()?;
    String::from_utf8(bytes).ok()
}

fn split_nul(joined: &str) -> Vec<String> {
    joined.split('\0').map(ToString::to_string).collect()
}

fn parse_mounts(records: &[String]) -> Result<Vec<VolumeMount>, String> {
    records
        .iter()
        .filter(|r| !r.is_empty())
        .map(|record| match record.split_once('=') {
            Some((tag, target)) if !tag.is_empty() && !target.is_empty() => Ok(VolumeMount {
                tag: tag.to_string(),
                target: format!("/{}", target.trim_start_matches('/')),
            }),
            _ => Err(format!("invalid volume mount {record:?}")),
        })
        .collect()
}

/// `access:serial`, as in the tag of a data disk.
fn parse_disk(tag: &str, target: String) -> Result<DiskMount, String> {
    match tag.split_once(':') {
        Some((access @ ("ro" | "rw"), serial)) if !serial.is_empty() => Ok(DiskMount {
            serial: serial.to_string(),
            target,
            read_only: access == "ro",
        }),
        _ => Err(format!("invalid data disk {tag:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    fn cmd(args: &[&str]) -> Vec<String> {
        // As in KernelCmdlineBuilder::cmd
        let line = format!("rw chvm.cmd={} quiet", b64(&args.join("\0")));
        parse(&line).unwrap().cmd
    }

    fn mount(tag: &str, target: &str) -> VolumeMount {
        VolumeMount {
            tag: tag.into(),
            target: target.into(),
        }
    }

    #[test]
    fn defaults() {
        assert_eq!(
            parse("console=hvc0 rw").unwrap(),
            InitConfig {
                cmd: vec!["/bin/sh".into()],
                env: vec![],
                working_dir: "/".into(),
                user: None,
                mounts: vec![],
                disks: vec![],
                stdio: StdioConfig::default(),
            }
        );
    }

    #[test]
    fn stdio() {
        let stdio = |value: &str| parse(&format!("chvm.io={value}")).map(|config| config.stdio);
        let expected = StdioConfig {
            stdin: true,
            terminal: true,
            client: true,
            size: Some((24, 80)),
        };
        assert_eq!(stdio("stdin,tty,client,24x80"), Ok(expected));
        assert!(stdio("tty").unwrap().terminal);
        for invalid in ["", "x", "24x", "tyt"] {
            assert!(stdio(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn arguments_round_trip_including_empty_ones() {
        for args in [
            &["grep", "", "file"][..],
            &["echo", ""],
            &["", ""],
            &["sh", "-c", "a b\nc = d"],
        ] {
            assert_eq!(cmd(args), args);
        }
    }

    #[test]
    fn environment_and_workdir() {
        let line = format!(
            "chvm.env={} chvm.workdir={}",
            b64("A=1\0B=x y"),
            b64("/a b")
        );
        let config = parse(&line).unwrap();
        assert_eq!(config.env, ["A=1", "B=x y"]);
        assert_eq!(config.working_dir, "/a b");
    }

    #[test]
    fn user() {
        let user = |line| parse(line).unwrap().user;
        assert_eq!(user("chvm.user=1000:app").as_deref(), Some("1000:app"));
        assert_eq!(user("chvm.user="), None);
    }

    #[test]
    fn undecodable_values_are_errors() {
        for line in [
            "chvm.cmd=!",
            "chvm.cmd=abc",
            "chvm.cmd=/w==",
            "chvm.env=!",
            "chvm.mounts_b64=!",
        ] {
            let err = parse(line).unwrap_err();
            assert!(err.contains(line.split('=').next().unwrap()), "{err}");
            assert!(!err.contains("cut off"));
        }
        let long = format!("chvm.env={}", "A".repeat(KERNEL_CMDLINE_MAX - 9));
        assert!(parse(&long).unwrap_err().contains("cut off"));
    }

    #[test]
    fn disks_come_among_the_volumes() {
        let line = format!(
            "chvm.mounts_b64={} chvm.mounts_b64={}",
            b64("mount0=/v"),
            b64("disk:rw:a=/data\0disk:ro:b.c=/my data")
        );
        let config = parse(&line).unwrap();
        let disk = |serial: &str, target: &str, read_only| DiskMount {
            serial: serial.into(),
            target: target.into(),
            read_only,
        };
        assert_eq!(config.mounts, [mount("mount0", "/v")]);
        assert_eq!(
            config.disks,
            [disk("a", "/data", false), disk("b.c", "/my data", true)]
        );
        for invalid in ["disk:a=/d", "disk:xx:a=/d", "disk:rw:=/d"] {
            let line = format!("chvm.mounts_b64={}", b64(invalid));
            assert!(parse(&line).is_err(), "{invalid}");
        }
    }

    #[test]
    fn mounts() {
        let mounts = |records: &str| {
            parse(&format!("chvm.mounts_b64={}", b64(records))).map(|config| config.mounts)
        };
        assert_eq!(
            mounts("mount0=/my data\0mount1=/a,b=c").unwrap(),
            [mount("mount0", "/my data"), mount("mount1", "/a,b=c")]
        );
        assert_eq!(mounts("mount0=data").unwrap(), [mount("mount0", "/data")]);
        assert!(mounts("mount0").is_err());
    }
}
