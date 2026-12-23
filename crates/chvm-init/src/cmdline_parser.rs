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
//! | `chvm.mounts`     | the same records in plain text, joined by commas;    |
//! |                   | ignored if `chvm.mounts_b64` is present              |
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
}

#[derive(Debug, PartialEq, Eq)]
pub struct VolumeMount {
    pub tag: String,
    pub target: String,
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
    };
    let mut plain_mounts = None;
    let mut encoded_mounts = None;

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
            // Old hosts passed the path as it is
            "chvm.workdir" => {
                config.working_dir = decode_base64(value).unwrap_or_else(|| value.to_string())
            }
            "chvm.user" => config.user = (!value.is_empty()).then(|| value.to_string()),
            "chvm.mounts_b64" => {
                let records = split_nul(&decode(name, value)?);
                encoded_mounts = Some(parse_mounts(records.iter().map(String::as_str))?);
            }
            "chvm.mounts" => plain_mounts = Some(value),
            _ => {}
        }
    }
    config.mounts = match (encoded_mounts, plain_mounts) {
        (Some(mounts), _) => mounts,
        (None, Some(plain)) => parse_mounts(plain.split(','))?,
        (None, None) => Vec::new(),
    };
    Ok(config)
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

fn parse_mounts<'a>(records: impl Iterator<Item = &'a str>) -> Result<Vec<VolumeMount>, String> {
    records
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
            }
        );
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
        assert_eq!(parse("chvm.workdir=/a-b").unwrap().working_dir, "/a-b");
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
    fn mounts() {
        let plain = "chvm.mounts=mount0=/data,mount1=/a=b";
        assert_eq!(
            parse(plain).unwrap().mounts,
            [mount("mount0", "/data"), mount("mount1", "/a=b")]
        );
        let encoded = b64("mount0=/my data\0mount1=/a,b");
        // The encoded list wins, in either order
        for line in [
            format!("chvm.mounts_b64={encoded} {plain}"),
            format!("{plain} chvm.mounts_b64={encoded}"),
        ] {
            assert_eq!(
                parse(&line).unwrap().mounts,
                [mount("mount0", "/my data"), mount("mount1", "/a,b")]
            );
        }
        assert!(parse("chvm.mounts=mount0").is_err());
        // A comma in a path breaks the plain list, but not if it is unused
        assert!(parse("chvm.mounts=mount0=/a,b").is_err());
        let both = format!("chvm.mounts=mount0=/a,b chvm.mounts_b64={encoded}");
        assert_eq!(parse(&both).unwrap().mounts.len(), 2);
        let relative = parse("chvm.mounts=mount0=data").unwrap();
        assert_eq!(relative.mounts, [mount("mount0", "/data")]);
    }
}
