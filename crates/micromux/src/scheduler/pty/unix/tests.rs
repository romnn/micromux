use std::assert_matches;
use std::fs;

use color_eyre::eyre::{self, OptionExt as _};
use nix::{sys::signal::Signal, unistd::Pid};
use similar_asserts::assert_eq;

use super::super::*;
use super::termination::{KILL_VERIFICATION_INTERVAL, reap_retained, verify_reaped};
use super::*;
use crate::scheduler::input::{InputBudget, PtyInputKind, PtyInputPrepareError};
use crate::{MAX_PTY_INPUT_BATCH_BYTES, MAX_PTY_PASTE_BYTES};

#[derive(Clone, Debug)]
struct CountingKiller {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl portable_pty::ChildKiller for CountingKiller {
    fn kill(&mut self) -> io::Result<()> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
        Box::new(self.clone())
    }
}

struct ExitOnDropWriter {
    writer: Option<Box<dyn Write + Send>>,
    exited: Option<std::sync::mpsc::Sender<()>>,
    would_block: Option<std::sync::mpsc::Sender<()>>,
}

impl Write for ExitOnDropWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(writer) = self.writer.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "test PTY writer was already dropped",
            ));
        };
        let result = writer.write(buf);
        if matches!(&result, Err(err) if err.kind() == io::ErrorKind::WouldBlock)
            && let Some(would_block) = self.would_block.take()
        {
            let _ = would_block.send(());
        }
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        let Some(writer) = self.writer.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "test PTY writer was already dropped",
            ));
        };
        writer.flush()
    }
}

impl Drop for ExitOnDropWriter {
    fn drop(&mut self) {
        drop(self.writer.take());
        if let Some(exited) = self.exited.take() {
            let _ = exited.send(());
        }
    }
}

struct WaitingChild {
    exited: Mutex<std::sync::mpsc::Receiver<()>>,
    kill_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl std::fmt::Debug for WaitingChild {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WaitingChild")
            .finish_non_exhaustive()
    }
}

impl portable_pty::ChildKiller for WaitingChild {
    fn kill(&mut self) -> io::Result<()> {
        self.kill_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
        Box::new(CountingKiller {
            calls: self.kill_calls.clone(),
        })
    }
}

impl portable_pty::Child for WaitingChild {
    fn try_wait(&mut self) -> io::Result<Option<portable_pty::ExitStatus>> {
        match self.exited.lock().try_recv() {
            Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Ok(Some(portable_pty::ExitStatus::with_exit_code(0)))
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
        }
    }

    fn wait(&mut self) -> io::Result<portable_pty::ExitStatus> {
        self.exited
            .lock()
            .recv()
            .map_err(|err| io::Error::other(err.to_string()))?;
        Ok(portable_pty::ExitStatus::with_exit_code(0))
    }

    fn process_id(&self) -> Option<u32> {
        None
    }
}

fn target_with_invalid_os_ids(calls: Arc<std::sync::atomic::AtomicUsize>) -> TerminationTarget {
    TerminationTarget::new(
        Box::new(CountingKiller { calls }),
        Some(u32::MAX),
        LeaderIdentity {
            process_group_leader_id: Some(i32::MAX),
            stamp: None,
        },
        None,
    )
}

fn test_pty_handles(
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    size: Arc<AtomicU32>,
    log_reader: &LogReaderHandle,
) -> Result<(PtyHandles, PtyShutdown), Error> {
    let (events_tx, _events_rx) = mpsc::channel(1);
    PtyHandles::new(
        "svc".to_string(),
        RunId::new(1),
        events_tx,
        master,
        writer,
        size,
        log_reader,
    )
}

#[tokio::test]
async fn failed_sigterm_uses_backend_without_skipping_escalation() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut target = target_with_invalid_os_ids(calls.clone());
    let (events_tx, mut events_rx) = mpsc::channel(1);
    let service_id = "svc".to_string();
    let run_id = RunId::new(7);

    let started = target
        .request(
            &events_tx,
            &service_id,
            run_id,
            crate::spec::DEFAULT_STOP_GRACE_PERIOD,
            crate::spec::StopSignal::default(),
        )
        .await;

    assert!(!started.escalated);
    assert!(started.kill_deadline.is_some());
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    target.process.force_kill();
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_matches!(
        events_rx.recv().await,
        Some(ProcessEvent::Killed {
            service_id: killed_service_id,
            run_id: killed_run_id,
        }) if killed_service_id == service_id && killed_run_id == run_id
    );
}

