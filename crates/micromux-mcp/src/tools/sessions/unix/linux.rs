//! Watching a session process exit through a pidfd.

use std::time::Duration;

/// Waits for one observed process identity through a pidfd, so a recycled PID cannot pass for it.
///
/// Where no pidfd opens, it polls by PID instead.
pub(crate) struct ProcessExitWatch {
    pid: u32,
    pidfd: Option<tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>>,
    already_exited: bool,
}

impl ProcessExitWatch {
    pub(crate) fn new(pid: u32) -> Self {
        let opened = i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .map(|pid| rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()));
        let already_exited =
            matches!(&opened, Some(Err(error)) if *error == rustix::io::Errno::SRCH);
        let pidfd = opened.and_then(Result::ok).and_then(|fd| {
            #[expect(
                unsafe_code,
                reason = "an `OwnedFd` stays open and returns the same descriptor from \
                          `as_raw_fd` until the `AsyncFd` that owns it is dropped"
            )]
            let registered = unsafe { tokio::io::unix::AsyncFd::register(fd) };
            registered.ok()
        });
        Self {
            pid,
            pidfd,
            already_exited,
        }
    }

    pub(crate) async fn wait(self, timeout: Duration) -> bool {
        if self.already_exited {
            return true;
        }
        if let Some(pidfd) = self.pidfd {
            return tokio::time::timeout(timeout, pidfd.readable())
                .await
                .is_ok_and(|ready| ready.is_ok());
        }
        super::wait_until_stopped(self.pid, timeout).await
    }
}
