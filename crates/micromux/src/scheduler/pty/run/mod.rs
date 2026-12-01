//! A run's task, which owns the run from its admission until its process was reaped.
//!
//! The scheduler admits a run and spawns its task, which:
//!
//! - launches the run's process on a thread of its own, since resolving the working directory,
//!   locking the fence, opening the terminal and the spawn all block, the spawn until the process
//!   executed its program;
//! - reports the start once the process started its command, by the launch deadline: right after
//!   the spawn for a direct child, on the shim's report for a contained one;
//! - stops the process once the run is cancelled, force-kills it past the grace period, and reaps
//!   it;
//! - for a process that started its command, runs the cleanup, or under a shim that owns the
//!   cleanup ends the probe before the shim's cleanup and mirrors the cleanup's log;
//! - reports the run's end.
//!
//! It never waits for the scheduler: every notice goes to a queue without a bound, of which a run
//! sends a few, so a scheduler that is held up elsewhere holds up no teardown.
//! Only a health notice waits, in the probe, until the scheduler took it.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::platform::{PtySlave, RunChild};
use super::{
    ChildEvent, Error, HEALTH_TASK_STOP_TIMEOUT, LogReaderHandle, PTY_HANGUP_AFTER_ESCALATION,
    PtyHandles, Registrations, Spawn, Terminal,
};
use crate::cleanup::{CleanupOutcome, LogTail};
use crate::containment::{PendingStart, Report};
use crate::model::RunSink;
use crate::scheduler::{ProcessEvent, RunEnd, RunId, ServiceID};
use crate::service::{Service, SpawnWorkingDirectory};

/// How long a launch may take from the run's admission until its process started its command,
/// before the run fails to start.
///
/// A launch takes milliseconds; the bound reports a launch held up by a slow filesystem, a loaded
/// host or a wedged shim as a failed start, while the run still owns whatever the launch starts
/// late.
pub(in crate::scheduler) const LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);

/// The margin a shim that owns the cleanup gets for the forced sweep after a timed-out cleanup
/// and for its exit, see [`owned_cleanup_budget`].
const OWNED_CLEANUP_MARGIN: Duration = Duration::from_secs(5);

/// Where a run locks the fence of the resource its service needs.
pub(in crate::scheduler) struct FenceSource {
    pub(in crate::scheduler) store: crate::session::ResourceStore,
    pub(in crate::scheduler) resource: String,
}

/// What a run's task needs.
pub(in crate::scheduler) struct RunParams {
    pub(in crate::scheduler) service: Service,
    pub(in crate::scheduler) run_id: RunId,
    pub(in crate::scheduler) sink: RunSink,
    pub(in crate::scheduler) events_tx: mpsc::UnboundedSender<ProcessEvent>,
    pub(in crate::scheduler) shutdown: CancellationToken,
    /// Cancelled to stop the run, and by the run itself once its process exited.
    pub(in crate::scheduler) terminate: CancellationToken,
    /// The size of the session's terminals, which the run's terminal follows.
    pub(in crate::scheduler) pty_size: watch::Receiver<portable_pty::PtySize>,
    /// When the run's process must have started its command, [`LAUNCH_TIMEOUT`] after the run's
    /// admission.
    pub(in crate::scheduler) launch_deadline: tokio::time::Instant,
    pub(in crate::scheduler) fence: Option<FenceSource>,
    /// The containment shim that launches the run, or `None` for a direct launch.
    pub(in crate::scheduler) shim: Option<&'static Path>,
}

/// Spawns the task of the run that `params` describes.
pub(in crate::scheduler) fn spawn_run(params: RunParams) -> tokio::task::JoinHandle<()> {
    tokio::spawn(run(params))
}

/// One run's notices to the scheduler.
struct Notices {
    events_tx: mpsc::UnboundedSender<ProcessEvent>,
    service_id: ServiceID,
    run_id: RunId,
    /// Whether the run's launch failed, which it reports once.
    launch_failed: bool,
}

impl Notices {
    /// Sends `event`; a scheduler that is gone no longer needs it.
    fn send(&self, event: ProcessEvent) {
        if self.events_tx.send(event).is_err() {
            tracing::debug!(
                service_id = self.service_id,
                run_id = self.run_id.get(),
                "the scheduler is gone"
            );
        }
    }

