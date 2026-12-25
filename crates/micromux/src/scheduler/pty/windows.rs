//! The Windows side of a PTY service: blocking portable-pty I/O, the spawn through portable-pty,
//! and the owner of the service's process, which the launch's thread stays and which terminates
//! its job, waits for it, and cleans up after it.

use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use super::owner::{Direct, EXIT_POLL_INTERVAL, Finish, OwnerEnd, Progress, Request};
use super::{ChildEvent, Error, LogReaderHandle, PTY_READ_BYTES, PtyRead, PtyWriter};
use crate::containment::{Report, StopPolicy};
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

/// Reads the service's output, which a thread of its own takes from portable-pty's blocking reads,
/// since those cannot wait for a limited time.
pub(super) struct PtyOutputReader(mpsc::Receiver<io::Result<Vec<u8>>>);

impl PtyOutputReader {
    pub(super) fn new(
        master: &(dyn portable_pty::MasterPty + Send),
    ) -> Result<(Self, LogReaderHandle), Error> {
        let mut reader = master
            .try_clone_reader()
            .map_err(|err| Error::operation("failed to clone pty reader", err))?;
        // Holds one chunk back, so a service that floods its terminal still waits for the reader.
        let (sender, chunks) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut buf = [0u8; PTY_READ_BYTES];
            loop {
                let chunk = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => Ok(buf.get(..n).unwrap_or_default().to_vec()),
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => Err(err),
                };
                let failed = chunk.is_err();
                if sender.send(chunk).is_err() || failed {
                    break;
                }
            }
        });
        Ok((
            Self(chunks),
            LogReaderHandle {
                cancellation: PtyCancellation::new(),
            },
        ))
    }

    /// Reads what the service wrote, waiting for it at most `quiet` when given.
    pub(super) fn read(
        &mut self,
        buf: &mut [u8; PTY_READ_BYTES],
        quiet: Option<Duration>,
    ) -> io::Result<PtyRead> {
        let received = match quiet {
            Some(quiet) => self.0.recv_timeout(quiet),
            None => self.0.recv().map_err(Into::into),
        };
        let chunk = match received {
            Ok(chunk) => chunk?,
            Err(mpsc::RecvTimeoutError::Timeout) => return Ok(PtyRead::Quiet),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(PtyRead::Ended),
        };
        // The thread reads into a buffer of the same size.
        let n = chunk.as_slice().read(buf)?;
        Ok(NonZeroUsize::new(n).map_or(PtyRead::Ended, PtyRead::Output))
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

/// What a contained launch registers before its shim exists, which Windows, where no launch is
/// contained, needs none of.
pub(super) struct Registrations;

impl Registrations {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the Unix registrations are fallible; one constructor keeps the caller portable"
    )]
    pub(super) fn new() -> io::Result<Self> {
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
/// No launch is contained on Windows, so the launch's contained inputs are always `None`.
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
    if let Some(super::Contained {
        start,
        registrations: Registrations,
    }) = contained
    {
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
    let super::owner::Channel { handle, owner } = super::owner::channel(pid);
    Ok(super::SpawnedChild {
        child: RunChild(handle),
        owner: Some(Owner {
            child,
            job,
            task: owner,
            finish: Finish { cleanup, fence },
        }),
    })
}

/// The owner of a run's process, which waits for it, closes its job, and runs the run's cleanup.
pub(super) struct Owner {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    /// The kill-on-close job holding the child's process tree.
    job: ProcessJob,
    /// The requests from the run's task, and the reports to it.
    task: OwnerEnd,
    finish: Finish,
}

impl Owner {
    /// Owns the process until it exited and the run's cleanup ended.
    ///
    /// Windows has no graceful stop, so a stop closes the job, which terminates the whole process
    /// tree at once, and so does the loss of the run's task.
    /// The job closes before the wait for the process goes on, so a process whose exit hangs, as
    /// on I/O that does not complete, holds up none of the rest of its tree.
    pub(super) fn run(self) {
        let Self {
            mut child,
            job,
            task,
            finish,
        } = self;
        let mut job = Some(job);
        let mut task_gone = false;
        let exit_code = loop {
            if exited(child.as_ref()) {
                break match child.wait() {
                    Ok(status) => status.exit_code().cast_signed(),
                    Err(err) => {
                        tracing::error!(
                            ?err,
                            pid = child.process_id(),
                            "failed to wait for process"
                        );
                        -1
                    }
                };
            }
            if task_gone {
                std::thread::sleep(EXIT_POLL_INTERVAL);
                continue;
            }
            match task.requests.recv_timeout(EXIT_POLL_INTERVAL) {
                Ok(Request::Stop(StopPolicy { grace, .. })) => {
                    // Windows terminates through the job, so naming a signal here would report
                    // one that is never delivered, and there is no grace period to wait out.
                    tracing::info!(
                        pid = child.process_id(),
                        ?grace,
                        "terminating process without a grace period"
                    );
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => task_gone = true,
            }
            if job.take().is_some() {
                super::owner::send(&task.progress, Progress::ForceKilled);
            }
        };
        // Closing the job terminates what the process left behind, before the cleanup starts.
        // ast-grep-ignore: no-explicit-drop
        drop(job);
        finish.run(exit_code, task);
    }
}

/// Whether `child` exited, which its process handle tells once it is signaled.
///
/// portable-pty's `try_wait` cannot tell: it takes a process that exited with 259, the value of
/// `STILL_ACTIVE`, for one that still runs.
/// A child without a handle reads as exited, so the owner blocks on its wait; no job could hold
/// such a child, so its spawn failed already.
fn exited(child: &(dyn portable_pty::Child + Send + Sync)) -> bool {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    child.as_raw_handle().is_none_or(|handle| {
        #[expect(
            unsafe_code,
            reason = "a wait with a zero timeout only reads whether the process handle is \
                      signaled, and `child` keeps the handle open for the call"
        )]
        let state = unsafe { WaitForSingleObject(handle, 0) };
        state == WAIT_OBJECT_0
    })
}

