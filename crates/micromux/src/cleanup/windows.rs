//! The Windows side of running a cleanup: the kill-on-close job that holds a direct cleanup.

use std::time::{Duration, Instant};

use crate::spec::StopSignal;

/// Does nothing: Windows starts no cleanup-only shim, since only Unix has a shim.
pub(super) fn kill_group(_child: &tokio::process::Child) {}

/// Does nothing: a direct cleanup's processes are held by its job instead.
pub(super) fn lead_own_group(_command: &mut std::process::Command) {}

pub(super) use win32job::Job as ProcessJob;

/// Puts a direct cleanup's process tree in a kill-on-close job, which closing terminates.
pub(super) fn attach_job(child: &std::process::Child) -> Result<ProcessJob, String> {
    use std::os::windows::io::AsRawHandle as _;

    crate::windows_job::attach_kill_on_close(child.as_raw_handle() as isize)
        .map_err(|err| err.to_string())
}

/// Waits for a directly run cleanup, terminating its job once it runs past `timeout`.
///
/// Closing the job also kills whatever the cleanup leaves behind once it exits.
pub(super) fn wait_direct(
    child: &mut std::process::Child,
    timeout: Duration,
    _stop_signal: StopSignal,
    job: ProcessJob,
) -> super::DirectExit {
    let deadline = Instant::now().checked_add(timeout);
    let exited = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(Ok(status)),
            Ok(None) => {}
            Err(err) => break Some(Err(err)),
        }
        let now = Instant::now();
        let wait = match deadline {
            Some(deadline) if now >= deadline => break None,
            Some(deadline) => super::EXIT_POLL_INTERVAL.min(deadline - now),
            None => super::EXIT_POLL_INTERVAL,
        };
        std::thread::sleep(wait);
    };
    drop(job);
    let Some(status) = exited else {
        if let Err(err) = child.kill() {
            tracing::debug!(?err, "cannot kill the cleanup past its timeout");
        }
        return super::DirectExit {
            status: child.wait(),
            timed_out: true,
        };
    };
    super::DirectExit {
        status,
        timed_out: false,
    }
}

/// Returns `None`: Windows processes do not die of signals.
pub(super) fn signal_name(_status: std::process::ExitStatus) -> Option<String> {
    None
}
