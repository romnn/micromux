//! The Windows side of running a cleanup: the kill-on-close job that holds a direct cleanup.

use std::time::Duration;

use crate::spec::StopSignal;

/// Does nothing: Windows starts no cleanup-only shim, since only Unix has a shim.
pub(super) fn kill_group(_child: &tokio::process::Child) {}

pub(super) use win32job::Job as ProcessJob;

/// Puts a direct cleanup's process tree in a kill-on-close job, which closing terminates.
pub(super) fn attach_job(child: &tokio::process::Child) -> Result<ProcessJob, String> {
    let handle = child
        .raw_handle()
        .ok_or_else(|| "the cleanup exposed no process handle".to_string())?;
    crate::windows_job::attach_kill_on_close(handle as isize).map_err(|err| err.to_string())
}

/// Waits for a directly run cleanup, terminating its job once it runs past `timeout`, and
/// returns its status and whether it timed out.
///
/// Closing the job also kills whatever the cleanup leaves behind once it exits.
pub(super) async fn wait_direct(
    child: &mut tokio::process::Child,
    timeout: Duration,
    _stop_signal: StopSignal,
    job: ProcessJob,
) -> (std::io::Result<std::process::ExitStatus>, bool) {
    if let Ok(status) = tokio::time::timeout(timeout, child.wait()).await {
        drop(job);
        return (status, false);
    }
    drop(job);
    let _ = child.start_kill();
    (child.wait().await, true)
}

/// Returns `None`: Windows processes do not die of signals.
pub(super) fn signal_name(_status: std::process::ExitStatus) -> Option<String> {
    None
}
