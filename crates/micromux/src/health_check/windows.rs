//! Probes on Windows, which runs no shim: the pipes that carry a probe's output.

use std::io;
use std::path::Path;
use std::process::ExitStatus;

/// The runtime's end of a pipe that carries a probe's output.
pub(super) type OutputReader = tokio::process::ChildStdout;

/// Opens a pipe for a probe's output, whose read end the runtime reads on its blocking threads.
pub(super) fn output_pipe() -> io::Result<(OutputReader, io::PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    let reader = std::process::ChildStdout::from(std::os::windows::io::OwnedHandle::from(reader));
    Ok((OutputReader::from_std(reader)?, writer))
}

/// The stand-in for a probe under a containment shim, which only Unix runs.
pub(super) enum ContainedProbe {}

impl ContainedProbe {
    /// Fails, since only Unix runs probes under a shim.
    pub(super) fn spawn(
        _shim: &'static Path,
        _program: &str,
        _args: &[String],
        _setup: super::Setup<'_>,
    ) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn started(&mut self) -> std::future::Ready<io::Result<()>> {
        match *self {}
    }

    pub(super) fn exited(&mut self) -> std::future::Ready<io::Result<ExitStatus>> {
        match *self {}
    }

    pub(super) fn stop(self) -> std::future::Ready<()> {
        match self {}
    }
}
