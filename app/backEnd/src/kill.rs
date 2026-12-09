//! Sending termination signals to processes, with human-readable errors.

use shared::{CommandResult, KillMode};

/// Send the signal for `mode` (SIGTERM for [`KillMode::Graceful`], SIGKILL for
/// [`KillMode::Force`]) to `pid`.
///
/// Refuses pid 0 (kernel), pid 1 (launchd/init) and the app's own pid, since
/// killing any of those is never what the user wants from a task manager.
pub(crate) fn kill(pid: u32, mode: KillMode) -> CommandResult {
    match check_target(pid).and_then(|()| send_signal(pid, mode)) {
        Ok(()) => CommandResult::Killed { pid },
        Err(error) => CommandResult::Failed { pid, error },
    }
}

/// Reject pids that must never be signalled.
fn check_target(pid: u32) -> Result<(), String> {
    match pid {
        0 => Err("Refusing to kill pid 0 (the kernel)".into()),
        1 => Err("Refusing to kill pid 1 (launchd) — the system would stop working".into()),
        p if p == std::process::id() => {
            Err("Refusing to kill Task Manager itself — close the window instead".into())
        }
        // pid_t is signed; larger values would wrap to negative pids, which
        // kill(2) interprets as "signal a whole process group".
        p if i32::try_from(p).is_err() => Err(format!("Invalid pid {p}")),
        _ => Ok(()),
    }
}

#[cfg(unix)]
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
        Some(libc::ESRCH) => "No such process — it may have already exited".into(),
        _ => format!("Could not signal process: {err}"),
    })
}

#[cfg(not(unix))]
fn send_signal(_pid: u32, _mode: KillMode) -> Result<(), String> {
    Err("Killing processes is not supported on this platform".into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn error_of(result: CommandResult) -> String {
        match result {
            CommandResult::Failed { error, .. } => error,
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
    fn refuses_protected_pids() {
        assert!(error_of(kill(0, KillMode::Force)).contains("pid 0"));
        assert!(error_of(kill(1, KillMode::Force)).contains("pid 1"));
        assert!(error_of(kill(std::process::id(), KillMode::Force)).contains("itself"));
        assert!(error_of(kill(u32::MAX, KillMode::Force)).contains("Invalid pid"));
    }

    #[test]
    fn missing_process_is_reported() {
        // Far above any real pid limit (macOS: 99_999, Linux default: 4_194_304).
        let error = error_of(kill(i32::MAX as u32, KillMode::Graceful));
        assert!(error.starts_with("No such process"), "{error}");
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
            assert_eq!(
                kill(child.id(), mode),
                CommandResult::Killed { pid: child.id() }
            );
            assert_eq!(child.wait().unwrap().signal(), Some(signal));
        }
    }
}