/// Regression: descendants that move into their own process group (as turborepo
/// task runners do) must not survive the forced sweep, which previously reached
/// only the leader's own group.
#[tokio::test]
async fn force_kill_reaps_descendants_that_left_the_process_group() -> eyre::Result<()> {
    use std::os::unix::process::CommandExt as _;

    // `set -m` enables job control, so the background sleep runs in its own
    // process group and killpg on the shell's group cannot reach it.
    let mut child = std::process::Command::new("bash")
        .args(["-c", "set -m; sleep 30 & wait"])
        .process_group(0)
        .spawn()?;
    let root = child.id();

    let root_stamp = crate::process_tree::stamp(root)
        .ok_or_else(|| eyre::eyre!("expected a stamp for the live shell"))?;

    // Wait for the escaped sleep to fork and move into its own group: bash calls
    // `setpgid` after `fork`, so a walk in between still sees the leader's group.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let left_group = |escapees: &[crate::process_tree::Descendant]| {
        escapees
            .iter()
            .any(|descendant| descendant.process_group.is_some_and(|group| group != root))
    };
    let mut escapees = crate::process_tree::descendants(root_stamp);
    while !left_group(&escapees) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        escapees = crate::process_tree::descendants(root_stamp);
    }
    if escapees.is_empty() {
        let _ = child.kill();
        let _ = child.wait();
        eyre::bail!("expected the escaped sleep to appear under the shell");
    }

    // The premise of the test is that `killpg` alone cannot reach these; if the
    // job were ever observed between `fork` and `setpgid` it would still be in
    // the leader's group and the test would silently degrade to a no-op.
    let leader_group = escapees
        .iter()
        .filter(|descendant| descendant.process_group != Some(root))
        .count();

    let mut target = TerminationTarget::new(
        Box::new(CountingKiller {
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }),
        Some(root),
        LeaderIdentity {
            process_group_leader_id: Some(i32::try_from(root)?),
            stamp: Some(root_stamp),
        },
        None,
    );
    target.process.force_kill_swept().await;
    // Reap the shell so the leader cannot linger as a zombie during polling.
    // Kill first: if the sweep regressed, `wait` would otherwise block on
    // `sleep 30 & wait` and turn a clean failure into a near-timeout.
    let _ = child.kill();
    let _ = child.wait();

    // Poll for the escapees to disappear: the kernel still has to reparent the
    // orphans to init and reap them after the SIGKILL sweep.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let all_gone = loop {
        let all_gone = escapees
            .iter()
            .all(|descendant| !crate::process_tree::is_alive(descendant.stamp));
        if all_gone || std::time::Instant::now() >= deadline {
            break all_gone;
        }
        std::thread::sleep(Duration::from_millis(25));
    };

    // Best-effort cleanup so a regression does not leak the sleeps.
    if !all_gone {
        for descendant in &escapees {
            let _ = crate::process_tree::send_signal(descendant.stamp, Signal::SIGKILL);
        }
    }
    eyre::ensure!(
        leader_group > 0,
        "no descendant left the leader's group; killpg alone would have reaped these"
    );
    eyre::ensure!(
        all_gone,
        "escaped descendants survived force_kill: {escapees:?}"
    );
    Ok(())
}

/// The graceful stop request must deliver the configured signal: an INT trap
/// writes a marker file, which SIGTERM, SIGHUP, SIGQUIT, or SIGKILL would all
/// fail to run.
#[tokio::test]
async fn request_delivers_configured_stop_signal() -> eyre::Result<()> {
    use std::os::unix::process::CommandExt as _;

    let fixture_dir = crate::test_util::unique_tmp_dir("stop-signal");
    fs::create_dir_all(&fixture_dir)?;
    let marker = fixture_dir.join("trapped");
    let ready = fixture_dir.join("ready");
    // Announce readiness only once the trap is installed. Signalling before bash
    // reaches the `trap` builtin kills it on the default SIGINT disposition, so
    // without this handshake the test fails most of the time. Paths travel
    // through the environment because interpolating them into the script breaks
    // on any TMPDIR containing a space or quote.
    // The loop is bounded so a failing run cannot leave the fixture behind.
    let script = "trap 'echo done > \"$MICROMUX_MARKER\"; exit 0' INT; \
                  : > \"$MICROMUX_READY\"; for ((i=0;i<120;i++)); do sleep 1; done";
    let mut child = std::process::Command::new("bash")
        .args(["-c", script])
        .env("MICROMUX_MARKER", &marker)
        .env("MICROMUX_READY", &ready)
        .process_group(0)
        .spawn()?;
    let root = child.id();

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let trap_installed = ready.exists();

    let mut target = TerminationTarget::new(
        Box::new(CountingKiller {
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }),
        Some(root),
        LeaderIdentity {
            process_group_leader_id: Some(i32::try_from(root)?),
            stamp: crate::process_tree::stamp(root),
        },
        None,
    );
    let (events_tx, _events_rx) = mpsc::channel(1);
    target
        .request(
            &events_tx,
            &"svc".to_string(),
            RunId::new(9),
            Duration::from_secs(5),
            crate::spec::StopSignal::Int,
        )
        .await;

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !marker.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    let marker_written = marker.exists();

    // Cleanup regardless of outcome so a failure does not leak the shell.
    let _ = nix::sys::signal::killpg(Pid::from_raw(i32::try_from(root)?), Signal::SIGKILL);
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&fixture_dir);

    eyre::ensure!(trap_installed, "fixture never installed its INT trap");
    eyre::ensure!(
        marker_written,
        "INT trap did not run; the configured stop signal was not delivered"
    );
    Ok(())
}

/// Regression: a descendant that ignores the stop signal must still be reaped
/// when the leader itself exits promptly.
///
/// The leader's exit ends the termination loop and reparents its descendants,
/// so nothing can rediscover them afterwards. Only the snapshot retained from
/// the graceful pass can still reach the escapee.
#[tokio::test]
async fn descendants_are_reaped_when_the_leader_exits_first() -> eyre::Result<()> {
    use std::os::unix::process::CommandExt as _;

    let fixture_dir = crate::test_util::unique_tmp_dir("leader-exits-first");
    fs::create_dir_all(&fixture_dir)?;
    let ready = fixture_dir.join("ready");
    // The background child ignores SIGTERM and runs in its own process group,
    // so neither the graceful signal nor a killpg can reap it. The leader exits
    // as soon as it is signalled. Everything is time-bounded: if the retention
    // this test guards ever regresses, the child is orphaned with no pid
    // recorded anywhere, and an unbounded fixture would leak it permanently.
    // The child blocks on one long sleep rather than respawning short ones,
    // which would race the sweep's final scan and flake the leak detection.
    let script = "set -m; (trap '' TERM; sleep 120 & : > \"$MICROMUX_READY\"; wait) & \
         trap 'exit 0' TERM; for ((i=0;i<600;i++)); do sleep 0.2; done";
    let mut child = std::process::Command::new("bash")
        .args(["-c", script])
        .env("MICROMUX_READY", &ready)
        .process_group(0)
        .spawn()?;
    let root = child.id();
    let root_stamp = crate::process_tree::stamp(root)
        .ok_or_else(|| eyre::eyre!("expected a stamp for the live shell"))?;

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }

    let mut target = TerminationTarget::new(
        Box::new(CountingKiller {
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }),
        Some(root),
        LeaderIdentity {
            process_group_leader_id: Some(i32::try_from(root)?),
            stamp: Some(root_stamp),
        },
        None,
    );
    let (events_tx, _events_rx) = mpsc::channel(1);
    target
        .request(
            &events_tx,
            &"svc".to_string(),
            RunId::new(13),
            Duration::from_millis(250),
            crate::spec::StopSignal::Term,
        )
        .await;

    let escapees = std::mem::take(&mut target.process.retained);
    // The leader dies to its own TERM handler, mimicking the loop's wait branch.
    let _ = child.wait();

    let _ = reap_retained(
        &"svc".to_string(),
        RunId::new(13),
        escapees.clone(),
        None,
        Some(tokio::time::Instant::now() + Duration::from_millis(250)),
    )
    .await;

    // SIGKILL delivery is asynchronous; give the kernel a moment to reap.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let all_gone = loop {
        let all_gone = escapees
            .iter()
            .all(|descendant| !crate::process_tree::is_alive(descendant.stamp));
        if all_gone || std::time::Instant::now() >= deadline {
            break all_gone;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    // Best-effort cleanup so a regression does not leak the fixture.
    for descendant in &escapees {
        let _ = crate::process_tree::send_signal(descendant.stamp, Signal::SIGKILL);
    }
    let _ = fs::remove_dir_all(&fixture_dir);

    eyre::ensure!(
        !escapees.is_empty(),
        "expected the TERM-ignoring child to be retained from the graceful pass"
    );
    eyre::ensure!(
        all_gone,
        "descendant that ignored SIGTERM survived after the leader exited"
    );
    Ok(())
}

