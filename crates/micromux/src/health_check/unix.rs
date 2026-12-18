//! Probes on Unix: the pipes that carry a probe's output, and a probe under a containment shim,
//! which stops what the probe started itself.

use std::io;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::ExitStatus;

use crate::child_process::{ChildExits, ShimChild};
use crate::containment::{Lifecycle, PendingStart, StopPolicy};

/// How a probe's shim stops the probe's processes: at once, since nothing waits for a probe to
/// wind down, and a cancelled probe must end before its service's cleanup.
const STOP: StopPolicy = StopPolicy {
    signal: crate::spec::StopSignal::Term,
    grace: std::time::Duration::ZERO,
};

/// The runtime's end of a pipe that carries a probe's output.
pub(super) type OutputReader = tokio::net::unix::pipe::Receiver;

/// Opens a pipe for a probe's output, whose read end it registers with the runtime, before the
/// spawn.
pub(super) fn output_pipe() -> io::Result<(OutputReader, io::PipeWriter)> {
    let (reader, writer) = io::pipe()?;
    Ok((OutputReader::from_owned_fd(reader.into())?, writer))
}

/// A probe under a containment shim, which stops what the probe started on its channel's end of
/// file, as it does once the supervisor is gone.
pub(super) struct ContainedProbe {
    /// The shim, which the reaper takes over should the probe's task be lost before the reap.
    shim: ShimChild,
    /// The supervisor's end of the shim's channel, which the probe keeps from its launch on, and
    /// whose closing is the probe's stop.
    lifecycle: Lifecycle,
}

impl ContainedProbe {
    /// Starts the shim at `shim`, which starts `program` with `args` as `setup` says.
    ///
    /// The channel and the wait for the shim's exit are registered before the spawn.
    pub(super) fn spawn(
        shim: &'static Path,
        program: &str,
        args: &[String],
        setup: super::Setup<'_>,
    ) -> io::Result<Self> {
        let (lifecycle, start) = PendingStart::new(shim)?;
        let exits = ChildExits::new()?;
        let wrapped = crate::containment::wrap(Path::new(program), args, STOP, None, None, &start);
        let mut command = wrapped.command();
        setup.apply(&mut command);
        command.envs(wrapped.env);
        // The shim leads a process group of its own, outside the terminal's foreground group.
        command.process_group(0);
        let child = start.spawn(&mut command)?;
        Ok(Self {
            shim: exits.own(child, None),
            lifecycle,
        })
    }

    /// Waits for the shim's report that it started the probe's command.
    ///
    /// It is cancel safe.
    pub(super) async fn started(&mut self) -> io::Result<()> {
        self.lifecycle.report().await?;
        Ok(())
    }

    /// Waits until the shim exited, once it killed what the probe left in its process group, and
    /// reaps it.
    ///
    /// It is cancel safe.
    pub(super) async fn exited(&mut self) -> io::Result<ExitStatus> {
        self.shim.wait().await
    }

    /// Closes the shim's channel, the shim's cue to stop the probe's processes, and waits until
    /// the shim exited and is reaped.
    pub(super) async fn stop(self) {
        let Self {
            mut shim,
            lifecycle,
        } = self;
        // Closing the channel is the shim's cue to stop the probe.
        // ast-grep-ignore: no-explicit-drop
        drop(lifecycle);
        if let Err(err) = shim.wait().await {
            tracing::debug!(?err, "cannot wait for the probe's containment shim");
        }
    }
}
