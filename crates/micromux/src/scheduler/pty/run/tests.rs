//! A run's task on its own, with direct launches and with contained ones under a stand-in shim
//! whose report a test holds back.

use std::path::{Path, PathBuf};
use std::time::Duration;

use color_eyre::eyre::{self, OptionExt as _};
use similar_asserts::assert_eq;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::stalls::{self, Stage};
use super::{RunParams, spawn_run};
use crate::scheduler::{ProcessEvent, RunEnd, RunId};
use crate::service::Service;
use crate::test_util::{service_config, spanned_string};

/// A stand-in for the shim, which `bash` runs as `__shim` from the run's working directory, so no
/// freshly written executable is ever executed.
///
/// It records its pid and the stop signals it gets, waits while `$SHIM_HOLD` exists, and reports
/// as `$SHIM_REPORT` says (`started`, `failed`, or `none`).
/// It exits right after a `failed` report, and after a `started` one for `started-exit`, as a shim
/// whose command exits at once does.
/// For `failed-stay` it stays after its `failed` report, ignoring its channel, as a suspended shim
/// would.
/// Otherwise it waits for its channel's end of file, which it records as `closed` before it
/// exits.
/// It ignores its terminal's hangup, which a closed terminal sends the session leader.
const SHIM: &str = indoc::indoc! {r#"
    for fd; do :; done
    echo $$ > "$SHIM_PID"
    for signal in TERM INT; do
        trap "echo $signal >> \"$SHIM_LOG\"" "$signal"
    done
    trap '' HUP
    while [ -e "$SHIM_HOLD" ]; do sleep 0.01; done
    case "$SHIM_REPORT" in
        started) printf '\001\000\000\000\000' >&"$fd" ;;
        started-exit) printf '\001\000\000\000\000' >&"$fd"; exit 0 ;;
        failed) printf '\002\002\000\000\000' >&"$fd"; exit 127 ;;
        failed-stay) printf '\002\002\000\000\000' >&"$fd"; exec sleep 60 ;;
    esac
    cat <&"$fd" > /dev/null
    echo closed >> "$SHIM_LOG"
"#};

/// The program the run's task starts its shim with.
const SHIM_PROGRAM: &str = "/bin/bash";

/// What a test's run leaves behind in its directory.
struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> eyre::Result<Self> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("__shim"), SHIM)?;
        Ok(Self { dir })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A service `id` that runs `script` in the fixture's directory, stops within a short
    /// grace period, and cleans up by appending to `cleaned`.
    fn service(&self, id: &str, script: &str, report: &str) -> eyre::Result<Service> {
        let mut config = service_config(id, ("sh", &["-c", script]));
        config.working_dir = Some(spanned_string(&self.dir.path().to_string_lossy()));
        config.stop_grace_period.inner = Duration::from_millis(100);
        for (name, value) in [
            (
                "SHIM_PID",
                self.path("shim-pid").to_string_lossy().into_owned(),
            ),
            (
                "SHIM_LOG",
                self.path("shim-log").to_string_lossy().into_owned(),
            ),
            (
                "SHIM_HOLD",
                self.path("hold").to_string_lossy().into_owned(),
            ),
            ("SHIM_REPORT", report.to_string()),
        ] {
            config
                .environment
                .insert(spanned_string(name), spanned_string(&value));
        }
        let cleanup = format!("echo cleaned >> {}", self.path("cleaned").display());
        config.cleanup = Some(crate::config::Cleanup {
            command: (
                spanned_string("sh"),
                vec![spanned_string("-c"), spanned_string(&cleanup)],
            ),
            timeout: Duration::from_secs(10),
        });
        Ok(Service::new(id, self.dir.path(), config)?)
    }

    /// Holds a contained launch's shim before its report until the hold is released.
    fn hold(&self) -> eyre::Result<()> {
        Ok(std::fs::write(self.path("hold"), "")?)
    }

    fn release(&self) -> eyre::Result<()> {
        Ok(std::fs::remove_file(self.path("hold"))?)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_default()
    }
}

