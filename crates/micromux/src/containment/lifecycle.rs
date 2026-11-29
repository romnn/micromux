//! The lifecycle channel between the supervisor and the shim of one contained launch.
//!
//! Each launch gets an anonymous Unix stream socket pair.
//! The shim gets its end as the fd that [`FLAG`] names, and the supervisor keeps the other end
//! until it reaped the shim.
//!
//! Two things travel over it, one each way:
//!
//! - The shim reports once whether it started the command: a [`RECORD_LEN`]-byte record that says
//!   `Started`, or `Failed` with the errno of the step that failed.
//!   Only the shim sees whether the command's `exec` succeeded, so the supervisor publishes a
//!   start only after `Started`, and a command the shim cannot run fails to start as it does
//!   without containment.
//! - The supervisor asks for the stop by shutting down its end for writing, which the shim reads
//!   as an end of file.
//!   A supervisor that dies closes its end, which the shim reads the same way.
//!   Either way the shim stops the service's processes itself, so it is the only sender of their
//!   stop signal.
//!
//! The shim tells a stop request from the supervisor's death by writing to the channel: a write
//! fails once the supervisor's end is closed, and succeeds while a live supervisor only shut it
//! down for writing.
//! Such a write raises no `SIGPIPE`, which Rust programs ignore from the start.

use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use nix::libc;

/// The shim flag that names the fd of the shim's end.
pub(super) const FLAG: &str = "--lifecycle-fd";

/// How long the supervisor waits for the shim's report before it fails the start.
///
/// A shim reports within milliseconds, right after it started the command; the bound only keeps a
/// wedged shim from holding up the scheduler.
const REPORT_TIMEOUT: Duration = Duration::from_secs(10);

/// The length of the shim's report: a tag byte and a native-endian `i32` errno.
const RECORD_LEN: usize = 5;

/// The tag of a report that the command started.
const STARTED: u8 = 1;

/// The tag of a report that the shim could not start the command.
const FAILED: u8 = 2;

/// Why the shim gave no usable report.
#[derive(Debug, thiserror::Error)]
enum NoReport {
    #[error("the containment shim exited without reporting whether the command started")]
    Ended,
    #[error("the containment shim did not report whether the command started within {0:?}")]
    TimedOut(Duration),
    #[error("the containment shim could not start the command")]
    Unexplained,
    #[error("the containment shim sent a malformed report")]
    Malformed,
}

/// The supervisor's side of a launch whose shim has not reported yet; it holds the shim's end
/// too, until the shim was spawned.
#[derive(Debug)]
pub(crate) struct PendingStart {
    supervisor: UnixStream,
    shim: OwnedFd,
}

impl PendingStart {
    /// Creates the channel, both of whose ends are close-on-exec.
    ///
    /// macOS sets the flag only after it created the pair, so a fork in another thread right then
    /// inherits both ends, which every child micromux starts closes or marks at once, see
    /// [`crate::child_process`].
    pub(crate) fn new() -> io::Result<Self> {
        let (supervisor, shim) = UnixStream::pair()?;
        // Set while both ends are open, since macOS refuses socket options on a socket whose peer
        // is gone, as it is once a shim exited without a report.
        supervisor.set_read_timeout(Some(REPORT_TIMEOUT))?;
        Ok(Self {
            supervisor,
            shim: shim.into(),
        })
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
    /// Until it does, a shim that exits without a report leaves [`Self::wait`] waiting out
    /// [`REPORT_TIMEOUT`] instead of reading an end of file.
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

    /// Waits for the spawned shim's report, up to [`REPORT_TIMEOUT`], and returns the handle that
    /// asks it to stop once it started the command.
    ///
    /// It blocks the calling thread.
    ///
    /// # Errors
    ///
    /// Returns the error with which the shim could not start the command, such as
    /// [`io::ErrorKind::NotFound`] for a missing program or interpreter, or an error saying that
    /// the shim gave no report.
    /// A shim from before the lifecycle channel rejects [`FLAG`] and exits without one.
    pub(crate) fn wait(self) -> io::Result<StopHandle> {
        let mut supervisor = self.into_supervisor();
        let mut record = [0; RECORD_LEN];
        supervisor.read_exact(&mut record).map_err(no_report)?;
        started(record)?;
        Ok(StopHandle(supervisor))
    }

    /// Waits for the spawned shim's report like [`Self::wait`], without blocking a thread and
    /// without its timeout, which the caller bounds by dropping the future.
    ///
    /// Dropping the future closes the supervisor's end with it.
    ///
    /// # Errors
    ///
    /// The same as [`Self::wait`], but for the timeout.
    pub(crate) async fn wait_async(self) -> io::Result<StopHandle> {
        use tokio::io::AsyncReadExt as _;

        let supervisor = self.into_supervisor();
        // A nonblocking socket never waits out the read timeout set in `new`.
        supervisor.set_nonblocking(true)?;
        let mut supervisor = tokio::net::UnixStream::from_std(supervisor)?;
        let mut record = [0; RECORD_LEN];
        supervisor
            .read_exact(&mut record)
            .await
            .map_err(no_report)?;
        started(record)?;
        Ok(StopHandle(supervisor.into_std()?))
    }

    /// The supervisor's end, once the supervisor's copy of the shim's end is dropped, so the
    /// shim's exit can read as an end of file.
    fn into_supervisor(self) -> UnixStream {
        let Self { supervisor, shim } = self;
        drop(shim);
        supervisor
    }
}

/// The error for a report that could not be read.
fn no_report(err: io::Error) -> io::Error {
    match err.kind() {
        io::ErrorKind::UnexpectedEof => io::Error::other(NoReport::Ended),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            io::Error::new(io::ErrorKind::TimedOut, NoReport::TimedOut(REPORT_TIMEOUT))
        }
        _ => err,
    }
}

