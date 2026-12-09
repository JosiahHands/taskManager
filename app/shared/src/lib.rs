//! Types shared between the backEnd (system sampler) and the frontEnd (GUI).

/// One running process, as seen in the Processes tab.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessInfo {
    pub pid: u32,
    /// Process start time, Unix seconds. Together with `pid` this identifies a process
    /// uniquely (PIDs get reused); see [`ProcessKey`].
    pub start_time: u64,
    pub parent_pid: Option<u32>,
    pub name: String,
    /// Owning user name, if it could be resolved.
    pub user: Option<String>,
    /// CPU usage in percent of ONE core (can exceed 100 on multi-core, like Activity Monitor),
    /// averaged over the last interval. `None` when macOS doesn't let an unprivileged app
    /// read it (other users' processes) or on a process's first sample.
    pub cpu_percent: Option<f32>,
    /// Resident memory in bytes. `None` when not readable without root.
    pub memory_bytes: Option<u64>,
    /// Bytes read from disk since the previous sample. `None` when not readable.
    pub disk_read_bytes: Option<u64>,
    /// Bytes written to disk since the previous sample. `None` when not readable.
    pub disk_write_bytes: Option<u64>,
    /// Seconds since the process started.
    pub run_time_secs: u64,
    pub status: ProcessStatus,
    pub exe_path: Option<String>,
}

impl ProcessInfo {
    pub fn key(&self) -> ProcessKey {
        ProcessKey {
            pid: self.pid,
            start_time: self.start_time,
        }
    }
}

/// Stable identity of one process: a PID alone can be reused by a new process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcessKey {
    pub pid: u32,
    /// Unix seconds, same as [`ProcessInfo::start_time`].
    pub start_time: u64,
}

/// Scheduler state of a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProcessStatus {
    Running,
    Sleeping,
    Idle,
    Stopped,
    Zombie,
    Unknown,
}

impl ProcessStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Sleeping => "Sleeping",
            Self::Idle => "Idle",
            Self::Stopped => "Stopped",
            Self::Zombie => "Zombie",
            Self::Unknown => "Unknown",
        }
    }
}

/// Whole-machine numbers for one sample, as seen in the Performance tab.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SystemStats {
    /// Average CPU usage over all cores, 0..=100.
    pub cpu_percent: f32,
    /// Per-core CPU usage, 0..=100 each.
    pub per_core_percent: Vec<f32>,
    pub cpu_brand: String,
    pub memory_used_bytes: u64,
    pub memory_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub swap_total_bytes: u64,
    /// Bytes read from all physical disks since the previous sample (device-level, so it
    /// includes processes the app can't inspect).
    pub disk_read_bytes: u64,
    /// Bytes written to all physical disks since the previous sample.
    pub disk_write_bytes: u64,
    /// Bytes received on all network interfaces since the previous sample.
    pub net_rx_bytes: u64,
    /// Bytes sent on all network interfaces since the previous sample.
    pub net_tx_bytes: u64,
    pub uptime_secs: u64,
    /// Always equals `Snapshot::processes.len()`.
    pub process_count: usize,
    pub os_version: String,
    pub host_name: String,
}

/// Everything the GUI needs for one refresh.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub processes: Vec<ProcessInfo>,
    pub stats: SystemStats,
    /// Seconds between this sample and the previous one (used to turn byte deltas into rates).
    pub interval_secs: f32,
}

/// How to stop a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillMode {
    /// SIGTERM — ask the process to quit ("End task").
    Graceful,
    /// SIGKILL — terminate immediately ("Force quit").
    Force,
}

/// Commands the GUI sends to the backend.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Signal `target`. The backend refuses if `target.pid` now belongs to a different
    /// process (different start time), so a stale row can never kill an unrelated process.
    Kill { target: ProcessKey, mode: KillMode },
    /// Change how often the backend samples.
    SetInterval { millis: u64 },
}

/// Result of a command, reported back to the GUI.
#[derive(Debug, Clone, PartialEq)]
pub enum CommandResult {
    /// The signal was delivered. The process may still take time to exit (or ignore SIGTERM).
    SignalSent {
        target: ProcessKey,
        mode: KillMode,
    },
    Failed {
        target: ProcessKey,
        error: String,
    },
}

/// Messages from backend to GUI.
#[derive(Debug, Clone)]
pub enum Update {
    Snapshot(Snapshot),
    CommandResult(CommandResult),
}

/// Format a byte count as "1.2 GB" etc. (base 1024, like Activity Monitor uses for memory).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Format a byte delta over `secs` as a rate, e.g. "3.4 MB/s".
pub fn format_rate(bytes: u64, secs: f32) -> String {
    if secs <= 0.0 {
        return "0 B/s".into();
    }
    format!("{}/s", format_bytes((bytes as f64 / secs as f64) as u64))
}

/// Format seconds as "3d 04:05:06" / "04:05:06".
pub fn format_duration(secs: u64) -> String {
    let (d, h, m, s) = (
        secs / 86_400,
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60,
    );
    if d > 0 {
        format!("{d}d {h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536 * 1024 * 1024), "1.5 GB");
    }

    #[test]
    fn rate() {
        assert_eq!(format_rate(2048, 2.0), "1.0 KB/s");
        assert_eq!(format_rate(10, 0.0), "0 B/s");
    }

    #[test]
    fn duration() {
        assert_eq!(format_duration(3661), "01:01:01");
        assert_eq!(format_duration(90_061), "1d 01:01:01");
    }
}
