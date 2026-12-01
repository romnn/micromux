//! A run's task on its own, with direct launches and with contained ones under stand-in shims
//! whose reports a test holds back: one from before the shim owned the cleanup, and one that owns
//! it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use color_eyre::eyre::{self, OptionExt as _};
use similar_asserts::assert_eq;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::stalls::{self, Stage};
use super::{RunParams, spawn_run};
use crate::containment::{Request, ShimEnd};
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
/// Otherwise it waits for its channel's end of file, keeping what it read before in `received`,
/// and records the end of file as `closed` before it exits.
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
    cat <&"$fd" > received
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
        Self::with_shim(SHIM)
    }

    /// A fixture whose shim owns the cleanup: `bash` runs its `__shim` as [`SHIM`], which runs
    /// [`owning_shim`] in a process of this test binary with the shim's arguments.
    fn owning() -> eyre::Result<Self> {
        let test_binary = std::env::current_exe()?;
        let stand_in = crate::shell_join([
            &*test_binary.to_string_lossy(),
            "--exact",
            "scheduler::pty::run::tests::owning_shim",
            "--nocapture",
            "--test-threads=1",
            "--",
        ]);
        Self::with_shim(&format!(
            "{OWNING_SHIM_PROCESS}=1 exec {stand_in} \"$@\" > /dev/null\n"
        ))
    }

    fn with_shim(shim: &str) -> eyre::Result<Self> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("__shim"), shim)?;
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

    /// Creates the file `name`.
    fn touch(&self, name: &str) -> eyre::Result<()> {
        Ok(std::fs::write(self.path(name), "")?)
    }
}

/// A run's task, with the queue of its notices and the session's model.
struct Run {
    events_rx: mpsc::UnboundedReceiver<ProcessEvent>,
    terminate: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    model: crate::model::SessionModelReader,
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
    let (model, writer) = crate::model::new([crate::test_util::initial_model_entry(&service.id)]);
    writer.begin_run(&service.id, 1);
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
        model,
    }
}

/// Receives the run's notices until its end, which it returns with those before it.
async fn until_end(run: &mut Run) -> eyre::Result<(Vec<ProcessEvent>, RunEnd)> {
    let mut events = Vec::new();
    loop {
        match next_event(run).await? {
            ProcessEvent::Exited { end, .. } => return Ok((events, end)),
            event => events.push(event),
        }
    }
}

/// Receives the run's next notice, apart from its reader's end, which is not the run's.
async fn next_event(run: &mut Run) -> eyre::Result<ProcessEvent> {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(20), run.events_rx.recv())
            .await?
            .ok_or_eyre("the run ended without reporting it")?;
        if !matches!(event, ProcessEvent::LogReaderFinished { .. }) {
            return Ok(event);
        }
    }
}