/// Whether the shim's report `record` says that it started the command.
fn started(record: [u8; RECORD_LEN]) -> io::Result<()> {
    let [tag, errno @ ..] = record;
    match (tag, i32::from_ne_bytes(errno)) {
        (STARTED, _) => Ok(()),
        (FAILED, 0) => Err(io::Error::other(NoReport::Unexplained)),
        (FAILED, errno) => Err(io::Error::from_raw_os_error(errno)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            NoReport::Malformed,
        )),
    }
}

/// The supervisor's end of a started launch's channel, which asks the shim to stop the service.
///
/// The supervisor holds it until it reaped the shim: dropping it earlier reads to the shim as the
/// supervisor's death, after which the shim runs the service's cleanup itself.
#[derive(Debug)]
pub(crate) struct StopHandle(UnixStream);

impl StopHandle {
    /// Asks the shim to stop the service's processes: their stop signal, the grace period, then
    /// `SIGKILL`.
    pub(crate) fn request_stop(&self) {
        // A shim that already exited has nothing left to stop.
        if let Err(err) = self.0.shutdown(std::net::Shutdown::Write) {
            tracing::debug!(?err, "the containment shim is gone before its stop request");
        }
    }
}

/// The shim's end of the channel.
#[derive(Debug)]
pub(super) struct ShimEnd(UnixStream);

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
    pub(super) unsafe fn adopt(fd: RawFd) -> io::Result<Self> {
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
        Ok(Self(stream))
    }

    /// Reports that the command started.
    pub(super) fn report_started(&self) {
        self.report(STARTED, 0);
    }

    /// Reports that the shim could not start the command, because of `cause` when it has an
    /// errno.
    pub(super) fn report_failure(&self, cause: Option<&io::Error>) {
        self.report(
            FAILED,
            cause.and_then(io::Error::raw_os_error).unwrap_or_default(),
        );
    }

    /// Writes the report, which a supervisor that died no longer reads.
    fn report(&self, tag: u8, errno: i32) {
        let [first, second, third, fourth] = errno.to_ne_bytes();
        let record: [u8; RECORD_LEN] = [tag, first, second, third, fourth];
        if let Err(err) = (&self.0).write_all(&record) {
            eprintln!("micromux shim: cannot report the start to the supervisor: {err}");
        }
    }

    /// Whether the channel reads an end of file: a stop request, or the supervisor's death.
    ///
    /// It never blocks.
    pub(super) fn stop_requested(&self) -> bool {
        let mut buf = [0; 16];
        loop {
            match (&self.0).read(&mut buf) {
                Ok(0) => return true,
                // The supervisor writes nothing but its end of file.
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
        (&self.0).write(&[0]).is_err_and(|err| {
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
    use std::os::unix::net::UnixStream;

    use color_eyre::eyre::{self, OptionExt as _};
    use similar_asserts::assert_eq;

    use super::{PendingStart, ShimEnd};

    /// A channel and the shim's end of it, as the shim adopts it.
    fn channel() -> eyre::Result<(PendingStart, ShimEnd)> {
        let start = PendingStart::new()?;
        let shim = ShimEnd::new(UnixStream::from(start.shim.try_clone()?))?;
        Ok((start, shim))
    }

    /// A shim that cannot start the command fails the start with the command's own error, as a
    /// failed `exec` without the shim does.
    #[test]
    fn a_failed_start_carries_its_errno() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        shim.report_failure(Some(&std::io::Error::from_raw_os_error(nix::libc::ENOENT)));

        let error = start.wait().err().ok_or_eyre("the start succeeded")?;
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(error.raw_os_error(), Some(nix::libc::ENOENT));
        Ok(())
    }

    /// The asynchronous wait reads the same reports as the blocking one: a failed start with its
    /// errno, and a start whose handle then asks the shim to stop.
    #[tokio::test]
    async fn the_async_wait_reads_the_same_reports() -> eyre::Result<()> {
        let (failed, failed_shim) = channel()?;
        failed_shim.report_failure(Some(&std::io::Error::from_raw_os_error(nix::libc::ENOENT)));
        let error = failed
            .wait_async()
            .await
            .err()
            .ok_or_eyre("the start succeeded")?;

        let (started, started_shim) = channel()?;
        started_shim.report_started();
        let stop = started.wait_async().await?;
        stop.request_stop();

        assert_eq!(error.raw_os_error(), Some(nix::libc::ENOENT));
        assert!(
            started_shim.stop_requested(),
            "the stop request was not read"
        );
        Ok(())
    }

    /// A shim that exits without a report, as one from before the channel does on the unknown
    /// flag, fails the start.
    #[test]
    fn a_shim_without_a_report_fails_the_start() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        drop(shim);

        let error = start.wait().err().ok_or_eyre("the start succeeded")?;
        assert_eq!(
            error.to_string(),
            "the containment shim exited without reporting whether the command started"
        );
        Ok(())
    }

    /// The shim reads the supervisor's stop request, after which it can still write to the
    /// channel, and tells it from the supervisor's death, which closes the channel.
    #[test]
    fn the_shim_tells_a_stop_request_from_the_supervisors_death() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        shim.report_started();
        let stop = start.wait()?;

        let requested_before = shim.stop_requested();
        stop.request_stop();
        let requested = shim.stop_requested();
        let closed_after_request = shim.supervisor_closed();
        drop(stop);

        assert!(!requested_before, "a running launch read as stopped");
        assert!(requested, "the stop request was not read");
        assert!(!closed_after_request, "a stop request read as a death");
        assert!(shim.supervisor_closed(), "a death read as a stop request");
        Ok(())
    }
}
