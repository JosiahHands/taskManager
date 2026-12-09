//! System sampler: runs on a background thread, sends [`Update`]s, accepts [`Command`]s.
//!
//! macOS only: the process list uses Darwin APIs (`sysctl(KERN_PROC)`,
//! `proc_pidinfo`, IOKit) directly.
//!
//! ```no_run
//! let (commands, updates) = backend::spawn(1000, || { /* request a repaint */ });
//! for update in updates.try_iter() {
//!     // apply Update::Snapshot / Update::CommandResult
//! }
//! commands.send(shared::Command::SetInterval { millis: 2000 }).ok();
//! ```

#[cfg(not(target_os = "macos"))]
compile_error!("the backend crate only supports macOS");

use shared::{
    Command, CommandResult, KillMode, ProcessInfo, ProcessKey, ProcessStatus, Snapshot,
    SystemStats, Update,
};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::io;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sysinfo::{MemoryRefreshKind, Networks, System, Users};

// ---- Public API ----

/// Allowed sampling interval range, in milliseconds.
const MIN_INTERVAL_MS: u64 = 250;
const MAX_INTERVAL_MS: u64 = 10_000;
/// After a signal is sent, sample again this soon so the process disappears
/// from the list promptly instead of waiting for the next regular tick.
const RESAMPLE_AFTER_KILL: Duration = Duration::from_millis(300);

/// Start the sampler thread.
///
/// * `interval_ms` — initial sampling interval (clamped to 250..=10_000).
/// * `on_update` — called after every message is sent (the GUI passes `ctx.request_repaint()`).
///
/// Returns a command sender and an update receiver. The thread exits when the
/// command sender is dropped or the update receiver is dropped.
///
/// The first [`Update::Snapshot`] arrives shortly after start (once the CPU
/// priming delay has passed), not after a full interval.
pub fn spawn(
    interval_ms: u64,
    on_update: impl Fn() + Send + 'static,
) -> (Sender<Command>, Receiver<Update>) {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (upd_tx, upd_rx) = mpsc::channel();
    let interval = clamp_interval(interval_ms);
    std::thread::Builder::new()
        .name("backend-sampler".into())
        .spawn(move || Worker::new(interval, upd_tx, on_update).run(&cmd_rx))
        .expect("failed to spawn backend sampler thread");
    (cmd_tx, upd_rx)
}

fn clamp_interval(millis: u64) -> Duration {
    Duration::from_millis(millis.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS))
}

// ---- Sampler loop ----

/// State owned by the sampler thread.
struct Worker<F> {
    /// `None` if sysinfo could not initialise; commands still work, but no snapshots are sent.
    sampler: Option<Sampler>,
    interval: Duration,
    /// When the last sample started.
    last_tick: Instant,
    next_tick: Instant,
    updates: Sender<Update>,
    on_update: F,
}

/// The thread should stop: the GUI dropped one end of a channel.
struct Disconnected;

impl<F: Fn()> Worker<F> {
    fn new(interval: Duration, updates: Sender<Update>, on_update: F) -> Self {
        let sampler = Sampler::new()
            .map_err(|e| eprintln!("backend: cannot read system information: {e}"))
            .ok();
        let now = Instant::now();
        Self {
            sampler,
            interval,
            last_tick: now,
            // Give sysinfo the minimum gap it needs between the priming
            // refresh and a meaningful CPU% reading, then send right away.
            next_tick: now + sysinfo::MINIMUM_CPU_UPDATE_INTERVAL,
            updates,
            on_update,
        }
    }

    fn run(mut self, commands: &Receiver<Command>) {
        // Returns only on disconnect.
        let _ = self.run_until_disconnected(commands);
    }

    /// Main loop. Pending commands are always drained before the next sample,
    /// so a slow sample or a slow `on_update` can never starve them; while
    /// waiting for the next tick we block on the command channel.
    fn run_until_disconnected(&mut self, commands: &Receiver<Command>) -> Result<(), Disconnected> {
        loop {
            loop {
                match commands.try_recv() {
                    Ok(command) => self.handle(command)?,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Err(Disconnected),
                }
            }
            let now = Instant::now();
            if now >= self.next_tick {
                self.tick(now)?;
                continue;
            }
            match commands.recv_timeout(self.next_tick - now) {
                Ok(command) => self.handle(command)?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(Disconnected),
            }
        }
    }

    fn tick(&mut self, now: Instant) -> Result<(), Disconnected> {
        self.last_tick = now;
        if let Some(sampler) = self.sampler.as_mut() {
            let snapshot = sampler.sample();
            self.send(Update::Snapshot(snapshot))?;
        }
        // Schedule from completion: if sampling (or the callback) overran the
        // interval we wait a full interval rather than sampling back-to-back.
        self.next_tick = Instant::now() + self.interval;
        Ok(())
    }

    fn handle(&mut self, command: Command) -> Result<(), Disconnected> {
        match command {
            Command::Kill { target, mode } => {
                let result = kill(target, mode);
                if matches!(result, CommandResult::SignalSent { .. }) {
                    self.next_tick = self.next_tick.min(Instant::now() + RESAMPLE_AFTER_KILL);
                }
                self.send(Update::CommandResult(result))
            }
            Command::SetInterval { millis } => {
                self.interval = clamp_interval(millis);
                // A shorter interval takes effect now (if that moment has passed,
                // the loop samples immediately); never postpone an earlier tick,
                // e.g. the quick re-sample scheduled after a kill.
                self.next_tick = self.next_tick.min(self.last_tick + self.interval);
                Ok(())
            }
        }
    }

