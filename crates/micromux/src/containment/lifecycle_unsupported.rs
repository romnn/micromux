//! The lifecycle channel's stand-in on platforms without a shim, where no launch is contained.

use std::ffi::OsString;
use std::io;

/// A contained launch's channel before the shim reported, which no launch here has.
#[derive(Debug)]
pub(crate) enum PendingStart {}

impl PendingStart {
    /// Fails, since only Unix runs services under a shim.
    pub(crate) fn new() -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn shim_args(&self) -> [OsString; 2] {
        match *self {}
    }

    pub(crate) fn spawn(
        &self,
        _command: &mut tokio::process::Command,
    ) -> io::Result<tokio::process::Child> {
        match *self {}
    }

    pub(crate) fn wait(self) -> io::Result<StopHandle> {
        match self {}
    }

    pub(crate) fn wait_async(self) -> std::future::Ready<io::Result<StopHandle>> {
        match self {}
    }
}

/// A started launch's stop handle, which no launch here has.
#[derive(Debug)]
pub(crate) enum StopHandle {}

impl StopHandle {
    pub(crate) fn request_stop(&self) {
        match *self {}
    }
}
