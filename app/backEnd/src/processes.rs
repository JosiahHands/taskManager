//! The process list: identity for every process, accounting where macOS allows it.
//!
//! Processes are tracked by [`ProcessKey`] (pid + start time), so a reused pid
//! starts fresh instead of inheriting the previous process's counters.

use crate::darwin::{self, KinfoProc};
use shared::{ProcessInfo, ProcessKey, ProcessStatus};
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::time::Duration;

/// Re-read exe path and name at least this often (in samples), to catch an
/// `exec` that keeps the same 16-byte kernel command name.
const IDENTITY_REFRESH_SAMPLES: u64 = 30;

/// What we remember about a process between samples.
struct Tracked {
    /// `p_comm` when `name`/`exe_path` were last read; a change means the process exec'd.
    comm: String,
    name: String,
    exe_path: Option<String>,
    identity_sample: u64,
    /// Counters from the previous sample (`None` = not readable).
    cpu_time_ns: Option<u64>,
    disk: Option<(u64, u64)>,
}

#[derive(Default)]
pub(crate) struct ProcessTable {
    tracked: HashMap<ProcessKey, Tracked>,
    samples: u64,
}

impl ProcessTable {
    /// Read every process. `interval` is the time since the previous call and
    /// turns counter deltas into CPU% and per-interval disk bytes; processes
    /// seen for the first time have `None` for those.
    pub(crate) fn sample(
        &mut self,
        interval: Duration,
        now_unix: u64,
        user_names: &HashMap<u32, String>,
    ) -> io::Result<Vec<ProcessInfo>> {
        self.samples += 1;
        let interval_ns = interval.as_nanos() as f64;
        let mut previous = std::mem::take(&mut self.tracked);
        let mut out = Vec::new();

        for k in darwin::all_processes()? {
            // A process without a start time is mid-exit (or not a real process); skip it.
            if k.start_time == 0 {
                continue;
            }
            let key = ProcessKey {
                pid: k.pid,
                start_time: k.start_time,
            };
            let mut entry = match previous.remove(&key) {
                Some(t)
                    if t.comm == k.comm
                        && self.samples - t.identity_sample < IDENTITY_REFRESH_SAMPLES =>
                {
                    t
                }
                // It exec'd (command name changed) or the periodic re-check is due:
                // re-read name/exe but keep the counters.
                Some(t) => identity(&k, self.samples, t.cpu_time_ns, t.disk),
                None => identity(&k, self.samples, None, None),
            };

            let task = darwin::task_stats(k.pid);
            let disk = darwin::disk_io(k.pid);
            let cpu_time_ns = task.map(|t| t.cpu_time_ns);

            let cpu_percent = match (cpu_time_ns, entry.cpu_time_ns) {
                (Some(now), Some(before)) if interval_ns > 0.0 => {
                    Some((now.saturating_sub(before) as f64 / interval_ns * 100.0) as f32)
                }
                _ => None,
            };
            let (disk_read_bytes, disk_write_bytes) = match (disk, entry.disk) {
                (Some((r, w)), Some((r0, w0))) => {
                    (Some(r.saturating_sub(r0)), Some(w.saturating_sub(w0)))
                }
                _ => (None, None),
            };
            entry.cpu_time_ns = cpu_time_ns;
            entry.disk = disk;

            out.push(ProcessInfo {
                pid: k.pid,
                start_time: k.start_time,
                parent_pid: (k.pid != 0).then_some(k.ppid),
                name: entry.name.clone(),
                user: user_names.get(&k.uid).cloned(),
                cpu_percent,
                memory_bytes: task.map(|t| t.resident_bytes),
                disk_read_bytes,
                disk_write_bytes,
                run_time_secs: now_unix.saturating_sub(k.start_time),
                status: status(k.stat, task.map(|t| t.running_threads)),
                exe_path: entry.exe_path.clone(),
            });
            self.tracked.insert(key, entry);
        }
        // Whatever is left in `previous` has exited and is dropped here.
        out.sort_unstable_by_key(|p| p.pid);
        Ok(out)
    }
}

/// Read name and exe path (they change only on exec).
fn identity(
    k: &KinfoProc,
    sample: u64,
    cpu_time_ns: Option<u64>,
    disk: Option<(u64, u64)>,
) -> Tracked {
    let exe_path = darwin::exe_path(k.pid);
    let argv0 = darwin::argv0(k.pid);
    let name = display_name(argv0.as_deref(), &k.comm, exe_path.as_deref());
    Tracked {
        comm: k.comm.clone(),
        name,
        exe_path,
        identity_sample: sample,
        cpu_time_ns,
        disk,
    }
}

/// Pick the name to show, matching `ps -c` / Activity Monitor where possible:
/// 1. the file name of `argv[0]` (readable for our own processes; e.g. Claude Code's
///    binary lives at `.../versions/2.1.3` but is launched as `claude`), without a
///    login shell's leading `-`;
/// 2. otherwise `p_comm` (the exec'd file name, cut at 16 bytes), extended to the full
///    executable file name when that file name starts with it.
fn display_name(argv0: Option<&str>, comm: &str, exe_path: Option<&str>) -> String {
    if let Some(a) = argv0
        .map(|a| a.rsplit('/').next().unwrap_or(a).trim_start_matches('-'))
        .filter(|a| !a.is_empty())
    {
        return a.to_string();
    }
    let file = exe_path
        .and_then(|p| Path::new(p).file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty());
    match file {
        Some(f) if comm.is_empty() || f.starts_with(comm) => f,
        _ if !comm.is_empty() => comm.to_string(),
        Some(f) => f,
        None => String::new(),
    }
}

