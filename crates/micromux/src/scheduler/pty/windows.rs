//! The Windows side of a PTY service: blocking portable-pty I/O, the spawn through portable-pty,
//! the owner of the service's process, which the launch's thread stays and which waits for it,
//! closes its job and cleans up after it, and the run's handle on the process, which stops it
//! through the backend.

use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::owner::Finish;
use super::{ChildEvent, Error, LogReaderHandle, PTY_HANGUP_AFTER_ESCALATION, PtyWriter};
use crate::containment::Report;
use crate::scheduler::ServiceID;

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

/// What a launch prepares before its child exists, which Windows needs none of: the launch's
/// thread stays the child's owner, see [`spawn_child`].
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

/// Starts the launch's program on the PTY through portable-pty, and takes it over at once: the
/// launch's thread stays its owner.
///
/// No launch is contained on Windows, so the launch's lifecycle channel is always `None`.
pub(super) fn spawn_child(
    slave: &PtySlave,
    spawn: super::Spawn<'_>,
) -> Result<super::SpawnedChild, Error> {
    let super::Spawn {
        program,
        args,
        working_dir,
        env,
        start,
        registrations: Registrations,
        fence,
        cleanup,
        service_id,
        run_id,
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
    let PtySlave(slave) = slave;
    let mut child = slave
        .spawn_command(cmd)
        .map_err(|err| Error::operation("failed to spawn in pty", err))?;
    let pid = child.process_id();
    tracing::debug!(
        service_id,
        run_id = run_id.get(),
        pid,
        "spawned the service's process"
    );
    let job = match attach_job(child.as_ref()) {
        Ok(job) => job,
        Err(err) => {
            // A child that cannot be contained is terminated.
            if let Err(kill) = child.kill() {
                tracing::warn!(
                    ?kill,
                    pid,
                    "failed to kill a process that cannot be contained"
                );
            }
            return Err(err);
        }
    };
    let (requests_tx, requests) = std::sync::mpsc::channel();
    let (reports, reports_rx) = tokio::sync::mpsc::unbounded_channel();
    Ok(super::SpawnedChild {
        child: RunChild {
            killer: child.clone_killer(),
            pid,
            requests: Some(requests_tx),
            reports: reports_rx,
            running: true,
        },
        owner: Some(Owner {
            child,
            job,
            requests,
            finish: Finish {
                cleanup,
                fence,
                reports,
            },
        }),
    })
}

/// What the run's task asks of its child's owner, which is nothing but the end of its requests:
/// the end of the run's probe, or the loss of the task.
pub(super) enum Request {}

/// The owner of a run's process, which waits for it, closes its job, and runs the run's cleanup.
pub(super) struct Owner {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    /// The kill-on-close job holding the child's process tree.
    job: ProcessJob,
    requests: std::sync::mpsc::Receiver<Request>,
    finish: Finish,
}

impl Owner {
    /// Owns the process until it exited and the run's cleanup ended.
    pub(super) fn run(self) {
        let Self {
            mut child,
            job,
            requests,
            finish,
        } = self;
        let exit_code = match child.wait() {
            Ok(status) => i32::try_from(status.exit_code()).unwrap_or(i32::MAX),
            Err(err) => {
                tracing::error!(?err, pid = child.process_id(), "failed to wait for process");
                -1
            }
        };
        // Closing the job terminates what the process left behind, before the cleanup starts.
        drop(job);
        finish.run(exit_code, &requests);
    }
}

/// The run's task's handle on its process, which the launch's thread owns.
pub(super) struct RunChild {
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    pid: Option<u32>,
    /// The requests to the owner, until the run's task ended them.
    requests: Option<std::sync::mpsc::Sender<Request>>,
    reports: tokio::sync::mpsc::UnboundedReceiver<Report>,
    /// Whether the process may still run, until its owner reported anything.
    running: bool,
}

impl RunChild {
    pub(super) fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Does nothing, since no launch is contained on Windows.
    #[expect(
        clippy::unused_self,
        clippy::needless_pass_by_value,
        reason = "the Unix child of a contained run takes its channel, which no launch here has; \
                  one signature keeps the caller portable"
    )]
    pub(super) fn attach(&mut self, lifecycle: crate::containment::Lifecycle) {
        match lifecycle {}
    }

    /// Waits for the owner's next report, and else its end, which reads as the exit, with the exit
    /// code it reported before, or -1 for an owner that reported none.
    ///
    /// It is cancel safe.
    pub(super) async fn next(&mut self, _report: bool) -> ChildEvent {
        let received = self.reports.recv().await;
        self.running = false;
        match received {
            Some(report) => ChildEvent::Reported(Ok(report)),
            None => ChildEvent::Exited(-1),
        }
    }

    /// No launch here has a report to read after its exit.
    #[expect(
        clippy::unused_self,
        reason = "the Unix child of a contained run reads its shim's report; one signature keeps \
                  the caller portable"
    )]
    pub(super) fn report_after_exit(&mut self) -> Option<io::Result<Report>> {
        None
    }

    /// Terminates the process at once, since Windows has no graceful stop signal, and returns
    /// when the terminal hangs up should the process still be there.
    pub(super) fn stop(
        &mut self,
        service_id: &ServiceID,
        _grace: Duration,
        _stop_signal: crate::spec::StopSignal,
        _shim_owns_cleanup: bool,
    ) -> Option<tokio::time::Instant> {
        // Windows terminates through the backend, so naming a signal here would report
        // one that is never delivered.
        tracing::info!(pid = self.pid, service_id, "terminating process");
        self.kill();
        let now = tokio::time::Instant::now();
        now.checked_add(PTY_HANGUP_AFTER_ESCALATION)
    }

    /// Ends the run's requests, which the owner takes as its cue to run the cleanup, once the
    /// run's probe ended.
    pub(super) fn end_requests(&mut self) {
        drop(self.requests.take());
    }

    /// Takes nothing: the owner keeps the fence until the cleanup ended.
    #[expect(
        clippy::unused_self,
        reason = "the Unix child of a contained run hands its fence over; one signature keeps the \
                  caller portable"
    )]
    pub(super) fn take_fence(&mut self) -> Option<std::fs::File> {
        None
    }

    /// Terminates the process through the backend handle.
    fn kill(&mut self) {
        if self.running
            && let Err(err) = self.killer.kill()
        {
            tracing::warn!(?err, pid = self.pid, "failed to kill process");
        }
    }
}