    fn started(&self, pid: Option<u32>, handles: PtyHandles) {
        self.send(ProcessEvent::Started {
            service_id: self.service_id.clone(),
            run_id: self.run_id,
            pid,
            since: tokio::time::Instant::now(),
            handles,
        });
    }

    /// Reports that the run's launch failed, unless it reported so already.
    fn fail_launch(&mut self, error: Error) {
        if !std::mem::replace(&mut self.launch_failed, true) {
            self.send(ProcessEvent::LaunchFailed {
                service_id: self.service_id.clone(),
                run_id: self.run_id,
                error,
            });
        }
    }

    fn killed(&self) {
        self.send(ProcessEvent::Killed {
            service_id: self.service_id.clone(),
            run_id: self.run_id,
        });
    }

    fn cleanup_started(&self, exit_code: i32) {
        self.send(ProcessEvent::CleanupStarted {
            service_id: self.service_id.clone(),
            run_id: self.run_id,
            exit_code,
        });
    }

    fn exited(&self, end: RunEnd) {
        self.send(ProcessEvent::Exited {
            service_id: self.service_id.clone(),
            run_id: self.run_id,
            end,
        });
    }

    /// Reports the end of a run whose launch started no process.
    fn ended_without_process(&self, log_reader: Option<LogReaderHandle>) {
        let now = tokio::time::Instant::now();
        self.exited(RunEnd {
            exit_code: None,
            exited_at: now,
            finished_at: now,
            cleanup: None,
            launch_failed: self.launch_failed,
            log_reader,
        });
    }
}

/// Whether the run's process started its command.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Exec {
    /// A contained run's shim has not reported yet.
    Pending,
    /// The command started, under a shim that reported owning the run's cleanup when
    /// `shim_owns_cleanup` says so.
    Started {
        shim_owns_cleanup: bool,
    },
    Failed,
}

impl Exec {
    fn started(self) -> bool {
        matches!(self, Self::Started { .. })
    }

    fn shim_owns_cleanup(self) -> bool {
        self == Self::Started {
            shim_owns_cleanup: true,
        }
    }
}

/// A stop the run asked for.
struct Stop {
    /// When the stop is overdue, which force-kills a process unless its shim may own the cleanup.
    kill_deadline: Option<tokio::time::Instant>,
    /// Whether the deadline passed, or the stop was forceful already.
    overdue: bool,
}

