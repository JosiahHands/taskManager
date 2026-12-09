//! Turns `sysinfo` state into [`Snapshot`]s.
//!
//! A [`Sampler`] is created once and refreshed in place every tick: sysinfo
//! computes CPU%, disk and network deltas relative to the previous refresh, so
//! re-creating it would lose that history (and be slower).

use shared::{ProcessInfo, Snapshot, SystemStats};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use sysinfo::{
    MemoryRefreshKind, Networks, Process, ProcessRefreshKind, ProcessesToUpdate, System, Uid,
    UpdateKind, Users,
};

/// How often the uid -> user name table (and host name) is re-read.
const USER_REFRESH_EVERY: Duration = Duration::from_secs(60);
/// Minimum gap between early user-table refreshes triggered by an unknown uid.
const USER_REFRESH_MIN_GAP: Duration = Duration::from_secs(10);

/// Holds the long-lived sysinfo handles and the bits of state needed to
/// produce one [`Snapshot`] per call to [`Sampler::sample`].
pub(crate) struct Sampler {
    system: System,
    /// `None` if the platform refused to enumerate interfaces; network stats are then 0.
    networks: Option<Networks>,
    /// uid -> user name, rebuilt from `sysinfo::Users` occasionally.
    user_names: HashMap<Uid, String>,
    users: Option<Users>,
    users_refreshed_at: Instant,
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
    pub(crate) fn new() -> Result<Self, sysinfo::Error> {
        let mut system = System::new()?;
        system.refresh_cpu_usage();
        system.refresh_memory_specifics(MemoryRefreshKind::everything());
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, process_refresh_kind());

        let cpu_brand = system
            .cpus()
            .first()
            .map(|cpu| cpu.brand().trim().to_owned())
            .unwrap_or_default();

        let mut sampler = Self {
            system,
            networks: Networks::new_with_refreshed_list().ok(),
            user_names: HashMap::new(),
            users: Users::new().ok(),
            users_refreshed_at: Instant::now(),
            cpu_brand,
            os_version: System::long_os_version().unwrap_or_default(),
            host_name: String::new(),
            last_sample_at: Instant::now(),
        };
        sampler.refresh_users_and_host();
        Ok(sampler)
    }

    /// Refresh everything the GUI shows and build a [`Snapshot`].
    pub(crate) fn sample(&mut self) -> Snapshot {
        let now = Instant::now();
        let interval_secs = now.duration_since(self.last_sample_at).as_secs_f32();
        self.last_sample_at = now;

        self.system.refresh_cpu_usage();
        self.system
            .refresh_memory_specifics(MemoryRefreshKind::everything());
        self.system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            process_refresh_kind(),
        );
        let (net_rx_bytes, net_tx_bytes) = self.refresh_network();
        self.maybe_refresh_users();

        let mut processes: Vec<ProcessInfo> = self
            .system
            .processes()
            .values()
            .map(|p| self.process_info(p))
            .collect();
        processes.sort_unstable_by_key(|p| p.pid);

        let stats = SystemStats {
            cpu_percent: self.system.global_cpu_usage(),
            per_core_percent: self.system.cpus().iter().map(|c| c.usage()).collect(),
            cpu_brand: self.cpu_brand.clone(),
            memory_used_bytes: self.system.used_memory(),
            memory_total_bytes: self.system.total_memory(),
            swap_used_bytes: self.system.used_swap(),
            swap_total_bytes: self.system.total_swap(),
            disk_read_bytes: processes.iter().map(|p| p.disk_read_bytes).sum(),
            disk_write_bytes: processes.iter().map(|p| p.disk_write_bytes).sum(),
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
            interval_secs,
        }
    }

    fn process_info(&self, p: &Process) -> ProcessInfo {
        let disk = p.disk_usage();
        ProcessInfo {
            pid: p.pid().as_u32(),
            parent_pid: p.parent().map(|pp| pp.as_u32()),
            name: p.name().to_string_lossy().into_owned(),
            user: owner_uid(p).and_then(|uid| self.user_names.get(&uid).cloned()),
            cpu_percent: p.cpu_usage(),
            memory_bytes: p.memory(),
            disk_read_bytes: disk.read_bytes,
            disk_write_bytes: disk.written_bytes,
            run_time_secs: p.run_time(),
            status: p.status().to_string(),
            exe_path: p.exe().map(|path| path.to_string_lossy().into_owned()),
        }
    }

    /// Refresh interfaces and return (received, transmitted) bytes since the
    /// previous refresh, summed over all non-loopback interfaces.
    fn refresh_network(&mut self) -> (u64, u64) {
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

    /// Re-read the user table periodically, or early (rate-limited) when a
    /// process has a uid we cannot name (e.g. an account created after start).
    fn maybe_refresh_users(&mut self) {
        let since = self.users_refreshed_at.elapsed();
        let due = since >= USER_REFRESH_EVERY
            || (since >= USER_REFRESH_MIN_GAP
                && self
                    .system
                    .processes()
                    .values()
                    .filter_map(|p| p.user_id())
                    .any(|uid| !self.user_names.contains_key(uid)));
        if due {
            self.refresh_users_and_host();
        }
    }

    fn refresh_users_and_host(&mut self) {
        self.users_refreshed_at = Instant::now();
        if let Some(users) = self.users.as_mut() {
            users.refresh();
            self.user_names = users
                .iter()
                .map(|u| (u.id().clone(), u.name().to_owned()))
                .collect();
            // Directory Services stores `nobody` as uid "-2", which sysinfo cannot
            // parse into an unsigned uid, so it is missing from the list.
            #[cfg(target_os = "macos")]
            if let Ok(nobody) = Uid::try_from(u32::MAX as usize - 1) {
                self.user_names
                    .entry(nobody)
                    .or_insert_with(|| "nobody".into());
            }
        }
        if let Ok(host) = System::host_name() {
            self.host_name = host;
        }
    }
}

