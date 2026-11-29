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

    /// Passes the shim's end to the shim that `command` starts where `command` has a fork hook,
    /// whose marking would close the end otherwise.
    ///
    /// A command without one is spawned through [`Self::spawn_inheriting`] alone.
    pub(crate) fn pass_through_hook(&self, command: &mut std::process::Command) {
        if cfg!(feature = "mark-fds-on-every-spawn") {
            crate::child_process::pass_fd(command, self.shim_fd());
        }
    }

    /// Runs `spawn` with the shim's end inheritable, for a launch through `posix_spawn`, which
    /// runs no hook in the child.
    ///
    /// Another thread that forks meanwhile inherits the end as well, which every child micromux
    /// starts closes or marks at once, see [`crate::child_process`].
    /// Until it does, a shim that exits without a report leaves [`Self::wait`] waiting out
    /// [`REPORT_TIMEOUT`] instead of reading an end of file.
    pub(crate) fn spawn_inheriting<T>(
        &self,
        spawn: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        rustix::io::fcntl_setfd(&self.shim, rustix::io::FdFlags::empty())?;
        let spawned = spawn();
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
        let Self {
            mut supervisor,
            shim,
        } = self;
        // The shim holds the only other copy of its end now, so its exit is an end of file.
        drop(shim);
        supervisor.set_read_timeout(Some(REPORT_TIMEOUT))?;
        let mut record = [0; RECORD_LEN];
        supervisor
            .read_exact(&mut record)
            .map_err(|err| match err.kind() {
                io::ErrorKind::UnexpectedEof => io::Error::other(NoReport::Ended),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                    io::Error::new(io::ErrorKind::TimedOut, NoReport::TimedOut(REPORT_TIMEOUT))
                }
                _ => err,
            })?;
        let [tag, errno @ ..] = record;
        match (tag, i32::from_ne_bytes(errno)) {
            (STARTED, _) => Ok(StopHandle(supervisor)),
            (FAILED, 0) => Err(io::Error::other(NoReport::Unexplained)),
            (FAILED, errno) => Err(io::Error::from_raw_os_error(errno)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                NoReport::Malformed,
            )),
        }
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

    /// Calls `stop` from a thread of its own once the channel reads an end of file: a stop
    /// request, or the supervisor's death.
    ///
    /// # Errors
    ///
    /// Fails when the thread cannot start.
    pub(super) fn on_stop(&self, stop: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let mut reader = self.0.try_clone()?;
        std::thread::Builder::new()
            .name("lifecycle".to_string())
            .spawn(move || {
                let mut buf = [0; 1];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        // The supervisor writes nothing but its end of file.
                        Ok(_) => {}
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                        // A failed read means as much as a closed channel: nothing can ask for
                        // the stop any longer.
                        Err(_) => break,
                    }
                }
                stop();
            })?;
        Ok(())
    }

    /// Whether the supervisor's end is closed, as it is once the supervisor died, rather than only
    /// shut down for writing by a live supervisor that asked for the stop.
    pub(super) fn supervisor_closed(&self) -> bool {
        (&self.0).write(&[0]).is_err()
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
        let shim = ShimEnd(UnixStream::from(start.shim.try_clone()?));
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

    /// The shim tells the supervisor's stop request, after which it can still write to the
    /// channel, from the supervisor's death, which closes it.
    #[test]
    fn the_shim_tells_a_stop_request_from_the_supervisors_death() -> eyre::Result<()> {
        let (start, shim) = channel()?;
        shim.report_started();
        let stop = start.wait()?;
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        shim.on_stop(move || {
            let _ = stopped_tx.send(());
        })?;

        stop.request_stop();
        stopped_rx.recv_timeout(std::time::Duration::from_secs(10))?;
        let closed_after_request = shim.supervisor_closed();
        drop(stop);

        assert!(!closed_after_request, "a stop request read as a death");
        assert!(shim.supervisor_closed(), "a death read as a stop request");
        Ok(())
    }
}