#[expect(
    clippy::too_many_lines,
    reason = "the run's ladder is one state machine; its arms share the launch deadline, the stop \
              and the start report, which splitting further would have to thread by hand"
)]
async fn run(params: RunParams) {
    let RunParams {
        service,
        run_id,
        sink,
        events_tx,
        shutdown,
        terminate,
        mut pty_size,
        launch_deadline,
        fence,
        shim,
    } = params;
    let mut notices = Notices {
        events_tx,
        service_id: service.id.clone(),
        run_id,
        launch_failed: false,
    };

    // Every registration with the runtime comes before the launch spawns anything, since one that
    // failed after the spawn would leave the child without an owner.
    // The shim of a service with a cleanup finds the offer of it as it starts.
    let offered = shim.is_some() && service.spec.cleanup.is_some();
    let registered = shim
        .map(|shim| {
            let start = PendingStart::new(shim)?;
            if offered {
                start.offer_cleanup(run_id.get())?;
            }
            Ok(start)
        })
        .transpose()
        .map_err(|err: std::io::Error| {
            Error::operation("failed to create the containment channel", err)
        })
        .and_then(|start| Ok((start, Registrations::new()?)));
    let (start, registrations) = match registered {
        Ok(registered) => registered,
        Err(err) => {
            notices.fail_launch(err);
            notices.ended_without_process(None);
            return;
        }
    };

    // The launch blocks, so it runs on a thread of its own, and the task only waits for its
    // result.
    let (launched_tx, mut launched_rx) = oneshot::channel();
    let launch = Launch {
        service: service.clone(),
        run_id,
        sink: sink.clone(),
        events_tx: notices.events_tx.clone(),
        size: *pty_size.borrow_and_update(),
        fence,
        start,
        registrations,
        shutdown: shutdown.clone(),
        terminate: terminate.clone(),
    };
    let thread = std::thread::Builder::new()
        .name("micromux-launch".to_string())
        .spawn(move || {
            let launched = launch.run(&launched_tx);
            // A run whose task is gone drops what its launch started, which hands a child to the
            // reaper.
            if launched_tx.send(launched).is_err() {
                tracing::debug!("the run's task is gone before its launch ended");
            }
        });
    if let Err(err) = thread {
        notices.fail_launch(Error::operation("failed to start the launch thread", err));
        notices.ended_without_process(None);
        return;
    }

    // The deadline covers the launch and the shim's report.
    let deadline = tokio::time::sleep_until(launch_deadline);
    tokio::pin!(deadline);
    let launched = loop {
        tokio::select! {
            biased;
            launched = &mut launched_rx => break launched.ok(),
            () = &mut deadline, if !notices.launch_failed => {
                notices.fail_launch(Error::LaunchTimedOut(LAUNCH_TIMEOUT));
                // A launch that has not spawned yet spawns nothing now, and a process it spawns
                // late is stopped once it arrives.
                terminate.cancel();
            }
        }
    };
    let Some(LaunchResult {
        log_reader,
        spawned,
    }) = launched
    else {
        notices.fail_launch(Error::operation(
            "failed to spawn in pty",
            "the launch ended without a result",
        ));
        notices.ended_without_process(None);
        return;
    };
    let Spawned {
        mut child,
        mut terminal,
        handles,
        working_dir,
        environment,
    } = match spawned {
        Ok(Some(spawned)) => spawned,
        // The run was stopped before its launch spawned anything.
        Ok(None) => {
            notices.ended_without_process(log_reader);
            return;
        }
        Err(err) => {
            notices.fail_launch(err);
            notices.ended_without_process(log_reader);
            return;
        }
    };

    let service_id = &service.id;
    let pid = child.pid();
    let mut handles = Some(handles);
    let mut probe = None;
    // The start, which a direct child made once its spawn returned.
    let mut exec = if child.lifecycle().is_some() {
        Exec::Pending
    } else {
        Exec::Started {
            shim_owns_cleanup: false,
        }
    };
    // The shim's reports are read until its start, and from a shim that owns the cleanup until
    // its last.
    let mut reading = exec == Exec::Pending;
    let mut owned = OwnedCleanup::default();
    let cleanup_log = service
        .spec
        .cleanup
        .as_ref()
        .and_then(|cleanup| cleanup.files.as_ref())
        .map(|files| files.log.clone());
    // A shim that was offered the cleanup may own it, until it reports a start without it or a
    // failure.
    // Such a shim enforces the service's and the cleanup's timeouts itself, and killing it would
    // lose the cleanup, so its stop's watchdog only reports an overrun.
    let may_own_cleanup =
        |exec: Exec| offered && (exec == Exec::Pending || exec.shim_owns_cleanup());
    let mut stop: Option<Stop> = None;
    let mut hangup_at: Option<tokio::time::Instant> = None;
    let mut size_open = true;
    let mut tail_ticks = tokio::time::interval(crate::cleanup::TAIL_INTERVAL);
    tail_ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let stopping = || shutdown.is_cancelled() || terminate.is_cancelled();
    // Reports the start of a process that started its command, and returns whether it did.
    // A run reports its start only while nothing stops it, and only by its launch deadline: the
    // deadline holds even for a start that became known only once it had passed, which then fails
    // the launch and stops the run.
    let report_start = |handles: &mut Option<PtyHandles>, notices: &mut Notices| {
        let Some(handles) = handles.take_if(|_| !notices.launch_failed && !stopping()) else {
            return false;
        };
        if tokio::time::Instant::now() >= launch_deadline {
            notices.fail_launch(Error::LaunchTimedOut(LAUNCH_TIMEOUT));
            terminate.cancel();
            return false;
        }
        notices.started(pid, handles);
        true
    };
    let exit_code = loop {
        // A started run is probed.
        if exec.started() && report_start(&mut handles, &mut notices) {
            probe = spawn_health_task(HealthTask {
                service: &service,
                run_id,
                sink: &sink,
                working_dir: &working_dir,
                events_tx: &notices.events_tx,
                shutdown: &shutdown,
                terminate: &terminate,
            });
        }
        tokio::select! {
            biased;
            event = child.next(reading) => match event {
                ChildEvent::Exited(exit_code) => break exit_code,
                ChildEvent::Reported(Ok(Report::Started { owns_cleanup }))
                    if exec == Exec::Pending =>
                {
                    exec = Exec::Started {
                        shim_owns_cleanup: owns_cleanup,
                    };
                    reading = owns_cleanup;
                }
                ChildEvent::Reported(Ok(report)) => {
                    if let Some(exit_code) = owned.take(report, cleanup_log.as_deref()) {
                        // The process is gone, so the run is no longer ready.
                        notices.cleanup_started(exit_code);
                        // The shim runs the cleanup once the probe ended, on the end of the
                        // supervisor's requests.
                        stop_health_task(service_id, &mut probe).await;
                        if let Some(lifecycle) = child.lifecycle() {
                            lifecycle.end_requests();
                        }
                    }
                }
                ChildEvent::Reported(Err(err)) if exec == Exec::Pending => {
                    exec = Exec::Failed;
                    reading = false;
                    notices.fail_launch(Error::operation("failed to spawn in pty", err));
                    // A shim that stays after its failure is stopped like any other, so the run
                    // cannot stay stopping.
                    terminate.cancel();
                }
                // The shim sent all it ever will, or a report it should not have.
                ChildEvent::Reported(Err(err)) => {
                    tracing::debug!(?err, %service_id, "no more reports from the containment shim");
                    reading = false;
                }
            },
            () = async {
                tokio::select! {
                    () = shutdown.cancelled() => {}
                    () = terminate.cancelled() => {}
                }
            }, if stop.is_none() && owned.service_end.is_none() => {
                // The overrun of a shim that may own the cleanup counts from the end of the
                // cleanup's budget too.
                let budget = service
                    .spec
                    .cleanup
                    .as_ref()
                    .filter(|_| may_own_cleanup(exec))
                    .map_or(Duration::ZERO, |cleanup| owned_cleanup_budget(cleanup.timeout));
                let kill_deadline = child
                    .stop(
                        service_id,
                        service.spec.stop_grace_period.saturating_add(budget),
                        service.spec.stop_signal,
                        exec.shim_owns_cleanup(),
                    )
                    .await;
                notices.killed();
                // A stop without a force-kill deadline was forceful already.
                let overdue = kill_deadline.is_none();
                if overdue {
                    hangup_at = Some(tokio::time::Instant::now() + PTY_HANGUP_AFTER_ESCALATION);
                }
                stop = Some(Stop { kill_deadline, overdue });
            }
            () = &mut deadline, if exec == Exec::Pending && !notices.launch_failed => {
                notices.fail_launch(Error::LaunchTimedOut(LAUNCH_TIMEOUT));
                terminate.cancel();
            }
            () = super::super::sleep_until_some(stop.as_ref().and_then(|stop| stop.kill_deadline)),
                if stop.as_ref().is_some_and(|stop| !stop.overdue) =>
            {
                if may_own_cleanup(exec) {
                    tracing::warn!(
                        ?pid,
                        %service_id,
                        run_id = run_id.get(),
                        "the containment shim overran its stop and cleanup's budget; it may own \
                         the cleanup, so it is left to finish"
                    );
                } else {
                    child.escalate();
                    hangup_at = Some(tokio::time::Instant::now() + PTY_HANGUP_AFTER_ESCALATION);
                }
                if let Some(stop) = &mut stop {
                    stop.overdue = true;
                }
            }
            () = super::super::sleep_until_some(hangup_at), if hangup_at.is_some() => {
                // A descendant in another session can keep the terminal open past the
                // escalation, which can keep the child's exit from completing.
                tracing::warn!(
                    ?pid,
                    %service_id,
                    run_id = run_id.get(),
                    "termination escalated but the process is still unreaped; closing its pty"
                );
                terminal.hang_up();
                hangup_at = None;
            }
            changed = pty_size.changed(), if size_open => match changed {
                Ok(()) => terminal.resize(*pty_size.borrow_and_update()),
                Err(_closed) => size_open = false,
            },
            _ = tail_ticks.tick(), if owned.tail.is_some() => {
                if let Some(tail) = &mut owned.tail {
                    tail.poll(&sink);
                }
            }
        }
    };
    let reaped_at = tokio::time::Instant::now();
    // A shim that reported right before it exited may have been reaped before its reports were
    // read; what it sent is queued by now.
    while reading {
        match child.report_after_exit() {
            Some(Ok(Report::Started { owns_cleanup })) if exec == Exec::Pending => {
                exec = Exec::Started {
                    shim_owns_cleanup: owns_cleanup,
                };
                reading = owns_cleanup;
            }
            Some(Ok(report)) => {
                if let Some(exit_code) = owned.take(report, cleanup_log.as_deref()) {
                    notices.cleanup_started(exit_code);
                }
            }
            Some(Err(err)) if exec == Exec::Pending => {
                notices.fail_launch(Error::operation("failed to spawn in pty", err));
                exec = Exec::Failed;
                reading = false;
            }
            Some(Err(_)) | None => reading = false,
        }
    }
    // The service's end, as the shim that owns the cleanup reported it, or the reap.
    let (exit_code, exited_at) = match &owned.service_end {
        Some(ServiceEnd { exit_code, at }) => (*exit_code, *at),
        None => (exit_code, reaped_at),
    };
    // A start read only after the reap is still reported, ahead of the end, so a dependent that
    // waits for it sees it; nothing probes the process, which is gone.
    if exec.started() {
        report_start(&mut handles, &mut notices);
    }
    // Ends the probe.
    terminate.cancel();

    // Only a process that started its command has something to clean up, whether or not it
    // started by its deadline.
    // A shim that owns the cleanup ran it already.
    // Otherwise the cleanup goes to its shim first, so a supervisor that dies during the reap
    // below still leaves it to run; the fence goes with it.
    let prepared = service
        .spec
        .cleanup
        .clone()
        .filter(|_| {
            exec == Exec::Started {
                shim_owns_cleanup: false,
            }
        })
        .map(|spec| {
            // The process is gone, so the run is no longer ready.
            // The scheduler learns that first, since the cleanup's preparation below can block.
            notices.cleanup_started(exit_code);
            crate::cleanup::CleanupTask {
                spec,
                run_generation: run_id.get(),
                stop_signal: service.spec.stop_signal,
                environment,
                working_dir,
                sink: sink.clone(),
                fence: child.take_fence(),
            }
            .prepare()
        });
    // Input stops and the master closes, while the reader drains what the terminal still holds.
    terminal.release();
    // The kill must land before `Exited`: that event frees the scheduler to start a replacement
    // or finish a shutdown drain, and neither may outrun live escapees.
    if let Some(stop) = &stop {
        child
            .reap_escapees(service_id, run_id, stop.kill_deadline)
            .await;
    }
    stop_health_task(service_id, &mut probe).await;
    let cleanup = if let Some(prepared) = prepared {
        Some(prepared.run().await)
    } else if exec.shim_owns_cleanup() {
        // The log is mirrored whole before `Exited`.
        if let Some(tail) = owned.tail.take() {
            tail.finish(&sink);
        }
        // A cleanup whose end the shim did not report may have done its work, so it never runs
        // again.
        Some(owned.outcome.take().unwrap_or_else(|| {
            CleanupOutcome::failed(
                "the containment shim ended before it reported how the cleanup ended".to_string(),
            )
        }))
    } else {
        None
    };
    notices.exited(RunEnd {
        exit_code: Some(exit_code),
        exited_at,
        finished_at: tokio::time::Instant::now(),
        cleanup,
        launch_failed: notices.launch_failed,
        log_reader,
    });
    // The run has ended, so the resource's fence may go.
    drop(child.take_fence());

    // Best-effort tail: the kills themselves already landed before `Exited`, so a runtime
    // teardown cutting this short loses only the retry rounds and the leak warning.
    child.verify_kills(service_id, run_id).await;
}