    fn send(&self, update: Update) -> Result<(), Disconnected> {
        self.updates.send(update).map_err(|_| Disconnected)?;
        (self.on_update)();
        Ok(())
    }
}

// ---- Snapshot sampler ----
//
// sysinfo provides the machine-wide numbers (CPU, memory, network, users); the
// process list comes from [`ProcessTable`], which uses the macOS APIs directly
// because sysinfo returns zeros/garbage for processes owned by other users and
// keeps stale CPU% for idle processes.

/// How often the uid -> user name table (and host name) is re-read.
const USER_REFRESH_EVERY: Duration = Duration::from_secs(60);
/// Minimum gap between early user-table refreshes triggered by an unknown uid.
const USER_REFRESH_MIN_GAP: Duration = Duration::from_secs(10);

/// Holds the long-lived handles and the previous-sample state needed to
/// produce one [`Snapshot`] per call to [`Sampler::sample`].
///
/// Created once and refreshed in place every tick: CPU%, disk and network
/// numbers are deltas against the previous sample, so re-creating it would
/// lose that history (and be slower).
struct Sampler {
    system: System,
    processes: ProcessTable,
    /// `None` if the platform refused to enumerate interfaces; network stats are then 0.
    networks: Option<Networks>,
    /// Lifetime counters per block device id, from the previous sample.
    disk_counters: HashMap<u64, (u64, u64)>,
    /// uid -> user name, rebuilt from `sysinfo::Users` occasionally.
    user_names: HashMap<u32, String>,
    users: Option<Users>,
    users_refreshed_at: Instant,
    /// The previous sample had a process whose owner could not be named.
    unknown_owner_seen: bool,
    cpu_brand: String,
    os_version: String,
    host_name: String,
    last_sample_at: Instant,
}

impl Sampler {
    /// Create the sampler and take the priming sample.
    ///
    /// CPU usage is a delta between two refreshes, so the first [`sample`]
    /// should come at least [`sysinfo::MINIMUM_CPU_UPDATE_INTERVAL`] later.
    ///
    /// [`sample`]: Sampler::sample
    fn new() -> Result<Self, sysinfo::Error> {
        let mut system = System::new()?;
        system.refresh_cpu_usage();
        let cpu_brand = system
            .cpus()
            .first()
            .map(|cpu| cpu.brand().trim().to_owned())
            .unwrap_or_default();

        let mut sampler = Self {
            system,
            processes: ProcessTable::default(),
            networks: Networks::new_with_refreshed_list().ok(),
            disk_counters: HashMap::new(),
            user_names: HashMap::new(),
            users: Users::new().ok(),
            users_refreshed_at: Instant::now(),
            unknown_owner_seen: false,
            cpu_brand,
            os_version: System::long_os_version().unwrap_or_default(),
            host_name: String::new(),
            last_sample_at: Instant::now(),
        };
        sampler.refresh_users_and_host();
        sampler.disk_deltas();
        // Baseline per-process counters (result discarded).
        let _ = sampler
            .processes
            .sample(Duration::ZERO, unix_now(), &sampler.user_names);
        Ok(sampler)
    }

    /// Refresh everything the GUI shows and build a [`Snapshot`].
    fn sample(&mut self) -> Snapshot {
        let now = Instant::now();
        let interval = now.duration_since(self.last_sample_at);
        self.last_sample_at = now;

        self.system.refresh_cpu_usage();
        self.system
            .refresh_memory_specifics(MemoryRefreshKind::everything());
        let (net_rx_bytes, net_tx_bytes) = self.network_deltas();
        let (disk_read_bytes, disk_write_bytes) = self.disk_deltas();

        if self.users_refresh_due() {
            self.refresh_users_and_host();
        }
        let processes = self
            .processes
            .sample(interval, unix_now(), &self.user_names)
            .unwrap_or_else(|e| {
                eprintln!("backend: cannot list processes: {e}");
                Vec::new()
            });
        self.unknown_owner_seen = processes.iter().any(|p| p.user.is_none());

        let stats = SystemStats {
            cpu_percent: self.system.global_cpu_usage(),
            per_core_percent: self.system.cpus().iter().map(|c| c.usage()).collect(),
            cpu_brand: self.cpu_brand.clone(),
            memory_used_bytes: self.system.used_memory(),
            memory_total_bytes: self.system.total_memory(),
            swap_used_bytes: self.system.used_swap(),
            swap_total_bytes: self.system.total_swap(),
            disk_read_bytes,
            disk_write_bytes,
            net_rx_bytes,
            net_tx_bytes,
            uptime_secs: System::uptime().unwrap_or_default(),
            process_count: processes.len(),
            os_version: self.os_version.clone(),
            host_name: self.host_name.clone(),
        };

        Snapshot {
            processes,
            stats,
            interval_secs: interval.as_secs_f32(),
        }
    }

    /// Bytes read/written on all block devices since the previous call.
    /// A device that appears between samples contributes from its second sample on.
    fn disk_deltas(&mut self) -> (u64, u64) {
        let mut totals = (0, 0);
        let mut counters = HashMap::new();
        for dev in block_devices_io() {
            if let Some(&(r0, w0)) = self.disk_counters.get(&dev.id) {
                totals.0 += dev.read_bytes.saturating_sub(r0);
                totals.1 += dev.written_bytes.saturating_sub(w0);
            }
            counters.insert(dev.id, (dev.read_bytes, dev.written_bytes));
        }
        self.disk_counters = counters;
        totals
    }