/// A run's task, with the queue of its notices.
struct Run {
    events_rx: mpsc::UnboundedReceiver<ProcessEvent>,
    terminate: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

/// Spawns the run of `service`, under the stand-in shim when `contained`.
fn run(service: Service, contained: bool) -> Run {
    run_by(
        service,
        contained,
        tokio::time::Instant::now() + super::LAUNCH_TIMEOUT,
    )
}

/// Spawns the run of `service` as [`run`] does, whose process must start its command by
/// `launch_deadline`.
fn run_by(service: Service, contained: bool, launch_deadline: tokio::time::Instant) -> Run {
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (_reader, writer) = crate::model::new([crate::test_util::initial_model_entry(&service.id)]);
    let terminate = CancellationToken::new();
    let task = spawn_run(RunParams {
        sink: writer.run_sink(&service.id, 1),
        service,
        run_id: RunId::new(1),
        events_tx,
        shutdown: CancellationToken::new(),
        terminate: terminate.clone(),
        pty_size: tokio::sync::watch::Sender::new(portable_pty::PtySize::default()).subscribe(),
        launch_deadline,
        fence: None,
        shim: contained.then_some(Path::new(SHIM_PROGRAM)),
    });
    Run {
        events_rx,
        terminate,
        task,
    }
}

/// Receives the run's notices until its end, which it returns with those before it.
async fn until_end(run: &mut Run) -> eyre::Result<(Vec<ProcessEvent>, RunEnd)> {
    let mut events = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(20), run.events_rx.recv())
            .await?
            .ok_or_eyre("the run ended without reporting it")?;
        match event {
            ProcessEvent::Exited { end, .. } => return Ok((events, end)),
            // The reader's end is not the run's.
            ProcessEvent::LogReaderFinished { .. } => {}
            event => events.push(event),
        }
    }
}

/// Waits for the pid that a process writes to `path`.
async fn pid_in(path: &Path) -> eyre::Result<i32> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(pid) = std::fs::read_to_string(path)
            .ok()
            .and_then(|pid| pid.trim().parse().ok())
        {
            return Ok(pid);
        }
        eyre::ensure!(
            tokio::time::Instant::now() < deadline,
            "nothing wrote its pid to {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Waits up to ten seconds for `pid` to be gone and reaped, which a zombie is not.
fn reaped(pid: i32) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
            == Err(nix::errno::Errno::ESRCH)
        {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether `event` is a start report.
fn is_started(event: &ProcessEvent) -> bool {
    matches!(event, ProcessEvent::Started { .. })
}

/// A run stopped before its launch spawned anything never spawns, and ends without a process or
/// a failure.
#[tokio::test]
async fn a_run_stopped_before_its_spawn_spawns_nothing() -> eyre::Result<()> {
    let fixture = Fixture::new()?;
    let pid_file = fixture.path("pid");
    let script = format!("echo $$ > {}; exec sleep 60", pid_file.display());
    let stall = stalls::stall("before-spawn", Stage::Spawn);
    let mut run = run(fixture.service("before-spawn", &script, "none")?, false);

    // The launch opened the terminal and waits before its spawn, when the stop comes.
    tokio::time::sleep(Duration::from_millis(100)).await;
    run.terminate.cancel();
    drop(stall);
    let (events, end) = until_end(&mut run).await?;

    assert!(events.is_empty(), "the run reported {events:?}");
    assert_eq!((end.exit_code, end.launch_failed), (None, false));
    assert!(end.log_reader.is_some(), "the run's reader was lost");
    assert!(!pid_file.exists(), "the stopped run spawned its process");
    Ok(())
}

/// A shim held before its report, whose run is stopped meanwhile, fails its start once it reports
/// so, and its run runs no cleanup and reports no start.
#[tokio::test]
async fn a_failed_report_after_a_stop_runs_no_cleanup() -> eyre::Result<()> {
    let fixture = Fixture::new()?;
    fixture.hold()?;
    let mut run = run(fixture.service("failed", "sleep 60", "failed")?, true);
    let shim = pid_in(&fixture.path("shim-pid")).await?;

    run.terminate.cancel();
    tokio::time::sleep(Duration::from_millis(100)).await;
    fixture.release()?;
    let (events, end) = until_end(&mut run).await?;

    assert!(!events.iter().any(is_started), "a failed run started");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ProcessEvent::LaunchFailed { .. })),
        "the failure was not reported: {events:?}"
    );
    assert!(end.launch_failed);
    assert!(
        end.cleanup.is_none(),
        "a command that never ran was cleaned up"
    );
    assert_eq!(fixture.read("cleaned"), "");
    assert!(reaped(shim), "the shim was not reaped");
    assert_eq!(fixture.read("shim-log"), "", "the shim was signalled");
    Ok(())
}

