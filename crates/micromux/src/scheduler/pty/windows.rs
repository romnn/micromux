//! The Windows side of a PTY service: blocking portable-pty I/O, the spawn through portable-pty,
//! and a stop through the backend.

use std::ffi::{OsStr, OsString};
use std::future::Ready;
use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::{Error, LogReaderHandle, PtyWriter};
use crate::scheduler::{RunId, ServiceID};

/// A cloneable, idempotent cancellation signal for PTY workers.
///
/// It stops queued writes between portable-pty calls, while blocking readers still rely on EOF.
#[derive(Clone)]
pub(super) struct PtyCancellation {
    cancelled: Arc<AtomicBool>,
}

impl PtyCancellation {
    fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// The PTY writer worker's endpoint, which portable-pty gives no readiness handle on Windows.
pub(super) struct WriterEndpoint {
    writer: Box<dyn Write + Send>,
}

impl WriterEndpoint {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "Unix setup is fallible; one constructor keeps the API consistent"
    )]
    pub(super) fn new(
        _master: &(dyn portable_pty::MasterPty + Send),
        writer: Box<dyn Write + Send>,
    ) -> Result<(Self, PtyCancellation), Error> {
        Ok((Self { writer }, PtyCancellation::new()))
    }
}

impl PtyWriter {
    pub(super) fn write_input(&mut self, data: &[u8]) -> io::Result<()> {
        // Portable PTY exposes no readiness handle for interrupting a blocked write on this
        // platform.
        //
        // The dedicated writer thread still keeps the scheduler responsive, but it may retain its
        // endpoint until the platform write returns.
        self.endpoint.writer.write_all(data)?;
        self.endpoint.writer.flush()
    }

    pub(super) fn write_terminal_response(&mut self, data: &[u8]) -> io::Result<()> {
        self.endpoint.writer.write_all(data)?;
        self.endpoint.writer.flush()
    }
}

/// Reads the service's output with blocking portable-pty reads.
pub(super) struct PtyOutputReader(io::BufReader<Box<dyn Read + Send>>);

impl PtyOutputReader {
    pub(super) fn new(
        master: &(dyn portable_pty::MasterPty + Send),
    ) -> Result<(Self, LogReaderHandle), Error> {
        let reader = master
            .try_clone_reader()
            .map_err(|err| Error::operation("failed to clone pty reader", err))?;
        Ok((
            Self(io::BufReader::new(reader)),
            LogReaderHandle {
                cancellation: PtyCancellation::new(),
            },
        ))
    }

    pub(super) fn read(&mut self, buf: &mut [u8]) -> io::Result<Option<NonZeroUsize>> {
        Ok(NonZeroUsize::new(self.0.read(buf)?))
    }
}

/// Opens the endpoint that writes input and terminal responses to the child.
pub(super) fn open_pty_writer(
    master: &(dyn portable_pty::MasterPty + Send),
) -> Result<Box<dyn Write + Send>, Error> {
    master
        .take_writer()
        .map_err(|err| Error::operation("failed to take pty writer", err))
}

/// The slave side of a run's PTY, which portable-pty spawns on.
pub(super) struct PtySlave(Box<dyn portable_pty::SlavePty + Send>);

impl PtySlave {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the Unix slave needs the device path, which can be missing; one constructor \
                  keeps the caller portable"
    )]
    pub(super) fn new(
        device: Box<dyn portable_pty::SlavePty + Send>,
        _master: &(dyn portable_pty::MasterPty + Send),
    ) -> Result<Self, Error> {
        Ok(Self(device))
    }
}

/// Starts `program` on the PTY through portable-pty.
///
/// No launch is contained on Windows, so `pending_start` is always `None`.
pub(super) fn spawn_child<'a>(
    slave: &PtySlave,
    program: &OsStr,
    args: Vec<OsString>,
    working_dir: &Path,
    env: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
    _pending_start: Option<&crate::containment::PendingStart>,
) -> Result<SpawnedChild, Error> {
    let mut cmd = portable_pty::CommandBuilder::new(program);
    cmd.args(args);
    cmd.cwd(working_dir);
    for (name, value) in env {
        cmd.env(name, value);
    }
    let PtySlave(slave) = slave;
    slave
        .spawn_command(cmd)
        .map(SpawnedChild)
        .map_err(|err| Error::operation("failed to spawn in pty", err))
}