/// Dropping the spawn guard without disarming — the failed-startup path — must
/// sweep the descendants the child managed to fork before setup failed,
/// including ones that already escaped the process group: the child has been
/// executing since spawn, so "it had no chance to fork" does not hold.
#[tokio::test]
async fn dropping_spawn_guard_sweeps_escaped_descendants() -> eyre::Result<()> {
    use std::os::unix::process::CommandExt as _;

    let fixture_dir = crate::test_util::unique_tmp_dir("guard-drop-sweep");
    fs::create_dir_all(&fixture_dir)?;
    let ready = fixture_dir.join("ready");
    let escapee_pid_file = fixture_dir.join("escapee-pid");
    // The escapee moves to its own group (`set -m`), out of the killpg's reach;
    // only the guard's walk can find it. Everything blocks on bounded sleeps.
    let script = "set -m; \
         bash -c 'echo $$ > \"$MICROMUX_ESCAPEE_PID\"; sleep 120 & \
                  : > \"$MICROMUX_READY\"; wait' & \
         wait";
    let mut child = std::process::Command::new("bash")
        .args(["-c", script])
        .env("MICROMUX_READY", &ready)
        .env("MICROMUX_ESCAPEE_PID", &escapee_pid_file)
        .process_group(0)
        .spawn()?;
    let root = child.id();
    let root_stamp = crate::process_tree::stamp(root)
        .ok_or_else(|| eyre::eyre!("expected a stamp for the live shell"))?;

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let escapee_pid: i32 = fs::read_to_string(&escapee_pid_file)?.trim().parse()?;

    let guard = SpawnedChildGuard::new(
        Box::new(CountingKiller {
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }),
        Some(root),
        LeaderIdentity {
            process_group_leader_id: Some(i32::try_from(root)?),
            stamp: Some(root_stamp),
        },
    );
    // No disarm: this is the startup-error path.
    drop(guard);

    // The kills are synchronous but the deaths are not; `ESRCH` proves the
    // escapee is fully retired.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let escapee_gone = loop {
        let gone = nix::sys::signal::kill(Pid::from_raw(escapee_pid), None)
            == Err(nix::errno::Errno::ESRCH);
        if gone || std::time::Instant::now() >= deadline {
            break gone;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    // Best-effort cleanup so a regression does not leak the fixture.
    let _ = nix::sys::signal::kill(Pid::from_raw(escapee_pid), Signal::SIGKILL);
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&fixture_dir);

    eyre::ensure!(
        escapee_gone,
        "escapee {escapee_pid} survived the spawn guard's failed-startup sweep"
    );
    Ok(())
}