/// macOS keeps every live process in SRUN; whether it is actually running is
/// a property of its threads, which we can only see for our own processes.
fn status(stat: u8, running_threads: Option<i32>) -> ProcessStatus {
    match (stat, running_threads) {
        (darwin::SSTOP, _) => ProcessStatus::Stopped,
        (darwin::SZOMB, _) => ProcessStatus::Zombie,
        (darwin::SIDL, _) => ProcessStatus::Idle,
        (darwin::SRUN, Some(n)) if n > 0 => ProcessStatus::Running,
        (darwin::SRUN, Some(_)) => ProcessStatus::Sleeping,
        _ => ProcessStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[test]
    fn status_mapping() {
        assert_eq!(status(darwin::SRUN, Some(2)), ProcessStatus::Running);
        assert_eq!(status(darwin::SRUN, Some(0)), ProcessStatus::Sleeping);
        assert_eq!(status(darwin::SRUN, None), ProcessStatus::Unknown);
        assert_eq!(status(darwin::SSTOP, None), ProcessStatus::Stopped);
        assert_eq!(status(darwin::SZOMB, None), ProcessStatus::Zombie);
    }

    #[test]
    fn every_process_has_real_identity() {
        let mut table = ProcessTable::default();
        let procs = table
            .sample(Duration::from_secs(1), now_unix(), &HashMap::new())
            .unwrap();
        const THIRTY_YEARS: u64 = 30 * 365 * 86_400;
        for p in &procs {
            assert!(p.start_time > 0, "{p:?}");
            assert!(p.run_time_secs < THIRTY_YEARS, "{p:?}");
            assert!(!p.name.is_empty(), "{p:?}");
        }
        let launchd = procs.iter().find(|p| p.pid == 1).expect("launchd listed");
        assert_eq!(launchd.parent_pid, Some(0));
        assert_eq!(launchd.exe_path.as_deref(), Some("/sbin/launchd"));
        assert!(launchd.run_time_secs < THIRTY_YEARS);
        // First sample: no deltas yet, for anyone.
        assert!(procs
            .iter()
            .all(|p| p.cpu_percent.is_none() && p.disk_read_bytes.is_none()));
        // But memory is a level, available at once for our own processes.
        let me = procs.iter().find(|p| p.pid == std::process::id()).unwrap();
        assert!(me.memory_bytes.unwrap() > 0);
        assert_eq!(me.parent_pid, Some(std::os::unix::process::parent_id()));
    }

    /// A busy child shows high CPU; once SIGSTOPped it must drop to ~0 rather
    /// than keep its last value (a sysinfo quirk this module replaces).
    #[test]
    fn cpu_percent_tracks_a_busy_then_stopped_child() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "while :; do :; done"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut table = ProcessTable::default();
        let mut last = Instant::now();
        let mut sample = |table: &mut ProcessTable| {
            std::thread::sleep(Duration::from_millis(300));
            let interval = last.elapsed();
            last = Instant::now();
            let procs = table.sample(interval, now_unix(), &HashMap::new()).unwrap();
            procs
                .into_iter()
                .find(|p| p.pid == pid)
                .expect("child listed")
        };

        let first = sample(&mut table);
        assert_eq!(first.cpu_percent, None, "first sample has no delta");
        let busy = sample(&mut table);
        // SAFETY: plain signal to our own child.
        unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
        assert!(busy.cpu_percent.unwrap() > 50.0, "busy: {busy:?}");
        assert_eq!(busy.status, ProcessStatus::Running);

        sample(&mut table); // interval straddling the stop
        let stopped = sample(&mut table);
        // SAFETY: as above.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        child.wait().unwrap();
        assert!(stopped.cpu_percent.unwrap() < 5.0, "stopped: {stopped:?}");
        assert_eq!(stopped.status, ProcessStatus::Stopped);
    }

    #[test]
    fn display_name_rules() {
        // argv[0] wins (versioned binary launched as `claude`, login shell, full path).
        assert_eq!(
            display_name(
                Some("claude"),
                "2.1.336",
                Some("/u/.local/share/claude/versions/2.1.336")
            ),
            "claude"
        );
        assert_eq!(display_name(Some("-zsh"), "zsh", Some("/bin/zsh")), "zsh");
        assert_eq!(
            display_name(
                Some("/A.app/Contents/MacOS/T3 Code (Beta) Helper (Renderer)"),
                "T3 Code (Beta) H",
                None
            ),
            "T3 Code (Beta) Helper (Renderer)"
        );
        // No argv[0] (other users' processes): comm, extended by a matching file name.
        assert_eq!(
            display_name(
                None,
                "T3 Code (Beta) H",
                Some("/A.app/Contents/MacOS/T3 Code (Beta) Helper (Renderer)")
            ),
            "T3 Code (Beta) Helper (Renderer)"
        );
        assert_eq!(
            display_name(None, "launchd", Some("/sbin/launchd")),
            "launchd"
        );
        assert_eq!(display_name(Some(""), "kernel_task", None), "kernel_task");
        assert_eq!(display_name(None, "", Some("/bin/zsh")), "zsh");
    }
}
