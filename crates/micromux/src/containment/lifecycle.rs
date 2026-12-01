//! The lifecycle channel between the supervisor and the shim of one contained launch.
//!
//! Each launch gets an anonymous Unix stream socket pair.
//! The shim gets its end as the fd that [`FLAG`] names, and the supervisor keeps the other end
//! until it reaped the shim.
//!
//! The shim reports in [`RECORD_LEN`]-byte records, a tag byte and a native-endian 32-bit value:
//!
//! - It reports once whether it started the command: `Started`, or `Failed` with the errno of the
//!   step that failed.
//!   Only the shim sees whether the command's `exec` succeeded, so the supervisor publishes a
//!   start only after `Started`, and a command the shim cannot run fails to start as it does
//!   without containment.
//! - A shim that owns the service's cleanup says so in its start, then reports the service's end,
//!   that the cleanup's log holds its header, and how the cleanup ended.
//!   A timeout has a record of its own, so it never reads as a cleanup that exited with 124.
//!
//! The supervisor's requests are [`REQUEST_LEN`]-byte records, a tag byte and a native-endian
//! 64-bit value:
//!
//! - For a service with a cleanup, the supervisor queues an offer, with the run's generation for
//!   the log's header, before it spawns the shim, so the shim finds it as it starts.
//!   A shim that accepts owns the cleanup from the command's start on.
//!   A shim from before the offer ignores it and reports a plain `Started`, and a supervisor from
//!   before the offer sends none, which leaves the shim to the cleanup's earlier division of work.
//! - It asks a shim that owns the cleanup to stop with a stop request, which keeps the channel
//!   open.
//!   Once the run's probe ended, it shuts its end down for writing, and the shim runs the cleanup
//!   on that end of file.
//! - It asks any other shim to stop by shutting down its end for writing, which the shim reads as
//!   an end of file; until the start report arrived it cannot know which shim it has, and a shim
//!   from before the offer would discard a stop request.
//!   A supervisor that dies closes its end, which the shim reads the same way.
//!   Either way the shim stops the service's processes itself, so it is the only sender of their
//!   stop signal, and a shim that owns the cleanup runs it on the end of file.
//!
//! A shim that does not own the cleanup tells a stop request from the supervisor's death by
//! writing to the channel: a write fails once the supervisor's end is closed, and succeeds while a
//! live supervisor only shut it down for writing.
//! Such a write raises no `SIGPIPE`, which Rust programs ignore from the start.

use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use nix::libc;

use super::Report;
use crate::cleanup::{CleanupOutcome, Ending};

/// The shim flag that names the fd of the shim's end.
pub(super) const FLAG: &str = "--lifecycle-fd";

/// The length of the shim's records: a tag byte and a native-endian 32-bit value.
const RECORD_LEN: usize = 5;

/// The tag of a report that the command started.
const STARTED: u8 = 1;

/// The tag of a report that the shim could not start the command, with the errno.
const FAILED: u8 = 2;

/// The tag of a report that the command started under a shim that owns the cleanup.
const STARTED_OWNING_CLEANUP: u8 = 3;

/// The tag of a report that the service's processes are gone, with their exit code.
const SERVICE_ENDED: u8 = 4;

/// The tag of a report that the cleanup's log holds its header, with the header's length.
const LOG_READY: u8 = 5;

/// The tag of a report that the cleanup exited, with its status.
const CLEANUP_EXITED: u8 = 6;

/// The tag of a report that a signal killed the cleanup.
const CLEANUP_SIGNALED: u8 = 7;

/// The tag of a report that the cleanup ran past its timeout and was stopped.
const CLEANUP_TIMED_OUT: u8 = 8;

/// The tag of a report that the cleanup could not be started or waited for.
const CLEANUP_NOT_RUN: u8 = 9;

/// The length of the supervisor's requests: a tag byte and a native-endian 64-bit value.
const REQUEST_LEN: usize = 9;

/// The tag of the offer of the cleanup, with the run's generation.
const OFFER: u8 = 1;

/// The tag of the request to stop the service, for a shim that owns the cleanup.
const STOP: u8 = 2;

/// Why the shim gave no usable report.
#[derive(Debug, thiserror::Error)]
enum NoReport {
    #[error("the containment shim exited without reporting whether the command started")]
    Ended,
    #[error("the containment shim could not start the command")]
    Unexplained,
    #[error("the containment shim sent a malformed report")]
    Malformed,
}

