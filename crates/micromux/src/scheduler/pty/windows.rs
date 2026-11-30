//! The Windows side of a PTY service: blocking portable-pty I/O, the spawn through portable-pty,
//! and the owner of the service's process, which a thread of its own waits for and which stops it
//! through the backend.

use std::future::Ready;
use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::oneshot;

use super::{ChildEvent, Error, LogReaderHandle, PtyWriter};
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

/// What a launch prepares before its child exists, which Windows needs none of: its waiter starts
/// with the spawn, see [`spawn_child`].
pub(super) struct Registrations;

impl Registrations {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the Unix registrations are fallible; one constructor keeps the caller portable"
    )]
    pub(super) fn new() -> Result<Self, Error> {
        Ok(Self)
    }
}

/// The slave side of a run's PTY, which portable-pty spawns on.
///
/// It is one of the two owners of the pseudoconsole, which closes once both are gone.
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

/// The thread that closes a PTY's master, since closing a pseudoconsole can block on older
/// Windows until its output was read, which the run's reader keeps doing meanwhile.
///
/// It starts with the terminal, so the close never falls back to the thread that asks for it.
pub(super) struct MasterCloser(std::sync::mpsc::Sender<Box<dyn portable_pty::MasterPty + Send>>);

impl MasterCloser {
    pub(super) fn start() -> Result<Self, Error> {
        let (master_tx, master_rx) =
            std::sync::mpsc::channel::<Box<dyn portable_pty::MasterPty + Send>>();
        std::thread::Builder::new()
            .name("micromux-pty-close".to_string())
            // A terminal that is dropped before it hands its master over ends the thread too.
            .spawn(move || drop(master_rx.recv()))
            .map_err(|err| Error::operation("failed to start the pty close thread", err))?;
        Ok(Self(master_tx))
    }

    /// Hands `master` to the thread, which closes it.
    pub(super) fn close(&self, master: Box<dyn portable_pty::MasterPty + Send>) {
        // The thread waits for this one master, so it is gone only after a panic.
        // The master then leaks rather than close here, where the close could block.
        if let Err(std::sync::mpsc::SendError(master)) = self.0.send(master) {
            tracing::error!("the pty close thread is gone; leaving the pty open");
            std::mem::forget(master);
        }
    }
}

/// Starts the launch's program on the PTY through portable-pty, and takes it over at once.
///
/// No launch is contained on Windows, so the launch's lifecycle channel is always `None`.
pub(super) fn spawn_child(slave: &PtySlave, spawn: super::Spawn<'_>) -> Result<RunChild, Error> {
    let super::Spawn {
        program,
        args,
        working_dir,
        env,
        start,
        registrations: Registrations,
        fence,
        service_id,
    } = spawn;
    if let Some(start) = start {
        match start {}
    }
    let mut cmd = portable_pty::CommandBuilder::new(program);
    cmd.args(args);
    cmd.cwd(working_dir);
    for (name, value) in env {
        cmd.env(name, value);
    }
    // The waiter exists before the child, so handing the child over cannot fail for want of a
    // thread.
    let waiter = Waiter::start().map_err(|err| Error::operation("failed to spawn in pty", err))?;
    let PtySlave(slave) = slave;
    let child = slave
        .spawn_command(cmd)
        .map_err(|err| Error::operation("failed to spawn in pty", err))?;
    tracing::debug!(
        service_id,
        pid = child.process_id(),
        "spawned the service's process"
    );
    let job = attach_job(child.as_ref());
    let mut owner = RunChild {
        killer: child.clone_killer(),
        pid: child.process_id(),
        exit: Some(waiter.adopt(child)),
        job: None,
        fence,
    };
    // A child that cannot be contained is terminated as its owner drops.
    owner.job = Some(job?);
    Ok(owner)
}

/// The thread that waits for one child, since portable-pty waits on Windows only by blocking.
struct Waiter {
    child: std::sync::mpsc::Sender<Box<dyn portable_pty::Child + Send + Sync>>,
    exit: oneshot::Receiver<io::Result<portable_pty::ExitStatus>>,
}

impl Waiter {
    /// Starts the thread, which waits for the child it is handed.
    fn start() -> io::Result<Self> {
        let (child_tx, child_rx) =
            std::sync::mpsc::channel::<Box<dyn portable_pty::Child + Send + Sync>>();
        let (exit_tx, exit) = oneshot::channel();
        std::thread::Builder::new()
            .name("micromux-child-waiter".to_string())
            .spawn(move || {
                // A launch that failed to spawn hands nothing over.
                if let Ok(mut child) = child_rx.recv() {
                    // An owner that is gone no longer needs the status; the wait still closed the
                    // process's handle.
                    let _ = exit_tx.send(child.wait());
                }
            })?;
        Ok(Self {
            child: child_tx,
            exit,
        })
    }

