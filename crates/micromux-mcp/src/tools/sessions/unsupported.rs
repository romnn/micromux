//! Session processes on platforms where micromux can neither start nor watch them.

use std::future::Ready;
use std::path::Path;
use std::time::Duration;

use super::SpawnedServe;

/// Reports a stopped session as exited at once, since nothing here can watch its process.
pub(crate) struct ProcessExitWatch;

impl ProcessExitWatch {
    pub(crate) fn new(_pid: u32) -> Self {
        Self
    }

    #[expect(
        clippy::unused_self,
        reason = "the Unix watch waits on what it observed; one call shape keeps the caller portable"
    )]
    pub(crate) fn wait(self, _timeout: Duration) -> Ready<bool> {
        std::future::ready(true)
    }
}

/// Assumes a process may still run, since nothing here can check.
pub(crate) fn process_alive(_pid: u32) -> bool {
    true
}

pub(crate) fn spawn_detached_serve(_config_path: &Path) -> std::io::Result<SpawnedServe> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "start_session is only supported on unix",
    ))
}
