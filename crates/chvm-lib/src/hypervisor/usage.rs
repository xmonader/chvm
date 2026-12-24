//! What a VM really uses of the host's CPU time and memory.

use std::time::{Duration, Instant};

use crate::error::{ChvmError, Result};

/// CPU time is counted in ticks of 10 ms, so this gives steps of 2%.
const SAMPLE_TIME: Duration = Duration::from_millis(500);

/// Usage of a VM's hypervisor process, whose threads are the vCPUs and whose
/// memory is that of the guest. The virtiofsd processes are not included.
#[derive(Debug, Clone, Copy)]
pub struct Usage {
    /// 100 is one CPU of the host.
    pub cpu_percent: f64,
    /// Since the VM was started.
    pub cpu_time: Duration,
    /// Resident memory. A guest rarely gives memory back once it has used it.
    pub memory_bytes: u64,
}

/// Measure the usage of process `pid` over a short time.
pub async fn measure(pid: i32) -> Result<Usage> {
    let (start, before) = (Instant::now(), sample(pid)?);
    tokio::time::sleep(SAMPLE_TIME).await;
    let (elapsed, after) = (start.elapsed(), sample(pid)?);
    let used = after.cpu_time.saturating_sub(before.cpu_time);
    Ok(Usage {
        cpu_percent: 100.0 * used.as_secs_f64() / elapsed.as_secs_f64(),
        cpu_time: after.cpu_time,
        memory_bytes: after.memory_bytes,
    })
}

#[derive(Debug, PartialEq)]
struct Sample {
    cpu_time: Duration,
    memory_bytes: u64,
}

fn sample(pid: i32) -> Result<Sample> {
    let path = format!("/proc/{pid}/stat");
    let stat = std::fs::read_to_string(&path)?;
    // SAFETY: sysconf(3) has no preconditions.
    let (ticks, page) = unsafe {
        (
            libc::sysconf(libc::_SC_CLK_TCK),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    parse_stat(&stat, ticks as u64, page as u64)
        .ok_or_else(|| ChvmError::Other(format!("cannot understand {path}")))
}

/// See proc_pid_stat(5). The name, in parentheses, can contain anything.
fn parse_stat(stat: &str, ticks_per_second: u64, page_size: u64) -> Option<Sample> {
    let (_, after_name) = stat.rsplit_once(')')?;
    // The first of these is field 3.
    let fields: Vec<&str> = after_name.split_whitespace().collect();
    let field = |number: usize| fields.get(number - 3)?.parse::<u64>().ok();
    let ticks = field(14)?.checked_add(field(15)?)?;
    Some(Sample {
        cpu_time: Duration::from_millis(ticks.checked_mul(1000)?.checked_div(ticks_per_second)?),
        memory_bytes: field(24)?.checked_mul(page_size)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stat_line_is_understood_whatever_the_name() {
        let stat = "42 (a) R 1 (b) S 1 42 42 0 -1 4194560 900 0 0 0 250 50 7 7 20 0 5 0 99 \
                    1000000 256 18446744073709551615 1 1 0";
        let sample = parse_stat(stat, 100, 4096).unwrap();
        assert_eq!(sample.cpu_time, Duration::from_secs(3));
        assert_eq!(sample.memory_bytes, 1024 * 1024);
        assert_eq!(parse_stat("42 (x) S 1", 100, 4096), None);
    }

    #[tokio::test]
    async fn a_busy_process_is_measured() {
        let own = std::process::id() as i32;
        let busy = std::thread::spawn(|| {
            let start = Instant::now();
            while start.elapsed() < SAMPLE_TIME * 2 {
                std::hint::spin_loop();
            }
        });
        let usage = measure(own).await.unwrap();
        busy.join().unwrap();
        assert!(usage.cpu_percent > 5.0, "{usage:?}");
        assert!(usage.memory_bytes > 1024 * 1024, "{usage:?}");
        assert!(measure(-1).await.is_err());
    }
}
