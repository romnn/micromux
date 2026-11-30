//! Owning a probe's process tree on Windows through a kill-on-close job.

use std::io;
use std::process::ExitStatus;

/// Does nothing: Windows has no process groups, and a probe's job holds what it starts instead.
pub(crate) fn lead_own_group(_command: &mut tokio::process::Command) {}

pub(super) use win32job::Job as ProcessJob;

/// Puts a probe's process tree in a kill-on-close job, which closing terminates.
pub(super) fn attach_job(process: &tokio::process::Child) -> io::Result<ProcessJob> {
    let handle = process
        .raw_handle()
        .ok_or_else(|| io::Error::other("healthcheck child exposed no process handle"))?;
    crate::windows_job::attach_kill_on_close(handle as isize).map_err(io::Error::other)
}

/// Does nothing: closing the probe's job kills its process tree instead.
pub(super) fn kill_group(_process: &tokio::process::Child) {}

/// Waits for the probe, whose job kills what it leaves behind once the attempt drops the job.
pub(crate) async fn wait_for_probe_status(
    process: &mut tokio::process::Child,
) -> Result<ExitStatus, io::Error> {
    process.wait().await
}
