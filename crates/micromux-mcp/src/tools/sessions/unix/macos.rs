//! Watching a session process exit by polling its PID.

use std::time::Duration;

/// Waits for one observed process to exit by polling its PID, which retains the usual PID-reuse
/// race.
pub(crate) struct ProcessExitWatch {
    pid: u32,
}

impl ProcessExitWatch {
    pub(crate) fn new(pid: u32) -> Self {
        Self { pid }
    }

    pub(crate) async fn wait(self, timeout: Duration) -> bool {
        super::wait_until_stopped(self.pid, timeout).await
    }
}