    /// Refresh interfaces and return (received, transmitted) bytes since the
    /// previous refresh, summed over all non-loopback interfaces.
    fn network_deltas(&mut self) -> (u64, u64) {
        let Some(networks) = self.networks.as_mut() else {
            return (0, 0);
        };
        networks.refresh(true);
        networks
            .iter()
            // Loopback traffic never leaves the machine; Activity Monitor omits it too.
            .filter(|(name, _)| !name.to_string_lossy().starts_with("lo"))
            .fold((0, 0), |(rx, tx), (_, data)| {
                (rx + data.received(), tx + data.transmitted())
            })
    }

    /// Re-read the user table periodically, or early (rate-limited) when the
    /// last sample had a uid we cannot name (e.g. an account created after start).
    fn users_refresh_due(&self) -> bool {
        let since = self.users_refreshed_at.elapsed();
        since >= USER_REFRESH_EVERY || (self.unknown_owner_seen && since >= USER_REFRESH_MIN_GAP)
    }

    fn refresh_users_and_host(&mut self) {
        self.users_refreshed_at = Instant::now();
        if let Some(users) = self.users.as_mut() {
            users.refresh();
            self.user_names = users
                .iter()
                .map(|u| (**u.id(), u.name().to_owned()))
                .collect();
            // Directory Services stores `nobody` as uid "-2", which sysinfo cannot
            // parse into an unsigned uid, so it is missing from the list.
            self.user_names
                .entry(u32::MAX - 1)
                .or_insert_with(|| "nobody".into());
        }
        if let Ok(host) = System::host_name() {
            self.host_name = host;
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// ---- Process table ----
//
// Identity for every process, accounting where macOS allows it. Processes are
// tracked by [`ProcessKey`] (pid + start time), so a reused pid starts fresh
// instead of inheriting the previous process's counters.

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
struct ProcessTable {
    tracked: HashMap<ProcessKey, Tracked>,
    samples: u64,
}

impl ProcessTable {
    /// Read every process. `interval` is the time since the previous call and
    /// turns counter deltas into CPU% and per-interval disk bytes; processes
    /// seen for the first time have `None` for those.
    fn sample(
        &mut self,
        interval: Duration,
        now_unix: u64,
        user_names: &HashMap<u32, String>,
    ) -> io::Result<Vec<ProcessInfo>> {
        self.samples += 1;
        let interval_ns = interval.as_nanos() as f64;
        let mut previous = std::mem::take(&mut self.tracked);
        let mut out = Vec::new();

        for k in all_processes()? {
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

            let task = task_stats(k.pid);
            let disk = disk_io(k.pid);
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
    let exe_path = exe_path(k.pid);
    let argv0 = argv0(k.pid);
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
        (SSTOP, _) => ProcessStatus::Stopped,
        (SZOMB, _) => ProcessStatus::Zombie,
        (SIDL, _) => ProcessStatus::Idle,
        (SRUN, Some(n)) if n > 0 => ProcessStatus::Running,
        (SRUN, Some(_)) => ProcessStatus::Sleeping,
        _ => ProcessStatus::Unknown,
    }
}

// ---- Kill ----

/// Send the signal for `mode` (SIGTERM for [`KillMode::Graceful`], SIGKILL for
/// [`KillMode::Force`]) to `target`.
///
/// Refuses pid 0 (kernel), pid 1 (launchd) and the app's own pid, and refuses
/// if `target.pid` now belongs to a different process than the one the user
/// picked (pids are reused), detected by comparing start times.
///
/// A tiny race remains between the start-time check and `kill(2)`; macOS has no
/// pidfd-style API to close it, and a pid being freed *and* reused within that
/// window is vanishingly unlikely.
fn kill(target: ProcessKey, mode: KillMode) -> CommandResult {
    match check_target(target).and_then(|()| send_signal(target.pid, mode)) {
        Ok(()) => CommandResult::SignalSent { target, mode },
        Err(error) => CommandResult::Failed { target, error },
    }
}

const NO_SUCH_PROCESS: &str = "No such process — it may have already exited";

/// Reject pids that must never be signalled, and stale targets.
fn check_target(target: ProcessKey) -> Result<(), String> {
    match target.pid {
        0 => return Err("Refusing to kill pid 0 (the kernel)".into()),
        1 => return Err("Refusing to kill pid 1 (launchd) — the system would stop working".into()),
        p if p == std::process::id() => {
            return Err("Refusing to kill Task Manager itself — close the window instead".into())
        }
        // pid_t is signed; larger values would wrap to negative pids, which
        // kill(2) interprets as "signal a whole process group".
        p if i32::try_from(p).is_err() => return Err(format!("Invalid pid {p}")),
        _ => {}
    }
    match process(target.pid) {
        None => Err(NO_SUCH_PROCESS.into()),
        Some(current) if current.start_time != target.start_time => {
            Err("Process has already exited (PID reused)".into())
        }
        Some(_) => Ok(()),
    }
}

fn send_signal(pid: u32, mode: KillMode) -> Result<(), String> {
    let signal = match mode {
        KillMode::Graceful => libc::SIGTERM,
        KillMode::Force => libc::SIGKILL,
    };
    // `check_target` guarantees the pid fits in a positive pid_t.
    let pid_t = pid as libc::pid_t;
    // SAFETY: kill(2) has no memory-safety preconditions; it only takes integers.
    if unsafe { libc::kill(pid_t, signal) } == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    Err(match err.raw_os_error() {
        Some(libc::EPERM) => {
            "Permission denied — process is owned by another user or protected by the system".into()
        }
        Some(libc::ESRCH) => NO_SUCH_PROCESS.into(),
        _ => format!("Could not signal process: {err}"),
    })
}

// ---- macOS FFI ----
//
// Safe wrappers over the macOS process and IOKit APIs the sampler needs.
//
// What an unprivileged app may read (verified on macOS 26):
//
// | API                                   | own processes | other users' processes |
// |---------------------------------------|---------------|------------------------|
// | `sysctl(KERN_PROC)` → `kinfo_proc`    | yes           | yes                    |
// | `proc_pidpath`                        | yes           | yes                    |
// | `proc_pidinfo(PROC_PIDTASKINFO)`      | yes           | EPERM                  |
// | `proc_pid_rusage`                     | yes           | EPERM                  |
// | `proc_pidinfo(PROC_PIDTBSDINFO)`      | yes           | EPERM                  |
// | IOKit `IOBlockStorageDriver` stats    | n/a (device-level, always readable)    |
//
// So identity (pid, parent, owner, start time, coarse state, exe) is available
// for every process, while CPU time, memory and disk I/O are only available
// for processes owned by the current user. (`ps`/`top` get the rest because
// they are setuid root.)

// --- kinfo_proc ---

/// `sizeof(struct kinfo_proc)` and field offsets on 64-bit macOS (arm64 and
/// x86_64 share the LP64 layout). libc doesn't bind `kinfo_proc`, so we read
/// the fields we need from the raw bytes; the values were taken from
/// `offsetof()` in C and are checked by the tests (a wrong size makes every
/// lookup fail).
const KINFO_PROC_SIZE: usize = 648;
const OFF_START_SEC: usize = 0; // kp_proc.p_starttime.tv_sec (i64)
const OFF_STAT: usize = 36; // kp_proc.p_stat (char)
const OFF_PID: usize = 40; // kp_proc.p_pid (i32)
const OFF_COMM: usize = 243; // kp_proc.p_comm (char[MAXCOMLEN + 1])
const COMM_LEN: usize = 17;
const OFF_UID: usize = 420; // kp_eproc.e_ucred.cr_uid (u32)
const OFF_PPID: usize = 560; // kp_eproc.e_ppid (i32)

/// `p_stat` values from `<sys/proc.h>`.
const SIDL: u8 = 1;
const SRUN: u8 = 2;
const SSTOP: u8 = 4;
const SZOMB: u8 = 5;

/// The parts of `kinfo_proc` we use. Readable for every process.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KinfoProc {
    pid: u32,
    ppid: u32,
    /// Effective user id (what `ps` and Activity Monitor show as the user).
    uid: u32,
    /// Unix seconds.
    start_time: u64,
    /// Raw `p_stat`. On macOS this is only SIDL/SRUN/SSTOP/SZOMB: a sleeping
    /// process is still SRUN; real run state lives in the threads.
    stat: u8,
    /// Kernel command name, truncated to 16 bytes. Changes on exec.
    comm: String,
}

impl KinfoProc {
    fn parse(raw: &[u8]) -> Self {
        let i32_at = |off: usize| i32::from_ne_bytes(raw[off..off + 4].try_into().unwrap());
        let u32_at = |off: usize| u32::from_ne_bytes(raw[off..off + 4].try_into().unwrap());
        let i64_at = |off: usize| i64::from_ne_bytes(raw[off..off + 8].try_into().unwrap());
        let comm = &raw[OFF_COMM..OFF_COMM + COMM_LEN];
        let comm_len = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        Self {
            pid: i32_at(OFF_PID).max(0) as u32,
            ppid: i32_at(OFF_PPID).max(0) as u32,
            uid: u32_at(OFF_UID),
            start_time: i64_at(OFF_START_SEC).max(0) as u64,
            stat: raw[OFF_STAT],
            comm: String::from_utf8_lossy(&comm[..comm_len]).into_owned(),
        }
    }
}

/// Every process on the system, in one `sysctl` call.
fn all_processes() -> io::Result<Vec<KinfoProc>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    // The process table can grow between the size query and the read; retry.
    for _ in 0..4 {
        let mut len: libc::size_t = 0;
        // SAFETY: a null buffer asks the kernel for the needed size only.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        len += 32 * KINFO_PROC_SIZE; // headroom for processes spawned meanwhile
        let mut buf = vec![0u8; len];
        // SAFETY: `buf` is valid for writes of `len` bytes; the kernel updates `len`.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOMEM) {
                continue;
            }
            return Err(err);
        }
        if !len.is_multiple_of(KINFO_PROC_SIZE) {
            return Err(io::Error::other("unexpected kinfo_proc size"));
        }
        let (records, _) = buf[..len].as_chunks::<KINFO_PROC_SIZE>();
        return Ok(records.iter().map(|r| KinfoProc::parse(r)).collect());
    }
    Err(io::Error::other("process table kept growing"))
}