/// Receives the run's notices until the one that `wanted` matches, and returns those before it.
async fn until(
    run: &mut Run,
    wanted: impl Fn(&ProcessEvent) -> bool,
) -> eyre::Result<Vec<ProcessEvent>> {
    let mut events = Vec::new();
    loop {
        let event = next_event(run).await?;
        if wanted(&event) {
            return Ok(events);
        }
        events.push(event);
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

/// Whether `event` reports the start of the run's cleanup.
fn is_cleanup_started(event: &ProcessEvent) -> bool {
    matches!(event, ProcessEvent::CleanupStarted { .. })
}

/// Whether `event` reports the run's stop.
fn is_killed(event: &ProcessEvent) -> bool {
    matches!(event, ProcessEvent::Killed { .. })
}

/// The outcome of a cleanup that exited with 0.
fn cleaned() -> crate::cleanup::CleanupOutcome {
    crate::cleanup::CleanupOutcome {
        exit_code: Some(0),
        timed_out: false,
        error: None,
    }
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
///
/// Its service has no cleanup, so the shim was offered none and its stop's watchdog is lethal.
#[tokio::test]
async fn a_shim_killed_without_a_report_runs_no_cleanup() -> eyre::Result<()> {
    let fixture = Fixture::new()?;
    fixture.hold()?;
    let mut service = fixture.service("silent", "sleep 60", "none")?;
    service.spec.cleanup = None;
    let mut run = run(service, true);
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
    let stall = stalls::stall("taken-late", Stage::Spawned);
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    let mut run = run_by(
        fixture.service("taken-late", &script, "none")?,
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

/// A direct run whose task is lost during its stop, while its process still ignores the stop,
/// leaves no descendant that the stop retained.
///
/// The descendant left the process group and outlived its parent, so neither the group nor a
/// walk from the process reaches it any more, and only what the stop retained still names it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_direct_run_kills_what_its_stop_retained() -> eyre::Result<()> {
    let fixture = Fixture::new()?;
    std::fs::write(
        fixture.path("parent.sh"),
        "set -m; sh helper.sh & echo $$ > parent-pid; wait",
    )?;
    std::fs::write(
        fixture.path("helper.sh"),
        "trap '' TERM; echo $$ > helper-pid; exec sleep 60",
    )?;
    let mut service = fixture.service(
        "lost-stopping",
        "bash parent.sh & trap '' TERM; while :; do sleep 0.1; done",
        "none",
    )?;
    // The stop's grace outlasts the loss of the process, which ignores the stop.
    service.spec.stop_grace_period = Duration::from_secs(60);
    let mut run = run(service, false);
    let helper = pid_in(&fixture.path("helper-pid")).await?;
    let parent = pid_in(&fixture.path("parent-pid")).await?;

    // The stop retains the helper, which ignores it, while its parent dies of it.
    run.terminate.cancel();
    eyre::ensure!(reaped(parent), "the helper's parent outlived the stop");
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
    assert!(gone, "the retained helper outlived its lost run");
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

/// The environment variable that has [`owning_shim`] run, which only the stand-in's process gets,
/// see [`Fixture::owning`].
const OWNING_SHIM_PROCESS: &str = "MICROMUX_TEST_OWNING_SHIM";

/// Stands in for a shim that owns the cleanup, in the process that [`Fixture::owning`] starts,
/// through the shim's own end of the lifecycle channel.
///
/// It records its pid, and in `$SHIM_LOG` each request it reads (`offer`, `stop`, or `closed` for
/// an end of file), then waits while `$SHIM_HOLD` exists, and reports a start that owns the
/// cleanup.
/// Its service ends on the request it reads next, or on its own once `end` exists when
/// `$SHIM_ENDS_ON_ITS_OWN` is set, with exit code 3, which it reports.
/// Then it reads the end of the supervisor's requests, and cleans up: with a log, it writes the
/// header
/// `micromux: cleanup after run 1` and reports it, then the output `line one` and `line two`, the
/// latter without a newline.
/// It waits while `hold-cleanup` exists, reports that the cleanup exited with 0, and records
/// `done`.
/// It ignores its terminal's hangup and its stop signals, and lives on when the supervisor's end
/// closes, as the shim does.
#[test]
fn owning_shim() -> eyre::Result<()> {
    use std::io::Write as _;

    if std::env::var_os(OWNING_SHIM_PROCESS).is_none() {
        return Ok(());
    }
    for signal in [
        signal_hook::consts::SIGHUP,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
    ] {
        signal_hook::flag::register(signal, std::sync::Arc::default())?;
    }
    let args = std::env::args().collect::<Vec<_>>();
    let flag = |name: &str| args.iter().skip_while(|arg| *arg != name).nth(1);
    let fd = flag("--lifecycle-fd")
        .ok_or_eyre("the shim got no lifecycle channel")?
        .parse()?;
    #[expect(
        unsafe_code,
        reason = "the stand-in's process got its end of the channel from the supervisor, and takes \
                  it only here"
    )]
    let adopted = unsafe { ShimEnd::adopt(fd) };
    let mut channel = adopted?;
    let variable = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .ok_or_else(|| eyre::eyre!("${name} is not set"))
    };
    let log = variable("SHIM_LOG")?;
    let record = |line: &str| -> eyre::Result<()> {
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)?;
        Ok(writeln!(log, "{line}")?)
    };
    let read_request = |channel: &mut ShimEnd| -> eyre::Result<()> {
        let request = loop {
            if let Some(request) = channel.next_request() {
                break request;
            }
            channel.wait(Duration::from_secs(1));
        };
        record(match request {
            Request::Offer { .. } => "offer",
            Request::Stop => "stop",
            Request::Closed => "closed",
        })
    };
    let wait_while = |exists: bool, path: &Path| {
        while path.exists() == exists {
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    std::fs::write(variable("SHIM_PID")?, std::process::id().to_string())?;
    read_request(&mut channel)?;
    wait_while(true, &variable("SHIM_HOLD")?);
    channel.report_started_owning_cleanup();
    if std::env::var_os("SHIM_ENDS_ON_ITS_OWN").is_some() {
        wait_while(false, Path::new("end"));
    } else {
        read_request(&mut channel)?;
    }
    channel.report_service_ended(3);
    read_request(&mut channel)?;
    if let Some(cleanup_log) = flag("--cleanup-log") {
        let header = "micromux: cleanup after run 1\n";
        std::fs::write(cleanup_log, header)?;
        channel.report_log_ready(header.len());
        let mut cleanup_log = std::fs::OpenOptions::new().append(true).open(cleanup_log)?;
        write!(cleanup_log, "line one\nline two")?;
    }
    wait_while(true, Path::new("hold-cleanup"));
    channel.report_cleanup(&crate::cleanup::Ending::Exited(0));
    record("done")
}

/// A probe that runs until it is stopped, and records its pid in `probe-pid`.
fn probe_until_stopped() -> crate::HealthcheckSpec {
    crate::HealthcheckSpec {
        test: ["sh", "-c", "echo $$ > probe-pid; exec sleep 60"]
            .map(str::to_string)
            .to_vec(),
        timeout: Duration::from_secs(60),
        ..crate::HealthcheckSpec::default()
    }
}

/// Waits until the run of `id`, which `stall` holds once its probe ended, ended the probe, as the
/// probe's finished attempt in the model tells, and returns whether the shim had read the end of
/// the supervisor's requests by then; then lets the run go on, and waits until the shim read it.
///
/// An end of the requests sent before the probe ended has half a second to reach the shim.
async fn released_before_the_probe_ended(
    fixture: &Fixture,
    run: &Run,
    id: &str,
    stall: stalls::Stall,
) -> eyre::Result<bool> {
    let released = || {
        fixture
            .read("shim-log")
            .lines()
            .any(|line| line == "closed")
    };
    let probe_ended = || {
        run.model
            .healthchecks(id)
            .last()
            .is_some_and(|attempt| attempt.result.is_some())
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !probe_ended() {
        eyre::ensure!(
            tokio::time::Instant::now() < deadline,
            "the probe never ended"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let released_early = released();
    drop(stall);
    while !released() {
        eyre::ensure!(
            tokio::time::Instant::now() < deadline,
            "the supervisor never ended its requests"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(released_early)
}

/// The warning the stop's watchdog logs for a shim that may own the cleanup.
const OVERRUN: &str = "overran its stop and cleanup's budget";

/// What the tracing of this test's thread logs from the warning level up, as plain lines.
#[derive(Clone, Default)]
struct Warnings(std::sync::Arc<parking_lot::Mutex<Vec<u8>>>);

impl std::io::Write for Warnings {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Warnings {
    /// Collects the warnings of this thread, where a test's runtime runs the run's task, until
    /// the returned guard is dropped.
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let warnings = Self::default();
        let writer = warnings.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        (warnings, tracing::subscriber::set_default(subscriber))
    }

    /// Waits up to thirty seconds for a warning that contains `text`.
    async fn wait_for(&self, text: &str) -> eyre::Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !String::from_utf8_lossy(&self.0.lock()).contains(text) {
            eyre::ensure!(
                tokio::time::Instant::now() < deadline,
                "nothing warned of {text:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }
}

/// Gives `service` the shortest budget for its stop and cleanup, which the stop's watchdog
/// reports the overrun of: the grace period, the probe's stop, a cleanup timeout of a tenth of a
/// second, and the fixed margins, about 17 seconds.
fn with_the_shortest_budget(mut service: Service) -> Service {
    if let Some(cleanup) = &mut service.spec.cleanup {
        cleanup.timeout = Duration::from_millis(100);
    }
    service
}

/// Only a contained service with a cleanup is offered it: the shim of one without finds nothing
/// on its channel before the stop.
#[tokio::test]
async fn only_a_service_with_a_cleanup_is_offered_it() -> eyre::Result<()> {
    let with = Fixture::new()?;
    let mut with_run = run(with.service("with", "sleep 60", "started")?, true);
    let without = Fixture::new()?;
    let mut service = without.service("without", "sleep 60", "started")?;
    service.spec.cleanup = None;
    let mut without_run = run(service, true);

    for run in [&mut with_run, &mut without_run] {
        until(run, is_started).await?;
        run.terminate.cancel();
        until_end(run).await?;
    }

    // The offer is its tag, then the run's generation, 1, in native byte order.
    let mut offer = vec![1];
    offer.extend(1_u64.to_ne_bytes());
    assert_eq!(std::fs::read(with.path("received"))?, offer);
    assert_eq!(std::fs::read(without.path("received"))?, Vec::<u8>::new());
    Ok(())
}

/// A stop before the start report closes the channel, which a shim from before the offer reads as
/// the stop, and which leaves a shim that owns the cleanup to run it without a further wait.
/// Such a shim may own the cleanup, so its stop's watchdog only reports that it overran the whole
/// budget of the stop and the cleanup, and never kills it.
#[tokio::test]
async fn a_stop_before_the_start_closes_the_channel_and_spares_the_owner() -> eyre::Result<()> {
    let (warnings, _logging) = Warnings::capture();
    let fixture = Fixture::owning()?;
    fixture.hold()?;
    let service = with_the_shortest_budget(fixture.service("early", "sleep 60", "")?);
    let mut run = run(service, true);
    let shim = pid_in(&fixture.path("shim-pid")).await?;

    // The stop comes before the shim's start report, which it holds past the stop's budget.
    run.terminate.cancel();
    warnings.wait_for(OVERRUN).await?;
    let killed_early = nix::sys::signal::kill(nix::unistd::Pid::from_raw(shim), None).is_err();
    fixture.release()?;
    let (events, end) = until_end(&mut run).await?;

    assert!(!killed_early, "the shim was killed before its start report");
    // The shim read the stop as an end of file, which also ended the requests.
    assert_eq!(fixture.read("shim-log"), "offer\nclosed\nclosed\ndone\n");
    assert!(
        !events.iter().any(is_started),
        "a stopped run reported its start"
    );
    assert!(events.iter().any(is_cleanup_started), "{events:?}");
    assert_eq!(end.exit_code, Some(3));
    assert_eq!(end.cleanup, Some(cleaned()));
    assert!(reaped(shim), "the shim was not reaped");
    Ok(())
}

/// A stop after the start report of a shim that owns the cleanup is a request that keeps the
/// channel open, which the supervisor closes for writing only once the run's probe ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_after_the_start_is_a_request_and_the_cleanup_follows_the_probe() -> eyre::Result<()>
{
    let fixture = Fixture::owning()?;
    let mut service = fixture.service("stopped", "sleep 60", "")?;
    service.spec.healthcheck = Some(probe_until_stopped());
    let stall = stalls::stall("stopped", Stage::ProbeStopped);
    let mut run = run(service, true);
    let shim = pid_in(&fixture.path("shim-pid")).await?;
    let started = until(&mut run, is_started).await?;
    pid_in(&fixture.path("probe-pid")).await?;

    run.terminate.cancel();
    let released_early = released_before_the_probe_ended(&fixture, &run, "stopped", stall).await?;
    let (events, end) = until_end(&mut run).await?;

    assert!(started.is_empty(), "{started:?}");
    assert!(
        !released_early,
        "the cleanup was released before the probe ended"
    );
    assert_eq!(fixture.read("shim-log"), "offer\nstop\nclosed\ndone\n");
    let killed = events.iter().position(is_killed);
    let cleanup_started = events.iter().position(is_cleanup_started);
    assert!(killed.is_some() && killed < cleanup_started, "{events:?}");
    assert_eq!(end.exit_code, Some(3));
    assert_eq!(end.cleanup, Some(cleaned()));
    assert!(reaped(shim), "the shim was not reaped");
    Ok(())
}

/// A service that ends on its own under a shim that owns the cleanup reads as stopping at once,
/// while the cleanup still runs, and the end of the requests reaches the shim only once the probe
/// ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_that_ends_on_its_own_is_cleaned_up_after_its_probe() -> eyre::Result<()> {
    let fixture = Fixture::owning()?;
    let mut service = fixture.service("ending", "sleep 60", "")?;
    service.spec.healthcheck = Some(probe_until_stopped());
    service
        .spec
        .environment
        .insert("SHIM_ENDS_ON_ITS_OWN".to_string(), "1".to_string());
    let stall = stalls::stall("ending", Stage::ProbeStopped);
    let mut run = run(service, true);
    let shim = pid_in(&fixture.path("shim-pid")).await?;
    until(&mut run, is_started).await?;
    pid_in(&fixture.path("probe-pid")).await?;

    // The service ends while its probe runs, and the cleanup holds.
    fixture.touch("hold-cleanup")?;
    fixture.touch("end")?;
    let before = until(&mut run, is_cleanup_started).await?;
    let released_early = released_before_the_probe_ended(&fixture, &run, "ending", stall).await?;
    let cleaning = fixture.read("shim-log");
    std::fs::remove_file(fixture.path("hold-cleanup"))?;
    let (after, end) = until_end(&mut run).await?;

    // The scheduler learned of the cleanup while it ran, not once the shim was reaped.
    assert_eq!(cleaning, "offer\nclosed\n");
    assert!(
        !released_early,
        "the cleanup was released before the probe ended"
    );
    assert!(!before.iter().any(is_killed), "{before:?}");
    assert!(after.is_empty(), "{after:?}");
    assert_eq!(fixture.read("shim-log"), "offer\nclosed\ndone\n");
    assert_eq!(end.exit_code, Some(3));
    assert_eq!(end.cleanup, Some(cleaned()));
    assert!(reaped(shim), "the shim was not reaped");
    Ok(())
}

/// A shim that owns the cleanup is never killed by its stop's watchdog, which only reports that
/// it overran the whole budget of the stop and the cleanup.
#[tokio::test]
async fn an_owned_cleanup_past_its_budget_is_left_to_finish() -> eyre::Result<()> {
    let (warnings, _logging) = Warnings::capture();
    let fixture = Fixture::owning()?;
    let service = with_the_shortest_budget(fixture.service("slow", "sleep 60", "")?);
    let mut run = run(service, true);
    let shim = pid_in(&fixture.path("shim-pid")).await?;
    until(&mut run, is_started).await?;

    fixture.touch("hold-cleanup")?;
    run.terminate.cancel();
    until(&mut run, is_cleanup_started).await?;
    warnings.wait_for(OVERRUN).await?;
    let killed = nix::sys::signal::kill(nix::unistd::Pid::from_raw(shim), None).is_err();
    std::fs::remove_file(fixture.path("hold-cleanup"))?;
    let (_, end) = until_end(&mut run).await?;

    assert!(
        !killed,
        "the watchdog killed the shim that owns the cleanup"
    );
    assert_eq!(fixture.read("shim-log"), "offer\nstop\nclosed\ndone\n");
    assert_eq!(end.cleanup, Some(cleaned()));
    assert!(reaped(shim), "the shim was not reaped");
    Ok(())
}

/// The cleanup's log is mirrored into the run's log from past the header that the shim wrote,
/// whole before the run's end, and left as it is: never truncated by the supervisor, and never
/// opened before the shim wrote the header, while it held the previous cleanup's output.
#[tokio::test]
async fn the_cleanup_log_is_mirrored_whole_from_its_header() -> eyre::Result<()> {
    let fixture = Fixture::owning()?;
    let mut service = fixture.service("logged", "sleep 60", "")?;
    if let Some(cleanup) = &mut service.spec.cleanup {
        cleanup.files = Some(crate::spec::CleanupFiles {
            log: fixture.path("cleanup.log"),
            lock: fixture.path("cleanup.lock"),
        });
    }
    service
        .spec
        .environment
        .insert("SHIM_ENDS_ON_ITS_OWN".to_string(), "1".to_string());
    std::fs::write(fixture.path("cleanup.log"), "old output\n")?;
    fixture.touch("end")?;
    let mut run = run(service, true);

    let (_, end) = until_end(&mut run).await?;
    let mirrored = run
        .model
        .logs("logged", None)
        .into_iter()
        .map(|line| line.line)
        .filter(|line| line.starts_with("[cleanup]"))
        .collect::<Vec<_>>();

    assert_eq!(mirrored, ["[cleanup] line one", "[cleanup] line two"]);
    assert_eq!(
        fixture.read("cleanup.log"),
        "micromux: cleanup after run 1\nline one\nline two"
    );
    assert_eq!(end.cleanup, Some(cleaned()));
    Ok(())
}

/// A run whose task is lost while the supervisor lives on ends its probe, and leaves the cleanup
/// to the shim that owns it, which reads the closed channel as the stop and as the end of the
/// requests.
#[tokio::test]
async fn a_lost_run_ends_its_probe_and_leaves_the_cleanup_to_its_owner() -> eyre::Result<()> {
    let fixture = Fixture::owning()?;
    let mut service = fixture.service("lost-owner", "sleep 60", "")?;
    service.spec.healthcheck = Some(probe_until_stopped());
    let mut run = run(service, true);
    let shim = pid_in(&fixture.path("shim-pid")).await?;
    until(&mut run, is_started).await?;
    let probe = pid_in(&fixture.path("probe-pid")).await?;

    run.task.abort();
    let aborted = (&mut run.task).await;
    // The probe's teardown runs on the runtime, which this test's waits leave free.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while nix::sys::signal::kill(nix::unistd::Pid::from_raw(probe), None).is_ok()
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let probe_gone = nix::sys::signal::kill(nix::unistd::Pid::from_raw(probe), None).is_err();
    let shim_reaped = reaped(shim);

    assert!(aborted.is_err_and(|err| err.is_cancelled()));
    assert!(probe_gone, "the lost run's probe still runs");
    assert!(shim_reaped, "the shim was not reaped");
    assert_eq!(fixture.read("shim-log"), "offer\nclosed\nclosed\ndone\n");
    Ok(())
}