/// A contained launch's channel before the shim's spawn: the supervisor's end, already
/// registered with the runtime, and the shim's end, which the spawn passes to the shim.
#[derive(Debug)]
pub(crate) struct PendingStart {
    supervisor: Lifecycle,
    shim: OwnedFd,
    /// The shim's executable.
    executable: &'static Path,
}

impl PendingStart {
    /// Creates the channel for a shim at `executable`, both of whose ends are close-on-exec.
    ///
    /// It registers the supervisor's end with the runtime, so it must run inside one, and before
    /// the spawn, since a child whose channel failed to register would have nobody to report to.
    ///
    /// macOS sets the flag only after it created the pair, so a fork in another thread right then
    /// inherits both ends, which every child micromux starts closes or marks at once, see
    /// [`crate::child_process`].
    pub(crate) fn new(executable: &'static Path) -> io::Result<Self> {
        let (supervisor, shim) = UnixStream::pair()?;
        supervisor.set_nonblocking(true)?;
        Ok(Self {
            supervisor: Lifecycle {
                stream: tokio::net::UnixStream::from_std(supervisor)?,
                record: [0; RECORD_LEN],
                filled: 0,
            },
            shim: shim.into(),
            executable,
        })
    }

    /// Offers the shim the service's cleanup, for the run of `run_generation`.
    ///
    /// Call it before the spawn, so the shim finds the offer as it starts.
    ///
    /// # Errors
    ///
    /// Returns an error when the offer cannot be queued.
    pub(crate) fn offer_cleanup(&self, run_generation: u64) -> io::Result<()> {
        self.supervisor.send(OFFER, run_generation)
    }

    /// The shim's executable.
    pub(crate) fn executable(&self) -> &'static Path {
        self.executable
    }

    /// The shim's arguments that hand it its end.
    pub(crate) fn shim_args(&self) -> [OsString; 2] {
        [FLAG.into(), self.shim.as_raw_fd().to_string().into()]
    }

    /// The fd of the shim's end, which a launch through a fork hook passes with
    /// [`crate::child_process::pass_fd`].
    pub(crate) fn shim_fd(&self) -> RawFd {
        self.shim.as_raw_fd()
    }

    /// Spawns the shim that `command` starts and hands it the shim's end.
    ///
    /// With the `mark-fds-on-every-spawn` feature, `command` comes from
    /// [`super::Wrapped::command`] with a fork hook that marks every fd, so a hook after it passes
    /// the end.
    /// Without it, std spawns the shim through `posix_spawn`, which runs no hook, so the end is
    /// inheritable for the duration of the spawn.
    /// Another thread that forks meanwhile inherits the end as well, which every child micromux
    /// starts closes or marks at once, see [`crate::child_process`].
    /// Until it does, a shim that exits without a report leaves [`Lifecycle::report`] waiting
    /// instead of reading an end of file.
    pub(crate) fn spawn(
        &self,
        command: &mut tokio::process::Command,
    ) -> io::Result<tokio::process::Child> {
        if cfg!(feature = "mark-fds-on-every-spawn") {
            crate::child_process::pass_fd(command.as_std_mut(), self.shim_fd());
            return command.spawn();
        }
        rustix::io::fcntl_setfd(&self.shim, rustix::io::FdFlags::empty())?;
        let spawned = command.spawn();
        rustix::io::fcntl_setfd(&self.shim, rustix::io::FdFlags::CLOEXEC)?;
        spawned
    }

    /// The supervisor's end, once the supervisor's copy of the shim's end is dropped, so the
    /// shim's exit can read as an end of file.
    ///
    /// Call it once the shim is spawned.
    pub(crate) fn into_lifecycle(self) -> Lifecycle {
        let Self {
            supervisor,
            shim,
            executable: _,
        } = self;
        drop(shim);
        supervisor
    }

    /// Waits for the spawned shim's start report, without blocking a thread and without a
    /// timeout, which the caller bounds by dropping the future, and returns the supervisor's end.
    ///
    /// # Errors
    ///
    /// Returns the error with which the shim could not start the command, see
    /// [`Lifecycle::report`].
    pub(crate) async fn wait(self) -> io::Result<Lifecycle> {
        let mut lifecycle = self.into_lifecycle();
        lifecycle.report().await?;
        Ok(lifecycle)
    }
}

