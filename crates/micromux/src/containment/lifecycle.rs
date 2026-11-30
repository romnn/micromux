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
use std::path::Path;

use nix::libc;

/// The shim flag that names the fd of the shim's end.
pub(super) const FLAG: &str = "--lifecycle-fd";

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

    /// Waits for the spawned shim's report, without blocking a thread and without a timeout,
    /// which the caller bounds by dropping the future, and returns the supervisor's end.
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

/// The supervisor's end of a contained launch's channel, which reads the shim's report and asks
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
    /// Waits for the shim's report, and returns whether the shim started the command.
    ///
    /// It is cancel safe: a report that arrives across several calls is read whole.
    ///
    /// # Errors
    ///
    /// Returns the error with which the shim could not start the command, such as
    /// [`io::ErrorKind::NotFound`] for a missing program or interpreter, or an error saying that
    /// the shim gave no report.
    /// A shim from before the lifecycle channel rejects [`FLAG`] and exits without one.
    pub(crate) async fn report(&mut self) -> io::Result<()> {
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
        started(self.record)
    }

    /// Reads what is left of the shim's report without waiting, once the shim was reaped, and
    /// returns whether the shim started the command.
    ///
    /// A reaped shim sent all it ever will, so this reads until the report is whole or nothing is
    /// queued, which reads as no report.
    /// It reads the socket itself, since the runtime's readiness may not know of data that arrived
    /// just before the shim's exit.
    ///
    /// # Errors
    ///
    /// The same as [`Self::report`].
    pub(crate) fn report_after_exit(&mut self) -> io::Result<()> {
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
        started(self.record)
    }

    /// Asks the shim to stop the service's processes: their stop signal, the grace period, then
    /// `SIGKILL`.
    ///
    /// It shuts the channel down for writing only, so a report the shim sends later still
    /// arrives.
    pub(crate) fn request_stop(&self) {
        // The shutdown takes no new fd, so it reaches the shim even when the process has none
        // left.
        // A shim that already exited has nothing left to stop.
        if let Err(err) = rustix::net::shutdown(&self.stream, rustix::net::Shutdown::Write) {
            tracing::debug!(?err, "the containment shim is gone before its stop request");
        }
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
    use std::os::fd::AsRawFd as _;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::Duration;

    use color_eyre::eyre::{self, OptionExt as _};
    use similar_asserts::assert_eq;

    use super::{PendingStart, ShimEnd};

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
        let ShimEnd(stream) = &shim;
        let mut writer = stream;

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
        lifecycle.request_stop();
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
    /// it.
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
        lifecycle.request_stop();

        assert!(exhausted, "a descriptor was still free");
        assert!(shim.stop_requested(), "the stop request was not read");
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

        lifecycle.request_stop();
        let requested = shim.stop_requested();
        shim.report_started();

        assert!(requested, "the stop request was not read");
        lifecycle.report().await?;
        Ok(())
    }
}