/// A shim held before its report, whose run is stopped meanwhile, still starts the command once
/// let go, which the run then cleans up after once, though it reports no start.
#[tokio::test]
async fn a_started_report_after_a_stop_runs_the_cleanup_once() -> eyre::Result<()> {
    let fixture = Fixture::new()?;
    fixture.hold()?;
    let mut run = run(fixture.service("started", "sleep 60", "started")?, true);
    let shim = pid_in(&fixture.path("shim-pid")).await?;

    run.terminate.cancel();
    tokio::time::sleep(Duration::from_millis(100)).await;
    fixture.release()?;
    let (events, end) = until_end(&mut run).await?;

    assert!(
        !events.iter().any(is_started),
        "a stopped run reported its start"
    );
    assert!(!end.launch_failed);
    assert!(
        end.cleanup.is_some(),
        "a command that ran was not cleaned up"
    );
    assert_eq!(fixture.read("cleaned"), "cleaned\n");
    assert!(reaped(shim), "the shim was not reaped");
    // The stop request closed only the supervisor's side for writing, which the shim read.
    assert_eq!(fixture.read("shim-log"), "closed\n");
    Ok(())
}

/// A shim that never reports and outstays its stop is force-killed, after which its run runs no
/// cleanup.
#[tokio::test]
async fn a_shim_killed_without_a_report_runs_no_cleanup() -> eyre::Result<()> {
    let fixture = Fixture::new()?;
    fixture.hold()?;
    let mut run = run(fixture.service("silent", "sleep 60", "none")?, true);
    let shim = pid_in(&fixture.path("shim-pid")).await?;

    run.terminate.cancel();
    let (events, end) = until_end(&mut run).await?;

    assert!(
        !events.iter().any(is_started),
        "a silent shim's run started"
    );
    assert!(end.launch_failed);
    assert!(
        end.cleanup.is_none(),
        "a command that never ran was cleaned up"
    );
    assert!(reaped(shim), "the shim was not reaped");
    Ok(())
}