/// The supervisor's end of a contained launch's channel, which reads the shim's reports and asks
/// the shim to stop the service.
///
/// The supervisor holds it until it reaped the shim: closing it earlier reads to the shim as the
/// supervisor's death, after which the shim stops the service and runs its cleanup itself.
#[derive(Debug)]
pub(crate) struct Lifecycle {
    stream: tokio::net::UnixStream,
    /// The report as far as it arrived, so a read that a caller abandons loses nothing.
    record: [u8; RECORD_LEN],
    filled: usize,
}

impl Lifecycle {
    /// Waits for the shim's next report.
    ///
    /// It is cancel safe: a report that arrives across several calls is read whole.
    ///
    /// # Errors
    ///
    /// Returns the error with which the shim could not start the command, such as
    /// [`io::ErrorKind::NotFound`] for a missing program or interpreter, or an error saying that
    /// the shim gave no report, which it also returns once a shim has sent all it ever will.
    /// A shim from before the lifecycle channel rejects [`FLAG`] and exits without a report.
    /// Its launch fails, and is never tried again: an end of file alone cannot tell that the
    /// command did not run.
    pub(crate) async fn report(&mut self) -> io::Result<Report> {
        while let Some(rest @ [_, ..]) = self.record.get_mut(self.filled..) {
            self.stream.readable().await?;
            match self.stream.try_read(rest) {
                Ok(0) => return Err(io::Error::other(NoReport::Ended)),
                Ok(read) => self.filled = self.filled.saturating_add(read),
                // A stale readiness is cleared by the failed read, so the next wait asks the
                // system again.
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(err) => return Err(err),
            }
        }
        self.take_record()
    }

    /// Reads the next report the shim queued without waiting, once the shim was reaped.
    ///
    /// A reaped shim sent all it ever will, so this reads until a report is whole or nothing is
    /// queued, which reads as no report.
    /// It reads the socket itself, since the runtime's readiness may not know of data that arrived
    /// just before the shim's exit.
    ///
    /// # Errors
    ///
    /// The same as [`Self::report`].
    pub(crate) fn report_after_exit(&mut self) -> io::Result<Report> {
        while let Some(rest @ [_, ..]) = self.record.get_mut(self.filled..) {
            match rustix::io::read(&self.stream, rest) {
                Ok(0) | Err(rustix::io::Errno::AGAIN) => {
                    return Err(io::Error::other(NoReport::Ended));
                }
                Ok(read) => self.filled = self.filled.saturating_add(read),
                Err(rustix::io::Errno::INTR) => {}
                Err(err) => return Err(err.into()),
            }
        }
        self.take_record()
    }

    /// Parses the whole record, and makes room for the next.
    fn take_record(&mut self) -> io::Result<Report> {
        self.filled = 0;
        parse(self.record)
    }

    /// Asks the shim to stop the service's processes: their stop signal, the grace period, then
    /// `SIGKILL`.
    ///
    /// A shim whose start report said that it owns the cleanup, as `shim_owns_cleanup` tells,
    /// gets a stop request, after which the channel stays open until [`Self::end_requests`].
    /// Any other shim, and one whose start report has not been read yet, gets the end of file of
    /// [`Self::end_requests`] at once.
    /// Until the start report, no probe has started, so the shim may run the cleanup right after
    /// the stop.
    pub(crate) fn request_stop(&self, shim_owns_cleanup: bool) {
        if !shim_owns_cleanup {
            self.end_requests();
        } else if let Err(err) = self.send(STOP, 0) {
            tracing::debug!(?err, "the containment shim is gone before its stop request");
        }
    }

    /// Shuts the supervisor's end down for writing, which the shim reads as an end of file: the
    /// stop for a shim that does not own the cleanup, and for one that does, once the run's
    /// probe ended, its cue to run the cleanup.
    ///
    /// A report the shim sends later still arrives.
    pub(crate) fn end_requests(&self) {
        // The shutdown takes no new fd and queues no data, so it reaches the shim even when the
        // process has no fd or memory to spare.
        // A shim that already exited reads nothing more.
        if let Err(err) = rustix::net::shutdown(&self.stream, rustix::net::Shutdown::Write) {
            tracing::debug!(
                ?err,
                "the containment shim is gone before the end of its requests"
            );
        }
    }

