//! The Unix side of running a cleanup: the process group a direct cleanup leads, and the lock a
//! cleanup's shim holds while it cleans up.

use std::fs::File;
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use super::{CLEANUP_LOCK_SLACK, CLEANUP_STOP_GRACE};
use crate::spec::StopSignal;

/// Takes the cleanup lock at `path` if nobody holds it, for about `hold` plus
/// [`CLEANUP_LOCK_SLACK`], see [`record_deadline`].
///
/// Returns `None` when another holder has it.
///
/// # Errors
///
/// Returns an error when the lock file cannot be opened or locked.
pub(crate) fn try_lock(path: &Path, hold: Duration) -> std::io::Result<Option<File>> {
    let file = super::open_lock(path)?;
    match file.try_lock() {
        Ok(()) => {
            record_deadline(&file, hold);
            Ok(Some(file))
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

/// Takes the cleanup lock at `path`, waiting for its holder to release it, for at most `hold`
/// plus [`CLEANUP_LOCK_SLACK`].
///
/// # Errors
///
/// Returns an error when the lock file cannot be opened or locked.
pub(crate) fn lock(path: &Path, hold: Duration) -> std::io::Result<File> {
    let file = super::open_lock(path)?;
    file.lock()?;
    record_deadline(&file, hold);
    Ok(file)
}

/// Records in the held lock `file` that its holder expects to hold it for `hold` plus
/// [`CLEANUP_LOCK_SLACK`] from now, as Unix milliseconds, which a starting session waits for it at
/// most.
///
/// The deadline is the session's wait budget, an estimate rather than a bound: a shim that owns a
/// cleanup holds the lock while it waits for its supervisor's go, which has no deadline.
/// A deadline that cannot be recorded leaves the session to its own estimate.
pub(crate) fn record_deadline(file: &File, hold: Duration) {
    use std::io::Seek as _;

    let deadline = std::time::SystemTime::now() + hold + CLEANUP_LOCK_SLACK;
    let millis = deadline
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut file = file;
    if let Err(err) = file
        .set_len(0)
        .and_then(|()| file.rewind())
        .and_then(|()| write!(file, "{millis}"))
    {
        // The shim's terminal hangs up with a supervisor that died, where `eprintln!` would panic
        // and end the shim before its cleanup.
        let _ = writeln!(
            std::io::stderr(),
            "micromux shim: cannot record the cleanup lock's deadline: {err}"
        );
    }
}

/// Kills the process group a cleanup-only shim leads, which holds its cleanup.
pub(super) fn kill_group(child: &tokio::process::Child) {
    if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
}

/// Makes a direct cleanup lead a process group of its own, which holds what it starts, outside the
/// terminal's foreground group.
pub(super) fn lead_own_group(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;

    command.process_group(0);
}

/// Unix needs no job object: a direct cleanup's processes are reached through its process group.
pub(super) struct ProcessJob;

#[expect(
    clippy::unnecessary_wraps,
    reason = "attaching the Windows job is fallible; one constructor keeps the caller portable"
)]
pub(super) fn attach_job(_child: &std::process::Child) -> Result<ProcessJob, String> {
    Ok(ProcessJob)
}

/// Waits for a directly run cleanup, stopping its process group once it runs past `timeout`.
///
/// Whatever the cleanup leaves in its process group is killed once it exited, before it is
/// reaped, while its pid still names the group.
pub(super) fn wait_direct(
    child: &mut std::process::Child,
    timeout: Duration,
    stop_signal: StopSignal,
    _job: ProcessJob,
) -> super::DirectExit {
    use nix::sys::signal::Signal;

    let pid = child.id();
    let signal_group = |signal: Signal| {
        let Ok(group) = i32::try_from(pid) else {
            return;
        };
        if let Err(err) = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group), signal) {
            tracing::debug!(
                ?err,
                ?signal,
                group,
                "cannot signal the cleanup's process group"
            );
        }
    };
    // Whether the cleanup exited by `deadline`, or ever without one; only a status that another
    // waiter took fails it, and any other failed check is made again.
    let exited_by = |deadline: Option<Instant>| -> std::io::Result<bool> {
        let mut check_failed = false;
        loop {
            match crate::child_process::has_exited(pid) {
                Ok(true) => return Ok(true),
                Ok(false) => check_failed = false,
                Err(err) if err.raw_os_error() == Some(nix::libc::ECHILD) => return Err(err),
                Err(err) => {
                    if !std::mem::replace(&mut check_failed, true) {
                        tracing::warn!(?err, pid, "cannot check whether the cleanup exited");
                    }
                }
            }
            let now = Instant::now();
            let wait = match deadline {
                Some(deadline) if now >= deadline => return Ok(false),
                Some(deadline) => super::EXIT_POLL_INTERVAL.min(deadline - now),
                None => super::EXIT_POLL_INTERVAL,
            };
            std::thread::sleep(wait);
        }
    };
    let timed_out = exited_by(Instant::now().checked_add(timeout)).and_then(|exited| {
        if exited {
            return Ok(false);
        }
        signal_group(stop_signal.to_nix());
        if !exited_by(Instant::now().checked_add(CLEANUP_STOP_GRACE))? {
            signal_group(Signal::SIGKILL);
            exited_by(None)?;
        }
        Ok(true)
    });
    match timed_out {
        Ok(timed_out) => {
            signal_group(Signal::SIGKILL);
            super::DirectExit {
                status: child.wait(),
                timed_out,
            }
        }
        // Another waiter took the cleanup's status, so its pid may name another process by now,
        // and its group is never signalled again.
        Err(err) => super::DirectExit {
            status: Err(err),
            timed_out: false,
        },
    }
}

/// The name of the signal that killed a cleanup, if one did.
pub(super) fn signal_name(status: std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt as _;

    let signal = status.signal()?;
    Some(nix::sys::signal::Signal::try_from(signal).map_or_else(
        |_| format!("signal {signal}"),
        |signal| signal.as_str().to_string(),
    ))
}