/// Holds up the runtime's one thread until one of its tasks was woken from elsewhere, as a launch
/// that hands its result over wakes its run's task, so the task takes that result late.
fn wait_for_a_wake() -> eyre::Result<()> {
    let metrics = tokio::runtime::Handle::current().metrics();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while metrics.global_queue_depth() == 0 {
        eyre::ensure!(
            std::time::Instant::now() < deadline,
            "the launch never handed its result over"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

/// Runs a contained launch whose shim reports its start and exits before the run's task takes the
/// launch's result, so the task reads the start only after the reap, and returns the run's
/// notices and end.
///
/// The run's launch deadline passes before the task takes the result when `late`.
async fn start_read_after_the_reap(late: bool) -> eyre::Result<(Vec<ProcessEvent>, RunEnd)> {
    let fixture = Fixture::new()?;
    fixture.hold()?;
    let id = format!("quick-{late}");
    let stall = stalls::stall(&id, Stage::Spawned);
    let deadline = std::time::Instant::now()
        + if late {
            Duration::from_millis(500)
        } else {
            super::LAUNCH_TIMEOUT
        };
    let mut run = run_by(
        fixture.service(&id, "exit 0", "started-exit")?,
        true,
        deadline.into(),
    );
    let shim = pid_in(&fixture.path("shim-pid")).await?;

    // The runtime's one thread stays here until the launch handed its result over, so the
    // runtime polls the run's task before it looks for readiness: the task sees the shim's exit
    // while the runtime has not seen the report arrive.
    fixture.release()?;
    rustix::process::waitid(
        rustix::process::WaitId::Pid(
            rustix::process::Pid::from_raw(shim).ok_or_eyre("the shim has no pid")?,
        ),
        rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOWAIT,
    )?;
    if late {
        std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
    }
    drop(stall);
    wait_for_a_wake()?;
    until_end(&mut run).await
}

/// A start the run reads only once its shim was reaped, as a shim whose command exits at once
/// can leave it, is still reported ahead of the run's end, for a dependent that waits for it.
#[tokio::test]
async fn a_start_read_after_the_reap_is_reported_before_the_end() -> eyre::Result<()> {
    let (events, end) = start_read_after_the_reap(false).await?;

    assert_eq!(events.iter().filter(|event| is_started(event)).count(), 1);
    assert!(!end.launch_failed);
    assert!(
        end.cleanup.is_some(),
        "a command that ran was not cleaned up"
    );
    Ok(())
}

/// A start the run reads only once its shim was reaped, and only past its launch deadline, fails
/// the launch rather than reporting a start, while the command it started is still cleaned up
/// after.
#[tokio::test]
async fn a_start_read_after_the_reap_past_the_deadline_fails_the_launch() -> eyre::Result<()> {
    let (events, end) = start_read_after_the_reap(true).await?;

    assert!(!events.iter().any(is_started), "a late start was reported");
    assert!(end.launch_failed);
    assert!(
        end.cleanup.is_some(),
        "a command that ran was not cleaned up"
    );
    Ok(())
}

/// A direct launch whose result the run takes only past its launch deadline, together with the
/// due deadline, as a runtime that polls the run late sees them, fails the launch rather than
/// reporting a start, while the command it started is still cleaned up after.
#[tokio::test]
async fn a_launch_taken_past_its_deadline_reports_no_start() -> eyre::Result<()> {
    let fixture = Fixture::new()?;
    let pid_file = fixture.path("pid");
    let script = format!("echo $$ > {}; exec sleep 60", pid_file.display());
    let stall = stalls::stall("late", Stage::Spawned);
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let mut run = run_by(
        fixture.service("late", &script, "none")?,
        false,
        deadline.into(),
    );
    pid_in(&pid_file).await?;

    // The runtime's one thread stays here past the deadline, until the launch handed its result
    // over, so the run's task finds both ready at once.
    std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
    drop(stall);
    wait_for_a_wake()?;
    let (events, end) = until_end(&mut run).await?;

    assert!(!events.iter().any(is_started), "a late start was reported");
    assert!(end.launch_failed);
    assert!(
        end.cleanup.is_some(),
        "a command that ran was not cleaned up"
    );
    Ok(())
}

/// A shim that reports its failure and then stays, as a suspended one would, is stopped and
/// force-killed past its grace, so its run ends, without a cleanup.
#[tokio::test]
async fn a_shim_that_stays_after_its_failure_is_stopped() -> eyre::Result<()> {
    let fixture = Fixture::new()?;
    let mut run = run(fixture.service("stays", "sleep 60", "failed-stay")?, true);
    let shim = pid_in(&fixture.path("shim-pid")).await?;

    let (events, end) = until_end(&mut run).await?;

    assert!(!events.iter().any(is_started), "a failed run started");
    assert!(end.launch_failed);
    assert!(
        end.cleanup.is_none(),
        "a command that never ran was cleaned up"
    );
    assert!(reaped(shim), "the shim was not reaped");
    Ok(())
}

/// A direct run whose task is lost during its stop leaves no descendant that the stop retained,
/// whether its process still ignores the stop or was reaped already.
///
/// The descendant left the process group and outlived its parent, so neither the group nor a
/// walk from the process reaches it any more, and only what the stop retained still names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_direct_run_kills_what_its_stop_retained() -> eyre::Result<()> {
    for reaped_first in [false, true] {
        let fixture = Fixture::new()?;
        std::fs::write(
            fixture.path("parent.sh"),
            "set -m; sh helper.sh & echo $$ > parent-pid; wait",
        )?;
        std::fs::write(
            fixture.path("helper.sh"),
            "trap '' TERM; echo $$ > helper-pid; exec sleep 60",
        )?;
        // The process ignores its stop, or exits on it, while its helper's parent always exits.
        let script = if reaped_first {
            "bash parent.sh & wait"
        } else {
            "bash parent.sh & trap '' TERM; while :; do sleep 0.1; done"
        };
        let id = format!("lost-{reaped_first}");
        let mut service = fixture.service(&id, script, "none")?;
        // The stop's grace outlasts the loss of a process that ignores it, and ends soon for the
        // escapee of one that exited.
        service.spec.stop_grace_period = if reaped_first {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(60)
        };
        let mut run = run(service, false);
        let helper = pid_in(&fixture.path("helper-pid")).await?;
        let parent = pid_in(&fixture.path("parent-pid")).await?;

        // The stop retains the helper, which ignores it, while its parent dies of it.
        run.terminate.cancel();
        eyre::ensure!(reaped(parent), "the helper's parent outlived the stop");
        if reaped_first {
            loop {
                let event = tokio::time::timeout(Duration::from_secs(10), run.events_rx.recv())
                    .await?
                    .ok_or_eyre("the run ended early")?;
                if matches!(event, ProcessEvent::ProcessExited { .. }) {
                    break;
                }
            }
        }
        run.task.abort();
        let aborted = (&mut run.task).await;
        let gone = reaped(helper);
        if !gone {
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(helper),
                nix::sys::signal::Signal::SIGKILL,
            )?;
        }

        assert!(aborted.is_err_and(|err| err.is_cancelled()));
        assert!(
            gone,
            "reaped first: {reaped_first}: the retained helper outlived its lost run"
        );
    }
    Ok(())
}

/// How a test loses a run's task.
#[derive(Clone, Copy, Debug)]
enum Loss {
    /// The task is aborted.
    Abort,
    /// The runtime the task runs on shuts down.
    RuntimeShutdown,
}

/// Loses the task of a run, directly launched or under the stand-in shim, while its launch is
/// stuck right after the spawn, or once the run started, and returns the fixture and the pid of
/// the process the run started.
fn lose_run(loss: Loss, contained: bool, during_launch: bool) -> eyre::Result<(Fixture, i32)> {
    let fixture = Fixture::new()?;
    let id = format!("lost-{loss:?}-{contained}-{during_launch}");
    let pid_file = fixture.path("pid");
    let script = format!("echo $$ > {}; exec sleep 60", pid_file.display());
    let service = fixture.service(&id, &script, "started")?;
    let stall = during_launch.then(|| stalls::stall(&id, Stage::Spawned));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let pid = runtime.block_on(async {
        let mut run = run(service, contained);
        let pid = if contained {
            pid_in(&fixture.path("shim-pid")).await?
        } else {
            pid_in(&pid_file).await?
        };
        if !during_launch {
            let event = tokio::time::timeout(Duration::from_secs(10), run.events_rx.recv())
                .await?
                .ok_or_eyre("the run ended early")?;
            eyre::ensure!(is_started(&event), "the run did not start: {event:?}");
        }
        if let Loss::Abort = loss {
            run.task.abort();
            let aborted = (&mut run.task).await;
            eyre::ensure!(
                aborted.is_err_and(|err| err.is_cancelled()),
                "the task was not aborted"
            );
        }
        eyre::Ok(pid)
    })?;
    runtime.shutdown_background();
    // A launch stuck past its task's loss ends now, and finds nobody to hand its process to.
    drop(stall);
    Ok((fixture, pid))
}

/// A direct run that loses its task, during its launch or once started, leaves its process
/// killed and reaped.
#[test]
fn a_direct_run_that_loses_its_task_leaves_its_process_reaped() -> eyre::Result<()> {
    for loss in [Loss::Abort, Loss::RuntimeShutdown] {
        for during_launch in [true, false] {
            let (_fixture, pid) = lose_run(loss, false, during_launch)?;
            assert!(
                reaped(pid),
                "{loss:?}, during the launch: {during_launch}: the process outlived its run"
            );
        }
    }
    Ok(())
}

/// A contained run that loses its task, during its launch or once started, never signals its
/// shim: the closed channel tells the shim to stop, and the shim is reaped once it exited.
#[test]
fn a_contained_run_that_loses_its_task_leaves_its_shim_to_stop_unsignalled() -> eyre::Result<()> {
    for loss in [Loss::Abort, Loss::RuntimeShutdown] {
        for during_launch in [true, false] {
            let (fixture, pid) = lose_run(loss, true, during_launch)?;
            let context = format!("{loss:?}, during the launch: {during_launch}");
            assert!(reaped(pid), "{context}: the shim outlived its run");
            assert_eq!(fixture.read("shim-log"), "closed\n", "{context}");
        }
    }
    Ok(())
}