/// How long a shim that owns the cleanup may take once the service's processes are gone, before
/// the supervisor reports the overrun: the probe's stop, the cleanup's timeout, the stop of a
/// cleanup past it, and a margin for the forced sweep and the shim's exit.
fn owned_cleanup_budget(timeout: Duration) -> Duration {
    HEALTH_TASK_STOP_TIMEOUT
        .saturating_add(timeout)
        .saturating_add(crate::cleanup::CLEANUP_STOP_GRACE)
        .saturating_add(OWNED_CLEANUP_MARGIN)
}

/// When the service's processes were gone, as a shim that owns the cleanup reported.
struct ServiceEnd {
    exit_code: i32,
    at: tokio::time::Instant,
}

/// What a shim that owns the run's cleanup reported after its start.
#[derive(Default)]
struct OwnedCleanup {
    service_end: Option<ServiceEnd>,
    /// The mirror of the cleanup's log, from the header on that the shim wrote.
    tail: Option<LogTail>,
    outcome: Option<CleanupOutcome>,
}

impl OwnedCleanup {
    /// Takes in `report`, and returns the service's exit code when it is the first report of the
    /// service's end.
    ///
    /// `log` is the cleanup's log, which is mirrored once the shim wrote its header, and never
    /// opened before, when it still holds the previous cleanup's output.
    fn take(&mut self, report: Report, log: Option<&Path>) -> Option<i32> {
        match report {
            Report::ServiceEnded { exit_code } if self.service_end.is_none() => {
                self.service_end = Some(ServiceEnd {
                    exit_code,
                    at: tokio::time::Instant::now(),
                });
                Some(exit_code)
            }
            Report::LogReady { header_len } => {
                self.tail = log.and_then(|log| {
                    LogTail::attach(log, header_len)
                        .inspect_err(|err| {
                            let path = log.display();
                            tracing::warn!(?err, %path, "cannot mirror the cleanup log");
                        })
                        .ok()
                });
                None
            }
            Report::CleanupEnded(outcome) => {
                self.outcome = Some(outcome);
                None
            }
            Report::Started { .. } | Report::ServiceEnded { .. } => None,
        }
    }
}