/// The run's task's handle on its process, which the launch's thread owns.
pub(super) struct RunChild(Direct);

impl RunChild {
    pub(super) fn pid(&self) -> Option<u32> {
        self.0.pid()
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

    /// Waits for the owner's next word, see [`Direct::next`]; no launch here has a shim to report.
    pub(super) async fn next(&mut self, _report: bool) -> ChildEvent {
        self.0.next().await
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

    /// Asks the owner to terminate the process tree, since Windows has no graceful stop.
    pub(super) fn stop(
        &mut self,
        _service_id: &ServiceID,
        stop: StopPolicy,
        _shim_owns_cleanup: bool,
    ) {
        self.0.stop(stop);
    }

    /// Ends the run's requests, see [`Direct::end_requests`].
    pub(super) fn end_requests(&mut self) {
        self.0.end_requests();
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
    use std::path::Path;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use color_eyre::eyre::{self, OptionExt as _};
    use googletest::prelude::*;
    use similar_asserts::assert_eq;

    use super::{ChildEvent, Finish, Owner, Report, RunChild, StopPolicy, attach_job};
    use crate::test_util::{service_config, spanned_string};
    use crate::windows_job::tests::{
        GATE_ENV, HELD_FILE_ENV, HELPER_TIMEOUT, LEAVE_ENV, PARENT_HELPER, READY_FILE_ENV,
        helper_command,
    };

    /// A cleanup in `directory` that echoes `cleaned` into its log at `log`.
    fn cleanup_into(directory: &Path, log: &Path) -> eyre::Result<crate::cleanup::Cleanup> {
        let mut config = service_config("svc", ("cmd", &["/C", "exit 0"]));
        config.working_dir = Some(spanned_string(&directory.to_string_lossy()));
        config.cleanup = Some(crate::config::Cleanup {
            command: (
                spanned_string("cmd"),
                vec![spanned_string("/C"), spanned_string("echo cleaned")],
            ),
            timeout: Duration::from_secs(10),
        });
        let service = crate::service::Service::new("svc", directory, config)?;
        let mut spec = service
            .spec
            .cleanup
            .clone()
            .ok_or_eyre("the service has no cleanup")?;
        spec.files = Some(crate::spec::CleanupFiles {
            log: log.to_path_buf(),
            lock: directory.join("cleanup.lock"),
        });
        Ok(crate::cleanup::Cleanup {
            spec,
            run_generation: 1,
            stop_signal: crate::spec::StopSignal::default(),
            environment: std::collections::HashMap::new(),
            working_dir: service.spawn_working_directory()?,
        })
    }

    /// The owner of a run's process closes the service's job, which kills what the service left
    /// behind, before it prepares the cleanup's log once the run's requests ended.
    ///
    /// The cleanup's log is the very file that what the service left behind holds without sharing
    /// it, so a log prepared while the job is open could not be opened.
    #[test]
    fn the_service_job_closes_before_the_cleanup_log_is_prepared() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let gate = directory.path().join("start");
        let held = directory.path().join("cleanup.log");
        let ready = directory.path().join("ready");
        let cleanup = cleanup_into(directory.path(), &held)?;

        // The service starts what it leaves behind only once the job holds it, so that inherits
        // the job, and exits once that holds the cleanup's log.
        let mut child = helper_command(PARENT_HELPER)?
            .env(GATE_ENV, &gate)
            .env(HELD_FILE_ENV, &held)
            .env(READY_FILE_ENV, &ready)
            .env(LEAVE_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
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
        let super::super::owner::Channel { handle, owner } =
            super::super::owner::channel(Some(child.id()));
        let mut handle = RunChild(handle);
        let owner = Owner {
            child: Box::new(child),
            job,
            task: owner,
            finish: Finish {
                cleanup: Some(cleanup),
                fence: None,
            },
        };
        let owning = std::thread::spawn(move || owner.run());
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;

        // The owner reports the service's end, and waits for the end of the run's requests
        // before it prepares the cleanup: the log goes free meanwhile, as the job's closure
        // killed its holder.
        let ended = runtime.block_on(handle.next(false));
        let deadline = Instant::now() + HELPER_TIMEOUT;
        let mut released = false;
        while !released && Instant::now() < deadline {
            released = OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&held)
                .is_ok();
            std::thread::sleep(Duration::from_millis(10));
        }
        handle.end_requests();
        let mut reports = Vec::new();
        loop {
            match runtime.block_on(handle.next(false)) {
                ChildEvent::Reported(Ok(report)) => reports.push(report),
                ChildEvent::Exited(_) => break,
                event => eyre::bail!("the owner sent {event:?}"),
            }
        }
        owning
            .join()
            .map_err(|_| eyre::eyre!("the owner's thread panicked"))?;
        let log = std::fs::read_to_string(&held)?;

        assert!(
            matches!(
                ended,
                ChildEvent::Reported(Ok(Report::ServiceEnded { exit_code: 0 }))
            ),
            "{ended:?}"
        );
        assert!(released, "the job was still open while the cleanup waited");
        // The log was prepared, and the cleanup wrote to it.
        assert!(
            matches!(reports.first(), Some(Report::LogReady { .. })),
            "{reports:?}"
        );
        assert!(
            matches!(reports.last(), Some(Report::CleanupEnded(outcome)) if outcome.succeeded()),
            "{reports:?}"
        );
        assert_eq!(log.lines().nth(1).map(str::trim_end), Some("cleaned"));
        Ok(())
    }

    /// A stop closes the service's job while the wait for its process goes on, so a process whose
    /// exit hangs holds up none of the rest of its tree.
    ///
    /// The process the owner waits for stays out of the job, as one whose exit hangs outlives the
    /// job's closure, and runs until the test kills it.
    #[test]
    fn a_stop_closes_the_job_while_the_wait_for_the_process_goes_on() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let gate = directory.path().join("start");
        let held = directory.path().join("held");
        let ready = directory.path().join("ready");

        // The job holds a tree whose descendant holds `held` without sharing it.
        let mut tree = helper_command(PARENT_HELPER)?
            .env(GATE_ENV, &gate)
            .env(HELD_FILE_ENV, &held)
            .env(READY_FILE_ENV, &ready)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let job = match attach_job(&tree) {
            Ok(job) => job,
            Err(err) => {
                tree.kill()?;
                tree.wait()?;
                return Err(err.into());
            }
        };
        std::fs::write(&gate, b"go")?;
        let deadline = Instant::now() + HELPER_TIMEOUT;
        while !ready.exists() {
            assert_that!(Instant::now(), lt(deadline), "the descendant did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        // The process waits for a gate that never opens.
        let process = helper_command(PARENT_HELPER)?
            .env(GATE_ENV, directory.path().join("never"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut killer = portable_pty::ChildKiller::clone_killer(&process);
        let super::super::owner::Channel { handle, owner } =
            super::super::owner::channel(Some(process.id()));
        let mut handle = RunChild(handle);
        let owner = Owner {
            child: Box::new(process),
            job,
            task: owner,
            finish: Finish {
                cleanup: None,
                fence: None,
            },
        };
        let owning = std::thread::spawn(move || owner.run());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;

        handle.stop(&"svc".into(), StopPolicy::default(), false);
        let stopped = runtime.block_on(handle.next(false));
        let deadline = Instant::now() + HELPER_TIMEOUT;
        let mut released = false;
        while !released && Instant::now() < deadline {
            released = OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&held)
                .is_ok();
            std::thread::sleep(Duration::from_millis(10));
        }
        let waiting = runtime
            .block_on(async {
                tokio::time::timeout(Duration::from_millis(200), handle.next(false)).await
            })
            .is_err();
        killer.kill()?;
        let ended = runtime.block_on(handle.next(false));
        let last = runtime.block_on(handle.next(false));
        owning
            .join()
            .map_err(|_| eyre::eyre!("the owner's thread panicked"))?;
        tree.wait()?;

        assert!(matches!(stopped, ChildEvent::ForceKilled), "{stopped:?}");
        assert!(released, "the job stayed open while its process ran");
        assert!(waiting, "the owner stopped waiting for the process");
        assert!(
            matches!(ended, ChildEvent::Reported(Ok(Report::ServiceEnded { .. }))),
            "{ended:?}"
        );
        assert!(matches!(last, ChildEvent::Exited(_)), "{last:?}");
        Ok(())
    }

    /// Runs `cmd` in a pseudoconsole until it exits with `exit_code`, under an owner, and returns
    /// the owner's first word on it.
    ///
    /// The harness answers the pseudoconsole's request for the cursor's position, as the session's
    /// terminal does: portable-pty creates it to inherit the cursor, and it runs no process until
    /// the answer came.
    /// The process exits only once it read a line, which the harness writes once the job holds it.
    fn end_in_a_pseudoconsole(exit_code: u32) -> eyre::Result<ChildEvent> {
        use std::io::{Read as _, Write as _};

        // portable-pty's errors come from anyhow, which this crate does not name.
        let pty = |err| eyre::eyre!("{err:#}");
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .map_err(pty)?;
        let input = std::sync::Arc::new(parking_lot::Mutex::new(
            pair.master.take_writer().map_err(pty)?,
        ));
        let mut output = pair.master.try_clone_reader().map_err(pty)?;
        let answers = std::sync::Arc::clone(&input);
        std::thread::spawn(move || -> std::io::Result<()> {
            let mut buffer = [0; 1024];
            loop {
                let read = output.read(&mut buffer)?;
                let Some(read) = buffer.get(..read).filter(|read| !read.is_empty()) else {
                    return Ok(());
                };
                if read.windows(4).any(|request| request == b"\x1b[6n") {
                    let mut answer = answers.lock();
                    answer.write_all(b"\x1b[1;1R")?;
                    answer.flush()?;
                }
            }
        });
        let exit_code = exit_code.to_string();
        let mut command = portable_pty::CommandBuilder::new("cmd");
        command.args(["/C", "set", "/p", "line=", "&", "exit", &exit_code]);
        let child = pair.slave.spawn_command(command).map_err(pty)?;
        let job = attach_job(child.as_ref())?;
        {
            let mut line = input.lock();
            line.write_all(b"\r\n")?;
            line.flush()?;
        }
        let super::super::owner::Channel { handle, owner } =
            super::super::owner::channel(child.process_id());
        let mut handle = RunChild(handle);
        let owner = Owner {
            child,
            job,
            task: owner,
            finish: Finish {
                cleanup: None,
                fence: None,
            },
        };
        std::thread::spawn(move || owner.run());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        runtime
            .block_on(async { tokio::time::timeout(HELPER_TIMEOUT, handle.next(false)).await })
            .map_err(|_elapsed| eyre::eyre!("the owner reported nothing in {HELPER_TIMEOUT:?}"))
    }

    /// The owner reports the end of a process in a pseudoconsole with its exit code, which shows
    /// that the harness of the test below works.
    #[test]
    fn a_process_in_a_pseudoconsole_ends_with_its_exit_code() -> eyre::Result<()> {
        let ended = end_in_a_pseudoconsole(3)?;
        assert!(
            matches!(
                ended,
                ChildEvent::Reported(Ok(Report::ServiceEnded { exit_code: 3 }))
            ),
            "{ended:?}"
        );
        Ok(())
    }

    /// The owner reports the end of a process in a pseudoconsole that exited with 259, which
    /// portable-pty's `try_wait` takes for a process that still runs.
    #[test]
    fn a_process_that_exits_with_259_ends() -> eyre::Result<()> {
        let ended = end_in_a_pseudoconsole(259)?;
        assert!(
            matches!(
                ended,
                ChildEvent::Reported(Ok(Report::ServiceEnded { exit_code: 259 }))
            ),
            "{ended:?}"
        );
        Ok(())
    }
}