impl Drop for RunChild {
    /// Terminates a process that is still running once its task is lost; its owner then closes
    /// its job, which terminates the rest of its tree, and runs its cleanup.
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

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use color_eyre::eyre::{self, OptionExt as _};
    use similar_asserts::assert_eq;

    use super::{Finish, Owner, Report, attach_job};
    use crate::test_util::{service_config, spanned_string};

    const SERVICE_HELPER: &str = "scheduler::pty::windows::tests::service_helper";
    const LEFTOVER_HELPER: &str = "scheduler::pty::windows::tests::leftover_helper";
    const GATE_ENV: &str = "MICROMUX_PTY_TEST_GATE";
    const HELD_FILE_ENV: &str = "MICROMUX_PTY_TEST_HELD_FILE";
    const READY_FILE_ENV: &str = "MICROMUX_PTY_TEST_READY_FILE";
    const HELPER_TIMEOUT: Duration = Duration::from_secs(30);

    fn required_path(name: &str) -> eyre::Result<PathBuf> {
        std::env::var_os(name)
            .map(PathBuf::from)
            .ok_or_else(|| eyre::eyre!("missing {name}"))
    }

    fn helper_command(test: &str) -> eyre::Result<Command> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args([
                "--ignored",
                "--exact",
                test,
                "--nocapture",
                "--test-threads=1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Ok(command)
    }

    /// Waits up to [`HELPER_TIMEOUT`] for `path` to exist.
    fn wait_for(path: &std::path::Path) -> eyre::Result<()> {
        let deadline = Instant::now() + HELPER_TIMEOUT;
        while !path.exists() {
            eyre::ensure!(Instant::now() < deadline, "{} never came", path.display());
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    /// Stands in for a service: once its job holds it, it starts a process that it leaves behind,
    /// and exits as soon as that process holds its file.
    #[test]
    #[ignore = "spawned by the_service_job_closes_before_the_cleanup_starts"]
    fn service_helper() -> eyre::Result<()> {
        wait_for(&required_path(GATE_ENV)?)?;
        let leftover = helper_command(LEFTOVER_HELPER)?.spawn()?;
        wait_for(&required_path(READY_FILE_ENV)?)?;
        drop(leftover);
        Ok(())
    }

    /// Stands in for what a service leaves behind: it holds its file exclusively until it is
    /// killed.
    #[test]
    #[ignore = "spawned by service_helper"]
    fn leftover_helper() -> eyre::Result<()> {
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(required_path(HELD_FILE_ENV)?)?;
        std::fs::write(required_path(READY_FILE_ENV)?, b"ready")?;
        std::thread::sleep(Duration::from_mins(5));
        drop(held);
        Ok(())
    }

    /// The owner of a run's process closes the service's job, which kills what the service left
    /// behind, before it prepares the cleanup, which waits for the end of the run's requests.
    #[test]
    fn the_service_job_closes_before_the_cleanup_starts() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let gate = directory.path().join("start");
        let held = directory.path().join("held");
        let ready = directory.path().join("ready");
        let cleaned = directory.path().join("cleaned");
        let mut config = service_config("svc", ("cmd", &["/C", "exit 0"]));
        config.working_dir = Some(spanned_string(&directory.path().to_string_lossy()));
        config.cleanup = Some(crate::config::Cleanup {
            command: (
                spanned_string("cmd"),
                vec![
                    spanned_string("/C"),
                    spanned_string("echo cleaned> cleaned"),
                ],
            ),
            timeout: Duration::from_secs(10),
        });
        let service = crate::service::Service::new("svc", directory.path(), config)?;
        let spec = service
            .spec
            .cleanup
            .clone()
            .ok_or_eyre("the service has no cleanup")?;

        // The service starts what it leaves behind only once the job holds it, so that inherits
        // the job.
        let mut child = helper_command(SERVICE_HELPER)?
            .env(GATE_ENV, &gate)
            .env(HELD_FILE_ENV, &held)
            .env(READY_FILE_ENV, &ready)
            .spawn()?;
        let job = match attach_job(&child) {
            Ok(job) => job,
            Err(err) => {
                child.kill()?;
                child.wait()?;
                return Err(err.into());
            }
        };
        std::fs::write(&gate, b"go")?;
        let (requests_tx, requests) = std::sync::mpsc::channel();
        let (reports, mut reports_rx) = tokio::sync::mpsc::unbounded_channel();
        let owner = Owner {
            child: Box::new(child),
            job,
            requests,
            finish: Finish {
                cleanup: Some(crate::cleanup::Cleanup {
                    spec,
                    run_generation: 1,
                    stop_signal: crate::spec::StopSignal::default(),
                    environment: std::collections::HashMap::new(),
                    working_dir: service.spawn_working_directory()?,
                }),
                fence: None,
                reports,
            },
        };
        let owning = std::thread::spawn(move || owner.run());

        // The service exits once what it left behind holds its file, and the owner reports that.
        let ended = reports_rx.blocking_recv();
        // The owner prepares the cleanup only once the run's requests ended, which they have not:
        // the file goes free meanwhile, as the job's closure killed its holder.
        let deadline = Instant::now() + HELPER_TIMEOUT;
        let mut released = false;
        while !released && Instant::now() < deadline {
            released = std::fs::remove_file(&held).is_ok();
            std::thread::sleep(Duration::from_millis(10));
        }
        let cleaned_early = cleaned.exists();
        drop(requests_tx);
        let cleanup = reports_rx.blocking_recv();
        owning
            .join()
            .map_err(|_| eyre::eyre!("the owner's thread panicked"))?;

        assert_eq!(ended, Some(Report::ServiceEnded { exit_code: 0 }));
        assert!(released, "the job was still open while the cleanup waited");
        assert!(
            !cleaned_early,
            "the cleanup ran before the run's requests ended"
        );
        assert!(
            matches!(&cleanup, Some(Report::CleanupEnded(outcome)) if outcome.succeeded()),
            "{cleanup:?}"
        );
        Ok(())
    }
}