/// What a run's probe needs.
#[derive(Clone, Copy)]
struct HealthTask<'a> {
    service: &'a Service,
    run_id: RunId,
    sink: &'a RunSink,
    working_dir: &'a SpawnWorkingDirectory,
    events_tx: &'a mpsc::UnboundedSender<ProcessEvent>,
    shutdown: &'a CancellationToken,
    terminate: &'a CancellationToken,
}

/// A run's probe, which ends once the run ends it, or once the run's task is lost.
struct Probe {
    task: tokio::task::JoinHandle<()>,
    /// The probe's cancellation, which a lost task drops with it.
    cancellation: DropGuard,
}

/// Starts the run's probe, for a service with a healthcheck.
fn spawn_health_task(task: HealthTask<'_>) -> Option<Probe> {
    let HealthTask {
        service,
        run_id,
        sink,
        working_dir,
        events_tx,
        shutdown,
        terminate,
    } = task;
    let health_check = service.spec.healthcheck.clone()?;
    let cancellation = terminate.child_token();
    let params = crate::health_check::RunLoopParams {
        service_id: service.id.clone(),
        run_id,
        sink: sink.clone(),
        working_dir: Some(working_dir.clone()),
        environment: service
            .spec
            .environment
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        events_tx: events_tx.clone(),
        shutdown: shutdown.clone(),
        terminate: cancellation.clone(),
        stop: super::stop_policy(service),
    };
    Some(Probe {
        task: tokio::spawn(crate::health_check::run_loop(health_check, params)),
        cancellation: cancellation.drop_guard(),
    })
}