    /// Hands `child` to the thread, which waits for it from now on, and returns where its exit
    /// arrives.
    fn adopt(
        self,
        child: Box<dyn portable_pty::Child + Send + Sync>,
    ) -> oneshot::Receiver<io::Result<portable_pty::ExitStatus>> {
        if let Err(std::sync::mpsc::SendError(mut child)) = self.child.send(child) {
            // The thread ended without waiting, which leaves the child to its owner's kill.
            if let Err(err) = child.kill() {
                tracing::warn!(?err, "failed to kill a child its waiter did not take");
            }
        }
        self.exit
    }
}

/// Gives a shutdown nothing to wait for before every child whose owner was lost is killed: a lost
/// owner kills its child as it drops.
pub(in crate::scheduler) fn orphans_killed() -> Option<oneshot::Receiver<()>> {
    None
}

/// A run's child process, from its spawn until its waiter saw it exit.
pub(super) struct RunChild {
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    pid: Option<u32>,
    /// Where the waiter reports the exit, until it did.
    exit: Option<oneshot::Receiver<io::Result<portable_pty::ExitStatus>>>,
    /// The kill-on-close job holding the child's process tree, which terminates what remains of
    /// it once the run ended.
    job: Option<ProcessJob>,
    fence: Option<std::fs::File>,
}

impl RunChild {
    pub(super) fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// No launch is contained on Windows.
    #[expect(
        clippy::unused_self,
        reason = "the Unix child of a contained run has a channel; one signature keeps the caller \
                  portable"
    )]
    pub(super) fn lifecycle(&mut self) -> Option<&mut crate::containment::Lifecycle> {
        None
    }

    /// Waits for the child to exit, and returns its exit code; no launch here reports.
    ///
    /// It is cancel safe, and once the child exited it never returns again.
    pub(super) async fn next(&mut self, _report: bool) -> ChildEvent {
        let Some(exit) = &mut self.exit else {
            return std::future::pending().await;
        };
        let status = exit.await;
        self.exit = None;
        ChildEvent::Exited(match status {
            Ok(Ok(status)) => i32::try_from(status.exit_code()).unwrap_or(i32::MAX),
            Ok(Err(err)) => {
                tracing::error!(?err, pid = self.pid, "failed to wait for process");
                -1
            }
            Err(err) => {
                tracing::error!(?err, pid = self.pid, "process waiter ended early");
                -1
            }
        })
    }

    /// No launch here has a report to read.
    #[expect(
        clippy::unused_self,
        reason = "the Unix child of a contained run reads its shim's report; one signature keeps \
                  the caller portable"
    )]
    pub(super) fn report_after_exit(&mut self) -> Option<io::Result<()>> {
        None
    }

    /// Terminates the process at once, since Windows has no graceful stop signal, and returns no
    /// force-kill deadline.
    ///
    /// Like every stop step here it completes synchronously, and returns a ready future only to
    /// match the Unix stop, which awaits its descendant sweeps.
    pub(super) fn stop(
        &mut self,
        service_id: &ServiceID,
        _force_kill_after: Duration,
        _stop_signal: crate::spec::StopSignal,
    ) -> Ready<Option<tokio::time::Instant>> {
        // Windows terminates through the backend, so naming a signal here would report
        // one that is never delivered.
        tracing::info!(pid = self.pid, service_id, "terminating process");
        self.kill();
        std::future::ready(None)
    }

    pub(super) fn escalate(&mut self) -> Ready<()> {
        self.kill();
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

    pub(super) fn take_fence(&mut self) -> Option<std::fs::File> {
        self.fence.take()
    }

    /// Terminates the process through the backend handle.
    fn kill(&mut self) {
        if self.exit.is_some()
            && let Err(err) = self.killer.kill()
        {
            tracing::warn!(?err, pid = self.pid, "failed to kill process");
        }
    }
}

impl Drop for RunChild {
    /// Terminates a child that is still running once its owner is lost; its job, dropped with
    /// it, terminates the rest of its tree, and its waiter closes its handle.
    fn drop(&mut self) {
        self.kill();
    }
}

use win32job::Job as ProcessJob;

/// Puts the service's process tree in a kill-on-close job, which terminates what remains of it
/// once the run ended.
fn attach_job(child: &(dyn portable_pty::Child + Send + Sync)) -> Result<ProcessJob, Error> {
    let handle = child.as_raw_handle().ok_or_else(|| {
        Error::operation(
            "failed to contain service process",
            "child did not expose a process handle",
        )
    })?;
    crate::windows_job::attach_kill_on_close(handle as isize)
        .map_err(|err| Error::operation("failed to contain service process", err))
}
