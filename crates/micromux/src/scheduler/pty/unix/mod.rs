//! The Unix side of a PTY service: readiness-based PTY I/O that teardown can interrupt, the spawn
//! on the PTY's slave, and the stop of the service's process tree.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use filedescriptor::{
    AsRawFileDescriptor, FileDescriptor, POLLERR, POLLHUP, POLLIN, POLLOUT, Pipe, pollfd,
};
use nix::errno::Errno;
use parking_lot::Mutex;
use portable_pty::unix::RawFd;

use super::{Error, LogReaderHandle, PtyWriter};

mod spawn;
mod termination;
#[cfg(test)]
mod tests;

cfg_select! {
    target_os = "linux" => {
        mod linux;
        use linux::PtyPoller;
    }
    target_os = "macos" => {
        mod macos;
        use macos::PtyPoller;
    }
}

pub(super) use termination::{LeaderIdentity, ProcessTarget};

const POLL_EVENTS: i16 = POLLIN | POLLHUP | POLLERR;

/// Maximum time PTY input may make no write progress.
///
/// Each successful write restarts the interval, so a slow reader may consume a large paste without
/// letting a fully stalled reader occupy the writer worker indefinitely.
const PTY_INPUT_WRITE_TIMEOUT: Duration = Duration::from_millis(500);

fn poll_error_is_retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
    )
}

/// A cloneable, idempotent cancellation signal for PTY workers.
///
/// The workers poll a pipe owned by the signal, so dropping its write end interrupts their
/// readiness waits.
#[derive(Clone)]
pub(super) struct PtyCancellation {
    cancelled: Arc<AtomicBool>,
    cancel_write: Arc<Mutex<Option<FileDescriptor>>>,
}

impl PtyCancellation {
    fn pipe() -> Result<(FileDescriptor, Self), Error> {
        let pipe = Pipe::new()
            .map_err(|err| Error::operation("failed to create pty cancellation pipe", err))?;
        Ok((
            pipe.read,
            Self {
                cancelled: Arc::new(AtomicBool::new(false)),
                cancel_write: Arc::new(Mutex::new(Some(pipe.write))),
            },
        ))
    }

    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.cancel_write.lock().take();
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// The PTY writer worker's endpoint, with the terminal's write readiness and the cancellation
/// pipe it waits on.
pub(super) struct WriterEndpoint {
    writer: Box<dyn Write + Send>,
    poll_write: FileDescriptor,
    cancel_read: FileDescriptor,
    poller: PtyPoller,
}

impl WriterEndpoint {
    /// Makes the PTY nonblocking for `writer`, and returns the endpoint along with the
    /// cancellation that interrupts a wait on it.
    pub(super) fn new(
        master: &(dyn portable_pty::MasterPty + Send),
        writer: Box<dyn Write + Send>,
    ) -> Result<(Self, PtyCancellation), Error> {
        let poll_write = configure_nonblocking_pty(master)?;
        let poller =
            PtyPoller::new().map_err(|err| Error::operation("failed to create pty poller", err))?;
        let (cancel_read, cancellation) = PtyCancellation::pipe()?;
        Ok((
            Self {
                writer,
                poll_write,
                cancel_read,
                poller,
            },
            cancellation,
        ))
    }
}

impl PtyWriter {
    pub(super) fn write_input(&mut self, data: &[u8]) -> io::Result<()> {
        self.write_all(data, Some(PTY_INPUT_WRITE_TIMEOUT))
    }

    pub(super) fn write_terminal_response(&mut self, data: &[u8]) -> io::Result<()> {
        // Keep a response ahead of later input and retry backpressure without a deadline.
        //
        // This avoids deliberately abandoning a partially written escape sequence, while PTY
        // cancellation still interrupts the wait during teardown.
        self.write_all(data, None)
    }