/// Ends the run's probe, and waits for it to end.
async fn stop_health_task(service_id: &ServiceID, probe: &mut Option<Probe>) {
    let Some(Probe {
        mut task,
        cancellation,
    }) = probe.take()
    else {
        return;
    };
    drop(cancellation);
    if tokio::time::timeout(HEALTH_TASK_STOP_TIMEOUT, &mut task)
        .await
        .is_err()
    {
        tracing::warn!(%service_id, "timed out stopping healthcheck task");
        task.abort();
        if let Err(err) = task.await
            && !err.is_cancelled()
        {
            tracing::warn!(?err, %service_id, "the healthcheck task failed");
        }
    }
    #[cfg(all(test, unix))]
    stalls::hold(service_id, stalls::Stage::ProbeStopped).await;
}

/// A run's launch, which runs on a thread of its own.
struct Launch {
    service: Service,
    run_id: RunId,
    sink: RunSink,
    events_tx: mpsc::UnboundedSender<ProcessEvent>,
    size: portable_pty::PtySize,
    fence: Option<FenceSource>,
    /// The lifecycle channel of a contained launch.
    start: Option<PendingStart>,
    registrations: Registrations,
    shutdown: CancellationToken,
    terminate: CancellationToken,
}

/// What a launch ended with.
struct LaunchResult {
    /// The reader of the run's terminal, once it was opened, which drains it whatever came after.
    log_reader: Option<LogReaderHandle>,
    /// The run's process, or `None` for a run stopped before its spawn.
    spawned: Result<Option<Spawned>, Error>,
}