/// The uid owning `p`.
///
/// sysinfo reads it with `PROC_PIDTBSDINFO`, which macOS refuses for processes
/// owned by other users (root daemons etc.), so fall back to the "short BSD
/// info" flavour, which is permitted for every process.
fn owner_uid(p: &Process) -> Option<Uid> {
    p.user_id()
        .cloned()
        .or_else(|| fallback_uid(p.pid().as_u32()))
}

#[cfg(target_os = "macos")]
fn fallback_uid(pid: u32) -> Option<Uid> {
    let pid = libc::c_int::try_from(pid).ok()?;
    // SAFETY: proc_bsdshortinfo is plain old data, so all-zero is a valid value.
    let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
    // SAFETY: the buffer is valid for writes of `size` bytes and lives for the call.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDT_SHORTBSDINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    Uid::try_from(info.pbsi_ruid as usize).ok()
}

#[cfg(not(target_os = "macos"))]
fn fallback_uid(_pid: u32) -> Option<Uid> {
    None
}

/// The per-process fields we display, and nothing more (no cmd line, environ, cwd, ...).
fn process_refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::nothing()
        .with_cpu()
        .with_memory()
        .with_disk_usage()
        // Paths and owners do not change over a process's life: fetch once.
        .with_exe(UpdateKind::OnlyIfNotSet)
        .with_user(UpdateKind::OnlyIfNotSet)
        // Per-thread entries (Linux only) would otherwise show up as processes.
        .without_tasks()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_fills_system_and_own_process_fields() {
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
        assert!(me.memory_bytes > 0);
        assert!(me.user.is_some(), "own user should resolve");
        assert!(me.exe_path.is_some());
        assert!(me.parent_pid.is_some());
        assert!(!me.status.is_empty());

        // launchd (pid 1) is owned by root, i.e. by another user than the test.
        let launchd = snap.processes.iter().find(|p| p.pid == 1);
        if cfg!(target_os = "macos") {
            assert_eq!(launchd.and_then(|p| p.user.as_deref()), Some("root"));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fallback_uid_resolves_root_processes() {
        assert_eq!(fallback_uid(1), Uid::try_from(0usize).ok());
        assert_eq!(fallback_uid(i32::MAX as u32), None);
    }
}