    fn write_all(
        &mut self,
        mut remaining: &[u8],
        stall_timeout: Option<Duration>,
    ) -> io::Result<()> {
        let mut deadline = stall_timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        while !remaining.is_empty() {
            if self.cancellation.is_cancelled() {
                return Err(Self::cancelled());
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(Self::input_timeout());
            }

            match self.endpoint.writer.write(remaining) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write the complete pty data",
                    ));
                }
                Ok(written) => {
                    remaining = remaining.get(written..).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "pty writer reported more bytes than it received",
                        )
                    })?;
                    deadline =
                        stall_timeout.and_then(|timeout| Instant::now().checked_add(timeout));
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    self.wait_until_writable(deadline)?;
                }
                Err(err) => return Err(err),
            }
        }
        self.endpoint.writer.flush()
    }

    fn cancelled() -> io::Error {
        io::Error::new(io::ErrorKind::Interrupted, "pty writer was cancelled")
    }

    fn input_timeout() -> io::Error {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out waiting for pty input backpressure to clear",
        )
    }

    fn wait_until_writable(&self, deadline: Option<Instant>) -> io::Result<()> {
        loop {
            let timeout = match deadline {
                Some(deadline) => Some(
                    deadline
                        .checked_duration_since(Instant::now())
                        .ok_or_else(Self::input_timeout)?,
                ),
                None => None,
            };
            let mut descriptors = [
                pollfd {
                    fd: self.endpoint.poll_write.as_raw_fd(),
                    events: POLLOUT | POLLHUP | POLLERR,
                    revents: 0,
                },
                pollfd {
                    fd: self.endpoint.cancel_read.as_raw_fd(),
                    events: POLL_EVENTS,
                    revents: 0,
                },
            ];

            match self.endpoint.poller.poll(&mut descriptors, timeout) {
                Ok(0) => return Err(Self::input_timeout()),
                Ok(_) => {
                    let writer_events = descriptors
                        .first()
                        .map_or(0, |descriptor| descriptor.revents);
                    let cancel_events = descriptors
                        .get(1)
                        .map_or(0, |descriptor| descriptor.revents);
                    if cancel_events & POLL_EVENTS != 0 {
                        return Err(Self::cancelled());
                    }
                    if writer_events & POLLOUT != 0 {
                        return Ok(());
                    }
                    if writer_events & (POLLHUP | POLLERR) != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "pty closed while waiting to write",
                        ));
                    }
                }
                Err(err) if poll_error_is_retryable(&err) => {}
                Err(err) => return Err(err),
            }
        }
    }
}

/// Reads the service's output, waiting on the PTY and its cancellation pipe at once.
pub(super) struct PtyOutputReader {
    reader: Box<dyn Read + Send>,
    poll_read: FileDescriptor,
    cancel_read: FileDescriptor,
    cancelled: Arc<AtomicBool>,
    poller: PtyPoller,
}

impl PtyOutputReader {
    pub(super) fn new(
        master: &(dyn portable_pty::MasterPty + Send),
    ) -> Result<(Self, LogReaderHandle), Error> {
        let (cancel_read, cancellation) = PtyCancellation::pipe()?;
        let poll_read = dup_pty_master(master, "failed to clone pty poll fd")?;
        let reader = master
            .try_clone_reader()
            .map_err(|err| Error::operation("failed to clone pty reader", err))?;
        let poller =
            PtyPoller::new().map_err(|err| Error::operation("failed to create pty poller", err))?;
        let reader = Self {
            reader,
            poll_read,
            cancel_read,
            cancelled: cancellation.cancelled.clone(),
            poller,
        };
        Ok((reader, LogReaderHandle { cancellation }))
    }