/// What a launch started.
struct Spawned {
    child: RunChild,
    terminal: Terminal,
    /// The scheduler's handles on the terminal, which the start report hands over.
    handles: PtyHandles,
    working_dir: SpawnWorkingDirectory,
    /// The environment the process started with.
    environment: HashMap<String, String>,
}

impl Launch {
    /// Launches the run, unless it was stopped or its task, which waits on `task`, is gone.
    fn run(self, task: &oneshot::Sender<LaunchResult>) -> LaunchResult {
        let mut log_reader = None;
        let spawned = self.spawn(task, &mut log_reader);
        LaunchResult {
            log_reader,
            spawned,
        }
    }

    /// Spawns the run's process, after it opened the terminal and its reader, whose handle goes
    /// to `log_reader`.
    fn spawn(
        self,
        task: &oneshot::Sender<LaunchResult>,
        log_reader: &mut Option<LogReaderHandle>,
    ) -> Result<Option<Spawned>, Error> {
        let Self {
            service,
            run_id,
            sink,
            events_tx,
            size,
            fence,
            start,
            registrations,
            shutdown,
            terminate,
        } = self;
        let stopped = || shutdown.is_cancelled() || terminate.is_cancelled() || task.is_closed();
        if stopped() {
            return Ok(None);
        }
        let Some((prog, args)) = service.spec.command.split_first() else {
            return Err(Error::EmptyCommand);
        };
        let working_dir = service
            .spawn_working_directory()
            .map_err(|err| Error::operation("failed to resolve anchored working directory", err))?;
        let program = working_dir.resolve_program(prog);
        // The supervisor locks the resource's fence for the whole run: the run's shim locks it by
        // path too, and its cleanup gets the locked descriptor.
        let fence = fence
            .map(|FenceSource { store, resource }| store.lock_fence(&resource))
            .transpose()
            .map_err(|err| Error::operation("failed to lock the resource fence", err))?;
        let (fence_path, fence_lock) = fence.map(|fence| (fence.path, fence.lock)).unzip();

        let mut environment = super::env_vars_for_service(&service);
        environment
            .entry("TERM".to_string())
            .or_insert_with(|| "xterm-256color".to_string());
        let mut env_keys = environment.keys().map(String::as_str).collect::<Vec<_>>();
        env_keys.sort_unstable();
        // Values may contain secrets from env files; log only the key names.
        tracing::info!(
            service_id = service.id,
            prog,
            args_count = args.len(),
            ?env_keys,
            "start service"
        );

        let pair = portable_pty::native_pty_system()
            .openpty(size)
            .map_err(|err| Error::operation("failed to open pty", err))?;
        let slave = PtySlave::new(pair.slave, pair.master.as_ref())?;
        // The reader starts before the spawn, so it drains the terminal on every path from here,
        // as an exiting session leader on macOS waits for that, and a failed launch keeps its
        // output.
        let connected = super::connect(super::Connect {
            master: pair.master,
            service_id: service.id.clone(),
            run_id,
            sink,
            events_tx,
            size,
        })?;
        *log_reader = Some(connected.log_reader);
        #[cfg(all(test, unix))]
        stalls::wait(&service.id, stalls::Stage::Spawn);
        if stopped() {
            return Ok(None);
        }

        let leader = SessionLeader::of(LeaderParams {
            service: &service,
            program,
            args,
            environment: &environment,
            fence: fence_path.as_deref(),
            start: start.as_ref(),
        });
        let child = super::platform::spawn_child(
            &slave,
            Spawn {
                program: leader.program.as_os_str(),
                args: leader.args,
                working_dir: working_dir.as_path(),
                env: leader.env,
                start,
                registrations,
                fence: fence_lock,
                service_id: &service.id,
            },
        )?;
        // The terminal hangs up once the child and what it started are gone, which needs the
        // supervisor's slave closed.
        drop(slave);
        #[cfg(all(test, unix))]
        stalls::wait(&service.id, stalls::Stage::Spawned);
        Ok(Some(Spawned {
            child,
            terminal: connected.terminal,
            handles: connected.handles,
            working_dir,
            environment,
        }))
    }
}