/// One process by pid, or `None` if it doesn't exist (any user's process).
fn process(pid: u32) -> Option<KinfoProc> {
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        i32::try_from(pid).ok()?,
    ];
    let mut buf = [0u8; KINFO_PROC_SIZE];
    let mut len: libc::size_t = KINFO_PROC_SIZE;
    // SAFETY: `buf` is valid for writes of `len` bytes; the kernel updates `len`.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    // A missing pid is not an error: the kernel just returns zero bytes.
    (rc == 0 && len == KINFO_PROC_SIZE).then(|| KinfoProc::parse(&buf))
}

// --- per-process accounting (own processes only) ---

/// CPU, memory and thread state from `PROC_PIDTASKINFO`.
#[derive(Debug, Clone, Copy)]
struct TaskStats {
    /// User + system CPU time, nanoseconds, including exited threads.
    cpu_time_ns: u64,
    resident_bytes: u64,
    running_threads: i32,
}

/// `None` for other users' processes (EPERM), zombies and exited processes.
fn task_stats(pid: u32) -> Option<TaskStats> {
    let pid = i32::try_from(pid).ok()?;
    // SAFETY: proc_taskinfo is plain old data, so all-zero is a valid value.
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `info` is valid for writes of `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            size,
        )
    };
    (written == size).then(|| TaskStats {
        cpu_time_ns: abs_to_ns(info.pti_total_user.saturating_add(info.pti_total_system)),
        resident_bytes: info.pti_resident_size,
        running_threads: info.pti_numrunning,
    })
}

/// Lifetime (bytes read, bytes written) from `proc_pid_rusage`; `None` for
/// other users' processes.
fn disk_io(pid: u32) -> Option<(u64, u64)> {
    let pid = i32::try_from(pid).ok()?;
    // SAFETY: rusage_info_v2 is plain old data, so all-zero is a valid value.
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    // SAFETY: the kernel writes one rusage_info_v2 into `info` (the API takes
    // the buffer as `rusage_info_t *` for historical reasons).
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V2,
            std::ptr::addr_of_mut!(info).cast(),
        )
    };
    (rc == 0).then_some((info.ri_diskio_bytesread, info.ri_diskio_byteswritten))
}

/// Executable path (any user's process; `None` for zombies and kernel_task).
fn exe_path(pid: u32) -> Option<String> {
    let pid = i32::try_from(pid).ok()?;
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` is valid for writes of `buf.len()` bytes.
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let len = usize::try_from(len).ok().filter(|&l| l > 0)?;
    Some(String::from_utf8_lossy(&buf[..len]).into_owned())
}

