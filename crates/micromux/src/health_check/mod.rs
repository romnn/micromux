use crate::{
    model::RunSink,
    scheduler::{OutputStream, ProcessEvent, RunId, ServiceID},
};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

cfg_select! {
    unix => {
        mod unix;
        use unix as platform;
    }
    windows => {
        mod windows;
        use windows as platform;
    }
}

pub(crate) use platform::{lead_own_group, wait_for_probe_status};

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    strum::Display,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
/// The resolved health verdict for a service.
pub enum Health {
    /// The service's healthcheck is currently passing.
    Healthy,
    /// The service's healthcheck is currently failing.
    Unhealthy,
    /// A newer peer sent a health verdict this binary does not know yet.
    #[serde(other)]
    Unknown,
}

/// How long to wait for stdout/stderr readers to flush after the probe process exits.
const OUTPUT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::model::SessionModelReader;
    use crate::test_util::{initial_model_entry, unique_tmp_dir};
    use color_eyre::eyre;
    use similar_asserts::assert_eq;
    use std::path::PathBuf;

    /// A `CMD-SHELL` probe is shown with its script quoted as the single `-c` argument it is.
    #[test]
    fn attempt_command_quotes_a_cmd_shell_script() -> eyre::Result<()> {
        let test =
            crate::spec::normalize_command(&["CMD-SHELL".to_string(), "echo 'ok'".to_string()])?;
        let hc = crate::HealthcheckSpec {
            test,
            ..crate::HealthcheckSpec::default()
        };
        assert_eq!(command_string(&hc), r#"sh -c "echo 'ok'""#);
        Ok(())
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> eyre::Result<Self> {
            let dir = unique_tmp_dir(prefix);
            std::fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run_sink(id: &str, run_generation: u64) -> (SessionModelReader, RunSink) {
        let (reader, writer) = crate::model::new([initial_model_entry(id)]);
        let id = id.to_string();
        writer.begin_run(&id, run_generation);
        (reader, writer.run_sink(&id, run_generation))
    }

    /// A probe past its timeout is killed, and its attempt finishes as failed, not cancelled.
    #[tokio::test(start_paused = true)]
    async fn timeout_kills_child_and_emits_finished() -> eyre::Result<()> {
        use nix::errno::Errno;
        use nix::sys::signal::kill;
        use nix::unistd::Pid;

        let dir = TempDir::new("micromux-hc-timeout")?;
        let pid_path = dir.0.join("pid");

        let hc = crate::HealthcheckSpec {
            test: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("echo $$ > {} && sleep 60", pid_path.to_string_lossy()),
            ],
            timeout: std::time::Duration::from_millis(50),
            retries: 1,
            ..crate::HealthcheckSpec::default()
        };

        let (reader, sink) = run_sink("svc", 1);
        let shutdown = CancellationToken::new();
        let terminate = CancellationToken::new();
        let env = std::collections::HashMap::new();

        let probe = super::run(
            &hc,
            1,
            RunParams {
                working_dir: Some(dir.0.as_path()),
                environment: &env,
                sink,
                shutdown,
                terminate,
                stop: crate::containment::StopPolicy::default(),
            },
        );
        // A paused clock stands still while a blocking task runs, so the timeout cannot kill the
        // probe before it recorded its pid, however slowly `sh` starts.
        // Then the clock runs in real time again, for the timeout and the cleanup alike.
        let recorded = async {
            let pid_path = pid_path.clone();
            let pid = tokio::task::spawn_blocking(move || -> eyre::Result<i32> {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                loop {
                    // The redirection creates the file before `echo` writes to it, so only a line
                    // with its newline is complete.
                    if let Ok(line) = std::fs::read_to_string(&pid_path)
                        && line.ends_with('\n')
                    {
                        return Ok(line.trim().parse()?);
                    }
                    eyre::ensure!(
                        std::time::Instant::now() < deadline,
                        "the probe never recorded its pid"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            })
            .await;
            tokio::time::resume();
            pid
        };
        let (res, pid) = tokio::join!(probe, recorded);
        let pid = pid??;
        assert!(matches!(
            res,
            Err(Error {
                source: ErrorReason::Timeout,
                ..
            })
        ));

        let history = reader.healthchecks("svc");
        let result = history
            .last()
            .and_then(|attempt| attempt.result.as_ref())
            .ok_or_else(|| eyre::eyre!("missing finished timeout attempt"))?;
        assert!(!result.success);
        assert!(!result.cancelled);

        // The probe's `sleep` outlasts the test, so a probe already gone when the run returns was
        // killed, not waited out.
        match kill(Pid::from_raw(pid), None) {
            Err(Errno::ESRCH) => {}
            other => {
                eyre::bail!("expected ESRCH for dead pid, got {other:?}");
            }
        }

        Ok(())
    }

    #[tokio::test]
    async fn terminated_probe_emits_cancelled_finished() -> eyre::Result<()> {
        let hc = crate::HealthcheckSpec {
            test: vec!["sh".to_string(), "-c".to_string(), "sleep 5".to_string()],
            timeout: std::time::Duration::from_secs(5),
            retries: 1,
            ..crate::HealthcheckSpec::default()
        };

        let (reader, sink) = run_sink("svc", 1);
        let mut changes = reader.subscribe();
        let shutdown = CancellationToken::new();
        let terminate = CancellationToken::new();
        let run_handle = tokio::spawn({
            let terminate = terminate.clone();
            async move {
                let env = std::collections::HashMap::new();
                super::run(
                    &hc,
                    1,
                    RunParams {
                        working_dir: None,
                        environment: &env,
                        sink,
                        shutdown,
                        terminate,
                        stop: crate::containment::StopPolicy::default(),
                    },
                )
                .await
            }
        });

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while reader.healthchecks("svc").is_empty() {
                let _ = changes.recv().await;
            }
        })
        .await
        .map_err(|_| eyre::eyre!("probe did not start"))?;
        terminate.cancel();

        let outcome = run_handle.await?;
        assert!(matches!(outcome, Ok(Outcome::Cancelled)));
        let history = reader.healthchecks("svc");
        let result = history
            .last()
            .and_then(|attempt| attempt.result.as_ref())
            .ok_or_else(|| eyre::eyre!("missing finished cancelled attempt"))?;
        assert!(result.cancelled);
        Ok(())
    }

    #[tokio::test]
    async fn successful_probe_kills_its_background_process_group_before_reaping() -> eyre::Result<()>
    {
        use nix::errno::Errno;
        use nix::sys::signal::kill;
        use nix::unistd::Pid;

        let dir = TempDir::new("micromux-hc-bg-stdout")?;
        let pid_path = dir.0.join("pid");

        let hc = crate::HealthcheckSpec {
            test: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    "(trap '' TERM HUP; sleep 5) & echo $! > {}; echo healthy; exit 0",
                    pid_path.to_string_lossy()
                ),
            ],
            timeout: std::time::Duration::from_secs(5),
            retries: 1,
            ..crate::HealthcheckSpec::default()
        };

        let (_reader, sink) = run_sink("svc", 1);
        let shutdown = CancellationToken::new();
        let terminate = CancellationToken::new();
        let env = std::collections::HashMap::new();

        let res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            super::run(
                &hc,
                1,
                RunParams {
                    working_dir: Some(dir.0.as_path()),
                    environment: &env,
                    sink,
                    shutdown,
                    terminate,
                    stop: crate::containment::StopPolicy::default(),
                },
            ),
        )
        .await
        .map_err(|_| eyre::eyre!("healthcheck waited for a background stdout holder"))?;

        assert!(matches!(res, Ok(Outcome::Healthy)));

        let pid_str = std::fs::read_to_string(&pid_path)?;
        let pid: i32 = pid_str.trim().parse()?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match kill(Pid::from_raw(pid), None) {
                Err(Errno::ESRCH) => break,
                Ok(()) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                other => {
                    eyre::bail!("background probe process survived group cleanup: {other:?}");
                }
            }
        }

        Ok(())
    }

    #[tokio::test]
    async fn probe_output_lines_are_bounded_before_model_ingress() -> eyre::Result<()> {
        use tokio::io::AsyncWriteExt as _;

        let (reader, mut writer) = tokio::io::duplex(crate::model::MODEL_STRING_MAX_BYTES * 2);
        let write = tokio::spawn(async move {
            writer
                .write_all(&vec![b'x'; crate::model::MODEL_STRING_MAX_BYTES * 2])
                .await?;
            writer.write_all(b"\nnext\n").await
        });
        let mut reader = BufReader::new(reader);
        let mut buffer = Vec::new();

        let first = read_bounded_line(&mut reader, &mut buffer)
            .await?
            .ok_or_else(|| eyre::eyre!("missing oversized line"))?;
        let second = read_bounded_line(&mut reader, &mut buffer)
            .await?
            .ok_or_else(|| eyre::eyre!("missing following line"))?;
        write.await??;

        assert_eq!(first.len(), crate::model::MODEL_STRING_MAX_BYTES);
        assert_eq!(second, "next");
        Ok(())
    }

    #[tokio::test]
    async fn probe_output_limit_preserves_utf8_boundaries() -> eyre::Result<()> {
        use tokio::io::AsyncWriteExt as _;

        let (reader, mut writer) = tokio::io::duplex(crate::model::MODEL_STRING_MAX_BYTES * 2);
        let write = tokio::spawn(async move {
            writer
                .write_all(&vec![b'x'; crate::model::MODEL_STRING_MAX_BYTES - 1])
                .await?;
            writer.write_all("é trailing\n".as_bytes()).await
        });
        let mut reader = BufReader::new(reader);
        let mut buffer = Vec::new();

        let line = read_bounded_line(&mut reader, &mut buffer)
            .await?
            .ok_or_else(|| eyre::eyre!("missing oversized UTF-8 line"))?;
        write.await??;

        assert_eq!(line.len(), crate::model::MODEL_STRING_MAX_BYTES - 1);
        assert!(!line.contains('\u{fffd}'));
        Ok(())
    }

    async fn started_attempts_before_unhealthy(retries: usize) -> eyre::Result<usize> {
        let hc = crate::HealthcheckSpec {
            test: vec!["sh".to_string(), "-c".to_string(), "exit 1".to_string()],
            interval: std::time::Duration::from_secs(10),
            timeout: std::time::Duration::from_millis(500),
            retries,
            ..crate::HealthcheckSpec::default()
        };

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let terminate = CancellationToken::new();
        let service_id: ServiceID = "svc".to_string();
        let run_id = RunId::new(1);
        let (reader, sink) = run_sink(&service_id, run_id.get());

        let handle = tokio::spawn({
            let terminate = terminate.clone();
            async move {
                run_loop(
                    hc,
                    RunLoopParams {
                        service_id,
                        run_id,
                        sink,
                        working_dir: None,
                        environment: std::collections::HashMap::new(),
                        events_tx,
                        shutdown,
                        terminate,
                        stop: crate::containment::StopPolicy::default(),
                    },
                )
                .await;
            }
        });

        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(2), events_rx.recv())
                .await?
                .ok_or_else(|| eyre::eyre!("healthcheck event channel closed"))?;
            if let ProcessEvent::Health {
                health: Health::Unhealthy,
                ..
            } = event
            {
                break;
            }
        }

        terminate.cancel();
        handle.await?;
        Ok(reader.healthchecks("svc").len())
    }

    /// A scheduler that is held up elsewhere has at most one health notice of a run queued,
    /// however often the probe passes meanwhile, and taking it lets the next one come.
    #[tokio::test]
    async fn a_held_scheduler_has_one_health_notice_queued() -> eyre::Result<()> {
        let hc = crate::HealthcheckSpec {
            test: vec!["true".to_string()],
            interval: std::time::Duration::from_millis(10),
            timeout: std::time::Duration::from_secs(5),
            retries: 1,
            ..crate::HealthcheckSpec::default()
        };
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let terminate = CancellationToken::new();
        let (_reader, sink) = run_sink("svc", 1);
        let handle = tokio::spawn(run_loop(
            hc,
            RunLoopParams {
                service_id: "svc".to_string(),
                run_id: RunId::new(1),
                sink,
                working_dir: None,
                environment: std::collections::HashMap::new(),
                events_tx,
                shutdown: CancellationToken::new(),
                terminate: terminate.clone(),
                stop: crate::containment::StopPolicy::default(),
            },
        ));

        // The scheduler takes nothing while the probe passes many times over.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let queued = events_rx.len();
        let first = events_rx
            .recv()
            .await
            .ok_or_else(|| eyre::eyre!("the probe sent no notice"))?;
        let ProcessEvent::Health { ack, .. } = first else {
            eyre::bail!("the probe sent another notice: {first:?}");
        };
        ack.send(())
            .map_err(|()| eyre::eyre!("the probe stopped waiting for its notice"))?;
        let second =
            tokio::time::timeout(std::time::Duration::from_secs(5), events_rx.recv()).await?;
        terminate.cancel();
        handle.await?;

        assert_eq!(queued, 1);
        assert!(
            matches!(
                second,
                Some(ProcessEvent::Health {
                    health: Health::Healthy,
                    ..
                })
            ),
            "the probe sent no notice once the first was taken: {second:?}"
        );
        Ok(())
    }

    /// A probe whose run ended before the probe's task first ran spawns nothing, as when the run's
    /// task is lost right after it started the probe.
    #[tokio::test]
    async fn a_probe_cancelled_before_it_runs_spawns_nothing() -> eyre::Result<()> {
        let hc = crate::HealthcheckSpec {
            test: vec!["true".to_string()],
            timeout: std::time::Duration::from_secs(5),
            ..crate::HealthcheckSpec::default()
        };
        let (events_tx, _events_rx) = mpsc::unbounded_channel();
        let terminate = CancellationToken::new();
        terminate.cancel();
        let (reader, sink) = run_sink("svc", 1);

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_loop(
                hc,
                RunLoopParams {
                    service_id: "svc".to_string(),
                    run_id: RunId::new(1),
                    sink,
                    working_dir: None,
                    environment: std::collections::HashMap::new(),
                    events_tx,
                    shutdown: CancellationToken::new(),
                    terminate,
                    stop: crate::containment::StopPolicy::default(),
                },
            ),
        )
        .await?;

        // A probe that started would have left its attempt, cancelled or not.
        assert_eq!(reader.healthchecks("svc").len(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn retries_is_number_of_failures_before_unhealthy() -> eyre::Result<()> {
        assert_eq!(started_attempts_before_unhealthy(1).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn zero_retries_is_floored_to_one_failure() -> eyre::Result<()> {
        assert_eq!(started_attempts_before_unhealthy(0).await?, 1);
        Ok(())
    }
}

#[derive(thiserror::Error, Debug)]
pub enum ErrorReason {
    #[error("timeout")]
    Timeout,
    #[error("failed with non-zero exit code {exit_code}")]
    Failed { exit_code: i32 },
    #[error("failed to spawn")]
    Spawn(#[from] std::io::Error),
}

#[derive(thiserror::Error, Debug)]
#[error("healthcheck `{command}` failed")]
pub struct Error {
    pub command: String,
    #[source]
    pub source: ErrorReason,
}

struct RunParams<'a> {
    pub working_dir: Option<&'a std::path::Path>,
    pub environment: &'a std::collections::HashMap<String, String>,
    pub sink: RunSink,
    pub shutdown: CancellationToken,
    pub terminate: CancellationToken,
    /// How a containment shim stops the probe's processes if the supervisor dies mid-probe.
    pub stop: crate::containment::StopPolicy,
}

pub(crate) struct RunLoopParams {
    pub service_id: ServiceID,
    pub run_id: RunId,
    pub sink: RunSink,
    pub working_dir: Option<crate::service::SpawnWorkingDirectory>,
    pub environment: std::collections::HashMap<String, String>,
    pub events_tx: mpsc::UnboundedSender<ProcessEvent>,
    pub shutdown: CancellationToken,
    pub terminate: CancellationToken,
    /// The owning service's stop policy, which the probe's containment shim applies.
    pub stop: crate::containment::StopPolicy,
}

/// What cut a probe short.
enum Interruption {
    /// The service is being stopped or restarted.
    Cancelled,
    /// The probe ran past its timeout.
    TimedOut,
}

/// The result of a single successful (or cancelled) probe run.
enum Outcome {
    /// The probe completed successfully.
    Healthy,
    /// The probe was cancelled because the service is shutting down or restarting.
    Cancelled,
}

fn log_probe_error(
    source: &ErrorReason,
    service_id: &ServiceID,
    attempt: usize,
    max_retries: usize,
) {
    match source {
        ErrorReason::Failed { exit_code } => {
            tracing::warn!(
                service_id,
                code = exit_code,
                attempt,
                max_attempts = max_retries,
                "health check failed",
            );
        }
        ErrorReason::Spawn(err) => {
            tracing::warn!(
                ?err,
                service_id,
                attempt,
                max_attempts = max_retries,
                "failed to run health check",
            );
        }
        ErrorReason::Timeout => {
            tracing::warn!(
                service_id,
                attempt,
                max_attempts = max_retries,
                "health check timed out",
            );
        }
    }
}

async fn record_probe_failure(
    params: &RunLoopParams,
    source: &ErrorReason,
    attempt: &mut usize,
    max_retries: usize,
    unhealthy: &mut bool,
) -> bool {
    log_probe_error(source, &params.service_id, *attempt, max_retries);

    // Mark unhealthy once on the failing transition, then keep probing so the service can
    // recover back to healthy (and unblock `condition: healthy` dependents) instead of giving
    // up permanently.
    if *unhealthy {
        return true;
    }

    *attempt = attempt.saturating_add(1);
    if *attempt >= max_retries {
        *unhealthy = true;
        return send_health(params, Health::Unhealthy).await;
    }
    true
}

/// Reports `health` to the scheduler, and waits until it took the notice, so a scheduler that is
/// held up elsewhere has at most one of the run's health notices queued.
///
/// Returns whether to keep probing: not once the run is cancelled, nor once the scheduler is gone
/// or dropped the notice of a run that is no longer current.
async fn send_health(params: &RunLoopParams, health: Health) -> bool {
    let (ack, acked) = tokio::sync::oneshot::channel();
    let sent = params.events_tx.send(ProcessEvent::Health {
        service_id: params.service_id.clone(),
        run_id: params.run_id,
        health,
        ack,
    });
    if sent.is_err() {
        return false;
    }
    tokio::select! {
        biased;
        () = params.shutdown.cancelled() => false,
        () = params.terminate.cancelled() => false,
        acked = acked => acked.is_ok(),
    }
}

pub async fn run_loop(health_check: crate::HealthcheckSpec, params: RunLoopParams) {
    let max_retries = health_check.retries;
    let start_delay = health_check.start_delay.unwrap_or_default();
    let interval = health_check.interval;
    tracing::info!(
        service_id = params.service_id,
        ?start_delay,
        ?interval,
        max_retries,
        "starting health check loop"
    );

    if !start_delay.is_zero() {
        tokio::select! {
            () = params.shutdown.cancelled() => return,
            () = params.terminate.cancelled() => return,
            () = tokio::time::sleep(start_delay) => {},
        };
    }

    let mut attempt = 0;
    let mut unhealthy = false;
    let mut attempt_id: u64 = 0;
    // Run one probe at a time so a slow command cannot accumulate overlapping descendants.
    // `HealthcheckSpec::retries` documents the resulting worst-case transition latency.
    loop {
        // A probe whose run ended before the probe's task first ran, as a run whose task was lost
        // right after it started the probe, spawns nothing.
        if params.shutdown.is_cancelled() || params.terminate.is_cancelled() {
            return;
        }
        attempt_id = attempt_id.wrapping_add(1);

        let res = run(
            &health_check,
            attempt_id,
            RunParams {
                working_dir: params
                    .working_dir
                    .as_ref()
                    .map(crate::service::SpawnWorkingDirectory::as_path),
                environment: &params.environment,
                sink: params.sink.clone(),
                shutdown: params.shutdown.clone(),
                terminate: params.terminate.clone(),
                stop: params.stop,
            },
        )
        .await;
        match res {
            Ok(Outcome::Cancelled) => return,
            Ok(Outcome::Healthy) => {
                if !send_health(&params, Health::Healthy).await {
                    return;
                }
                attempt = 0;
                unhealthy = false;
            }
            Err(err) => {
                if !record_probe_failure(
                    &params,
                    &err.source,
                    &mut attempt,
                    max_retries,
                    &mut unhealthy,
                )
                .await
                {
                    return;
                }
            }
        }

        tokio::select! {
            () = params.shutdown.cancelled() => return,
            () = params.terminate.cancelled() => return,
            () = tokio::time::sleep(interval) => {},
        };
    }
}

fn command_string(health_check: &crate::HealthcheckSpec) -> String {
    crate::shell_join(&health_check.test)
}

fn emit_spawn_failed(sink: &RunSink, attempt: u64, source: &std::io::Error) {
    sink.append_health_line(attempt, OutputStream::Stderr, source.to_string());
    sink.finish_health_attempt(attempt, false, -1, false);
}

fn spawn_output_task(
    reader: impl AsyncRead + Unpin + Send + 'static,
    attempt: u64,
    stream: OutputStream,
    sink: RunSink,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut line = Vec::new();
        loop {
            match read_bounded_line(&mut reader, &mut line).await {
                Ok(Some(line)) => {
                    sink.append_health_line(attempt, stream, line);
                }
                Ok(None) => break,
                Err(err) => {
                    tracing::error!(?err, "health check: failed to read line");
                }
            }
        }
    })
}

async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    line: &mut Vec<u8>,
) -> std::io::Result<Option<String>> {
    line.clear();
    let mut saw_input = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if !saw_input {
                return Ok(None);
            }
            break;
        }
        saw_input = true;
        let end = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |idx| idx + 1);
        let capture_limit = crate::model::MODEL_STRING_MAX_BYTES.saturating_add(3);
        let remaining = capture_limit.saturating_sub(line.len());
        if let Some(chunk) = available.get(..end.min(remaining)) {
            line.extend_from_slice(chunk);
        }
        let finished = available.get(end.saturating_sub(1)) == Some(&b'\n');
        reader.consume(end);
        if finished {
            break;
        }
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(Some(crate::model::truncate_to_first_bytes(
        String::from_utf8_lossy(line).into_owned(),
        crate::model::MODEL_STRING_MAX_BYTES,
    )))
}