/// A run's spawned process, which portable-pty waits for only by blocking a thread.
///
/// It is terminated should the run drop it before it waited for it, so a run that loses its
/// task, such as to a runtime shutdown, leaves no process behind.
pub(super) struct SpawnedChild(Box<dyn portable_pty::Child + Send + Sync>);

impl SpawnedChild {
    pub(super) fn pid(&self) -> Option<u32> {
        self.0.process_id()
    }

    /// The process that the run's stop terminates through the backend.
    pub(super) fn target(&self, _leader: LeaderIdentity) -> ProcessTarget {
        ProcessTarget {
            killer: self.0.clone_killer(),
            pid: self.pid(),
        }
    }

    /// Waits on the blocking pool, whose thread stays occupied until the process exited.
    ///
    /// The wait owns the process, so a wait that never runs drops it, which terminates it.
    pub(super) fn wait(mut self) -> super::ExitWait {
        let waiting = tokio::task::spawn_blocking(move || self.0.wait());
        Box::pin(async move { waiting.await.map_err(io::Error::other)? })
    }
}

impl Drop for SpawnedChild {
    fn drop(&mut self) {
        // A process that exited needs no reap on Windows: closing its handle is enough.
        if matches!(self.0.try_wait(), Ok(None))
            && let Err(err) = self.0.kill()
        {
            tracing::debug!(
                ?err,
                pid = self.pid(),
                "failed to terminate a dropped process"
            );
        }
    }
}

pub(super) use win32job::Job as ProcessJob;

/// Puts the service's process tree in a kill-on-close job, which terminates what remains of it
/// once the run ended.
pub(super) fn attach_job(child: &SpawnedChild) -> Result<ProcessJob, Error> {
    let SpawnedChild(child) = child;
    let handle = child.as_raw_handle().ok_or_else(|| {
        Error::operation(
            "failed to contain service process",
            "child did not expose a process handle",
        )
    })?;
    crate::windows_job::attach_kill_on_close(handle as isize)
        .map_err(|err| Error::operation("failed to contain service process", err))
}

/// Windows needs nothing beyond the pid to stop the spawned child.
#[derive(Clone, Copy)]
pub(super) struct LeaderIdentity;

impl LeaderIdentity {
    pub(super) fn observe(_pid: Option<u32>, _service_id: &ServiceID) -> Self {
        Self
    }
}

/// The spawned process the supervisor stops, which the backend terminates.
///
/// Its job terminates the rest of the process tree, see [`attach_job`].
pub(super) struct ProcessTarget {
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    pid: Option<u32>,
}

impl ProcessTarget {
    pub(super) fn log_stop(&self, service_id: &ServiceID, _stop_signal: crate::spec::StopSignal) {
        // Windows terminates through the backend, so naming a signal here would report
        // one that is never delivered.
        tracing::info!(pid = self.pid, service_id, "terminating process");
    }

    /// Terminates the process at once, since Windows has no graceful stop signal, and returns no
    /// force-kill deadline.
    ///
    /// Like every stop step here it completes synchronously, and returns a ready future only to
    /// match the Unix stop, which awaits its descendant sweeps.
    pub(super) fn stop(
        &mut self,
        _force_kill_after: Duration,
        _stop_signal: crate::spec::StopSignal,
    ) -> Ready<Option<tokio::time::Instant>> {
        self.kill_with_backend();
        std::future::ready(None)
    }

    pub(super) fn escalate(&mut self) -> Ready<()> {
        self.kill_with_backend();
        std::future::ready(())
    }

    /// Does nothing: the job terminates whatever outlived the process.
    #[expect(
        clippy::unused_self,
        reason = "the Unix reap sweeps the descendants it retained; one signature keeps the \
                  caller portable"
    )]
    pub(super) fn reap_escapees(
        &mut self,
        _service_id: &ServiceID,
        _run_id: RunId,
        _kill_deadline: Option<tokio::time::Instant>,
    ) -> Ready<()> {
        std::future::ready(())
    }

    /// Does nothing: no descendant was force-killed by stamp.
    #[expect(
        clippy::unused_self,
        reason = "the Unix verification confirms the swept descendants died; one signature keeps \
                  the caller portable"
    )]
    pub(super) fn verify_kills(&mut self, _service_id: &ServiceID, _run_id: RunId) -> Ready<()> {
        std::future::ready(())
    }

    /// Falls back to portable-pty's killer, which terminates the process through the backend
    /// handle.
    fn kill_with_backend(&mut self) {
        if let Err(err) = self.killer.kill() {
            tracing::warn!(?err, pid = self.pid, "failed to kill process");
        }
    }
}
