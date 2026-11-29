//! The Unix side of running a cleanup: the process group a direct cleanup leads, and the lock a
//! cleanup's shim holds while it cleans up.

use std::fs::File;
use std::io::Write as _;
use std::path::Path;
use std::time::Duration;

use super::{CLEANUP_LOCK_SLACK, CLEANUP_STOP_GRACE};
use crate::spec::StopSignal;

/// Takes the cleanup lock at `path` if nobody holds it, for at most `hold` plus
/// [`CLEANUP_LOCK_SLACK`].
///
/// Returns `None` when it is held, or cannot be opened.
pub(crate) fn try_lock(path: &Path, hold: Duration) -> Option<File> {
    let file = super::open_lock(path).ok()?;
    file.try_lock().ok()?;
    record_deadline(&file, hold);
    Some(file)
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

/// Records in the held lock `file` that its holder holds it for at most `hold` plus
/// [`CLEANUP_LOCK_SLACK`] from now, as Unix milliseconds, so a starting session knows how long to
/// wait for it.
///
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
        eprintln!("micromux shim: cannot record the cleanup lock's deadline: {err}");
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

/// Unix needs no job object: a direct cleanup's processes are reached through its process group.
pub(super) struct ProcessJob;

impl ProcessJob {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "attaching the Windows job is fallible; one constructor keeps the caller portable"
    )]
    pub(super) fn attach(_child: &tokio::process::Child) -> Result<Self, String> {
        Ok(Self)
    }
}

/// Waits for a directly run cleanup, stopping it once it runs past `timeout`, and returns its
/// status and whether it timed out.
///
/// Whatever the cleanup leaves in its process group is killed once it exits.
pub(super) async fn wait_direct(
    child: &mut tokio::process::Child,
    timeout: Duration,
    stop_signal: StopSignal,
    _job: ProcessJob,
) -> (std::io::Result<std::process::ExitStatus>, bool) {
    use crate::health_check::wait_for_probe_status;
    use nix::sys::signal::Signal;

    let signal_group = |child: &tokio::process::Child, signal: Signal| {
        // The leader is not reaped yet, so its pid still names its group.
        if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid), signal);
        }
    };
    if let Ok(status) = tokio::time::timeout(timeout, wait_for_probe_status(child)).await {
        return (status, false);
    }
    signal_group(child, stop_signal.to_nix());
    if let Ok(status) = tokio::time::timeout(CLEANUP_STOP_GRACE, wait_for_probe_status(child)).await
    {
        return (status, true);
    }
    signal_group(child, Signal::SIGKILL);
    (wait_for_probe_status(child).await, true)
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