/// A descendant that outlived the service must be force-killed by the cleanup
/// task rather than leaking silently — and so must the worker it forked after
/// the retained snapshot, which only the pre-kill expansion can discover.
///
/// The fixture ignores SIGTERM because the real target population has already
/// survived the graceful pass; accepting any exit here would let a regression to
/// SIGTERM pass unnoticed. Its single background sleep is forked before the
/// readiness handshake, so the expansion observes it deterministically; the
/// sleep itself bounds the fixture should a failing run leave it behind.
#[tokio::test]
async fn kill_verification_reaps_surviving_descendants() -> eyre::Result<()> {
    use std::os::unix::process::ExitStatusExt as _;

    let fixture_dir = crate::test_util::unique_tmp_dir("kill-verification");
    fs::create_dir_all(&fixture_dir)?;
    let ready = fixture_dir.join("ready");
    let worker_pid_file = fixture_dir.join("worker-pid");
    let mut child = std::process::Command::new("bash")
        .args([
            "-c",
            "trap '' TERM; sleep 120 & echo $! > \"$MICROMUX_WORKER_PID\"; \
             : > \"$MICROMUX_READY\"; wait",
        ])
        .env("MICROMUX_READY", &ready)
        .env("MICROMUX_WORKER_PID", &worker_pid_file)
        .spawn()?;
    let stamp = crate::process_tree::stamp(child.id())
        .ok_or_else(|| eyre::eyre!("expected a stamp for the live fixture"))?;

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let worker_pid: u32 = fs::read_to_string(&worker_pid_file)?.trim().parse()?;

    // Hand the live process to the reaper as if the sweep had missed it;
    // `kill_at: None` mirrors the escalation path where the grace window has
    // already elapsed, so the SIGKILL is delivered before this returns. The
    // worker is deliberately absent from the retained set: only the expansion
    // can reach it.
    let survivors = reap_retained(
        &"svc".to_string(),
        RunId::new(11),
        vec![crate::process_tree::Descendant {
            stamp,
            process_group: None,
        }],
        None,
        None,
    )
    .await;
    let worker_swept = survivors.iter().any(|survivor| survivor.pid == worker_pid);

    // The child is ours, so its death is observable via try_wait. The deadline
    // tracks the verification interval so raising that constant does not
    // silently break this test.
    let deadline = std::time::Instant::now() + KILL_VERIFICATION_INTERVAL * 25;
    let mut status = None;
    while status.is_none() && std::time::Instant::now() < deadline {
        status = child.try_wait()?;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // The verification tail must observe the deaths and return without incident.
    verify_reaped(&"svc".to_string(), RunId::new(11), survivors).await;

    // The worker reparented on the fixture's death; wait for the kernel to
    // fully retire it. `kill -0` is used rather than a stamp read: it keeps
    // succeeding for an unreaped zombie and cannot transiently misreport a
    // live process under load, so `ESRCH` proves the worker — and its copies
    // of the test's output handles — are certainly gone before the test exits.
    let worker_gone = match i32::try_from(worker_pid) {
        Ok(pid) => {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let gone = nix::sys::signal::kill(Pid::from_raw(pid), None)
                    == Err(nix::errno::Errno::ESRCH);
                if gone || std::time::Instant::now() >= deadline {
                    break gone;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
        Err(_) => false,
    };

    // Best-effort cleanup so a regression does not leak the fixture.
    let _ = child.kill();
    let _ = child.wait();
    if let Ok(worker_pid) = i32::try_from(worker_pid) {
        let _ = nix::sys::signal::kill(Pid::from_raw(worker_pid), Signal::SIGKILL);
    }
    let _ = fs::remove_dir_all(&fixture_dir);

    let status =
        status.ok_or_else(|| eyre::eyre!("the reaper did not kill the surviving descendant"))?;
    eyre::ensure!(
        status.signal() == Some(nix::libc::SIGKILL),
        "the reaper must escalate to SIGKILL, got {status:?}"
    );
    eyre::ensure!(
        worker_swept,
        "the expansion must sweep the worker the retained stamps did not name"
    );
    eyre::ensure!(
        worker_gone,
        "the swept worker survived the forced termination"
    );
    Ok(())
}

#[tokio::test]
async fn saturated_event_channel_does_not_delay_or_drop_termination_signal() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut target = target_with_invalid_os_ids(calls.clone());
    let (events_tx, mut events_rx) = mpsc::channel(1);
    events_tx
        .send(ProcessEvent::Killed {
            service_id: "occupied".to_string(),
            run_id: RunId::new(1),
        })
        .await
        .expect("test channel should accept its first event");

    let mut started = target
        .request(
            &events_tx,
            &"svc".to_string(),
            RunId::new(7),
            Duration::from_secs(1),
            crate::spec::StopSignal::default(),
        )
        .await;

    assert!(started.kill_deadline.is_some());
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(started.pending_notification.is_some());
    assert_matches!(
        events_rx.recv().await,
        Some(ProcessEvent::Killed { service_id, .. }) if service_id == "occupied"
    );
    if let Some(notification) = started.pending_notification.take() {
        assert!(notification.await.is_ok());
    }
    assert_matches!(
        events_rx.recv().await,
        Some(ProcessEvent::Killed {
            service_id,
            run_id,
        }) if service_id == "svc" && run_id == RunId::new(7)
    );
}

#[test]
fn bounded_log_split_preserves_utf8_characters() {
    let line = format!("x{}tail", "é".repeat(PTY_LOG_LINE_MAX_BYTES / 2 + 1));
    let split = bounded_line_split(line.as_bytes());

    assert!(std::str::from_utf8(&line.as_bytes()[..split]).is_ok());
    assert!(std::str::from_utf8(&line.as_bytes()[split..]).is_ok());
    assert!(split <= PTY_LOG_LINE_MAX_BYTES);
    assert_eq!(
        bounded_line_split(&vec![0x80; PTY_LOG_LINE_MAX_BYTES + 1]),
        PTY_LOG_LINE_MAX_BYTES
    );
}

/// Dropping the PTY writer at run teardown must not type anything into the terminal.
///
/// A typed line would reach a child that still holds the terminal, and its echo would come
/// back to the log reader as a blank record the child never wrote.
#[test]
fn dropping_the_pty_writer_types_nothing_into_the_terminal() -> eyre::Result<()> {
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .map_err(|err| eyre::eyre!("failed to open test PTY: {err}"))?;
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|err| eyre::eyre!("failed to clone test PTY reader: {err}"))?;

    drop(open_pty_writer(pair.master.as_ref())?);

    // The slave stays open with the default echoing line discipline, which echoes master
    // input back in order.
    // Everything echoed before this sentinel therefore came from dropping the writer.
    let mut sentinel = open_pty_writer(pair.master.as_ref())?;
    sentinel.write_all(b"Z")?;

    let (echo_tx, echo_rx) = std_mpsc::channel();
    thread::spawn(move || {
        let mut echo = Vec::new();
        let mut buf = [0u8; 64];
        while !echo.contains(&b'Z') {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => echo.extend_from_slice(buf.get(..n).unwrap_or_default()),
            }
        }
        let _ = echo_tx.send(echo);
    });
    let echo = echo_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|err| eyre::eyre!("the sentinel echo never arrived: {err}"))?;

    // Only the sentinel comes back, so the drop wrote nothing to the terminal.
    assert_eq!(String::from_utf8_lossy(&echo), "Z");
    Ok(())
}