    pub(super) fn read(&mut self, buf: &mut [u8]) -> io::Result<Option<NonZeroUsize>> {
        loop {
            if self.cancelled.load(Ordering::Acquire) {
                return Ok(None);
            }
            let mut fds = [
                pollfd {
                    fd: self.poll_read.as_raw_fd(),
                    events: POLL_EVENTS,
                    revents: 0,
                },
                pollfd {
                    fd: self.cancel_read.as_raw_fd(),
                    events: POLL_EVENTS,
                    revents: 0,
                },
            ];

            match self.poller.poll(&mut fds, None) {
                Ok(_) => {}
                Err(err) if poll_error_is_retryable(&err) => continue,
                Err(err) => return Err(err),
            }

            let mut events = fds.iter().map(|fd| fd.revents);
            let pty_events = events.next().unwrap_or_default();
            let cancel_events = events.next().unwrap_or_default();

            if self.cancelled.load(Ordering::Acquire) || cancel_events & POLL_EVENTS != 0 {
                return Ok(None);
            }

            if pty_events & POLL_EVENTS != 0 {
                match self.reader.read(buf) {
                    Ok(0) => return Ok(None),
                    Ok(n) => return Ok(NonZeroUsize::new(n)),
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                    Err(err) if err.raw_os_error() == Some(Errno::EIO as i32) => {
                        return Ok(None);
                    }
                    Err(err) => return Err(err),
                }
            }
        }
    }
}

struct BorrowedRawFd(RawFd);

impl AsRawFileDescriptor for BorrowedRawFd {
    fn as_raw_file_descriptor(&self) -> filedescriptor::RawFileDescriptor {
        self.0
    }
}

/// Duplicates the master descriptor; `operation` names the duplicate's purpose in errors.
fn dup_pty_master(
    master: &(dyn portable_pty::MasterPty + Send),
    operation: &'static str,
) -> Result<FileDescriptor, Error> {
    let pty_fd = master.as_raw_fd().ok_or_else(|| {
        Error::operation(
            "failed to access native pty",
            "master did not expose a raw fd",
        )
    })?;
    FileDescriptor::dup(&BorrowedRawFd(pty_fd)).map_err(|err| Error::operation(operation, err))
}

/// Opens the endpoint that writes input and terminal responses to the child.
///
/// This is a plain duplicate of the master descriptor, not portable-pty's
/// [`take_writer`](portable_pty::MasterPty::take_writer).
/// That writer sends a newline and the EOF character when it is dropped, which happens when a run
/// is torn down.
/// Those bytes would reach a child still holding the terminal as input nobody typed, and their
/// echo would come back as a blank log record that the child never wrote.
pub(super) fn open_pty_writer(
    master: &(dyn portable_pty::MasterPty + Send),
) -> Result<Box<dyn Write + Send>, Error> {
    let writer = dup_pty_master(master, "failed to clone pty writer fd")?;
    Ok(Box::new(writer))
}

/// Enables readiness-based PTY writes and cancellable teardown.
///
/// Unix master descriptors share one open file description, so setting the returned duplicate to
/// nonblocking also covers the writer and reader duplicates.
///
/// The same descriptor observes write readiness for that terminal.
fn configure_nonblocking_pty(
    master: &(dyn portable_pty::MasterPty + Send),
) -> Result<FileDescriptor, Error> {
    let mut descriptor = dup_pty_master(master, "failed to clone pty control fd")?;
    descriptor
        .set_non_blocking(true)
        .map_err(|err| Error::operation("failed to make pty nonblocking", err))?;
    Ok(descriptor)
}

/// The slave side of a run's PTY, which the spawn opens by its device path.
pub(super) struct PtySlave {
    path: PathBuf,
    #[expect(
        dead_code,
        reason = "held for RAII: the open slave keeps the master from reading an end of file \
                  before the process opened the slave itself"
    )]
    device: Box<dyn portable_pty::SlavePty + Send>,
}

impl PtySlave {
    pub(super) fn new(
        device: Box<dyn portable_pty::SlavePty + Send>,
        master: &(dyn portable_pty::MasterPty + Send),
    ) -> Result<Self, Error> {
        let path = master.tty_name().ok_or_else(|| {
            Error::operation("failed to spawn in pty", "the pty has no slave device path")
        })?;
        Ok(Self { path, device })
    }
}