    /// Writes a request, which takes no new fd and never waits: the shim's side holds a few
    /// requests at most.
    fn send(&self, tag: u8, value: u64) -> io::Result<()> {
        let [first, second, third, fourth, fifth, sixth, seventh, eighth] = value.to_ne_bytes();
        let request: [u8; REQUEST_LEN] = [
            tag, first, second, third, fourth, fifth, sixth, seventh, eighth,
        ];
        let written = rustix::io::write(&self.stream, &request)?;
        if written < REQUEST_LEN {
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(())
    }
}

/// The report that `record` holds.
fn parse(record: [u8; RECORD_LEN]) -> io::Result<Report> {
    let [tag, value @ ..] = record;
    let value = i32::from_ne_bytes(value);
    let cleanup = |exit_code, timed_out, error: Option<&str>| {
        Ok(Report::CleanupEnded(CleanupOutcome {
            exit_code,
            timed_out,
            error: error.map(str::to_string),
        }))
    };
    match tag {
        STARTED => Ok(Report::Started {
            owns_cleanup: false,
        }),
        STARTED_OWNING_CLEANUP => Ok(Report::Started { owns_cleanup: true }),
        FAILED if value == 0 => Err(io::Error::other(NoReport::Unexplained)),
        FAILED => Err(io::Error::from_raw_os_error(value)),
        SERVICE_ENDED => Ok(Report::ServiceEnded { exit_code: value }),
        LOG_READY => Ok(Report::LogReady {
            header_len: u64::from(value.cast_unsigned()),
        }),
        CLEANUP_EXITED => cleanup(Some(value), false, None),
        CLEANUP_SIGNALED => cleanup(None, false, None),
        CLEANUP_TIMED_OUT => cleanup(None, true, None),
        CLEANUP_NOT_RUN => cleanup(
            None,
            false,
            Some("the containment shim could not run the cleanup"),
        ),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            NoReport::Malformed,
        )),
    }
}

/// What the supervisor asks of a shim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Request {
    /// The service's cleanup is the shim's, and the run's generation names the run in its log.
    Offer { run_generation: u64 },
    /// Stop the service's processes.
    Stop,
    /// The supervisor's end is closed or shut down for writing: it asks for nothing more.
    ///
    /// For a shim that owns the cleanup, this is the cue to run it, whether a live supervisor
    /// ended its requests once the run's probe ended or before the start report, or the
    /// supervisor or the run's task is gone.
    Closed,
}

/// The shim's end of the channel.
#[derive(Debug)]
pub(crate) struct ShimEnd {
    stream: UnixStream,
    /// The supervisor's request as far as it arrived.
    request: [u8; REQUEST_LEN],
    filled: usize,
}

