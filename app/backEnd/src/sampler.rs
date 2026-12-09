//! Turns system state into [`Snapshot`]s.
//!
//! A [`Sampler`] is created once and refreshed in place every tick: CPU%,
//! disk and network numbers are deltas against the previous sample, so
//! re-creating it would lose that history (and be slower).
//!
//! sysinfo provides the machine-wide numbers (CPU, memory, network, users);
//! the process list comes from [`ProcessTable`], which uses the macOS APIs
//! directly because sysinfo returns zeros/garbage for processes owned by other
//! users and keeps stale CPU% for idle processes.

use crate::darwin;
use crate::processes::ProcessTable;
use shared::{Snapshot, SystemStats};
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sysinfo::{MemoryRefreshKind, Networks, System, Users};

/// How often the uid -> user name table (and host name) is re-read.
const USER_REFRESH_EVERY: Duration = Duration::from_secs(60);
/// Minimum gap between early user-table refreshes triggered by an unknown uid.
const USER_REFRESH_MIN_GAP: Duration = Duration::from_secs(10);

/// Holds the long-lived handles and the previous-sample state needed to
/// produce one [`Snapshot`] per call to [`Sampler::sample`].
pub(crate) struct Sampler {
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
    pub(crate) fn new() -> Result<Self, sysinfo::Error> {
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
    pub(crate) fn sample(&mut self) -> Snapshot {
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
        for dev in darwin::block_devices_io() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use shared::ProcessStatus;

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
}