/// Starts `program` as the session leader of the PTY, see [`spawn::spawn`].
pub(super) fn spawn_child<'a>(
    slave: &PtySlave,
    program: &OsStr,
    args: Vec<OsString>,
    working_dir: &Path,
    env: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
    pending_start: Option<&crate::containment::PendingStart>,
) -> Result<SpawnedChild, Error> {
    let child = spawn::spawn(
        &slave.path,
        program,
        args,
        working_dir,
        env,
        pending_start.map(crate::containment::PendingStart::shim_fd),
    )
    .map_err(|err| Error::operation("failed to spawn in pty", err))?;
    Ok(SpawnedChild(Some(child)))
}

/// A run's spawned process, which is killed and reaped should the run drop it before it waited
/// for it, so a run that loses its task, such as to a runtime shutdown, leaves no process behind.
pub(super) struct SpawnedChild(Option<std::process::Child>);

impl SpawnedChild {
    pub(super) fn pid(&self) -> Option<u32> {
        self.0.as_ref().map(std::process::Child::id)
    }

    /// The process tree that the run's stop targets.
    pub(super) fn target(&self, leader: LeaderIdentity) -> ProcessTarget {
        ProcessTarget::new(self.pid(), leader)
    }

    /// Waits on the blocking pool, whose thread stays occupied until the process exited.
    ///
    /// The wait owns the process, so a wait that never runs drops it, which kills it.
    pub(super) fn wait(mut self) -> super::ExitWait {
        let waiting = tokio::task::spawn_blocking(move || match self.0.as_mut() {
            Some(child) => child.wait().map(portable_pty::ExitStatus::from),
            None => Err(io::Error::other("the process was waited for already")),
        });
        Box::pin(async move { waiting.await.map_err(io::Error::other)? })
    }
}

impl Drop for SpawnedChild {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        // A process that exited was reaped by the wait or right here.
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        // The process leads its own group, so the group's kill takes its children along.
        if let Ok(pid) = i32::try_from(child.id()) {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        if let Err(err) = child.kill() {
            tracing::debug!(?err, pid = child.id(), "failed to kill a dropped process");
        }
        // On macOS an exiting session leader waits until its terminal's output drained, and its
        // terminal may still be open here, so the reap waits on a thread of its own.
        std::thread::spawn(move || child.wait());
    }
}

/// Unix has no job objects: the stop sweeps the service's process tree itself.
pub(super) struct ProcessJob;

#[expect(
    clippy::unnecessary_wraps,
    reason = "attaching the Windows job is fallible; one constructor keeps the caller portable"
)]
pub(super) fn attach_job(_child: &SpawnedChild) -> Result<ProcessJob, Error> {
    Ok(ProcessJob)
}

#[cfg(test)]
impl LogReaderHandle {
    /// A handle with no cancellation pipe, for unit tests that only exercise handle bookkeeping.
    pub(in crate::scheduler) fn test_dummy() -> Self {
        Self {
            cancellation: PtyCancellation {
                cancelled: Arc::new(AtomicBool::new(false)),
                cancel_write: Arc::new(Mutex::new(None)),
            },
        }
    }
}

#[cfg(test)]
impl super::PtyHandles {
    /// Handles over a fresh PTY with no child attached, for unit tests that need a
    /// `RunningService` without spawning a process.
    pub(in crate::scheduler) fn test_dummy() -> Result<Self, Error> {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| Error::operation("failed to open test pty", err))?;
        let writer = open_pty_writer(pair.master.as_ref())?;
        let log_reader = LogReaderHandle::test_dummy();
        let (events_tx, _events_rx) = tokio::sync::mpsc::channel(1);
        let (handles, _shutdown) = Self::new(
            "test".to_string(),
            super::RunId::new(1),
            events_tx,
            pair.master,
            writer,
            Arc::new(std::sync::atomic::AtomicU32::new(0)),
            &log_reader,
        )?;
        Ok(handles)
    }
}