impl ShimEnd {
    /// Takes ownership of `fd`, the shim's end, and marks it close-on-exec, so nothing the shim
    /// starts inherits it.
    ///
    /// # Errors
    ///
    /// Fails when `fd` is not open.
    ///
    /// # Safety
    ///
    /// Nothing else in the process may own `fd`.
    #[expect(
        unsafe_code,
        reason = "taking ownership of an fd breaks I/O safety if anything else owns it, so the \
                  caller vouches that nothing does"
    )]
    pub(crate) unsafe fn adopt(fd: RawFd) -> io::Result<Self> {
        // The fd is checked to be open before it is owned.
        #[expect(
            unsafe_code,
            reason = "`fcntl` takes a plain fd number, and on one that is not open it fails with \
                      `EBADF`"
        )]
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
        #[expect(
            unsafe_code,
            reason = "the fd is open, and the caller guarantees that nothing else owns it"
        )]
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        Self::new(stream)
    }

    /// Wraps `stream`, which the shim's main loop reads without blocking.
    fn new(stream: UnixStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            request: [0; REQUEST_LEN],
            filled: 0,
        })
    }

    /// The run generation of the supervisor's offer of the cleanup, if the supervisor queued one
    /// before it started the shim.
    pub(super) fn offer(&mut self) -> Option<u64> {
        match self.next_request() {
            Some(Request::Offer { run_generation }) => Some(run_generation),
            _ => None,
        }
    }

    /// The supervisor's next request, or `None` while none has arrived whole.
    ///
    /// It never blocks, and once the supervisor's end is closed it returns [`Request::Closed`]
    /// every time.
    /// It skips a request it does not know, as a newer supervisor may send.
    pub(crate) fn next_request(&mut self) -> Option<Request> {
        while let Some(rest @ [_, ..]) = self.request.get_mut(self.filled..) {
            match (&self.stream).read(rest) {
                Ok(0) => return Some(Request::Closed),
                Ok(read) => self.filled = self.filled.saturating_add(read),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return None,
                // A failed read means as much as a closed channel: the supervisor can no longer
                // ask for anything.
                Err(_) => return Some(Request::Closed),
            }
            if self.filled == REQUEST_LEN {
                self.filled = 0;
                let [tag, value @ ..] = self.request;
                match tag {
                    OFFER => {
                        return Some(Request::Offer {
                            run_generation: u64::from_ne_bytes(value),
                        });
                    }
                    STOP => return Some(Request::Stop),
                    _ => {}
                }
            }
        }
        None
    }

    /// Waits up to `timeout` for the supervisor to send something or close its end.
    pub(crate) fn wait(&self, timeout: Duration) {
        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

        let timeout = PollTimeout::try_from(timeout).unwrap_or(PollTimeout::MAX);
        let mut fds = [PollFd::new(self.stream.as_fd(), PollFlags::POLLIN)];
        // A failed or interrupted wait only makes the caller look sooner.
        let _ = poll(&mut fds, timeout);
    }

    /// Reports that the command started.
    pub(super) fn report_started(&self) {
        self.report(STARTED, 0);
    }

    /// Reports that the command started, under this shim as the owner of the cleanup.
    pub(crate) fn report_started_owning_cleanup(&self) {
        self.report(STARTED_OWNING_CLEANUP, 0);
    }

    /// Reports that the shim could not start the command, because of `cause` when it has an
    /// errno.
    pub(super) fn report_failure(&self, cause: Option<&io::Error>) {
        self.report(
            FAILED,
            cause.and_then(io::Error::raw_os_error).unwrap_or_default(),
        );
    }

    /// Reports that the service's processes are gone, with `exit_code`.
    pub(crate) fn report_service_ended(&self, exit_code: i32) {
        self.report(SERVICE_ENDED, exit_code);
    }

    /// Reports that the cleanup's log holds its header, `header_len` bytes long.
    ///
    /// A header too long for the record goes unreported, which leaves the log unmirrored.
    pub(crate) fn report_log_ready(&self, header_len: usize) {
        if let Ok(header_len) = u32::try_from(header_len) {
            self.report(LOG_READY, header_len.cast_signed());
        }
    }

    /// Reports how the cleanup ended.
    pub(crate) fn report_cleanup(&self, ending: &Ending) {
        match ending {
            Ending::Exited(code) => self.report(CLEANUP_EXITED, *code),
            Ending::Signaled(_) => self.report(CLEANUP_SIGNALED, 0),
            Ending::TimedOut(_) => self.report(CLEANUP_TIMED_OUT, 0),
            Ending::CannotRun(_) => self.report(CLEANUP_NOT_RUN, 0),
        }
    }

    /// Writes a report, which a supervisor that died no longer reads.
    fn report(&self, tag: u8, value: i32) {
        let [first, second, third, fourth] = value.to_ne_bytes();
        let record: [u8; RECORD_LEN] = [tag, first, second, third, fourth];
        // A write fails once the supervisor's end is closed, which leaves nobody to tell, since the
        // supervisor's terminal went with it.
        let _ = (&self.stream).write_all(&record);
    }

    /// Whether the channel reads an end of file: a stop request, or the supervisor's death.
    ///
    /// It never blocks.
    pub(super) fn stop_requested(&self) -> bool {
        let mut buf = [0; 16];
        loop {
            match (&self.stream).read(&mut buf) {
                Ok(0) => return true,
                // A supervisor that this shim does not own the cleanup for asks for nothing but
                // the stop, with its end of file.
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return false,
                // A failed read means as much as a closed channel: nothing can ask for the stop
                // any longer.
                Err(_) => return true,
            }
        }
    }

    /// Whether the supervisor's end is closed, as it is once the supervisor died, rather than only
    /// shut down for writing by a live supervisor that asked for the stop.
    ///
    /// Only a disconnected channel counts as closed.
    /// A write that fails otherwise, such as for want of buffer space, says nothing about the
    /// supervisor.
    pub(super) fn supervisor_closed(&self) -> bool {
        (&self.stream).write(&[0]).is_err_and(|err| {
            matches!(
                err.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::NotConnected
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::Duration;

    use color_eyre::eyre::{self, OptionExt as _};
    use similar_asserts::assert_eq;

    use super::{PendingStart, Report, Request, ShimEnd};
    use crate::cleanup::{CleanupOutcome, Ending};

    /// A channel and the shim's end of it, as the shim adopts it.
    fn channel() -> eyre::Result<(PendingStart, ShimEnd)> {
        let start = PendingStart::new(Path::new("/nonexistent/shim"))?;
        let shim = ShimEnd::new(UnixStream::from(start.shim.try_clone()?))?;
        Ok((start, shim))
    }

    /// A shim that cannot start the command fails the start with the command's own error, as a
    /// failed `exec` without the shim does.
    #[tokio::test]
    async fn a_failed_start_carries_its_errno() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        shim.report_failure(Some(&std::io::Error::from_raw_os_error(nix::libc::ENOENT)));

        let error = start.wait().await.err().ok_or_eyre("the start succeeded")?;
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(error.raw_os_error(), Some(nix::libc::ENOENT));
        Ok(())
    }

    /// A shim that exits without a report, as one from before the channel does on the unknown
    /// flag, fails the start.
    #[tokio::test]
    async fn a_shim_without_a_report_fails_the_start() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        drop(shim);

        let error = start.wait().await.err().ok_or_eyre("the start succeeded")?;
        assert_eq!(
            error.to_string(),
            "the containment shim exited without reporting whether the command started"
        );
        Ok(())
    }

    /// A report that arrives in pieces, across waits that a caller gave up on in between, is
    /// read whole.
    #[tokio::test]
    async fn a_report_split_across_abandoned_waits_is_read_whole() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        let mut lifecycle = start.into_lifecycle();
        let mut writer = &shim.stream;

        // The first part of a report, then a wait that the caller abandons, as a `select!` that
        // another branch wins does.
        let [first, rest @ ..] = nix::libc::ENOENT.to_ne_bytes();
        std::io::Write::write_all(&mut writer, &[super::FAILED, first])?;
        let abandoned = tokio::time::timeout(Duration::from_millis(50), lifecycle.report()).await;
        std::io::Write::write_all(&mut writer, &rest)?;
        let error = lifecycle
            .report()
            .await
            .err()
            .ok_or_eyre("the start succeeded")?;

        assert!(abandoned.is_err(), "a part of a report read as a report");
        assert_eq!(error.raw_os_error(), Some(nix::libc::ENOENT));
        Ok(())
    }

    /// The shim reads the supervisor's stop request, after which it can still write to the
    /// channel, and tells it from the supervisor's death, which closes the channel.
    #[tokio::test]
    async fn the_shim_tells_a_stop_request_from_the_supervisors_death() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        shim.report_started();
        let lifecycle = start.wait().await?;

        let requested_before = shim.stop_requested();
        lifecycle.request_stop(false);
        let requested = shim.stop_requested();
        let closed_after_request = shim.supervisor_closed();
        drop(lifecycle);

        assert!(!requested_before, "a running launch read as stopped");
        assert!(requested, "the stop request was not read");
        assert!(!closed_after_request, "a stop request read as a death");
        assert!(shim.supervisor_closed(), "a death read as a stop request");
        Ok(())
    }

    /// The environment variable that has [`stop_request_without_a_free_fd`] run, which
    /// [`a_stop_request_needs_no_free_fd`] sets only for its process of its own.
    const WITHOUT_A_FREE_FD: &str = "MICROMUX_TEST_STOP_REQUEST_WITHOUT_A_FREE_FD";

    /// A stop request takes no new fd, so it reaches the shim of a process that has none left,
    /// whose shim would otherwise run on until the supervisor's watchdog kills it.
    ///
    /// The process that runs out of descriptors is one of its own, so no other test runs short.
    #[test]
    fn a_stop_request_needs_no_free_fd() -> eyre::Result<()> {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "containment::lifecycle::tests::stop_request_without_a_free_fd",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(WITHOUT_A_FREE_FD, "1")
            .status()?;

        assert!(status.success(), "the stop request failed: {status}");
        Ok(())
    }

    /// Requests a stop in a process that has no descriptor left, and checks that the shim read
    /// it, as an end of file or, for a shim that owns the cleanup, as a stop request.
    ///
    /// It runs only in the process of [`a_stop_request_needs_no_free_fd`].
    #[tokio::test]
    async fn stop_request_without_a_free_fd() -> eyre::Result<()> {
        use rustix::process::{Resource, getrlimit, setrlimit};

        if std::env::var_os(WITHOUT_A_FREE_FD).is_none() {
            return Ok(());
        }
        let (start, shim) = channel()?;
        let lifecycle = start.into_lifecycle();
        let (owning_start, mut owning_shim) = channel()?;
        owning_shim.report_started_owning_cleanup();
        let owning = owning_start.wait().await?;

        // The descriptors below the lowest free one are all open, so a soft limit there leaves
        // no fd to take, as under `EMFILE`.
        let probe = std::fs::File::open("/dev/null")?;
        let lowest_free = probe.as_raw_fd();
        drop(probe);
        let limit = getrlimit(Resource::Nofile);
        setrlimit(
            Resource::Nofile,
            rustix::process::Rlimit {
                current: Some(u64::try_from(lowest_free)?),
                maximum: limit.maximum,
            },
        )?;
        let exhausted = std::fs::File::open("/dev/null").is_err();
        lifecycle.request_stop(false);
        owning.request_stop(true);

        assert!(exhausted, "a descriptor was still free");
        assert!(shim.stop_requested(), "the stop request was not read");
        assert_eq!(owning_shim.next_request(), Some(Request::Stop));
        Ok(())
    }

    /// A report the shim sent right before it exited is read after its reap, though the runtime
    /// never saw the channel become readable.
    #[tokio::test]
    async fn a_report_queued_before_the_exit_is_read_after_it() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        let mut lifecycle = start.into_lifecycle();
        shim.report_failure(Some(&std::io::Error::from_raw_os_error(nix::libc::ENOENT)));
        drop(shim);

        let error = lifecycle
            .report_after_exit()
            .err()
            .ok_or_eyre("the start succeeded")?;

        assert_eq!(error.raw_os_error(), Some(nix::libc::ENOENT));
        Ok(())
    }

    /// A shim that exited without a report reads as one, after its reap too.
    #[tokio::test]
    async fn no_report_after_the_exit_fails_the_start() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        let mut lifecycle = start.into_lifecycle();
        drop(shim);

        let error = lifecycle
            .report_after_exit()
            .err()
            .ok_or_eyre("the start succeeded")?;

        assert_eq!(
            error.to_string(),
            "the containment shim exited without reporting whether the command started"
        );
        Ok(())
    }

    /// A stop asked for before the shim reported still lets the report through.
    #[tokio::test]
    async fn a_report_after_the_stop_request_arrives() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        let mut lifecycle = start.into_lifecycle();

        lifecycle.request_stop(false);
        let requested = shim.stop_requested();
        shim.report_started();

        assert!(requested, "the stop request was not read");
        lifecycle.report().await?;
        Ok(())
    }

    /// The shim finds the offer that the supervisor queued before its start, with the run's
    /// generation, and a shim started without one finds none.
    #[tokio::test]
    async fn the_offer_reaches_the_shim_before_its_start() -> eyre::Result<()> {
        let (offered, mut offered_shim) = channel()?;
        offered.offer_cleanup(7)?;
        let (_plain, mut plain_shim) = channel()?;

        assert_eq!(offered_shim.offer(), Some(7));
        assert_eq!(plain_shim.offer(), None);
        Ok(())
    }

    /// A shim that owns the cleanup reports its start, the service's end, its log's header and
    /// the cleanup's end in turn, and the supervisor asks it to stop with a request that keeps the
    /// channel open, then ends its requests, after which the shim's reports still arrive.
    #[tokio::test]
    async fn an_owning_shim_and_its_supervisor_talk_in_records() -> eyre::Result<()> {
        let (start, mut shim) = channel()?;
        start.offer_cleanup(3)?;
        let offer = shim.offer();
        shim.report_started_owning_cleanup();
        let mut lifecycle = start.into_lifecycle();
        let started = lifecycle.report().await?;

        lifecycle.request_stop(true);
        let stop = shim.next_request();
        let idle = shim.next_request();
        shim.report_service_ended(143);
        let ended = lifecycle.report().await?;
        lifecycle.end_requests();
        let end = shim.next_request();
        shim.report_log_ready(42);
        shim.report_cleanup(&Ending::Exited(0));
        let log_ready = lifecycle.report().await?;
        let cleaned = lifecycle.report().await?;

        assert_eq!(offer, Some(3));
        assert_eq!(started, Report::Started { owns_cleanup: true });
        assert_eq!(stop, Some(Request::Stop));
        assert_eq!(idle, None, "the stop request closed the channel");
        assert_eq!(ended, Report::ServiceEnded { exit_code: 143 });
        assert_eq!(end, Some(Request::Closed));
        assert_eq!(log_ready, Report::LogReady { header_len: 42 });
        assert_eq!(
            cleaned,
            Report::CleanupEnded(CleanupOutcome {
                exit_code: Some(0),
                timed_out: false,
                error: None,
            })
        );
        // The end of the requests reads as such from then on.
        assert_eq!(shim.next_request(), Some(Request::Closed));
        Ok(())
    }

    /// The records keep their bytes, which a shim and a supervisor of different versions exchange
    /// after an upgrade: a tag byte, then the value in native byte order.
    #[tokio::test]
    async fn the_records_keep_their_bytes() -> eyre::Result<()> {
        let request = |tag: u8, value: u64| [&[tag][..], &value.to_ne_bytes()].concat();
        let report = |tag: u8, value: i32| [&[tag][..], &value.to_ne_bytes()].concat();
        let (start, shim) = channel()?;
        start.offer_cleanup(7)?;
        let lifecycle = start.into_lifecycle();

        lifecycle.request_stop(true);
        let mut requests = [0; 18];
        let requests_read = rustix::io::read(&shim.stream, &mut requests)?;
        shim.report_started();
        shim.report_started_owning_cleanup();
        shim.report_failure(Some(&std::io::Error::from_raw_os_error(nix::libc::ENOENT)));
        shim.report_service_ended(143);
        shim.report_log_ready(42);
        shim.report_cleanup(&Ending::Exited(124));
        shim.report_cleanup(&Ending::Signaled("SIGKILL".to_string()));
        shim.report_cleanup(&Ending::TimedOut(Duration::from_secs(1)));
        shim.report_cleanup(&Ending::CannotRun("gone".to_string()));
        let mut reports = [0; 45];
        let reports_read = rustix::io::read(&lifecycle.stream, &mut reports)?;

        assert_eq!(requests_read, requests.len());
        assert_eq!(requests.to_vec(), [request(1, 7), request(2, 0)].concat());
        assert_eq!(reports_read, reports.len());
        assert_eq!(
            reports.to_vec(),
            [
                report(1, 0),
                report(3, 0),
                report(2, nix::libc::ENOENT),
                report(4, 143),
                report(5, 42),
                report(6, 124),
                report(7, 0),
                report(8, 0),
                report(9, 0),
            ]
            .concat()
        );
        Ok(())
    }

    /// A cleanup past its timeout reports a timeout, never the 124 a cleanup can exit with
    /// itself, which reads as an exit code.
    #[tokio::test]
    async fn a_timeout_is_not_an_exit_with_124() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        let mut lifecycle = start.into_lifecycle();
        shim.report_cleanup(&Ending::TimedOut(Duration::from_secs(1)));
        shim.report_cleanup(&Ending::Exited(124));

        let timed_out = lifecycle.report().await?;
        let exited = lifecycle.report().await?;

        assert_eq!(
            timed_out,
            Report::CleanupEnded(CleanupOutcome {
                exit_code: None,
                timed_out: true,
                error: None,
            })
        );
        assert_eq!(
            exited,
            Report::CleanupEnded(CleanupOutcome {
                exit_code: Some(124),
                timed_out: false,
                error: None,
            })
        );
        Ok(())
    }
}