#[test]
fn paste_occupies_one_atomic_writer_queue_entry() -> eyre::Result<()> {
    let (write_queue, queued) = std_mpsc::sync_channel(1);
    let handles = PtyHandles {
        master: Arc::new(Mutex::new(None)),
        write_queue: Arc::new(Mutex::new(Some(write_queue))),
        size: Arc::new(AtomicU32::new(0)),
    };
    let paste = vec![b'x'; MAX_PTY_INPUT_BATCH_BYTES + 17];
    let budget = InputBudget::shared_with_limit(MAX_PTY_PASTE_BYTES);
    let input = PreparedPtyInput::prepare(
        &budget,
        "svc".to_string(),
        paste.clone(),
        PtyInputKind::Paste,
    )?;

    handles.write_input(input)?;

    match queued.try_recv() {
        Ok(PtyWrite::Input(input)) if input.kind() == PtyInputKind::Paste => {
            assert_eq!(input.data(), paste);
        }
        Ok(PtyWrite::Input(_) | PtyWrite::TerminalResponse(_)) => {
            panic!("paste was split into another queue entry")
        }
        Err(err) => panic!("paste was not queued: {err}"),
    }
    assert_matches!(queued.try_recv(), Err(std_mpsc::TryRecvError::Empty));
    Ok(())
}

#[test]
fn input_byte_budget_is_shared_across_service_queues() -> eyre::Result<()> {
    let input_budget = InputBudget::shared_with_limit(2 * MAX_PTY_PASTE_BYTES);
    let (first_queue, first_queued) = std_mpsc::sync_channel(2);
    let first = PtyHandles {
        master: Arc::new(Mutex::new(None)),
        write_queue: Arc::new(Mutex::new(Some(first_queue))),
        size: Arc::new(AtomicU32::new(0)),
    };
    let (second_queue, second_queued) = std_mpsc::sync_channel(2);
    let second = PtyHandles {
        master: Arc::new(Mutex::new(None)),
        write_queue: Arc::new(Mutex::new(Some(second_queue))),
        size: Arc::new(AtomicU32::new(0)),
    };
    let paste = vec![b'x'; MAX_PTY_PASTE_BYTES];

    first.write_input(PreparedPtyInput::prepare(
        &input_budget,
        "first".to_string(),
        paste.clone(),
        PtyInputKind::Paste,
    )?)?;
    second.write_input(PreparedPtyInput::prepare(
        &input_budget,
        "second".to_string(),
        paste.clone(),
        PtyInputKind::Paste,
    )?)?;
    assert_matches!(
        PreparedPtyInput::prepare(
            &input_budget,
            "first".to_string(),
            paste.clone(),
            PtyInputKind::Paste,
        ),
        Err(PtyInputPrepareError::BudgetExhausted { .. })
    );

    drop(second_queued.recv()?);
    first.write_input(PreparedPtyInput::prepare(
        &input_budget,
        "first".to_string(),
        paste,
        PtyInputKind::Paste,
    )?)?;
    drop(first_queued);
    Ok(())
}

#[test]
fn pty_input_write_times_out_when_the_slave_queue_is_full() -> eyre::Result<()> {
    let fixture_dir = tempfile::tempdir()?;
    let ready_file = fixture_dir.path().join("ready");
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .map_err(|err| eyre::eyre!("failed to open test PTY: {err}"))?;
    let mut command = portable_pty::CommandBuilder::new("sh");
    command.args(["-c", "stty raw -echo; : > \"$READY\"; exec sleep 60"]);
    command.env("READY", &ready_file);
    let mut child = pair
        .slave
        .spawn_command(command)
        .map_err(|err| eyre::eyre!("failed to spawn stalled raw-mode reader: {err}"))?;
    let poll_write = configure_nonblocking_pty(pair.master.as_ref())?;
    let (cancel_read, cancellation) = PtyCancellation::pipe()?;
    let writer = open_pty_writer(pair.master.as_ref())?;
    let (events_tx, _events_rx) = mpsc::channel(1);
    let mut writer = PtyWriter {
        service_id: "svc".to_string(),
        run_id: RunId::new(1),
        events_tx,
        cancellation,
        endpoint: WriterEndpoint {
            writer,
            poll_write,
            cancel_read,
            poller: PtyPoller::new()?,
        },
    };

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    while !ready_file.exists() {
        if Instant::now() >= ready_deadline {
            let _ = child.kill();
            let _ = child.wait();
            eyre::bail!("stalled raw-mode reader did not become ready");
        }
        thread::sleep(Duration::from_millis(10));
    }

    // The slave never drains its raw-mode input queue, so the worker must abandon this
    // batch at its deadline instead of remaining occupied forever.
    let started_at = Instant::now();
    let write_result = writer.write_input(&vec![b'x'; 1024 * 1024]);
    let write_elapsed = started_at.elapsed();

    let _ = child.kill();
    let _ = child.wait();
    if !matches!(
        &write_result,
        Err(err) if err.kind() == io::ErrorKind::TimedOut
    ) {
        eyre::bail!("stalled PTY write did not time out: {write_result:?}");
    }
    let earliest_timeout = PTY_INPUT_WRITE_TIMEOUT.saturating_sub(Duration::from_millis(100));
    if write_elapsed < earliest_timeout {
        eyre::bail!("stalled PTY write returned before the retry deadline");
    }
    if write_elapsed >= Duration::from_secs(3) {
        eyre::bail!("stalled PTY write exceeded its retry deadline");
    }
    Ok(())
}