#[derive(Default)]
struct OutputReaders {
    stdout: Option<tokio::task::JoinHandle<()>>,
    stderr: Option<tokio::task::JoinHandle<()>>,
}

impl OutputReaders {
    fn set_stdout(&mut self, task: tokio::task::JoinHandle<()>) {
        self.stdout = Some(task);
    }

    fn set_stderr(&mut self, task: tokio::task::JoinHandle<()>) {
        self.stderr = Some(task);
    }

    async fn drain(&mut self, timeout: std::time::Duration) -> bool {
        let (stdout_drained, stderr_drained) = tokio::join!(
            Self::join_with_timeout(&mut self.stdout, timeout),
            Self::join_with_timeout(&mut self.stderr, timeout),
        );
        stdout_drained && stderr_drained
    }

    async fn abort_and_join(&mut self) {
        Self::abort_task(&mut self.stdout).await;
        Self::abort_task(&mut self.stderr).await;
    }

    async fn join_with_timeout(
        task: &mut Option<tokio::task::JoinHandle<()>>,
        timeout: std::time::Duration,
    ) -> bool {
        let Some(mut handle) = task.take() else {
            return true;
        };

        match tokio::time::timeout(timeout, &mut handle).await {
            Ok(Ok(())) => true,
            Ok(Err(err)) => {
                tracing::error!(?err, "health check output reader task failed");
                true
            }
            Err(_) => {
                *task = Some(handle);
                false
            }
        }
    }

