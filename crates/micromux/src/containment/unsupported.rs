//! The stand-ins for the shim and its lifecycle channel on platforms without a shim, where no
//! launch is contained.

use std::ffi::OsString;
use std::io;
use std::path::Path;

/// Reports that this platform has no shim, and returns the usage error status.
///
/// # Safety
///
/// None here; it is `unsafe` only to match the Unix shim, whose caller vouches for its fd table.
#[expect(
    unsafe_code,
    reason = "the same signature as the Unix shim, so its one caller compiles on every platform"
)]
pub(super) unsafe fn run_shim(_args: impl Iterator<Item = OsString>) -> i32 {
    eprintln!("micromux shim: not supported on this platform");
    2
}

/// A contained launch's channel before the shim's spawn, which no launch here has.
#[derive(Debug)]
pub(crate) enum PendingStart {}

impl PendingStart {
    /// Fails, since only Unix runs services under a shim.
    pub(crate) fn new(_executable: &'static Path) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(crate) fn offer_cleanup(&self, _run_generation: u64) -> io::Result<()> {
        match *self {}
    }

    pub(crate) fn executable(&self) -> &'static Path {
        match *self {}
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

    pub(crate) fn wait(self) -> std::future::Ready<io::Result<Lifecycle>> {
        match self {}
    }
}

/// The supervisor's end of a contained launch's channel, which no launch here has.
#[derive(Debug)]
pub(crate) enum Lifecycle {}

impl Lifecycle {
    pub(crate) fn end_requests(&self) {
        match *self {}
    }
}
