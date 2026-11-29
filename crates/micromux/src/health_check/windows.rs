//! Owning a probe's process tree on Windows through a kill-on-close job.

use std::io;
use std::process::ExitStatus;

/// Does nothing: Windows has no process groups, and a probe's job holds what it starts instead.
pub(crate) fn lead_own_group(_command: &mut tokio::process::Command) {}

/// The kill-on-close job that holds a probe's process tree, which closing it terminates.
pub(super) struct ProcessJob {
    #[expect(
        dead_code,
        reason = "held only so the job, and with it the probe's process tree, lives until the \
                  attempt drops it"
    )]
    job: win32job::Job,
}

impl ProcessJob {
    pub(super) fn attach(process: &tokio::process::Child) -> io::Result<Self> {
        let handle = process
            .raw_handle()
            .ok_or_else(|| io::Error::other("healthcheck child exposed no process handle"))?;
        let job =
            crate::windows_job::attach_kill_on_close(handle as isize).map_err(io::Error::other)?;
        Ok(Self { job })
    }
}

/// Does nothing: closing the probe's job kills its process tree instead.
pub(super) fn kill_group(_process: &tokio::process::Child) {}

/// Waits for the probe, whose job kills what it leaves behind once the attempt drops the job.
pub(crate) async fn wait_for_probe_status(
    process: &mut tokio::process::Child,
) -> Result<ExitStatus, io::Error> {
    process.wait().await
}