#[test]
fn active_pty_input_retains_its_global_budget_without_blocking_enqueue() -> eyre::Result<()> {
    let fixture_dir = tempfile::tempdir()?;
    let ready_file = fixture_dir.path().join("ready");
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .map_err(|err| eyre::eyre!("failed to open test PTY: {err}"))?;
    let mut command = portable_pty::CommandBuilder::new("sh");
    command.args(["-c", "stty raw -echo; : > \"$READY\"; exec sleep 60"]);
    command.env("READY", &ready_file);
    let mut child = pair
        .slave
        .spawn_command(command)
        .map_err(|err| eyre::eyre!("failed to spawn stalled raw-mode reader: {err}"))?;
    let writer = open_pty_writer(pair.master.as_ref())?;
    let (would_block_tx, would_block_rx) = std::sync::mpsc::channel();
    let writer = ExitOnDropWriter {
        writer: Some(writer),
        exited: None,
        would_block: Some(would_block_tx),
    };
    let log_reader = LogReaderHandle::test_dummy();
    let (events_tx, mut events_rx) = mpsc::channel(1);
    let (handles, shutdown) = PtyHandles::new(
        "svc".to_string(),
        RunId::new(7),
        events_tx,
        pair.master,
        Box::new(writer),
        Arc::new(AtomicU32::new(0)),
        &log_reader,
    )?;

    let ready_deadline = Instant::now() + Duration::from_secs(3);
    while !ready_file.exists() {
        if Instant::now() >= ready_deadline {
            let _ = child.kill();
            let _ = child.wait();
            eyre::bail!("stalled raw-mode reader did not become ready");
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Enqueuing is the scheduler-facing operation. It must return well before the writer
    // worker reaches its backpressure deadline.
    let started_at = Instant::now();
    let budget = InputBudget::shared_with_limit(MAX_PTY_INPUT_BATCH_BYTES);
    handles.write_input(PreparedPtyInput::prepare(
        &budget,
        "svc".to_string(),
        vec![b'x'; MAX_PTY_INPUT_BATCH_BYTES],
        PtyInputKind::Input,
    )?)?;
    let enqueue_elapsed = started_at.elapsed();
    would_block_rx
        .recv_timeout(Duration::from_secs(3))
        .map_err(|err| eyre::eyre!("PTY writer did not reach backpressure: {err}"))?;
    assert_matches!(
        PreparedPtyInput::prepare(&budget, "svc".to_string(), vec![b'y'], PtyInputKind::Input,),
        Err(PtyInputPrepareError::BudgetExhausted { .. })
    );
    let event_deadline = Instant::now() + Duration::from_secs(3);
    let dropped = loop {
        match events_rx.try_recv() {
            Ok(event) => break event,
            Err(mpsc::error::TryRecvError::Empty) if Instant::now() < event_deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => eyre::bail!("PTY writer did not report discarded input: {err}"),
        }
    };
    assert_matches!(
        dropped,
        ProcessEvent::InputDropped {
            service_id,
            run_id,
            input_kind: "input",
            ..
        } if service_id == "svc" && run_id == RunId::new(7)
    );

    shutdown.close();
    let _ = child.kill();
    let _ = child.wait();
    let latest_enqueue = PTY_INPUT_WRITE_TIMEOUT.saturating_sub(Duration::from_millis(100));
    if enqueue_elapsed >= latest_enqueue {
        eyre::bail!("PTY input enqueue waited for slave backpressure");
    }
    Ok(())
}

#[test]
fn pty_input_write_retries_backpressure_for_an_active_raw_reader() -> eyre::Result<()> {
    const INPUT_LEN: usize = 64 * 1024;

    let expected_len = u64::try_from(INPUT_LEN)?;
    let fixture_dir = tempfile::tempdir()?;
    let ready_file = fixture_dir.path().join("ready");
    let output_file = fixture_dir.path().join("output");
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .map_err(|err| eyre::eyre!("failed to open test PTY: {err}"))?;
    let mut command = portable_pty::CommandBuilder::new("sh");
    command.args([
        "-c",
        "stty raw -echo; : > \"$READY\"; exec head -c \"$INPUT_LEN\" > \"$OUTPUT\"",
    ]);
    command.env("READY", &ready_file);
    command.env("OUTPUT", &output_file);
    command.env("INPUT_LEN", INPUT_LEN.to_string());
    let mut child = pair
        .slave
        .spawn_command(command)
        .map_err(|err| eyre::eyre!("failed to spawn raw-mode reader: {err}"))?;
    let writer = open_pty_writer(pair.master.as_ref())?;
    let log_reader = LogReaderHandle::test_dummy();
    let (handles, shutdown) = test_pty_handles(
        pair.master,
        writer,
        Arc::new(AtomicU32::new(0)),
        &log_reader,
    )?;

    let transfer_result = (|| -> eyre::Result<()> {
        let ready_deadline = Instant::now() + Duration::from_secs(3);
        while !ready_file.exists() {
            if Instant::now() >= ready_deadline {
                eyre::bail!("raw-mode reader did not become ready");
            }
            thread::sleep(Duration::from_millis(10));
        }

        let input = vec![b'x'; INPUT_LEN];
        let budget = InputBudget::shared_with_limit(INPUT_LEN);
        handles.write_input(PreparedPtyInput::prepare(
            &budget,
            "svc".to_string(),
            input,
            PtyInputKind::Input,
        )?)?;

        // Raw-mode queues are much smaller than this paste.
        //
        // The complete output proves transient `EAGAIN` was retried rather than treated as
        // a terminal write failure.
        let output_deadline = Instant::now() + Duration::from_secs(3);
        while fs::metadata(&output_file).map_or(0, |metadata| metadata.len()) < expected_len {
            if Instant::now() >= output_deadline {
                eyre::bail!("raw-mode reader received truncated input");
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    })();

    if transfer_result.is_err() {
        let _ = child.kill();
    }
    let wait_result = child.wait();
    shutdown.close();
    transfer_result?;
    let status = wait_result?;
    if !status.success() {
        eyre::bail!("raw-mode reader exited with {status}");
    }
    Ok(())
}

#[test]
fn pty_input_timeout_measures_stalls_instead_of_total_transfer_time() -> eyre::Result<()> {
    const INPUT_LEN: usize = 128 * 1024;
    const READ_SIZE: usize = 8 * 1024;
    const READ_INTERVAL: Duration = Duration::from_millis(100);

    let mut pipe = Pipe::new()?;
    pipe.write.set_non_blocking(true)?;
    let poll_write = pipe.write.try_clone()?;
    let (cancel_read, cancellation) = PtyCancellation::pipe()?;
    let (events_tx, _events_rx) = mpsc::channel(1);
    let mut writer = PtyWriter {
        service_id: "svc".to_string(),
        run_id: RunId::new(1),
        events_tx,
        cancellation,
        endpoint: WriterEndpoint {
            writer: Box::new(pipe.write),
            poll_write,
            cancel_read,
            poller: PtyPoller::new()?,
        },
    };
    let reader = thread::spawn(move || -> io::Result<usize> {
        let mut reader = pipe.read;
        let mut total = 0;
        let mut buffer = [0; READ_SIZE];
        loop {
            let read = reader.read(&mut buffer)?;
            if read == 0 {
                return Ok(total);
            }
            total += read;
            thread::sleep(READ_INTERVAL);
        }
    });

    let started = Instant::now();
    let result = writer.write_input(&vec![b'x'; INPUT_LEN]);
    let elapsed = started.elapsed();
    drop(writer);
    let received = reader
        .join()
        .map_err(|_| eyre::eyre!("slow pipe reader panicked"))??;

    result?;
    assert_eq!(received, INPUT_LEN);
    if elapsed <= PTY_INPUT_WRITE_TIMEOUT {
        eyre::bail!("test transfer did not outlive one stall interval");
    }
    Ok(())
}

#[test]
fn input_drop_notification_cannot_pin_the_pty_writer() -> eyre::Result<()> {
    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "injected PTY write failure",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let (events_tx, mut events_rx) = mpsc::channel(1);
    events_tx.try_send(ProcessEvent::Killed {
        service_id: "occupied".to_string(),
        run_id: RunId::new(1),
    })?;
    let poll_pipe = Pipe::new()?;
    let (cancel_read, cancellation) = PtyCancellation::pipe()?;
    let writer = PtyWriter {
        service_id: "svc".to_string(),
        run_id: RunId::new(7),
        events_tx,
        cancellation,
        endpoint: WriterEndpoint {
            writer: Box::new(FailingWriter),
            poll_write: poll_pipe.write,
            cancel_read,
            poller: PtyPoller::new()?,
        },
    };
    let (write_tx, write_rx) = std_mpsc::sync_channel(1);
    let budget = InputBudget::shared_with_limit(1);
    let input =
        PreparedPtyInput::prepare(&budget, "svc".to_string(), vec![b'x'], PtyInputKind::Input)?;
    write_tx.send(PtyWrite::Input(input))?;
    drop(write_tx);
    let (finished_tx, finished_rx) = std_mpsc::channel();
    let worker = thread::spawn(move || {
        writer.run(&write_rx);
        let _ = finished_tx.send(());
    });

    if let Err(err) = finished_rx.recv_timeout(Duration::from_secs(1)) {
        // Release an implementation that accidentally blocks on the full event channel so
        // the test does not leak its worker while reporting the regression.
        let _ = events_rx.try_recv();
        let _ = worker.join();
        return Err(eyre::eyre!(
            "PTY writer was pinned by its notification: {err}"
        ));
    }
    worker
        .join()
        .map_err(|_| eyre::eyre!("PTY writer thread panicked"))?;

    assert_matches!(
        events_rx.try_recv(),
        Ok(ProcessEvent::Killed { service_id, .. }) if service_id == "occupied"
    );
    PreparedPtyInput::prepare(&budget, "svc".to_string(), vec![b'y'], PtyInputKind::Input)?;
    Ok(())
}

#[test]
fn pty_terminal_response_survives_extended_backpressure() -> eyre::Result<()> {
    const RESPONSE_LEN: usize = 64 * 1024;

    let expected_len = u64::try_from(RESPONSE_LEN)?;
    let fixture_dir = tempfile::tempdir()?;
    let ready_file = fixture_dir.path().join("ready");
    let output_file = fixture_dir.path().join("output");
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .map_err(|err| eyre::eyre!("failed to open test PTY: {err}"))?;
    let mut command = portable_pty::CommandBuilder::new("sh");
    command.args([
        "-c",
        "stty raw -echo; : > \"$READY\"; sleep 1; \
         exec head -c \"$RESPONSE_LEN\" > \"$OUTPUT\"",
    ]);
    command.env("READY", &ready_file);
    command.env("OUTPUT", &output_file);
    command.env("RESPONSE_LEN", RESPONSE_LEN.to_string());
    let mut child = pair
        .slave
        .spawn_command(command)
        .map_err(|err| eyre::eyre!("failed to spawn delayed raw-mode reader: {err}"))?;
    let writer = open_pty_writer(pair.master.as_ref())?;
    let log_reader = LogReaderHandle::test_dummy();
    let (handles, shutdown) = test_pty_handles(
        pair.master,
        writer,
        Arc::new(AtomicU32::new(0)),
        &log_reader,
    )?;

    let transfer_result = (|| -> eyre::Result<()> {
        let ready_deadline = Instant::now() + Duration::from_secs(3);
        while !ready_file.exists() {
            if Instant::now() >= ready_deadline {
                eyre::bail!("delayed raw-mode reader did not become ready");
            }
            thread::sleep(Duration::from_millis(10));
        }

        let response = vec![b'x'; RESPONSE_LEN];
        handles
            .write_queue
            .lock()
            .as_ref()
            .ok_or_eyre("PTY writer closed before terminal response")?
            .try_send(PtyWrite::TerminalResponse(response))
            .map_err(|err| eyre::eyre!("failed to queue terminal response: {err}"))?;

        // The slave waits longer than the input-write deadline before reading.
        //
        // A complete output proves terminal replies retain their unwritten tail across
        // backpressure.
        let output_deadline = Instant::now() + Duration::from_secs(4);
        while fs::metadata(&output_file).map_or(0, |metadata| metadata.len()) < expected_len {
            if Instant::now() >= output_deadline {
                eyre::bail!("raw-mode reader received a truncated terminal response");
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    })();

    if transfer_result.is_err() {
        let _ = child.kill();
    }
    let wait_result = child.wait();
    shutdown.close();
    transfer_result?;
    let status = wait_result?;
    if !status.success() {
        eyre::bail!("delayed raw-mode reader exited with {status}");
    }
    Ok(())
}

#[test]
fn pty_shutdown_closes_interactive_handles_and_wakes_reader() -> eyre::Result<()> {
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|err| eyre::eyre!("failed to open test PTY: {err}"))?;
    let (mut reader, log_reader) = PtyOutputReader::new(pair.master.as_ref())?;
    let writer = open_pty_writer(pair.master.as_ref())?;
    let size = Arc::new(AtomicU32::new(0));
    let (handles, shutdown) = test_pty_handles(pair.master, writer, size, &log_reader)?;

    shutdown.close();

    // Closing the interactive handles alone is insufficient because the reader owns two
    // duplicated master descriptors.
    //
    // Its cancellation signal must also become readable.
    assert!(handles.master.lock().is_none());
    assert!(handles.write_queue.lock().is_none());
    assert_eq!(reader.read(&mut [0; 1])?, None);
    Ok(())
}

#[test]
fn dropping_pty_shutdown_cancels_a_blocked_terminal_response() -> eyre::Result<()> {
    const RESPONSE_LEN: usize = 1024 * 1024;

    let fixture_dir = tempfile::tempdir()?;
    let ready_file = fixture_dir.path().join("ready");
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .map_err(|err| eyre::eyre!("failed to open test PTY: {err}"))?;
    let mut command = portable_pty::CommandBuilder::new("sh");
    command.args(["-c", "stty raw -echo; : > \"$READY\"; exec sleep 60"]);
    command.env("READY", &ready_file);
    let mut child = pair
        .slave
        .spawn_command(command)
        .map_err(|err| eyre::eyre!("failed to spawn stalled raw-mode reader: {err}"))?;
    let writer = open_pty_writer(pair.master.as_ref())?;
    let (would_block_tx, would_block_rx) = std::sync::mpsc::channel();
    let (writer_dropped_tx, writer_dropped_rx) = std::sync::mpsc::channel();
    let writer = ExitOnDropWriter {
        writer: Some(writer),
        exited: Some(writer_dropped_tx),
        would_block: Some(would_block_tx),
    };
    let log_reader = LogReaderHandle::test_dummy();
    let (handles, shutdown) = test_pty_handles(
        pair.master,
        Box::new(writer),
        Arc::new(AtomicU32::new(0)),
        &log_reader,
    )?;

    let test_result = (|| -> eyre::Result<()> {
        let ready_deadline = Instant::now() + Duration::from_secs(3);
        while !ready_file.exists() {
            if Instant::now() >= ready_deadline {
                eyre::bail!("stalled raw-mode reader did not become ready");
            }
            thread::sleep(Duration::from_millis(10));
        }

        handles
            .write_queue
            .lock()
            .as_ref()
            .ok_or_eyre("PTY writer closed before terminal response")?
            .try_send(PtyWrite::TerminalResponse(vec![b'x'; RESPONSE_LEN]))
            .map_err(|err| eyre::eyre!("failed to queue terminal response: {err}"))?;
        would_block_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|err| eyre::eyre!("PTY writer did not reach backpressure: {err}"))?;

        // Keep the queue and slave open so only the shutdown capability's drop can wake
        // the blocked worker and release its writer endpoint.
        drop(shutdown);
        writer_dropped_rx
            .recv_timeout(Duration::from_secs(1))
            .map_err(|err| eyre::eyre!("PTY writer remained blocked after teardown: {err}"))?;
        assert!(handles.write_queue.lock().is_some());
        assert!(handles.master.lock().is_some());
        Ok(())
    })();

    let _ = child.kill();
    let _ = child.wait();
    test_result
}

#[tokio::test]
async fn escalation_closes_the_pty_before_reporting_exit() -> eyre::Result<()> {
    let pair = portable_pty::native_pty_system()
        .openpty(portable_pty::PtySize::default())
        .map_err(|err| eyre::eyre!("failed to open test PTY: {err}"))?;
    let writer = open_pty_writer(pair.master.as_ref())?;
    let (child_exited_tx, child_exited_rx) = std::sync::mpsc::channel();
    let writer = ExitOnDropWriter {
        writer: Some(writer),
        exited: Some(child_exited_tx),
        would_block: None,
    };
    let log_reader = LogReaderHandle::test_dummy();
    let (handles, pty_shutdown) = test_pty_handles(
        pair.master,
        Box::new(writer),
        Arc::new(AtomicU32::new(0)),
        &log_reader,
    )?;
    let _slave = pair.slave;

    let kill_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let child = WaitingChild {
        exited: Mutex::new(child_exited_rx),
        kill_calls: kill_calls.clone(),
    };
    let (events_tx, mut events_rx) = mpsc::channel(4);
    let shutdown = CancellationToken::new();
    let terminate = CancellationToken::new();
    spawn_termination_task_with_timing(
        TerminationTaskArgs {
            service_id: "svc".to_string(),
            run_id: RunId::new(7),
            events_tx,
            shutdown,
            terminate: terminate.clone(),
            killer: Box::new(CountingKiller {
                calls: kill_calls.clone(),
            }),
            pid: None,
            leader: LeaderIdentity {
                process_group_leader_id: None,
                stamp: None,
            },
            stop_signal: crate::spec::StopSignal::default(),
            shim: None,
            pty_shutdown,
            child: Box::new(child),
            health_task: None,
            cleanup: None,
            fence: None,
            process_job: ProcessJob,
        },
        TerminationTiming {
            force_kill_after: Duration::from_millis(10),
            pty_hangup_after: Duration::from_millis(10),
        },
    );

    terminate.cancel();
    let killed = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
        .await?
        .ok_or_eyre("termination task ended without a killed event")?;
    assert_matches!(killed, ProcessEvent::Killed { .. });

    // The fake child ignores both kill requests and finishes only when PTY shutdown drops
    // its writer.
    //
    // Receiving `Exited` therefore exercises the escalation deadline and close path.
    let exited = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
        .await?
        .ok_or_eyre("termination task ended without an exit event")?;
    assert_matches!(exited, ProcessEvent::Exited { exit_code: 0, .. });
    assert_eq!(kill_calls.load(Ordering::Relaxed), 2);
    assert!(handles.write_queue.lock().is_none());
    assert!(handles.master.lock().is_none());
    Ok(())
}
