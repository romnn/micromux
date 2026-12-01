//! The Windows side of running a cleanup, which starts no cleanup-only shim.

use std::fs::File;
use std::io;
use std::process::ExitStatus;

/// The stand-in for a cleanup-only shim, which only Unix starts, since only Unix has a shim.
pub(super) enum ShimProcess {}

impl ShimProcess {
    /// Fails, since only Unix has a shim.
    pub(super) fn spawn(
        _wrapped: &crate::containment::Wrapped,
        _cleanup: &super::Cleanup,
        _fence: Option<File>,
    ) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn go(&mut self) {
        match *self {}
    }

    pub(super) fn wait(&mut self) -> std::future::Ready<io::Result<ExitStatus>> {
        match *self {}
    }

    pub(super) fn kill(&self) {
        match *self {}
    }
}

/// Returns `None`: Windows processes do not die of signals.
pub(super) fn signal_name(_status: std::process::ExitStatus) -> Option<String> {
    None
}
