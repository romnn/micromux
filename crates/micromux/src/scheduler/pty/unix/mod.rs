//! The Unix side of a PTY service: readiness-based PTY I/O that teardown can interrupt, the spawn
//! on the PTY's slave, the owner of a direct run's process, which stops its process tree, reaps
//! it and cleans up after it, and the run's handle on its process.

use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use filedescriptor::{
    AsRawFileDescriptor, FileDescriptor, POLLERR, POLLHUP, POLLIN, POLLOUT, Pipe, pollfd,
};
use nix::errno::Errno;
use parking_lot::Mutex;
use portable_pty::unix::RawFd;

use super::{Error, LogReaderHandle, PTY_READ_BYTES, PtyRead, PtyWriter};

mod child;
mod owner;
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

/// What a contained launch registers before it spawns its shim.
pub(super) use crate::child_process::ChildExits as Registrations;
pub(super) use child::RunChild;
pub(super) use owner::Owner;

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

    /// Writes an escape sequence, such as a terminal response, whole.
    pub(super) fn write_sequence(&mut self, data: &[u8]) -> io::Result<()> {
        // Keep it ahead of later input and retry backpressure without a deadline.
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

    /// Reads what the service wrote, waiting for it at most `quiet` when given.
    pub(super) fn read(
        &mut self,
        buf: &mut [u8; PTY_READ_BYTES],
        quiet: Option<Duration>,
    ) -> io::Result<PtyRead> {
        loop {
            if self.cancelled.load(Ordering::Acquire) {
                return Ok(PtyRead::Ended);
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

            match self.poller.poll(&mut fds, quiet) {
                Ok(0) => return Ok(PtyRead::Quiet),
                Ok(_) => {}
                Err(err) if poll_error_is_retryable(&err) => continue,
                Err(err) => return Err(err),
            }

            let mut events = fds.iter().map(|fd| fd.revents);
            let pty_events = events.next().unwrap_or_default();
            let cancel_events = events.next().unwrap_or_default();

            if self.cancelled.load(Ordering::Acquire) || cancel_events & POLL_EVENTS != 0 {
                return Ok(PtyRead::Ended);
            }

            if pty_events & POLL_EVENTS != 0 {
                match self.reader.read(buf) {
                    Ok(n) => {
                        return Ok(NonZeroUsize::new(n).map_or(PtyRead::Ended, PtyRead::Output));
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                    Err(err) if err.raw_os_error() == Some(Errno::EIO as i32) => {
                        return Ok(PtyRead::Ended);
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

/// The slave side of a run's PTY, which the spawn opens by its path.
pub(super) struct PtySlave {
    path: std::path::PathBuf,
    /// portable-pty's open slave, which the run closes once its child is spawned, so the terminal
    /// hangs up once the child and what it started are gone.
    #[expect(
        dead_code,
        reason = "held for RAII: the open slave keeps the terminal from hanging up before the spawn"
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

/// Starts the launch's program as the session leader of the PTY, see [`spawn::spawn`], and
/// takes it over at once: a direct child goes to an owner that stays on the launch's thread, and
/// a containment shim to the run's task.
pub(super) fn spawn_child(
    slave: &PtySlave,
    spawn: super::Spawn<'_>,
) -> Result<super::SpawnedChild, Error> {
    let super::Spawn {
        program,
        args,
        working_dir,
        env,
        contained,
        fence,
        cleanup,
        service_id,
        run_id,
    } = spawn;
    let child = spawn::spawn(
        &slave.path,
        program,
        args,
        working_dir,
        env,
        contained
            .as_ref()
            .map(|contained| contained.start.shim_fd()),
    )
    .map_err(|err| Error::operation("failed to spawn in pty", err))?;
    if let Some(super::Contained {
        start,
        registrations,
    }) = contained
    {
        // The shim got its own copy of its end of the channel, so the launch's copy goes, and the
        // shim's exit reads as an end of file.
        // ast-grep-ignore: no-explicit-drop
        drop(start);
        return Ok(super::SpawnedChild {
            child: RunChild::contained(child, registrations, fence),
            owner: None,
        });
    }
    let super::owner::Channel { handle, owner } = super::owner::channel(Some(child.id()));
    Ok(super::SpawnedChild {
        child: RunChild::Direct(handle),
        owner: Some(Owner::new(owner::OwnerParams {
            child,
            task: owner,
            finish: super::owner::Finish { cleanup, fence },
            service_id,
            run_id,
        })),
    })
}

/// Closes the PTY's master, which on Unix only closes a descriptor, so it needs no thread.
pub(super) struct MasterCloser;

impl MasterCloser {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the Windows closer starts a thread, which can fail; one constructor keeps the \
                  caller portable"
    )]
    pub(super) fn start() -> Result<Self, Error> {
        Ok(Self)
    }

    #[expect(
        clippy::unused_self,
        reason = "the Windows closer hands the master to its thread; one signature keeps the \
                  caller portable"
    )]
    pub(super) fn close(&self, _master: Box<dyn portable_pty::MasterPty + Send>) {}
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