/// `argv[0]` as the process was launched (what `ps -c` shows). Readable only for
/// the current user's processes; `None` otherwise or if the args can't be parsed.
fn argv0(pid: u32) -> Option<String> {
    let pid = i32::try_from(pid).ok()?;
    let mut argmax: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: `argmax` is valid for writes of `len` bytes.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut argmax as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || argmax <= 0 {
        return None;
    }
    thread_local! {
        // Reused across calls: ARGMAX is ~1 MB and this runs for every process.
        static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    BUF.with_borrow_mut(|buf| {
        if buf.len() < argmax as usize {
            buf.resize(argmax as usize, 0);
        }
        let mut len = buf.len();
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: `buf` is valid for writes of `len` bytes.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        parse_procargs2_argv0(&buf[..len.min(buf.len())])
    })
}

/// `KERN_PROCARGS2` layout: `int argc`, the exec path, NUL padding, then argv.
fn parse_procargs2_argv0(buf: &[u8]) -> Option<String> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    if argc < 1 {
        return None;
    }
    let rest = &buf[4..];
    let exec_end = rest.iter().position(|&b| b == 0)?;
    let rest = &rest[exec_end..];
    let start = rest.iter().position(|&b| b != 0)?;
    let rest = &rest[start..];
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    let arg = String::from_utf8_lossy(&rest[..end]).into_owned();
    (!arg.is_empty()).then_some(arg)
}

/// `mach_timebase_info_data_t`; declared here because libc deprecates its
/// Mach bindings in favour of the mach2 crate.
#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

extern "C" {
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::kern_return_t;
}

/// Task CPU times are in the kernel's Mach absolute-time units (1 ns on Intel,
/// 125/3 ns on Apple Silicon).
fn abs_to_ns(abs: u64) -> u64 {
    static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
    let &(numer, denom) = TIMEBASE.get_or_init(|| {
        // Under Rosetta, mach_timebase_info reports Intel's 1/1, but the kernel
        // still returns task times in native Apple Silicon ticks (24 MHz).
        if is_translated() {
            return (125, 3);
        }
        let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
        // SAFETY: writes one mach_timebase_info into `info`.
        let ok = unsafe { mach_timebase_info(&mut info) } == 0 && info.denom != 0;
        if ok {
            (u64::from(info.numer), u64::from(info.denom))
        } else {
            (1, 1)
        }
    });
    (u128::from(abs) * u128::from(numer) / u128::from(denom)) as u64
}

