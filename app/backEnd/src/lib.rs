//! System sampler: runs on a background thread, sends [`Update`]s, accepts [`Command`]s.
//!
//! ```no_run
//! let (commands, updates) = backend::spawn(1000, || { /* request a repaint */ });
//! for update in updates.try_iter() {
//!     // apply Update::Snapshot / Update::CommandResult
//! }
//! commands.send(shared::Command::SetInterval { millis: 2000 }).ok();
//! ```

mod kill;
mod sampler;

use sampler::Sampler;
use shared::{Command, CommandResult, Update};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// Allowed sampling interval range, in milliseconds.
const MIN_INTERVAL_MS: u64 = 250;
const MAX_INTERVAL_MS: u64 = 10_000;
/// After a successful kill, sample again this soon so the process disappears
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

/// State owned by the sampler thread.
struct Worker<F> {
    /// `None` if sysinfo could not initialise; commands still work, but no snapshots are sent.
    sampler: Option<Sampler>,
    interval: Duration,
    last_tick: Instant,
    next_tick: Instant,
    updates: Sender<Update>,
    on_update: F,
}

/// The update receiver was dropped: the GUI is gone, so the thread should stop.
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

    /// Main loop: sample on schedule, and in between block on the command
    /// channel so commands are handled as soon as they arrive.
    fn run(mut self, commands: &Receiver<Command>) {
        loop {
            let now = Instant::now();
            if now >= self.next_tick {
                if self.tick(now).is_err() {
                    return;
                }
                continue;
            }
            let result = match commands.recv_timeout(self.next_tick - now) {
                Ok(command) => self.handle(command),
                Err(RecvTimeoutError::Timeout) => Ok(()),
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if result.is_err() {
                return;
            }
        }
    }

    fn tick(&mut self, now: Instant) -> Result<(), Disconnected> {
        self.last_tick = now;
        // Keep a steady cadence, but don't try to "catch up" if sampling overran.
        self.next_tick = (self.next_tick + self.interval).max(now + self.interval);
        match self.sampler.as_mut() {
            Some(sampler) => {
                let snapshot = sampler.sample();
                self.send(Update::Snapshot(snapshot))
            }
            None => Ok(()),
        }
    }

    fn handle(&mut self, command: Command) -> Result<(), Disconnected> {
        match command {
            Command::Kill { pid, mode } => {
                let result = kill::kill(pid, mode);
                if matches!(result, CommandResult::Killed { .. }) {
                    self.next_tick = self.next_tick.min(Instant::now() + RESAMPLE_AFTER_KILL);
                }
                self.send(Update::CommandResult(result))
            }
            Command::SetInterval { millis } => {
                self.interval = clamp_interval(millis);
                // Re-anchor on the last sample so a shorter interval takes effect now
                // (if that moment has already passed, the loop samples immediately).
                self.next_tick = self.last_tick + self.interval;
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

#[cfg(test)]
mod tests {
    use super::*;
    use shared::{KillMode, Snapshot};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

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
        commands
            .send(Command::Kill {
                pid: 1,
                mode: KillMode::Graceful,
            })
            .unwrap();
        match next_result(&updates) {
            CommandResult::Failed { pid: 1, error } => assert!(error.contains("pid 1")),
            other => panic!("unexpected {other:?}"),
        }
        assert!(sent.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn killing_a_child_process_succeeds() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let (commands, updates) = spawn(1_000, || {});
        commands
            .send(Command::Kill {
                pid,
                mode: KillMode::Force,
            })
            .unwrap();
        assert_eq!(next_result(&updates), CommandResult::Killed { pid });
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
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("thread did not exit"),
            }
        }
    }
}
