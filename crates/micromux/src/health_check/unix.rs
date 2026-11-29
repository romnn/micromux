//! Owning a probe's process tree on Unix through the process group the probe leads.

use std::io;
use std::process::ExitStatus;

/// Makes the command's child lead a process group of its own, which holds what it starts.
pub(crate) fn lead_own_group(command: &mut tokio::process::Command) {
    command.process_group(0);
}

/// Unix needs no job object: a probe's processes are reached through its process group.
pub(super) struct ProcessJob;

impl ProcessJob {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "attaching the Windows job is fallible; one constructor keeps the caller portable"
    )]
    pub(super) fn attach(_process: &tokio::process::Child) -> io::Result<Self> {
        Ok(Self)
    }
}

/// Kills the process group the probe leads, unless the probe was already reaped.
pub(super) fn kill_group(process: &tokio::process::Child) {
    if let Some(pid) = process.id().and_then(|pid| i32::try_from(pid).ok()) {
        // The owned child has not been waited yet, so its PID and process-group id cannot be
        // recycled before this signal.
        kill_process_group(pid);
    }
}

fn child_exit_is_pending(pid: i32) -> io::Result<bool> {
    let pid = rustix::process::Pid::from_raw(pid)
        .ok_or_else(|| io::Error::other("healthcheck pid must be positive"))?;
    loop {
        match rustix::process::waitid(
            rustix::process::WaitId::Pid(pid),
            rustix::process::WaitIdOptions::EXITED
                | rustix::process::WaitIdOptions::NOWAIT
                | rustix::process::WaitIdOptions::NOHANG,
        ) {
            Ok(status) => return Ok(status.is_some()),
            Err(rustix::io::Errno::INTR) => {}
            Err(err) => return Err(err.into()),
        }
    }
}

async fn wait_for_exit_without_reaping(pid: i32) -> io::Result<()> {
    let mut child_signal =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()).ok();
    loop {
        if child_exit_is_pending(pid)? {
            return Ok(());
        }
        if let Some(signal) = child_signal.as_mut() {
            if signal.recv().await.is_none() {
                child_signal = None;
            }
        } else {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

/// Waits for a child that leads its own process group, then kills what is left of the group
/// before reaping the leader, while its pid still names the group.
pub(crate) async fn wait_for_probe_status(
    process: &mut tokio::process::Child,
) -> Result<ExitStatus, io::Error> {
    let Some(pid) = process.id().and_then(|pid| i32::try_from(pid).ok()) else {
        return process.wait().await;
    };
    wait_for_exit_without_reaping(pid).await?;
    kill_process_group(pid);
    process.wait().await
}

fn kill_process_group(pid: i32) {
    let pid = nix::unistd::Pid::from_raw(pid);
    let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGKILL);
    let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
}