#[cfg(all(test, unix))]
mod tests;

/// What the PTY's session leader runs.
struct SessionLeader {
    program: std::path::PathBuf,
    args: Vec<OsString>,
    /// The service's environment, and under containment the variables that carry the command to
    /// its shim.
    env: Vec<(OsString, OsString)>,
}

/// What [`SessionLeader::of`] needs.
struct LeaderParams<'a> {
    service: &'a Service,
    program: std::path::PathBuf,
    args: &'a [String],
    environment: &'a HashMap<String, String>,
    fence: Option<&'a Path>,
    /// The lifecycle channel of a contained launch.
    start: Option<&'a PendingStart>,
}

impl SessionLeader {
    /// The service's command, or under containment the shim, which starts the command itself.
    fn of(params: LeaderParams<'_>) -> Self {
        let LeaderParams {
            service,
            program,
            args,
            environment,
            fence,
            start,
        } = params;
        let (program, args, carriers) = match start {
            Some(start) => {
                let shim = crate::containment::wrap(
                    &program,
                    args,
                    super::stop_policy(service),
                    service.spec.cleanup.as_ref(),
                    fence,
                    start,
                );
                (shim.program, shim.args, shim.env)
            }
            None => (
                program,
                args.iter().map(OsString::from).collect(),
                Vec::new(),
            ),
        };
        let env = environment
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .chain(
                carriers
                    .into_iter()
                    .map(|(name, value)| (OsString::from(name), value)),
            )
            .collect();
        Self { program, args, env }
    }
}

/// Launches that a test holds up on their thread, and runs that it holds up in their task, at a
/// stage of its choice.
#[cfg(all(test, unix))]
pub(in crate::scheduler) mod stalls {
    use parking_lot::{Condvar, Mutex};

    /// Where a launch is held up.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(in crate::scheduler) enum Stage {
        /// Before the spawn, which a run stopped meanwhile then never makes.
        Spawn,
        /// After the spawn, so the process runs while its run does not know of it yet, as during
        /// a slow `exec`.
        Spawned,
        /// Once the run's probe ended, so the run's next step waits.
        ProbeStopped,
    }

    static STALLED: Mutex<Vec<(String, Stage)>> = Mutex::new(Vec::new());
    static RELEASED: Condvar = Condvar::new();

    /// Holds up every launch or run of `service_id` at `stage` until the returned stall is dropped.
    pub(in crate::scheduler) fn stall(service_id: &str, stage: Stage) -> Stall {
        STALLED.lock().push((service_id.to_string(), stage));
        Stall {
            service_id: service_id.to_string(),
            stage,
        }
    }

    /// Held-up launches or runs of one service, which go on once it is dropped.
    pub(in crate::scheduler) struct Stall {
        service_id: String,
        stage: Stage,
    }

    impl Drop for Stall {
        fn drop(&mut self) {
            STALLED.lock().retain(|(service_id, stage)| {
                (service_id, *stage) != (&self.service_id, self.stage)
            });
            RELEASED.notify_all();
        }
    }

    /// Waits without blocking the runtime while the runs of `service_id` are held up at
    /// `stage`.
    pub(super) async fn hold(service_id: &str, stage: Stage) {
        let stalled = || {
            STALLED
                .lock()
                .iter()
                .any(|(stalled, at)| stalled == service_id && *at == stage)
        };
        while stalled() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Blocks while the launches of `service_id` are held up at `stage`.
    pub(super) fn wait(service_id: &str, stage: Stage) {
        let mut stalled = STALLED.lock();
        while stalled
            .iter()
            .any(|(stalled, at)| stalled == service_id && *at == stage)
        {
            RELEASED.wait(&mut stalled);
        }
    }
}
