//! What the kernel says about one process: CPU, resident memory and open descriptors. Linux only.
//! The tick is 100 a second (`CLK_TCK`, the value on every Linux this runs on).

use std::fs;

const TICKS_PER_SECOND: f64 = 100.0;

/// One reading of a process.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reading {
    /// User plus system CPU time so far, in seconds.
    pub cpu_seconds: f64,
    /// Resident set size now, in bytes.
    pub rss_bytes: u64,
    /// Open file descriptors now.
    pub fds: u64,
}

/// Read `/proc/<pid>`; `None` when the process is gone.
#[must_use]
pub fn read(pid: u32) -> Option<Reading> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let fds = fs::read_dir(format!("/proc/{pid}/fd")).ok()?.count();
    Some(Reading {
        cpu_seconds: cpu_seconds(&stat)?,
        rss_bytes: rss_bytes(&status)?,
        fds: u64::try_from(fds).unwrap_or(u64::MAX),
    })
}

/// `utime + stime` of a `/proc/<pid>/stat` line, in seconds. The command name may hold spaces and
/// parentheses, so the fields are counted from the last `)`.
#[must_use]
pub fn cpu_seconds(stat: &str) -> Option<f64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After the name: state is field 3, so utime (14) and stime (15) are at 11 and 12 here.
    let utime: f64 = fields.get(11)?.parse().ok()?;
    let stime: f64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) / TICKS_PER_SECOND)
}

/// `VmRSS` of a `/proc/<pid>/status` file, in bytes.
#[must_use]
pub fn rss_bytes(status: &str) -> Option<u64> {
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

/// The soft limit on open files of this process.
#[must_use]
pub fn own_nofile_soft() -> Option<u64> {
    let limits = fs::read_to_string("/proc/self/limits").ok()?;
    let line = limits.lines().find(|l| l.starts_with("Max open files"))?;
    let soft = line.split_whitespace().nth(3)?;
    if soft == "unlimited" {
        Some(u64::MAX)
    } else {
        soft.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stat_line_with_spaces_in_the_name_is_read() {
        let stat = "123 (another llm (gw)) S 1 123 123 0 -1 4194304 100 0 0 0 250 50 0 0 20 0 4 0 99 1000 200 18446744073709551615";
        assert_eq!(cpu_seconds(stat), Some(3.0));
    }

    #[test]
    fn rss_is_read_in_bytes() {
        assert_eq!(
            rss_bytes("Name:\tx\nVmRSS:\t   2048 kB\nThreads:\t4\n"),
            Some(2_097_152)
        );
    }

    #[test]
    fn this_process_can_be_read() {
        let reading = read(std::process::id()).expect("own /proc");
        assert!(reading.rss_bytes > 0 && reading.fds > 0);
    }
}