    async fn abort_task(task: &mut Option<tokio::task::JoinHandle<()>>) {
        if let Some(task) = task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for OutputReaders {
    fn drop(&mut self) {
        if let Some(task) = self.stdout.take() {
            task.abort();
        }
        if let Some(task) = self.stderr.take() {
            task.abort();
        }
    }
}

struct Running {
    sink: RunSink,
    attempt: u64,
    command: String,
    output_readers: OutputReaders,
    process: tokio::process::Child,
    /// A contained probe's channel to its shim, which takes a closed channel for the supervisor's
    /// death and would stop the probe.
    shim: Option<crate::containment::Lifecycle>,
    /// The job holding the probe's process tree on Windows, which dropping it kills.
    process_job: Option<platform::ProcessJob>,
}

/// Awaits `work` until it finishes, `deadline` passes, or the probe is cancelled.
async fn until_interrupted<T>(
    work: impl Future<Output = T>,
    deadline: std::pin::Pin<&mut tokio::time::Sleep>,
    shutdown: &CancellationToken,
    terminate: &CancellationToken,
) -> Result<T, Interruption> {
    tokio::select! {
        biased;
        value = work => Ok(value),
        () = shutdown.cancelled() => Err(Interruption::Cancelled),
        () = terminate.cancelled() => Err(Interruption::Cancelled),
        () = deadline => Err(Interruption::TimedOut),
    }
}

/// Tears down a probe that `interruption` cut short, and returns the attempt's result.
async fn interrupted(running: &mut Running, interruption: Interruption) -> Result<Outcome, Error> {
    cleanup_after_cancel(running).await;
    match interruption {
        Interruption::Cancelled => {
            // The service is being stopped/restarted: this is a cancellation, not a probe
            // result. Tear down the probe but do NOT report it as healthy or unhealthy.
            running
                .sink
                .finish_health_attempt(running.attempt, false, -1, true);
            Ok(Outcome::Cancelled)
        }
        Interruption::TimedOut => {
            running
                .sink
                .finish_health_attempt(running.attempt, false, -1, false);
            Err(Error {
                command: std::mem::take(&mut running.command),
                source: ErrorReason::Timeout,
            })
        }
    }
}

async fn cleanup_after_cancel(running: &mut Running) {
    platform::kill_group(&running.process);
    running.process_job = None;
    let already_exited = running.process.try_wait().ok().flatten().is_some();
    if !already_exited {
        let _ = running.process.start_kill();
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(1), running.process.wait()).await;
    }
    if !running.output_readers.drain(OUTPUT_DRAIN_TIMEOUT).await {
        running.output_readers.abort_and_join().await;
    }
}

async fn finish_with_exit(running: &mut Running, success: bool, exit_code: i32) {
    running.process_job = None;
    let drained = running.output_readers.drain(OUTPUT_DRAIN_TIMEOUT).await;

    if !drained {
        // A descendant may create another process group while retaining an output pipe. Abort the
        // readers after the owned group is gone instead of signaling a post-reap numeric id.
        running.output_readers.abort_and_join().await;
    }

    running
        .sink
        .finish_health_attempt(running.attempt, success, exit_code, false);
}

#[expect(
    clippy::too_many_lines,
    reason = "the probe lifecycle keeps spawn, timeout, output drain, and cleanup ordering together"
)]
async fn run(
    health_check: &crate::HealthcheckSpec,
    attempt: u64,
    params: RunParams<'_>,
) -> Result<Outcome, Error> {
    let command = command_string(health_check);

    let Some((prog, args)) = health_check.test.split_first() else {
        let source = std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "healthcheck command is empty",
        );
        emit_spawn_failed(&params.sink, attempt, &source);
        return Err(Error {
            command,
            source: ErrorReason::Spawn(source),
        });
    };

    params.sink.start_health_attempt(attempt, command.clone());

    // Under containment a shim starts the probe, so a probe still running when the supervisor
    // dies is cleaned up too.
    let (lifecycle, pending_start) = match crate::containment::channel() {
        Ok(channel) => channel.unzip(),
        Err(source) => {
            emit_spawn_failed(&params.sink, attempt, &source);
            return Err(Error {
                command,
                source: ErrorReason::Spawn(source),
            });
        }
    };
    let (mut cmd, carriers) = if let Some(pending_start) = &pending_start {
        let shim = crate::containment::wrap(
            std::path::Path::new(prog),
            args,
            params.stop,
            None,
            None,
            pending_start,
        );
        (Command::from(shim.command()), shim.env)
    } else {
        let mut cmd = Command::from(crate::child_process::command(prog));
        cmd.args(args);
        (cmd, Vec::new())
    };
    cmd.envs(params.environment.iter())
        .envs(carriers)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped());
    lead_own_group(&mut cmd);
    if let Some(dir) = params.working_dir {
        cmd.current_dir(dir);
    }

    // The shim keeps its own copy of its end, so the launch's copy goes with this match, and the
    // shim's exit reads as an end of file from now on.
    let spawned = match pending_start {
        Some(pending_start) => pending_start.spawn(&mut cmd),
        None => cmd.spawn(),
    };
    let process = spawned.map_err(|source| {
        emit_spawn_failed(&params.sink, attempt, &source);
        Error {
            command: command.clone(),
            source: ErrorReason::Spawn(source),
        }
    })?;
    let process_job = platform::attach_job(&process).map_err(|source| {
        emit_spawn_failed(&params.sink, attempt, &source);
        Error {
            command: command.clone(),
            source: ErrorReason::Spawn(source),
        }
    })?;

    let mut running = Running {
        sink: params.sink,
        attempt,
        command,
        output_readers: OutputReaders::default(),
        process,
        shim: None,
        process_job: Some(process_job),
    };

    // The timeout runs from the launch, so a contained probe's start counts against it.
    let deadline = tokio::time::sleep(health_check.timeout);
    tokio::pin!(deadline);

    // A contained probe has started once its shim started the command, which it reports right
    // after; a shim that could not start it fails the attempt as a failed spawn would.
    // The wait for that report ends at the deadline or the cancellation, as the probe does.
    if let Some(lifecycle) = lifecycle {
        match until_interrupted(
            lifecycle.wait_for_start(),
            deadline.as_mut(),
            &params.shutdown,
            &params.terminate,
        )
        .await
        {
            Ok(Ok(shim)) => running.shim = Some(shim),
            Ok(Err(source)) => {
                cleanup_after_cancel(&mut running).await;
                emit_spawn_failed(&running.sink, attempt, &source);
                return Err(Error {
                    command: std::mem::take(&mut running.command),
                    source: ErrorReason::Spawn(source),
                });
            }
            Err(interruption) => return interrupted(&mut running, interruption).await,
        }
    }

    if let Some(stderr) = running.process.stderr.take() {
        running.output_readers.set_stderr(spawn_output_task(
            stderr,
            attempt,
            OutputStream::Stderr,
            running.sink.clone(),
        ));
    }

    if let Some(stdout) = running.process.stdout.take() {
        running.output_readers.set_stdout(spawn_output_task(
            stdout,
            attempt,
            OutputStream::Stdout,
            running.sink.clone(),
        ));
    }

    // Always bound the probe so a hung command cannot block the loop (and dependents) forever.
    let status = match until_interrupted(
        wait_for_probe_status(&mut running.process),
        deadline,
        &params.shutdown,
        &params.terminate,
    )
    .await
    {
        Ok(status) => status,
        Err(interruption) => return interrupted(&mut running, interruption).await,
    };

    match status {
        Ok(status) if status.success() => {
            finish_with_exit(&mut running, true, status.code().unwrap_or(0)).await;
            Ok(Outcome::Healthy)
        }
        Ok(status) => {
            let exit_code = status.code().unwrap_or(-1);
            finish_with_exit(&mut running, false, exit_code).await;
            let command = std::mem::take(&mut running.command);
            Err(Error {
                command,
                source: ErrorReason::Failed { exit_code },
            })
        }
        Err(err) => {
            finish_with_exit(&mut running, false, -1).await;
            let command = std::mem::take(&mut running.command);
            Err(Error {
                command,
                source: ErrorReason::Spawn(err),
            })
        }
    }
}
