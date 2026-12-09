//! Sending termination signals to processes, with human-readable errors.

use crate::darwin;
use shared::{CommandResult, KillMode, ProcessKey};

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
pub(crate) fn kill(target: ProcessKey, mode: KillMode) -> CommandResult {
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
    match darwin::process(target.pid) {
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    /// The key the sampler would report for a live pid.
    pub(crate) fn key_of(pid: u32) -> ProcessKey {
        let start_time = darwin::process(pid).expect("process exists").start_time;
        ProcessKey { pid, start_time }
    }

    fn error_of(result: CommandResult) -> String {
        match result {
            CommandResult::Failed { error, .. } => error,
            other => panic!("expected failure, got {other:?}"),
        }
    }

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
}