/// Whether this x86_64 process runs under Rosetta 2.
fn is_translated() -> bool {
    let mut value: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: `value` is valid for writes of `len` bytes. The sysctl doesn't
    // exist on Intel Macs (ENOENT), which means "not translated".
    let rc = unsafe {
        libc::sysctlbyname(
            c"sysctl.proc_translated".as_ptr(),
            std::ptr::addr_of_mut!(value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    rc == 0 && value == 1
}

// --- physical disk I/O (IOKit) ---

type CFTypeRef = *const c_void;
type IoObject = libc::mach_port_t;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFTypeRef;
    fn IOServiceGetMatchingServices(
        main_port: libc::mach_port_t,
        matching: CFTypeRef,
        existing: *mut IoObject,
    ) -> libc::kern_return_t;
    fn IOIteratorNext(iterator: IoObject) -> IoObject;
    fn IOObjectRelease(object: IoObject) -> libc::kern_return_t;
    fn IORegistryEntryGetRegistryEntryID(entry: IoObject, id: *mut u64) -> libc::kern_return_t;
    fn IORegistryEntryCreateCFProperty(
        entry: IoObject,
        key: CFTypeRef,
        allocator: CFTypeRef,
        options: u32,
    ) -> CFTypeRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(alloc: CFTypeRef, s: *const c_char, encoding: u32) -> CFTypeRef;
    fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFNumberGetValue(number: CFTypeRef, kind: isize, out: *mut c_void) -> u8;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFRelease(cf: CFTypeRef);
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

/// An owned CoreFoundation object, released on drop.
struct Cf(CFTypeRef);

impl Cf {
    fn string(s: &CStr) -> Option<Self> {
        // SAFETY: `s` is a valid NUL-terminated string; null allocator = default.
        let r = unsafe {
            CFStringCreateWithCString(std::ptr::null(), s.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        };
        (!r.is_null()).then_some(Self(r))
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        // SAFETY: we own one reference to a non-null CF object.
        unsafe { CFRelease(self.0) }
    }
}

/// An owned IOKit object, released on drop.
struct Io(IoObject);

impl Drop for Io {
    fn drop(&mut self) {
        // SAFETY: we own one reference to this IOKit object.
        unsafe { IOObjectRelease(self.0) };
    }
}

/// Lifetime I/O counters of one block storage driver (one physical or disk-image device).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeviceIo {
    /// IORegistry entry id: stable while the device stays attached.
    id: u64,
    read_bytes: u64,
    written_bytes: u64,
}

/// Counters for every `IOBlockStorageDriver` (what `iostat` reports). Unlike
/// sysinfo's per-volume `Disks`, this counts each device once even when it
/// hosts several APFS volumes.
fn block_devices_io() -> Vec<DeviceIo> {
    let (Some(stats_key), Some(read_key), Some(write_key)) = (
        Cf::string(c"Statistics"),
        Cf::string(c"Bytes (Read)"),
        Cf::string(c"Bytes (Write)"),
    ) else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    // SAFETY: standard IOKit iteration. IOServiceGetMatchingServices consumes
    // the matching dictionary; every object we get back is released by `Io`/`Cf`;
    // dictionary values are borrowed (Get rule) and type-checked before use.
    unsafe {
        let matching = IOServiceMatching(c"IOBlockStorageDriver".as_ptr());
        if matching.is_null() {
            return devices;
        }
        let mut iter: IoObject = 0;
        // Port 0 = kIOMainPortDefault.
        if IOServiceGetMatchingServices(0, matching, &mut iter) != 0 {
            return devices;
        }
        let iter = Io(iter);
        loop {
            let service = IOIteratorNext(iter.0);
            if service == 0 {
                break;
            }
            let service = Io(service);
            let mut id = 0u64;
            if IORegistryEntryGetRegistryEntryID(service.0, &mut id) != 0 {
                continue;
            }
            let stats =
                IORegistryEntryCreateCFProperty(service.0, stats_key.0, std::ptr::null(), 0);
            if stats.is_null() {
                continue;
            }
            let stats = Cf(stats);
            if CFGetTypeID(stats.0) != CFDictionaryGetTypeID() {
                continue;
            }
            let number = |key: &Cf| -> Option<u64> {
                let value = CFDictionaryGetValue(stats.0, key.0);
                if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
                    return None;
                }
                let mut out = 0i64;
                (CFNumberGetValue(
                    value,
                    K_CF_NUMBER_SINT64_TYPE,
                    std::ptr::addr_of_mut!(out).cast(),
                ) != 0)
                    .then_some(out.max(0) as u64)
            };
            if let (Some(read_bytes), Some(written_bytes)) = (number(&read_key), number(&write_key))
            {
                devices.push(DeviceIo {
                    id,
                    read_bytes,
                    written_bytes,
                });
            }
        }
    }
    devices
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    // ---- Helpers ----

    const TIMEOUT: Duration = Duration::from_secs(5);

    fn next_snapshot(updates: &Receiver<Update>) -> Snapshot {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match updates.recv_timeout(left).expect("snapshot within timeout") {
                Update::Snapshot(s) => return s,
                Update::CommandResult(_) => continue,
            }
        }
    }

    fn next_result(updates: &Receiver<Update>) -> CommandResult {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match updates
                .recv_timeout(left)
                .expect("command result within timeout")
            {
                Update::CommandResult(r) => return r,
                Update::Snapshot(_) => continue,
            }
        }
    }

    fn kill_pid_1() -> Command {
        Command::Kill {
            target: ProcessKey {
                pid: 1,
                start_time: 0,
            },
            mode: KillMode::Graceful,
        }
    }

    /// The key the sampler would report for a live pid.
    fn key_of(pid: u32) -> ProcessKey {
        let start_time = process(pid).expect("process exists").start_time;
        ProcessKey { pid, start_time }
    }

    fn error_of(result: CommandResult) -> String {
        match result {
            CommandResult::Failed { error, .. } => error,
            other => panic!("expected failure, got {other:?}"),
        }
    }

    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    // ---- Public API / sampler loop ----

    #[test]
    fn interval_is_clamped() {
        assert_eq!(clamp_interval(0), Duration::from_millis(250));
        assert_eq!(clamp_interval(1_000), Duration::from_millis(1_000));
        assert_eq!(clamp_interval(u64::MAX), Duration::from_millis(10_000));
    }

    #[test]
    fn first_snapshot_arrives_quickly_and_contains_this_process() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let start = Instant::now();
        // Long interval: the first snapshot must not wait for it.
        let (_commands, updates) = spawn(10_000, move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });

        let snap = next_snapshot(&updates);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "took {:?}",
            start.elapsed()
        );
        assert!(snap.interval_secs > 0.0);
        let me = snap
            .processes
            .iter()
            .find(|p| p.pid == std::process::id())
            .expect("own pid in snapshot");
        assert!(!me.name.is_empty());
        assert!(calls.load(Ordering::SeqCst) >= 1, "on_update called");
    }

    #[test]
    fn commands_are_handled_between_ticks() {
        let (commands, updates) = spawn(10_000, || {});
        next_snapshot(&updates);

        // The next tick is ~10 s away, so a prompt reply proves we don't wait for it.
        let sent = Instant::now();
        commands.send(kill_pid_1()).unwrap();
        match next_result(&updates) {
            CommandResult::Failed { target, error } => {
                assert_eq!(target.pid, 1);
                assert!(error.contains("pid 1"));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(sent.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn slow_callback_does_not_starve_commands() {
        // Every send is followed by a callback longer than the interval, so the
        // sampler is always "late"; commands must still be served each round.
        let (commands, updates) = spawn(250, || std::thread::sleep(Duration::from_millis(600)));
        next_snapshot(&updates);
        commands.send(kill_pid_1()).unwrap();
        let sent = Instant::now();
        assert!(matches!(
            next_result(&updates),
            CommandResult::Failed { .. }
        ));
        // At most one sample + callback + the reply.
        assert!(
            sent.elapsed() < Duration::from_secs(3),
            "took {:?}",
            sent.elapsed()
        );
    }

    #[test]
    fn killing_a_child_process_succeeds() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let target = key_of(child.id());
        let (commands, updates) = spawn(1_000, || {});
        commands
            .send(Command::Kill {
                target,
                mode: KillMode::Force,
            })
            .unwrap();
        assert_eq!(
            next_result(&updates),
            CommandResult::SignalSent {
                target,
                mode: KillMode::Force
            }
        );
        assert!(!child.wait().unwrap().success());
    }

    #[test]
    fn set_interval_is_honored() {
        let (commands, updates) = spawn(10_000, || {});
        next_snapshot(&updates);

        commands.send(Command::SetInterval { millis: 300 }).unwrap();
        let start = Instant::now();
        for _ in 0..3 {
            let snap = next_snapshot(&updates);
            assert!(
                (0.15..1.0).contains(&snap.interval_secs),
                "interval_secs {}",
                snap.interval_secs
            );
        }
        // Three ticks at ~300 ms, far below the original 10 s interval.
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn thread_stops_when_command_sender_is_dropped() {
        let (commands, updates) = spawn(250, || {});
        next_snapshot(&updates);
        drop(commands);
        // Once the thread exits, its update sender is dropped and the channel disconnects.
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match updates.recv_timeout(left) {
                Ok(_) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("thread did not exit"),
            }
        }
    }

    // ---- Snapshot sampler ----

    #[test]
    fn sample_fills_system_and_process_fields() {
        let mut sampler = Sampler::new().expect("sysinfo should initialise");
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        let snap = sampler.sample();

        assert!(snap.interval_secs > 0.1, "interval {}", snap.interval_secs);
        let s = &snap.stats;
        assert!(!s.per_core_percent.is_empty());
        assert!(
            (0.0..=100.0).contains(&s.cpu_percent),
            "cpu {}",
            s.cpu_percent
        );
        assert!(s.per_core_percent.iter().all(|c| (0.0..=100.0).contains(c)));
        assert!(!s.cpu_brand.is_empty());
        assert!(s.memory_total_bytes > 0 && s.memory_used_bytes <= s.memory_total_bytes);
        assert!(s.uptime_secs > 0);
        assert!(!s.os_version.is_empty());
        assert!(!s.host_name.is_empty());
        assert_eq!(s.process_count, snap.processes.len());
        assert!(snap.processes.windows(2).all(|w| w[0].pid < w[1].pid));

        let me = snap
            .processes
            .iter()
            .find(|p| p.pid == std::process::id())
            .expect("own process present");
        assert!(!me.name.is_empty());
        assert!(me.memory_bytes.unwrap() > 0);
        // Baseline was taken in `new`, so the first real sample already has CPU%.
        assert!(me.cpu_percent.is_some());
        assert!(me.disk_read_bytes.is_some());
        assert!(me.user.is_some(), "own user should resolve");
        assert!(me.exe_path.is_some());
        assert!(matches!(
            me.status,
            ProcessStatus::Running | ProcessStatus::Sleeping
        ));

        // launchd is owned by root, i.e. by another user than the test.
        let launchd = snap.processes.iter().find(|p| p.pid == 1).unwrap();
        assert_eq!(launchd.user.as_deref(), Some("root"));
        if me.user.as_deref() != Some("root") {
            assert_eq!(
                launchd.cpu_percent, None,
                "not readable: must not be faked as 0"
            );
            assert_eq!(launchd.memory_bytes, None);
        }

        const THIRTY_YEARS: u64 = 30 * 365 * 86_400;
        assert!(snap
            .processes
            .iter()
            .all(|p| p.start_time > 0 && p.run_time_secs < THIRTY_YEARS));
    }

    // ---- Process table ----

    #[test]
    fn status_mapping() {
        assert_eq!(status(SRUN, Some(2)), ProcessStatus::Running);
        assert_eq!(status(SRUN, Some(0)), ProcessStatus::Sleeping);
        assert_eq!(status(SRUN, None), ProcessStatus::Unknown);
        assert_eq!(status(SSTOP, None), ProcessStatus::Stopped);
        assert_eq!(status(SZOMB, None), ProcessStatus::Zombie);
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
    /// than keep its last value (a sysinfo quirk the process table replaces).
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

    // ---- Kill ----

    #[test]
    fn refuses_protected_pids() {
        let kill_pid = |pid| kill(ProcessKey { pid, start_time: 1 }, KillMode::Force);
        assert!(error_of(kill_pid(0)).contains("pid 0"));
        assert!(error_of(kill_pid(1)).contains("pid 1"));
        assert!(error_of(kill_pid(std::process::id())).contains("itself"));
        assert!(error_of(kill_pid(u32::MAX)).contains("Invalid pid"));
    }

    #[test]
    fn missing_process_is_reported() {
        // Far above any real pid limit (macOS: 99_999).
        let target = ProcessKey {
            pid: i32::MAX as u32,
            start_time: 1,
        };
        let error = error_of(kill(target, KillMode::Graceful));
        assert!(error.starts_with("No such process"), "{error}");
    }

    #[test]
    fn refuses_reused_pid() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let real = key_of(child.id());
        let stale = ProcessKey {
            start_time: real.start_time - 1,
            ..real
        };
        let error = error_of(kill(stale, KillMode::Force));
        assert_eq!(error, "Process has already exited (PID reused)");
        assert!(
            child.try_wait().unwrap().is_none(),
            "child must not have been signalled"
        );

        assert_eq!(
            kill(real, KillMode::Force),
            CommandResult::SignalSent {
                target: real,
                mode: KillMode::Force
            }
        );
        child.wait().unwrap();
    }

    #[test]
    fn graceful_sends_sigterm_and_force_sends_sigkill() {
        for (mode, signal) in [
            (KillMode::Graceful, libc::SIGTERM),
            (KillMode::Force, libc::SIGKILL),
        ] {
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .unwrap();
            let target = key_of(child.id());
            assert_eq!(
                kill(target, mode),
                CommandResult::SignalSent { target, mode }
            );
            assert_eq!(child.wait().unwrap().signal(), Some(signal));
        }
    }

    // ---- macOS FFI ----

    #[test]
    fn kinfo_layout_matches_kernel() {
        let me = process(std::process::id()).expect("own process readable");
        assert_eq!(me.pid, std::process::id());
        assert_eq!(me.ppid, std::os::unix::process::parent_id());
        // SAFETY: geteuid has no preconditions.
        assert_eq!(me.uid, unsafe { libc::geteuid() });
        assert!(me.start_time > 1_600_000_000, "start {}", me.start_time);
        assert_eq!(me.stat, SRUN);
        assert!(!me.comm.is_empty());

        let launchd = process(1).expect("pid 1 readable without root");
        assert_eq!(
            (launchd.ppid, launchd.uid, launchd.comm.as_str()),
            (0, 0, "launchd")
        );
        assert!(launchd.start_time > 0 && launchd.start_time <= me.start_time);
    }

    #[test]
    fn missing_pid_is_none() {
        assert_eq!(process(i32::MAX as u32), None);
        assert_eq!(process(u32::MAX), None);
    }

    #[test]
    fn all_processes_lists_everyone_with_start_times() {
        let all = all_processes().unwrap();
        assert!(all.len() > 10);
        assert!(all.iter().any(|p| p.pid == std::process::id()));
        assert!(all.iter().any(|p| p.pid == 1));
        assert!(all.iter().all(|p| p.start_time > 0));
    }

    #[test]
    fn own_process_accounting_is_readable_but_roots_is_not() {
        let me = task_stats(std::process::id()).expect("own task info");
        assert!(me.cpu_time_ns > 0 && me.resident_bytes > 0 && me.running_threads >= 1);
        assert!(disk_io(std::process::id()).is_some());
        // SAFETY: getuid has no preconditions.
        if unsafe { libc::getuid() } != 0 {
            assert!(task_stats(1).is_none());
            assert!(disk_io(1).is_none());
        }
        assert_eq!(exe_path(1).as_deref(), Some("/sbin/launchd"));
    }

    #[test]
    fn cpu_time_is_in_nanoseconds() {
        let before = task_stats(std::process::id()).unwrap().cpu_time_ns;
        let start = std::time::Instant::now();
        let mut x = 0u64;
        while start.elapsed() < std::time::Duration::from_millis(200) {
            x = std::hint::black_box(x.wrapping_add(1));
        }
        let used = task_stats(std::process::id()).unwrap().cpu_time_ns - before;
        // ~200 ms of CPU on this thread (other test threads may add some).
        assert!(
            (150_000_000..2_000_000_000).contains(&used),
            "used {used} ns"
        );
    }

    #[test]
    fn block_devices_report_counters() {
        let devices = block_devices_io();
        assert!(!devices.is_empty(), "at least the boot disk");
        assert!(devices.iter().any(|d| d.read_bytes > 0));
    }

    #[test]
    fn procargs2_argv0_parsing() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/u/.local/share/claude/versions/2.1.336\0\0\0claude\0--resume\0");
        assert_eq!(parse_procargs2_argv0(&buf).as_deref(), Some("claude"));
        assert_eq!(parse_procargs2_argv0(&0i32.to_ne_bytes()), None);
        assert_eq!(parse_procargs2_argv0(b"\x01"), None);
    }

    #[test]
    fn argv0_of_own_process() {
        let me = argv0(std::process::id()).expect("own argv0 readable");
        assert!(!me.is_empty());
    }
}
