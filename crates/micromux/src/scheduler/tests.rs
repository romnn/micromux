use super::*;
use crate::config;
use crate::service::Service;
use crate::test_util::{service_config, spanned_string, unique_tmp_dir};
use color_eyre::eyre;
use indoc::indoc;
use std::assert_matches;
use std::fs;
use std::path::{Path, PathBuf};
use tokio::time::{Duration, timeout};
use yaml_spanned::Spanned;

use crate::RestartPolicy;
use crate::model::{Desired, Execution};
use similar_asserts::assert_eq;

/// Run the real scheduler with a test-only transition event sink.
async fn run_test_scheduler(
    services: &ServiceMap,
    commands_rx: mpsc::Receiver<Command>,
    events_rx: mpsc::UnboundedReceiver<ProcessEvent>,
    events_tx: mpsc::UnboundedSender<ProcessEvent>,
    test_events_tx: mpsc::Sender<Event>,
    shutdown: CancellationToken,
) -> Result<(), crate::GraphError> {
    let (_reader, writer) = crate::model::new(crate::initial_model_entries(services));
    let (_pty_input_tx, pty_input_rx) = mpsc::channel(1);
    scheduler(SchedulerInput {
        services: services.clone(),
        reload_config: None,
        commands_rx,
        pty_input_rx,
        events_rx,
        events_tx,
        test_events_tx: Some(test_events_tx),
        writer,
        shutdown,
        config_dir: Path::new(".").to_path_buf(),
        session_env_files: crate::SessionEnvFiles::default(),
        dynamic_policy: DynamicServicesPolicy::default(),
        session: std::sync::Arc::new(crate::session::SessionContext::unconfigured()),
        session_status: unrouted_session_status(),
        default_log_retention: crate::LogRetention::default(),
        default_log_display: crate::LogDisplay::default(),
    })
    .await
}

/// The live summary of a session without routes, which no reload ever changes.
fn unrouted_session_status() -> crate::SessionStatus {
    crate::SessionStatus::new(
        crate::SessionSummary {
            git: None,
            name: "test".to_string(),
            domain: "test.localhost".to_string(),
            host_suffix: "test.localhost".to_string(),
            proxy_port: 80,
            routes: Vec::new(),
            allocated_ports: indexmap::IndexMap::new(),
            routing: None,
            reservations: Vec::new(),
        },
        None,
    )
}

/// A scheduler running against a temp config plus model/control handles.
struct Harness {
    reader: crate::model::SessionModelReader,
    control: ServiceControl,
    commands: mpsc::Sender<Command>,
    terminal: TerminalControl,
    shutdown: CancellationToken,
    handle: tokio::task::JoinHandle<Result<(), crate::GraphError>>,
}

fn raise_test_file_descriptor_limit() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    static RAISE: std::sync::Once = std::sync::Once::new();
    RAISE.call_once(|| {
        // The production binary raises this before starting the scheduler. Mirror that environment
        // so concurrent PTY-heavy tests exercise supervision rather than the shell's soft limit.
        const TARGET: u64 = 4096;
        let current = getrlimit(Resource::Nofile);
        let desired = current
            .maximum
            .map_or(TARGET, |maximum| TARGET.min(maximum));
        if current.current.is_some_and(|limit| limit < desired) {
            let _ = setrlimit(
                Resource::Nofile,
                Rlimit {
                    current: Some(desired),
                    maximum: current.maximum,
                },
            );
        }
    });
}

fn spawn_harness(services: ServiceMap, reload_config: Option<ReloadConfig>) -> Harness {
    spawn_harness_with_policy(
        services,
        reload_config,
        Path::new(".").to_path_buf(),
        DynamicServicesPolicy::default(),
    )
}

fn spawn_harness_with_policy(
    services: ServiceMap,
    reload_config: Option<ReloadConfig>,
    config_dir: PathBuf,
    dynamic_policy: DynamicServicesPolicy,
) -> Harness {
    spawn_harness_with_session(
        services,
        reload_config,
        config_dir,
        dynamic_policy,
        std::sync::Arc::new(crate::session::SessionContext::unconfigured()),
    )
}

fn spawn_harness_with_session(
    services: ServiceMap,
    reload_config: Option<ReloadConfig>,
    config_dir: PathBuf,
    dynamic_policy: DynamicServicesPolicy,
    session: std::sync::Arc<crate::session::SessionContext>,
) -> Harness {
    spawn_harness_with_session_env_files(
        services,
        reload_config,
        config_dir,
        dynamic_policy,
        session,
        crate::SessionEnvFiles::default(),
    )
}

/// A harness whose session also has the session-wide `env_file` `session_env_files`.
fn spawn_harness_with_session_env_files(
    services: ServiceMap,
    reload_config: Option<ReloadConfig>,
    config_dir: PathBuf,
    dynamic_policy: DynamicServicesPolicy,
    session: std::sync::Arc<crate::session::SessionContext>,
    session_env_files: crate::SessionEnvFiles,
) -> Harness {
    raise_test_file_descriptor_limit();
    let (commands_tx, commands_rx) = mpsc::channel(64);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (reader, writer) = crate::model::new(crate::initial_model_entries(&services));
    let control = ServiceControl::new(commands_tx.clone());
    let (terminal, pty_input_rx) = TerminalControl::channel(commands_tx.clone());
    let shutdown = CancellationToken::new();
    let handle = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            scheduler(SchedulerInput {
                services,
                reload_config,
                commands_rx,
                pty_input_rx,
                events_rx,
                events_tx,
                test_events_tx: None,
                writer,
                shutdown,
                config_dir,
                session_env_files,
                dynamic_policy,
                session,
                session_status: unrouted_session_status(),
                default_log_retention: crate::LogRetention::default(),
                default_log_display: crate::LogDisplay::default(),
            })
            .await
        }
    });
    Harness {
        reader,
        control,
        commands: commands_tx,
        terminal,
        shutdown,
        handle,
    }
}

#[tokio::test]
async fn config_reload_wait_keeps_draining_process_events() -> eyre::Result<()> {
    let services = ServiceMap::default();
    let (_reader, writer) = crate::model::new(crate::initial_model_entries(&services));
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (test_events_tx, _test_events_rx) = mpsc::channel(1);
    let mut runtime = SchedulerRuntime::new(
        &services,
        SchedulerResources {
            reload_config: None,
            events_tx: events_tx.clone(),
            test_events: TestEventSink::new(test_events_tx),
            writer,
            shutdown: CancellationToken::new(),
            config_dir: PathBuf::new(),
            session_env_files: crate::SessionEnvFiles::default(),
            dynamic_policy: DynamicServicesPolicy::default(),
            session: std::sync::Arc::new(crate::session::SessionContext::unconfigured()),
            session_status: unrouted_session_status(),
            default_log_retention: LogRetention::default(),
            default_log_display: crate::LogDisplay::default(),
        },
    );
    for service_id in ["first", "second"] {
        events_tx.send(ProcessEvent::Killed {
            service_id: service_id.to_string(),
            run_id: RunId::new(1),
        })?;
    }
    let load = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(ServiceMap::default())
    };

    let loaded = runtime
        .await_loaded_services(&services, &mut events_rx, load)
        .await
        .map_err(|err| eyre::eyre!(err))?;

    assert!(loaded.is_empty());
    assert!(
        events_rx.is_empty(),
        "the scheduler took no process event during the config reload"
    );
    Ok(())
}

#[tokio::test]
async fn config_reload_wait_yields_to_session_shutdown() -> eyre::Result<()> {
    let services = ServiceMap::default();
    let (_reader, writer) = crate::model::new(crate::initial_model_entries(&services));
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (test_events_tx, _test_events_rx) = mpsc::channel(1);
    let shutdown = CancellationToken::new();
    let mut runtime = SchedulerRuntime::new(
        &services,
        SchedulerResources {
            reload_config: None,
            events_tx,
            test_events: TestEventSink::new(test_events_tx),
            writer,
            shutdown: shutdown.clone(),
            config_dir: PathBuf::new(),
            session_env_files: crate::SessionEnvFiles::default(),
            dynamic_policy: DynamicServicesPolicy::default(),
            session: std::sync::Arc::new(crate::session::SessionContext::unconfigured()),
            session_status: unrouted_session_status(),
            default_log_retention: LogRetention::default(),
            default_log_display: crate::LogDisplay::default(),
        },
    );
    shutdown.cancel();

    let result = runtime
        .await_loaded_services(
            &services,
            &mut events_rx,
            std::future::pending::<Result<ServiceMap, String>>(),
        )
        .await;

    assert_matches!(
        result,
        Err(error) if error == "config reload interrupted by session shutdown"
    );
    Ok(())
}

fn dynamic_params(id: &str, command: &[&str]) -> DynamicServiceParams {
    DynamicServiceParams {
        service: id.to_string(),
        spec: crate::PartialServiceSpec {
            command: Some(command.iter().map(|part| (*part).to_string()).collect()),
            ..crate::PartialServiceSpec::default()
        },
        from_service: None,
        extra_args: Vec::new(),
        expires_after: None,
        owner: Some("scheduler-test".to_string()),
        idempotency_key: None,
    }
}

fn enabled_dynamic_policy(root: &Path) -> eyre::Result<DynamicServicesPolicy> {
    Ok(DynamicServicesPolicy {
        enabled: true,
        allowed_working_roots: vec![root.canonicalize()?],
        max_services: 4,
        max_lifetime: Some(Duration::from_mins(1)),
    })
}

fn accepted(
    res: Result<ServiceCommandResult, SchedulerStopped>,
) -> eyre::Result<Vec<ServiceCommandAck>> {
    res.map_err(|_| eyre::eyre!("scheduler stopped"))?
        .map_err(|rejection| eyre::eyre!("unexpected rejection: {rejection}"))
}

fn dynamic_accepted(
    result: Result<DynamicServiceResult, SchedulerStopped>,
) -> eyre::Result<DynamicServiceAck> {
    result
        .map_err(|_| eyre::eyre!("scheduler stopped"))?
        .map_err(|rejection| eyre::eyre!("unexpected rejection: {rejection}"))
}

fn reconcile_accepted(
    result: Result<ReconcileResult, SchedulerStopped>,
) -> eyre::Result<ReconcileReceipt> {
    result
        .map_err(|_| eyre::eyre!("scheduler stopped"))?
        .map_err(|rejection| eyre::eyre!("unexpected rejection: {rejection}"))
}

async fn assert_idempotency_collision(control: &ServiceControl) -> eyre::Result<()> {
    let mut collision = dynamic_params("debug", &["true"]);
    collision.idempotency_key = Some("create-debug".to_string());
    let collision = control
        .start_dynamic(Caller::Local, collision)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(collision, Err(CommandRejection::PolicyDenied(_))));
    Ok(())
}

async fn assert_dynamic_creation_and_idempotency(harness: &Harness) -> eyre::Result<()> {
    let mut params = dynamic_params("debug", &["sh", "-c", "echo dynamic; sleep 60"]);
    params.idempotency_key = Some("create-debug".to_string());

    let created = dynamic_accepted(
        harness
            .control
            .start_dynamic(Caller::Local, params.clone())
            .await,
    )?;
    assert_eq!(created.revision, 1);
    assert_eq!(created.observed_generation, 0);
    wait_until(&harness.reader, "debug", |snapshot| {
        snapshot.execution == Execution::Running && snapshot.run_generation == 1
    })
    .await?;
    wait_for_log(&harness.reader, "debug", "dynamic").await?;

    let replay = dynamic_accepted(harness.control.start_dynamic(Caller::Local, params).await)?;
    assert!(replay.idempotent_replay);
    assert_eq!(replay.revision, created.revision);
    assert_eq!(
        harness
            .reader
            .service("debug")
            .map(|snapshot| snapshot.run_generation),
        Some(1)
    );
    assert_idempotency_collision(&harness.control).await?;

    let duplicate = harness
        .control
        .start_dynamic(Caller::Local, dynamic_params("debug", &["true"]))
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(duplicate, Err(CommandRejection::InvalidSpec(_))));
    Ok(())
}

async fn assert_dynamic_retirement(harness: &Harness) -> eyre::Result<()> {
    let stopped = dynamic_accepted(
        harness
            .control
            .stop_dynamic(Caller::Local, &"debug".into())
            .await,
    )?;
    assert!(!stopped.already_retired);
    let retired = wait_until(&harness.reader, "debug", |snapshot| {
        snapshot.retired == Some(RetiredReason::Stopped)
    })
    .await?;
    assert_eq!(retired.desired, Desired::Disabled);
    assert!(!harness.reader.logs("debug", None).is_empty());
    let stopped_again = dynamic_accepted(
        harness
            .control
            .stop_dynamic(Caller::Local, &"debug".into())
            .await,
    )?;
    assert!(stopped_again.already_retired);

    let mut blocked = dynamic_params("blocked", &["true"]);
    blocked.spec.depends_on = Some(vec![crate::DependencySpec {
        service: "debug".to_string(),
        condition: Some(config::DependencyCondition::Started),
    }]);
    let blocked = harness
        .control
        .start_dynamic(Caller::Local, blocked)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(
        blocked,
        Err(CommandRejection::InvalidSpec(message))
            if message.contains("depends on retired service")
                && message.contains("replace_dynamic_service")
    ));
    let restart = harness
        .control
        .restart(Caller::Local, &"debug".into())
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(restart, Err(CommandRejection::InvalidState(_))));

    let events = harness.reader.events("debug", None, None).0;
    for kind in [
        ServiceEventKind::Created,
        ServiceEventKind::Replaced,
        ServiceEventKind::Retired,
    ] {
        assert!(events.iter().any(|event| event.kind == kind));
    }
    Ok(())
}

async fn assert_incomplete_replacement_is_non_mutating(harness: &Harness) -> eyre::Result<()> {
    let before = harness
        .reader
        .service("debug")
        .ok_or_else(|| eyre::eyre!("debug service is missing"))?;
    let mut incomplete = dynamic_params("debug", &["true"]);
    incomplete.spec.command = None;

    let result = harness
        .control
        .replace_dynamic(Caller::Local, &"debug".into(), 1, incomplete)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;

    assert!(matches!(result, Err(CommandRejection::InvalidSpec(_))));
    let after = harness
        .reader
        .service("debug")
        .ok_or_else(|| eyre::eyre!("debug service disappeared"))?;
    assert_eq!(after.run_generation, before.run_generation);
    assert_eq!(
        after.dynamic.map(|dynamic| dynamic.revision),
        before.dynamic.map(|dynamic| dynamic.revision)
    );
    Ok(())
}

async fn wait_until<F>(
    reader: &crate::model::SessionModelReader,
    id: &str,
    mut predicate: F,
) -> eyre::Result<crate::model::ServiceSnapshot>
where
    F: FnMut(&crate::model::ServiceSnapshot) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(snapshot) = reader.service(id)
            && predicate(&snapshot)
        {
            return Ok(snapshot);
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!("timed out waiting for a condition on `{id}`");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_log(
    reader: &crate::model::SessionModelReader,
    id: &str,
    needle: &str,
) -> eyre::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if reader
            .logs(id, None)
            .iter()
            .any(|line| line.line.contains(needle))
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!("timed out waiting for `{needle}` in `{id}` logs");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_finished_health_attempt(
    reader: &crate::model::SessionModelReader,
    id: &str,
) -> eyre::Result<crate::model::HealthAttempt> {
    wait_for_finished_health_attempt_after(reader, id, 0).await
}

async fn wait_for_finished_health_attempt_after(
    reader: &crate::model::SessionModelReader,
    id: &str,
    after_attempt: u64,
) -> eyre::Result<crate::model::HealthAttempt> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(attempt) = reader
            .healthchecks(id)
            .into_iter()
            .rev()
            .find(|attempt| attempt.attempt > after_attempt && attempt.result.is_some())
        {
            return Ok(attempt);
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!("timed out waiting for a finished healthcheck on `{id}`");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[test]
fn effective_lifetime_clamps_requests_to_the_policy_cap() {
    let cap = Duration::from_mins(1);
    // Omitted or "none" fall to the policy default (the cap, or unbounded when uncapped).
    assert_eq!(effective_lifetime(Some(cap), None), Some(cap));
    assert_eq!(
        effective_lifetime(Some(cap), Some(Lease::Unbounded)),
        Some(cap)
    );
    assert_eq!(effective_lifetime(None, None), None);
    assert_eq!(effective_lifetime(None, Some(Lease::Unbounded)), None);
    // Bounded requests: clamped to the cap, honored under it, honored verbatim when uncapped.
    assert_eq!(
        effective_lifetime(Some(cap), Some(Lease::After(Duration::from_hours(1)))),
        Some(cap)
    );
    assert_eq!(
        effective_lifetime(Some(cap), Some(Lease::After(Duration::from_secs(30)))),
        Some(Duration::from_secs(30))
    );
    assert_eq!(
        effective_lifetime(None, Some(Lease::After(Duration::from_secs(30)))),
        Some(Duration::from_secs(30))
    );
}

#[test]
fn input_drop_throttle_reports_once_per_interval_with_a_count() {
    let mut throttle = InputDropThrottle::default();
    let started = tokio::time::Instant::now();

    assert!(throttle.record(started));
    assert!(!throttle.record(started));
    assert!(!throttle.record(started));
    assert_eq!(
        throttle.take_due(started + INPUT_DROP_REPORT_INTERVAL),
        Some(2)
    );
    assert!(!throttle.record(started + INPUT_DROP_REPORT_INTERVAL));
    assert_eq!(
        throttle.take_due(started + 2 * INPUT_DROP_REPORT_INTERVAL),
        Some(1)
    );
    assert_eq!(
        throttle.take_due(started + 3 * INPUT_DROP_REPORT_INTERVAL),
        None
    );
    assert!(throttle.record(started + 3 * INPUT_DROP_REPORT_INTERVAL));
}

#[test]
fn project_execution_maps_the_desired_execution_table() {
    assert_eq!(
        project_execution(false, &State::Pending, false, false),
        Execution::Pending
    );
    assert_eq!(
        project_execution(true, &State::Starting, false, false),
        Execution::Starting
    );
    assert_eq!(
        project_execution(true, &State::Running { health: None }, false, false),
        Execution::Running
    );
    assert_eq!(
        project_execution(true, &State::Killed, false, false),
        Execution::Stopping
    );
    // The decisive row: a disabled service still draining is Stopping, not already-Exited.
    assert_eq!(
        project_execution(true, &State::Disabled, true, false),
        Execution::Stopping
    );
    assert_eq!(
        project_execution(false, &State::Exited { exit_code: 0 }, true, false),
        Execution::Exited
    );
    assert_eq!(
        project_execution(false, &State::Disabled, true, false),
        Execution::Exited
    );
    assert_eq!(
        project_execution(false, &State::Disabled, false, false),
        Execution::Pending
    );
    // The other decisive rows: a service held back by a dependency reports the wait rather than the
    // state it is idling in, both before its first run and between later ones.
    assert_eq!(
        project_execution(false, &State::Pending, false, true),
        Execution::Blocked
    );
    assert_eq!(
        project_execution(false, &State::Exited { exit_code: 0 }, true, true),
        Execution::Blocked
    );
    // A live process is never blocked, whatever the last scheduling pass recorded.
    assert_eq!(
        project_execution(true, &State::Running { health: None }, true, true),
        Execution::Running
    );
}

#[test]
fn roster_entry_state_classifies_origin_and_retirement() -> eyre::Result<()> {
    let configured = Service::new(
        "configured",
        Path::new("."),
        service_config("configured", ("true", &[])),
    )?;
    let mut dynamic = Service::new(
        "dynamic",
        Path::new("."),
        service_config("dynamic", ("true", &[])),
    )?;
    dynamic.origin = ServiceOrigin::Dynamic(DynamicOrigin {
        created_at_unix_ms: 1,
        expires_at_unix_ms: None,
        owner: None,
        revision: 1,
    });
    let mut runtimes = HashMap::from([
        (
            configured.id.clone(),
            ServiceRuntime::new(ServiceRuntimeInit::from(&configured)),
        ),
        (
            dynamic.id.clone(),
            ServiceRuntime::new(ServiceRuntimeInit::from(&dynamic)),
        ),
    ]);

    assert_eq!(
        roster_entry_state(&runtimes, &configured.id, &configured),
        Some(RosterEntryState::LiveConfigured)
    );
    assert_eq!(
        roster_entry_state(&runtimes, &dynamic.id, &dynamic),
        Some(RosterEntryState::LiveDynamic)
    );

    if let Some(runtime) = runtimes.get_mut(&configured.id) {
        runtime.retired = Some(RetiredReason::Removed);
    }
    if let Some(runtime) = runtimes.get_mut(&dynamic.id) {
        runtime.retired = Some(RetiredReason::Stopped);
    }
    assert_eq!(
        roster_entry_state(&runtimes, &configured.id, &configured),
        Some(RosterEntryState::RetiredConfigured)
    );
    assert_eq!(
        roster_entry_state(&runtimes, &dynamic.id, &dynamic),
        Some(RosterEntryState::RetiredDynamic)
    );
    let missing = "missing".to_string();
    assert_eq!(roster_entry_state(&runtimes, &missing, &configured), None);
    Ok(())
}

#[tokio::test]
async fn failed_start_advances_generation_and_records_exit() {
    let mut runtime = ServiceRuntime::new(ServiceRuntimeInit {
        restart_policy: &crate::service::RestartPolicy::Never,
        startup_mode: StartupMode::Enabled,
    });
    admit_dummy_run(&mut runtime);

    finish_run(&mut runtime, &crate::ServiceSpec::default(), -1);

    assert_eq!(runtime.run_generation(), 1);
    assert_eq!(runtime.last_exit_code, Some(-1));
    assert!(matches!(runtime.state, State::Exited { exit_code: -1 }));
}

#[tokio::test]
async fn project_snapshot_reports_runtime_identity_and_config_drift() -> eyre::Result<()> {
    let mut service = Service::new(
        "svc",
        Path::new("."),
        service_config("svc", ("sh", &["-c", "sleep 60"])),
    )?;
    let spec = service.spec.clone();
    let mut runtime = ServiceRuntime::new(ServiceRuntimeInit::from(&service));
    runtime.run_config = Some(RunConfig::from(&service));
    start_dummy_run(&mut runtime);

    let (running, _) = project_snapshot(&service, &runtime);
    assert_eq!(running.pid, Some(42));
    assert!(running.started_at_unix_ms.is_some());
    assert!(!running.config_stale);

    service = Service::new(
        "svc",
        Path::new("."),
        service_config("svc", ("sh", &["-c", "sleep 60"])),
    )?;
    let (unchanged_reload, _) = project_snapshot(&service, &runtime);
    assert!(!unchanged_reload.config_stale);

    service.spec.command = vec!["false".to_string()];
    let (stale, _) = project_snapshot(&service, &runtime);
    assert!(stale.config_stale);
    assert_eq!(stale.command, vec!["sh", "-c", "sleep 60"]);

    finish_run(&mut runtime, &spec, 0);
    let (exited, uptime_started_at) = project_snapshot(&service, &runtime);
    assert_eq!(exited.pid, None);
    assert_eq!(exited.started_at_unix_ms, None);
    assert_eq!(uptime_started_at, None);
    Ok(())
}

/// A change that only reaches the process through its environment or its probe loop still needs
/// a restart, so it marks a live run stale like a command change does.
#[tokio::test]
async fn project_snapshot_reports_environment_and_healthcheck_drift() -> eyre::Result<()> {
    let mut service = Service::new(
        "svc",
        Path::new("."),
        service_config("svc", ("sh", &["-c", "sleep 60"])),
    )?;
    service.spec.healthcheck = Some(crate::HealthcheckSpec {
        test: vec!["true".to_string()],
        ..crate::HealthcheckSpec::default()
    });
    let mut runtime = ServiceRuntime::new(ServiceRuntimeInit::from(&service));
    runtime.run_config = Some(RunConfig::from(&service));
    start_dummy_run(&mut runtime);

    // An environment entry
    let mut changed_environment = service.clone();
    changed_environment
        .spec
        .environment
        .insert("API_URL".to_string(), "http://127.0.0.1:1".to_string());
    assert!(
        project_snapshot(&changed_environment, &runtime)
            .0
            .config_stale
    );

    // The color variables micromux adds to the environment
    let mut changed_color = service.clone();
    changed_color.enable_color = !service.enable_color;
    assert!(project_snapshot(&changed_color, &runtime).0.config_stale);

    // The probe command and its start delay, which the run's probe loop never reloads
    let mut changed_probe = service.clone();
    if let Some(healthcheck) = &mut changed_probe.spec.healthcheck {
        healthcheck.test = vec!["false".to_string()];
    }
    assert!(project_snapshot(&changed_probe, &runtime).0.config_stale);
    let mut changed_delay = service.clone();
    if let Some(healthcheck) = &mut changed_delay.spec.healthcheck {
        healthcheck.start_delay = Some(Duration::from_secs(5));
    }
    assert!(project_snapshot(&changed_delay, &runtime).0.config_stale);

    // The unchanged definition stays current.
    assert!(!project_snapshot(&service, &runtime).0.config_stale);

    // Once the run ended, the next start runs the current definition, so nothing is stale.
    finish_run(&mut runtime, &service.spec, 0);
    assert!(
        !project_snapshot(&changed_environment, &runtime)
            .0
            .config_stale
    );
    Ok(())
}

#[tokio::test]
async fn project_snapshot_reports_active_restart_backoff() -> eyre::Result<()> {
    let mut config = service_config("svc", ("false", &[]));
    config.restart_policy = crate::service::RestartPolicy::Always;
    let service = Service::new("svc", Path::new("."), config)?;
    let mut runtime = ServiceRuntime::new(ServiceRuntimeInit::from(&service));
    runtime.run_config = Some(RunConfig::from(&service));
    start_dummy_run(&mut runtime);
    finish_run(&mut runtime, &service.spec, 1);

    let (snapshot, _) = project_snapshot(&service, &runtime);

    let restart = snapshot
        .restart_state
        .ok_or_else(|| eyre::eyre!("missing active restart state"))?;
    assert_eq!(restart.backoff_delay, RESTART_BACKOFF_BASE);
    assert_eq!(restart.restarts_remaining, None);
    Ok(())
}

/// Admits a run without a task that launches anything.
fn admit_dummy_run(runtime: &mut ServiceRuntime) -> RunId {
    let run_id = runtime.allocate_run_id();
    runtime.mark_starting(RunningService {
        run_id,
        pid: None,
        terminate: CancellationToken::new(),
        pty: None,
        since: None,
        stop_requested: false,
        resource: None,
        reader_finished: false,
        task: tokio::spawn(async {}),
    });
    run_id
}

/// Admits a run and starts it with inert PTY handles, so lifecycle tests do not need a child
/// process.
fn start_dummy_run(runtime: &mut ServiceRuntime) -> RunId {
    let run_id = admit_dummy_run(runtime);
    runtime.mark_started(
        Some(42),
        tokio::time::Instant::now(),
        pty::PtyHandles::test_dummy(),
    );
    run_id
}

/// Ends the current run with `exit_code`, as its task reports it: its process exited now, and its
/// reader still drains.
fn finish_run(runtime: &mut ServiceRuntime, spec: &crate::ServiceSpec, exit_code: i32) {
    let now = tokio::time::Instant::now();
    runtime.finish_current_run(
        spec,
        exit_code,
        &mut RunEnd {
            exit_code: Some(exit_code),
            exited_at: now,
            finished_at: now,
            cleanup: None,
            launch_failed: false,
            log_reader: Some(pty::LogReaderHandle::test_dummy()),
        },
    );
}

// Cancelling an expired reader must retain its run ID until completion; otherwise eviction and
// recreation could make its completion event alias a new run.
#[tokio::test]
async fn post_exit_drain_cap_keeps_run_reserved_until_reader_finishes() -> eyre::Result<()> {
    let policy = crate::service::RestartPolicy::Never;
    let service_id = "svc".to_string();
    let mut runtime = ServiceRuntime::new(ServiceRuntimeInit {
        restart_policy: &policy,
        startup_mode: StartupMode::Enabled,
    });

    let run_id = start_dummy_run(&mut runtime);
    finish_run(&mut runtime, &spec_for(&policy), 0);
    assert_eq!(runtime.draining_log_readers.len(), 1);

    runtime.cancel_due_drains(&service_id, tokio::time::Instant::now());
    assert!(runtime.draining_log_readers[0].cancel_at.is_some());

    // The reservation outlives cancellation so retirement cannot reuse the run ID too early.
    runtime.cancel_due_drains(
        &service_id,
        tokio::time::Instant::now() + POST_EXIT_DRAIN_GRACE,
    );
    assert_eq!(runtime.draining_log_readers.len(), 1);
    assert!(runtime.draining_log_readers[0].cancel_at.is_none());

    runtime.finish_log_reader(run_id);
    assert!(runtime.draining_log_readers.is_empty());
    Ok(())
}

// PTY completion and process exit come from different threads, so either can arrive first.
#[tokio::test]
async fn log_reader_finished_leaves_no_draining_handle_in_either_order() -> eyre::Result<()> {
    let policy = crate::service::RestartPolicy::Never;
    let mut runtime = ServiceRuntime::new(ServiceRuntimeInit {
        restart_policy: &policy,
        startup_mode: StartupMode::Enabled,
    });

    // Reader finishes first (EOF/cancel before the exit is processed).
    let run_id = start_dummy_run(&mut runtime);
    runtime.finish_log_reader(run_id);
    finish_run(&mut runtime, &spec_for(&policy), 0);
    assert!(runtime.draining_log_readers.is_empty());

    // Exit is processed first; the reader keeps draining until its finish event removes it.
    let run_id = start_dummy_run(&mut runtime);
    finish_run(&mut runtime, &spec_for(&policy), 0);
    assert_eq!(runtime.draining_log_readers.len(), 1);
    runtime.finish_log_reader(run_id);
    assert!(runtime.draining_log_readers.is_empty());

    Ok(())
}

#[tokio::test]
async fn initially_disabled_service_stays_stopped_until_enabled() -> eyre::Result<()> {
    let mut config = service_config("svc", ("sh", &["-c", "sleep 60"]));
    config.startup_mode = StartupMode::Disabled;
    config.stop_signal = yaml_spanned::Spanned {
        span: yaml_spanned::spanned::Span::default(),
        inner: crate::spec::StopSignal::Int,
    };
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new("svc", Path::new("."), config)?,
    );
    let harness = spawn_harness(services, None);
    let id = "svc".to_string();

    let snapshot = harness
        .reader
        .service("svc")
        .ok_or_else(|| eyre::eyre!("missing service snapshot"))?;
    assert_eq!(snapshot.desired, Desired::Disabled);
    assert_eq!(snapshot.execution, Execution::Pending);
    assert_eq!(snapshot.run_generation, 0);
    // A disabled service may never be re-projected from a run, so the initial
    // projection itself must carry the configured signal instead of the default.
    assert_eq!(snapshot.stop_signal, crate::spec::StopSignal::Int);

    let rejected = harness
        .control
        .restart(Caller::Local, &id)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(rejected, Err(CommandRejection::InvalidState(_))));

    accepted(harness.control.enable(Caller::Local, &id).await)?;
    let snapshot = wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.desired == Desired::Enabled && snapshot.execution == Execution::Running
    })
    .await?;
    assert_eq!(snapshot.run_generation, 1);

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn service_control_latches_generation_and_rejects_restart_when_disabled() -> eyre::Result<()>
{
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            Path::new("."),
            service_config("svc", ("sh", &["-c", "sleep 60"])),
        )?,
    );
    let harness = spawn_harness(services, None);
    let id = "svc".to_string();

    let snapshot = wait_until(&harness.reader, "svc", |s| {
        s.execution == Execution::Running
    })
    .await?;
    assert_eq!(snapshot.run_generation, 1);

    // Restart acks the *pre-restart* generation; a new run bumps it to 2.
    let acks = accepted(harness.control.restart(Caller::Local, &id).await)?;
    assert_eq!(acks.first().map(|a| a.observed_generation), Some(1));
    wait_until(&harness.reader, "svc", |s| {
        s.run_generation == 2 && s.execution == Execution::Running
    })
    .await?;

    // A strict (acknowledged) restart of a disabled service is rejected, not a silent re-enable.
    accepted(harness.control.disable(Caller::Local, &id).await)?;
    wait_until(&harness.reader, "svc", |s| s.desired == Desired::Disabled).await?;
    let rejected = harness
        .control
        .restart(Caller::Local, &id)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(rejected, Err(CommandRejection::InvalidState(_))));

    // Enable is the operation that starts a disabled service.
    accepted(harness.control.enable(Caller::Local, &id).await)?;
    wait_until(&harness.reader, "svc", |s| {
        s.desired == Desired::Enabled && s.execution == Execution::Running
    })
    .await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn dynamic_service_create_replace_stop_and_idempotency() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let harness = spawn_harness_with_policy(
        ServiceMap::new(),
        None,
        dir.path().to_path_buf(),
        enabled_dynamic_policy(dir.path())?,
    );
    assert_dynamic_creation_and_idempotency(&harness).await?;
    assert_incomplete_replacement_is_non_mutating(&harness).await?;

    let stale = harness
        .control
        .replace_dynamic(
            Caller::Local,
            &"debug".into(),
            0,
            dynamic_params("debug", &["sh", "-c", "sleep 60"]),
        )
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(
        stale,
        Err(CommandRejection::RevisionMismatch {
            expected: 0,
            actual: 1
        })
    ));

    let replaced = dynamic_accepted(
        harness
            .control
            .replace_dynamic(
                Caller::Local,
                &"debug".into(),
                1,
                dynamic_params("debug", &["sh", "-c", "echo replaced; sleep 60"]),
            )
            .await,
    )?;
    assert_eq!(replaced.revision, 2);
    assert_eq!(replaced.observed_generation, 1);
    wait_until(&harness.reader, "debug", |snapshot| {
        snapshot.execution == Execution::Running && snapshot.run_generation == 2
    })
    .await?;
    wait_for_log(&harness.reader, "debug", "replaced").await?;

    assert_dynamic_retirement(&harness).await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn self_referential_dynamic_replace_overlays_and_reappends_extra_args() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let harness = spawn_harness_with_policy(
        ServiceMap::new(),
        None,
        dir.path().to_path_buf(),
        enabled_dynamic_policy(dir.path())?,
    );
    let id = "debug".to_string();
    let created = dynamic_accepted(
        harness
            .control
            .start_dynamic(
                Caller::Local,
                dynamic_params(&id, &["sh", "-c", "sleep 60"]),
            )
            .await,
    )?;
    assert_eq!(created.command, vec!["sh", "-c", "sleep 60"]);

    let mut replacement = dynamic_params(&id, &["unused"]);
    replacement.spec.command = None;
    replacement.spec.restart = Some(RestartPolicy::Always);
    replacement.from_service = Some(id.clone());
    replacement.extra_args = vec!["--trace".to_string()];
    let replaced = dynamic_accepted(
        harness
            .control
            .replace_dynamic(Caller::Local, &id, 1, replacement.clone())
            .await,
    )?;
    assert_eq!(replaced.revision, 2);
    assert_eq!(replaced.restart, RestartPolicy::Always);
    assert_eq!(replaced.command, vec!["sh", "-c", "sleep 60", "--trace"]);

    let repeated = dynamic_accepted(
        harness
            .control
            .replace_dynamic(Caller::Local, &id, 2, replacement)
            .await,
    )?;
    assert_eq!(repeated.revision, 3);
    assert_eq!(repeated.restart, RestartPolicy::Always);
    assert_eq!(
        repeated.command,
        vec!["sh", "-c", "sleep 60", "--trace", "--trace"]
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn dynamic_policy_limit_ttl_and_dependency_gating() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut dep_config = service_config("dep", ("sh", &["-c", "sleep 60"]));
    dep_config.startup_mode = StartupMode::Disabled;
    let mut services = ServiceMap::new();
    services.insert(
        "dep".to_string(),
        Service::new("dep", dir.path(), dep_config)?,
    );
    let mut policy = enabled_dynamic_policy(dir.path())?;
    policy.max_services = 1;
    policy.max_lifetime = Some(Duration::from_millis(250));
    let harness = spawn_harness_with_policy(services, None, dir.path().to_path_buf(), policy);
    let mut params = dynamic_params("worker", &["sh", "-c", "sleep 60"]);
    params.expires_after = Some(Lease::Unbounded);
    params.spec.depends_on = Some(vec![crate::DependencySpec {
        service: "dep".to_string(),
        condition: Some(config::DependencyCondition::Started),
    }]);
    let created = dynamic_accepted(harness.control.start_dynamic(Caller::Local, params).await)?;
    let now = unix_now_ms().unwrap_or_default();
    assert!(
        created
            .expires_at_unix_ms
            .is_some_and(|expires_at| expires_at.saturating_sub(now) <= 250)
    );
    let blocked = wait_until(&harness.reader, "worker", |snapshot| {
        snapshot.execution == Execution::Blocked
    })
    .await?;
    assert_eq!(blocked.run_generation, 0);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let blocked_events = harness
        .reader
        .events("worker", None, None)
        .0
        .into_iter()
        .filter(|event| event.kind == ServiceEventKind::DependencyBlocked)
        .count();
    assert_eq!(blocked_events, 1);

    let limited = harness
        .control
        .start_dynamic(Caller::Local, dynamic_params("other", &["true"]))
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(limited, Err(CommandRejection::LimitExceeded(_))));
    // A merely *disabled* dynamic still holds its slot; only retirement or expiry frees it.
    accepted(
        harness
            .control
            .disable(Caller::Local, &"worker".into())
            .await,
    )?;
    let limited = harness
        .control
        .start_dynamic(Caller::Local, dynamic_params("other", &["true"]))
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(limited, Err(CommandRejection::LimitExceeded(_))));
    accepted(
        harness
            .control
            .enable(Caller::Local, &"worker".into())
            .await,
    )?;
    accepted(harness.control.enable(Caller::Local, &"dep".into()).await)?;
    wait_until(&harness.reader, "worker", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    wait_until(&harness.reader, "worker", |snapshot| {
        snapshot.retired == Some(RetiredReason::Expired)
    })
    .await?;
    let events = harness.reader.events("worker", None, None).0;
    // Two blocking episodes, not one repeated event: disabling the worker ended the first wait, and
    // re-enabling it while `dep` was still down started a fresh one.
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == ServiceEventKind::DependencyBlocked)
            .count(),
        2
    );
    assert!(
        events
            .iter()
            .any(|event| event.kind == ServiceEventKind::DependencyReady)
    );

    dynamic_accepted(
        harness
            .control
            .start_dynamic(
                Caller::Local,
                dynamic_params("other", &["sh", "-c", "sleep 60"]),
            )
            .await,
    )?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn dynamic_lifetime_overflow_is_rejected_without_mutating_the_roster() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut policy = enabled_dynamic_policy(dir.path())?;
    policy.max_lifetime = Some(Duration::MAX);
    let harness =
        spawn_harness_with_policy(ServiceMap::new(), None, dir.path().to_path_buf(), policy);

    let result = harness
        .control
        .start_dynamic(Caller::Local, dynamic_params("too-long", &["true"]))
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;

    assert!(
        matches!(result, Err(CommandRejection::InvalidSpec(message)) if message.contains("monotonic clock"))
    );
    assert!(harness.reader.service("too-long").is_none());

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn unbounded_dynamic_lease_has_no_expiry_and_does_not_retire() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut policy = enabled_dynamic_policy(dir.path())?;
    policy.max_lifetime = None;
    let harness =
        spawn_harness_with_policy(ServiceMap::new(), None, dir.path().to_path_buf(), policy);
    let mut params = dynamic_params("unbounded", &["sh", "-c", "sleep 60"]);
    params.expires_after = Some(Lease::Unbounded);

    let receipt = dynamic_accepted(harness.control.start_dynamic(Caller::Local, params).await)?;
    assert_eq!(receipt.expires_at_unix_ms, None);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let snapshot = harness
        .reader
        .service("unbounded")
        .ok_or_else(|| eyre::eyre!("unbounded service is missing"))?;
    let dynamic = snapshot
        .dynamic
        .ok_or_else(|| eyre::eyre!("unbounded service has no dynamic metadata"))?;
    assert_eq!(dynamic.expires_at_unix_ms, None);
    assert_eq!(snapshot.retired, None);

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn renewing_dynamic_lease_preserves_the_running_process_and_revision() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let harness = spawn_harness_with_policy(
        ServiceMap::new(),
        None,
        dir.path().to_path_buf(),
        enabled_dynamic_policy(dir.path())?,
    );
    let mut params = dynamic_params("renewable", &["sh", "-c", "sleep 60"]);
    params.expires_after = Some(Lease::After(Duration::from_secs(10)));
    dynamic_accepted(harness.control.start_dynamic(Caller::Local, params).await)?;
    let before = wait_until(&harness.reader, "renewable", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    let before_expiry = before
        .dynamic
        .as_ref()
        .and_then(|dynamic| dynamic.expires_at_unix_ms)
        .ok_or_else(|| eyre::eyre!("bounded lease has no expiry"))?;

    let stale = harness
        .control
        .renew_dynamic(Caller::Local, &"renewable".into(), 0, None)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(
        stale,
        Err(CommandRejection::RevisionMismatch {
            expected: 0,
            actual: 1
        })
    ));

    let receipt = dynamic_accepted(
        harness
            .control
            .renew_dynamic(Caller::Local, &"renewable".into(), 1, None)
            .await,
    )?;
    let after = harness
        .reader
        .service("renewable")
        .ok_or_else(|| eyre::eyre!("renewable service is missing"))?;
    let after_dynamic = after
        .dynamic
        .as_ref()
        .ok_or_else(|| eyre::eyre!("renewable service has no dynamic metadata"))?;
    assert_eq!(receipt.revision, 1);
    assert_eq!(receipt.observed_generation, before.run_generation);
    assert_eq!(after.run_generation, before.run_generation);
    assert_eq!(after.pid, before.pid);
    assert_eq!(after_dynamic.revision, 1);
    assert!(
        after_dynamic
            .expires_at_unix_ms
            .is_some_and(|expiry| expiry > before_expiry)
    );
    assert!(
        harness
            .reader
            .events("renewable", None, None)
            .0
            .iter()
            .any(|event| event.kind == ServiceEventKind::LeaseRenewed)
    );

    dynamic_accepted(
        harness
            .control
            .stop_dynamic(Caller::Local, &"renewable".into())
            .await,
    )?;
    let retired = harness
        .control
        .renew_dynamic(Caller::Local, &"renewable".into(), 1, None)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(
        matches!(retired, Err(CommandRejection::InvalidState(message)) if message.contains("replace_dynamic_service"))
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn renewing_to_unbounded_clears_the_expiry_deadline() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut policy = enabled_dynamic_policy(dir.path())?;
    policy.max_lifetime = None;
    let harness =
        spawn_harness_with_policy(ServiceMap::new(), None, dir.path().to_path_buf(), policy);
    let mut params = dynamic_params("renewable", &["sh", "-c", "sleep 60"]);
    params.expires_after = Some(Lease::After(Duration::from_secs(10)));
    dynamic_accepted(harness.control.start_dynamic(Caller::Local, params).await)?;
    let before = harness
        .reader
        .service("renewable")
        .and_then(|snapshot| snapshot.dynamic)
        .and_then(|dynamic| dynamic.expires_at_unix_ms);
    assert!(before.is_some());

    let receipt = dynamic_accepted(
        harness
            .control
            .renew_dynamic(
                Caller::Local,
                &"renewable".into(),
                1,
                Some(Lease::Unbounded),
            )
            .await,
    )?;
    assert_eq!(receipt.expires_at_unix_ms, None);
    let after = harness
        .reader
        .service("renewable")
        .and_then(|snapshot| snapshot.dynamic)
        .and_then(|dynamic| dynamic.expires_at_unix_ms);
    assert_eq!(after, None);

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn reviving_retired_dynamic_requires_a_free_live_slot() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut policy = enabled_dynamic_policy(dir.path())?;
    policy.max_services = 1;
    let harness =
        spawn_harness_with_policy(ServiceMap::new(), None, dir.path().to_path_buf(), policy);

    dynamic_accepted(
        harness
            .control
            .start_dynamic(
                Caller::Local,
                dynamic_params("retired", &["sh", "-c", "sleep 60"]),
            )
            .await,
    )?;
    dynamic_accepted(
        harness
            .control
            .stop_dynamic(Caller::Local, &"retired".into())
            .await,
    )?;
    dynamic_accepted(
        harness
            .control
            .start_dynamic(
                Caller::Local,
                dynamic_params("occupant", &["sh", "-c", "sleep 60"]),
            )
            .await,
    )?;

    let replacement = harness
        .control
        .replace_dynamic(
            Caller::Local,
            &"retired".into(),
            1,
            dynamic_params("retired", &["sh", "-c", "sleep 60"]),
        )
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(
        replacement,
        Err(CommandRejection::LimitExceeded(_))
    ));
    assert!(harness.reader.service("retired").is_some_and(|snapshot| {
        snapshot
            .dynamic
            .is_some_and(|dynamic| dynamic.revision == 1)
            && snapshot.retired == Some(RetiredReason::Stopped)
    }));

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn dynamic_working_root_rejects_symlink_escape() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let allowed = dir.path().join("allowed");
    let outside = dir.path().join("outside");
    fs::create_dir_all(&allowed)?;
    fs::create_dir_all(&outside)?;
    std::os::unix::fs::symlink(&outside, allowed.join("escape"))?;
    let harness = spawn_harness_with_policy(
        ServiceMap::new(),
        None,
        dir.path().to_path_buf(),
        enabled_dynamic_policy(&allowed)?,
    );
    let mut params = dynamic_params("escaped", &["true"]);
    params.spec.working_dir = crate::SpecField::Value(PathBuf::from("allowed/escape"));

    let result = harness
        .control
        .start_dynamic(Caller::Local, params)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(
        matches!(result, Err(CommandRejection::PolicyDenied(message)) if message.contains("allowed_working_roots"))
    );
    assert!(harness.reader.service("escaped").is_none());

    // A plain `..` traversal must be caught by the same canonicalization.
    let mut params = dynamic_params("dotdot", &["true"]);
    params.spec.working_dir = crate::SpecField::Value(PathBuf::from("allowed/../outside"));
    let result = harness
        .control
        .start_dynamic(Caller::Local, params)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(
        matches!(result, Err(CommandRejection::PolicyDenied(message)) if message.contains("allowed_working_roots"))
    );
    assert!(harness.reader.service("dotdot").is_none());

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn dynamic_replace_rejects_cycles_before_mutating() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let harness = spawn_harness_with_policy(
        ServiceMap::new(),
        None,
        dir.path().to_path_buf(),
        enabled_dynamic_policy(dir.path())?,
    );
    dynamic_accepted(
        harness
            .control
            .start_dynamic(
                Caller::Local,
                dynamic_params("a", &["sh", "-c", "sleep 60"]),
            )
            .await,
    )?;
    let mut b = dynamic_params("b", &["sh", "-c", "sleep 60"]);
    b.spec.depends_on = Some(vec![crate::DependencySpec {
        service: "a".to_string(),
        condition: Some(config::DependencyCondition::Started),
    }]);
    dynamic_accepted(harness.control.start_dynamic(Caller::Local, b).await)?;
    let before = wait_until(&harness.reader, "a", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    let mut replacement = dynamic_params("a", &["false"]);
    replacement.spec.depends_on = Some(vec![crate::DependencySpec {
        service: "b".to_string(),
        condition: Some(config::DependencyCondition::Started),
    }]);
    let result = harness
        .control
        .replace_dynamic(Caller::Local, &"a".into(), 1, replacement)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(result, Err(CommandRejection::InvalidSpec(_))));
    let after = harness
        .reader
        .service("a")
        .ok_or_else(|| eyre::eyre!("service a disappeared"))?;
    assert_eq!(after.run_generation, before.run_generation);
    assert_eq!(after.command, before.command);
    assert_eq!(after.dynamic.map(|origin| origin.revision), Some(1));

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn retired_eviction_keeps_live_dependency_targets() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut policy = enabled_dynamic_policy(dir.path())?;
    policy.max_services = MAX_RETIRED_SERVICES + 4;
    let harness =
        spawn_harness_with_policy(ServiceMap::new(), None, dir.path().to_path_buf(), policy);

    dynamic_accepted(
        harness
            .control
            .start_dynamic(
                Caller::Local,
                dynamic_params("anchor", &["sh", "-c", "sleep 60"]),
            )
            .await,
    )?;
    wait_until(&harness.reader, "anchor", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    let mut dependent = dynamic_params("dependent", &["sh", "-c", "sleep 60"]);
    dependent.spec.depends_on = Some(vec![crate::DependencySpec {
        service: "anchor".to_string(),
        condition: Some(config::DependencyCondition::Started),
    }]);
    dynamic_accepted(
        harness
            .control
            .start_dynamic(Caller::Local, dependent)
            .await,
    )?;
    wait_until(&harness.reader, "dependent", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    dynamic_accepted(
        harness
            .control
            .stop_dynamic(Caller::Local, &"anchor".into())
            .await,
    )?;

    for index in 0..(MAX_RETIRED_SERVICES + 2) {
        let id = format!("disposable-{index:02}");
        dynamic_accepted(
            harness
                .control
                .start_dynamic(Caller::Local, dynamic_params(&id, &["true"]))
                .await,
        )?;
        wait_until(&harness.reader, &id, |snapshot| {
            snapshot.execution == Execution::Exited
        })
        .await?;
        dynamic_accepted(harness.control.stop_dynamic(Caller::Local, &id).await)?;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshots = harness.reader.services();
        let retired = snapshots
            .iter()
            .filter(|snapshot| snapshot.retired.is_some())
            .count();
        if retired <= MAX_RETIRED_SERVICES {
            assert!(snapshots.iter().any(|snapshot| snapshot.id == "anchor"));
            assert!(snapshots.iter().any(|snapshot| snapshot.id == "dependent"));
            // Eviction removes the *oldest* evictable entries: the first disposable goes even
            // though the (older) depended-upon anchor stays, and the newest disposable survives.
            assert!(
                !snapshots
                    .iter()
                    .any(|snapshot| snapshot.id == "disposable-00")
            );
            let newest = format!("disposable-{:02}", MAX_RETIRED_SERVICES + 1);
            assert!(snapshots.iter().any(|snapshot| snapshot.id == newest));
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!("retired dynamic roster did not return to its bounded size");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn retired_eviction_keeps_dependencies_until_their_dependents_are_evicted() -> eyre::Result<()>
{
    let dir = tempfile::tempdir()?;
    let mut policy = enabled_dynamic_policy(dir.path())?;
    policy.max_services = MAX_RETIRED_SERVICES + 4;
    let harness =
        spawn_harness_with_policy(ServiceMap::new(), None, dir.path().to_path_buf(), policy);

    dynamic_accepted(
        harness
            .control
            .start_dynamic(
                Caller::Local,
                dynamic_params("anchor", &["sh", "-c", "sleep 60"]),
            )
            .await,
    )?;
    let mut dependent = dynamic_params("dependent", &["sh", "-c", "sleep 60"]);
    dependent.spec.depends_on = Some(vec![crate::DependencySpec {
        service: "anchor".to_string(),
        condition: Some(config::DependencyCondition::Started),
    }]);
    dynamic_accepted(
        harness
            .control
            .start_dynamic(Caller::Local, dependent)
            .await,
    )?;
    wait_until(&harness.reader, "dependent", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    dynamic_accepted(
        harness
            .control
            .stop_dynamic(Caller::Local, &"dependent".into())
            .await,
    )?;
    dynamic_accepted(
        harness
            .control
            .stop_dynamic(Caller::Local, &"anchor".into())
            .await,
    )?;

    // Create exactly one excess tombstone. Removing both sides of the dependency would hide an
    // invalid intermediate graph.
    for index in 0..(MAX_RETIRED_SERVICES - 1) {
        let id = format!("disposable-{index:02}");
        dynamic_accepted(
            harness
                .control
                .start_dynamic(Caller::Local, dynamic_params(&id, &["true"]))
                .await,
        )?;
        wait_until(&harness.reader, &id, |snapshot| {
            snapshot.execution == Execution::Exited
        })
        .await?;
        dynamic_accepted(harness.control.stop_dynamic(Caller::Local, &id).await)?;
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshots = harness.reader.services();
        let retired = snapshots
            .iter()
            .filter(|snapshot| snapshot.retired.is_some())
            .count();
        if retired <= MAX_RETIRED_SERVICES {
            let has_anchor = snapshots.iter().any(|snapshot| snapshot.id == "anchor");
            let has_dependent = snapshots.iter().any(|snapshot| snapshot.id == "dependent");
            // Any surviving dependent must retain its dependency so later graph validation remains
            // usable.
            assert!(
                !has_dependent || has_anchor,
                "retired eviction left a dangling dependency"
            );
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!("retired dynamic roster did not return to its bounded size");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    dynamic_accepted(
        harness
            .control
            .start_dynamic(Caller::Local, dynamic_params("after-eviction", &["true"]))
            .await,
    )?;
    wait_until(&harness.reader, "after-eviction", |snapshot| {
        snapshot.execution == Execution::Exited
    })
    .await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn retired_eviction_waits_for_slow_processes_and_log_readers() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut policy = enabled_dynamic_policy(dir.path())?;
    policy.max_services = MAX_RETIRED_SERVICES + 2;
    let harness =
        spawn_harness_with_policy(ServiceMap::new(), None, dir.path().to_path_buf(), policy);
    let retired_ids = (0..=MAX_RETIRED_SERVICES)
        .map(|index| format!("slow-{index:02}"))
        .collect::<Vec<_>>();

    for id in &retired_ids {
        dynamic_accepted(
            harness
                .control
                .start_dynamic(
                    Caller::Local,
                    dynamic_params(id, &["sh", "-c", "trap '' TERM; echo ready; sleep 60"]),
                )
                .await,
        )?;
        wait_for_log(&harness.reader, id, "ready").await?;
    }
    for id in &retired_ids {
        dynamic_accepted(harness.control.stop_dynamic(Caller::Local, id).await)?;
    }

    dynamic_accepted(
        harness
            .control
            .start_dynamic(
                Caller::Local,
                dynamic_params("trigger", &["sh", "-c", "sleep 60"]),
            )
            .await,
    )?;

    let snapshots = harness.reader.services();
    for id in &retired_ids {
        assert!(
            snapshots.iter().any(|snapshot| &snapshot.id == id),
            "still-draining retired service `{id}` was evicted"
        );
    }

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn dynamic_services_are_denied_by_default() -> eyre::Result<()> {
    let harness = spawn_harness(ServiceMap::new(), None);
    let result = harness
        .control
        .start_dynamic(Caller::Local, dynamic_params("debug", &["true"]))
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(result, Err(CommandRejection::PolicyDenied(_))));
    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn commands_do_not_depend_on_event_subscribers() -> eyre::Result<()> {
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            Path::new("."),
            service_config("svc", ("sh", &["-c", "sleep 60"])),
        )?,
    );
    let harness = spawn_harness(services, None);
    let id = "svc".to_string();

    wait_until(&harness.reader, "svc", |s| {
        s.execution == Execution::Running
    })
    .await?;
    // Acknowledged commands round-trip and advance the model without any event-channel
    // subscriber; the model is the scheduler's only runtime publication path.
    let acks = accepted(harness.control.restart(Caller::Local, &id).await)?;
    assert_eq!(acks.first().map(|a| a.observed_generation), Some(1));
    wait_until(&harness.reader, "svc", |s| s.run_generation == 2).await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

fn reload_test_yaml(message: &str) -> String {
    indoc::formatdoc!(
        r#"
            version: "1"
            services:
              svc:
                command: ["sh", "-c", "echo {message}; sleep 60"]
        "#
    )
}

fn auto_reload_test_yaml(command: &str) -> eyre::Result<String> {
    let command = serde_json::to_string(command)?;
    Ok(indoc::formatdoc!(
        r#"
            version: "1"
            services:
              svc:
                command: ["sh", "-c", {command}]
                restart: always
        "#
    ))
}

fn reload_two_service_yaml(b_command: &str, b_port: u16) -> eyre::Result<String> {
    let b_command = serde_json::to_string(b_command)?;
    Ok(indoc::formatdoc!(
        r#"
            version: "1"
            services:
              a:
                command: ["sh", "-c", "sleep 60"]
              b:
                command: ["sh", "-c", {b_command}]
                ports: [{b_port}]
        "#
    ))
}

/// Reloads `config_path` against its own directory, the way a session started from it does.
fn reload_config(config_path: &Path) -> eyre::Result<ReloadConfig> {
    let config_dir = config_path
        .parent()
        .ok_or_else(|| eyre::eyre!("missing config parent"))?;
    Ok(ReloadConfig {
        config_path: config_path.to_path_buf(),
        config_dir: config_dir.to_path_buf(),
        strict_override: None,
        session: std::sync::Arc::new(crate::session::SessionContext::unconfigured()),
    })
}

fn services_from_config_path(config_path: &Path) -> eyre::Result<ServiceMap> {
    services_from_config_path_in_session(config_path, &crate::SessionEnvironment::default())
}

fn services_from_config_path_in_session(
    config_path: &Path,
    session: &crate::SessionEnvironment,
) -> eyre::Result<ServiceMap> {
    let raw = fs::read_to_string(config_path)?;
    let config_dir = config_path
        .parent()
        .ok_or_else(|| eyre::eyre!("missing config parent"))?;
    let mut diagnostics = Vec::new();
    let config = crate::config::from_str(&raw, config_dir, 0usize, None, &mut diagnostics)?;
    Ok(crate::load_services(&config, session)?.services)
}

#[test]
fn reload_re_reads_file_strict_mode() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    let yaml = |strict| {
        indoc::formatdoc!(
            r#"
                version: "1"
                strict: {strict}
                services:
                  svc:
                    command: ["sh", "-c", "true"]
                    unknown_key: true
            "#
        )
    };
    let reload = reload_config(&config_path)?;

    fs::write(&config_path, yaml("false"))?;
    load_services_from_disk(&reload).map_err(eyre::Report::msg)?;

    fs::write(&config_path, yaml("true"))?;
    let err = load_services_from_disk(&reload).expect_err("strict reload should reject warning");
    assert!(err.contains("unknown service field"));
    Ok(())
}

fn ordered_service_yaml(ids: &[&str]) -> String {
    let mut yaml = String::from(indoc::indoc! {r"
        version: 1
        services:
    "});
    for id in ids {
        let definition = format!(
            indoc! {r#"
            {id}:
              command: ["sh", "-c", "echo {id}-ready; sleep 60"]
              healthcheck:
                test: ["CMD", "true"]
                interval: 1h
        "#},
            id = id
        );
        for line in definition.lines() {
            yaml.push_str("  ");
            yaml.push_str(line);
            yaml.push('\n');
        }
    }
    yaml
}

fn roster_ids(reader: &crate::SessionModelReader) -> Vec<String> {
    reader
        .services()
        .into_iter()
        .map(|snapshot| snapshot.id)
        .collect()
}

#[tokio::test]
async fn reconcile_reorders_running_services_without_replacing_their_state() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    fs::write(
        &config_path,
        ordered_service_yaml(&["api", "worker", "query"]),
    )?;
    let harness = spawn_harness(
        services_from_config_path(&config_path)?,
        Some(reload_config(&config_path)?),
    );
    for id in ["api", "worker", "query"] {
        wait_for_log(&harness.reader, id, &format!("{id}-ready")).await?;
        wait_until(&harness.reader, id, |snapshot| {
            snapshot.health == Some(crate::Health::Healthy)
        })
        .await?;
    }
    let before = harness.reader.services();
    let mut changes = harness.reader.subscribe();
    fs::write(
        &config_path,
        ordered_service_yaml(&["api", "query", "worker"]),
    )?;

    let dry_run = reconcile_accepted(harness.control.reconcile_config(Caller::Local, true).await)?;
    assert_eq!(
        dry_run
            .actions
            .iter()
            .map(|action| action.service.as_str())
            .collect::<Vec<_>>(),
        ["query", "worker"]
    );
    assert!(
        dry_run
            .actions
            .iter()
            .all(|action| action.action == ReconcileActionKind::Changed
                && action.detail == "changed service order")
    );
    assert_eq!(roster_ids(&harness.reader), ["api", "worker", "query"]);
    let applied = reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    assert_eq!(applied.actions, dry_run.actions);
    assert_eq!(roster_ids(&harness.reader), ["api", "query", "worker"]);

    // A roster notification makes local and attached TUIs re-read the ordered model.
    let mut roster_changed = false;
    while let Ok(change) = changes.try_recv() {
        roster_changed |= change.kind == crate::ChangeKind::Roster;
    }
    assert!(roster_changed);
    for before in before {
        let after = harness
            .reader
            .service(&before.id)
            .ok_or_else(|| eyre::eyre!("missing {}", before.id))?;
        assert_eq!(after.run_generation, before.run_generation);
        assert_eq!(after.pid, before.pid);
        assert_eq!(after.desired, before.desired);
        assert_eq!(after.execution, before.execution);
        assert_eq!(after.health, before.health);
        assert!(!after.config_stale);
        assert!(!harness.reader.healthchecks(&before.id).is_empty());
        assert!(
            harness
                .reader
                .logs(&before.id, None)
                .iter()
                .any(|line| line.line.contains(&format!("{}-ready", before.id)))
        );
    }
    assert_eq!(
        reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?.actions,
        Vec::<ReconcileAction>::new()
    );

    // The ordinary restart/reload path must publish file order too.
    fs::write(
        &config_path,
        ordered_service_yaml(&["query", "worker", "api"]),
    )?;
    accepted(harness.control.restart(Caller::Local, &"api".into()).await)?;
    assert_eq!(roster_ids(&harness.reader), ["query", "worker", "api"]);
    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn reconcile_places_additions_and_revivals_before_dynamic_services_and_tombstones()
-> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    fs::write(
        &config_path,
        ordered_service_yaml(&["api", "worker", "query"]),
    )?;
    let harness = spawn_harness_with_policy(
        services_from_config_path(&config_path)?,
        Some(reload_config(&config_path)?),
        dir.path().to_path_buf(),
        enabled_dynamic_policy(dir.path())?,
    );
    dynamic_accepted(
        harness
            .control
            .start_dynamic(
                Caller::Local,
                dynamic_params("debug", &["sh", "-c", "sleep 60"]),
            )
            .await,
    )?;
    fs::write(
        &config_path,
        ordered_service_yaml(&["query", "added", "api"]),
    )?;
    reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    assert_eq!(
        roster_ids(&harness.reader),
        ["query", "added", "api", "worker", "debug"]
    );
    assert_eq!(
        harness
            .reader
            .service("worker")
            .and_then(|snapshot| snapshot.retired),
        Some(RetiredReason::Removed)
    );
    assert_eq!(
        harness
            .reader
            .service("debug")
            .map(|snapshot| snapshot.origin),
        Some(OriginKind::Dynamic)
    );

    fs::write(
        &config_path,
        ordered_service_yaml(&["worker", "api", "query", "added"]),
    )?;
    reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    assert_eq!(
        roster_ids(&harness.reader),
        ["worker", "api", "query", "added", "debug"]
    );
    assert!(
        harness
            .reader
            .service("worker")
            .is_some_and(|snapshot| snapshot.retired.is_none())
    );
    assert_eq!(
        reconcile_accepted(harness.control.reconcile_config(Caller::Local, true).await)?.actions,
        Vec::<ReconcileAction>::new()
    );
    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

async fn assert_reconcile_dry_run(
    harness: &Harness,
    before_x: &crate::model::ServiceSnapshot,
    before_y: &crate::model::ServiceSnapshot,
) -> eyre::Result<ReconcileReceipt> {
    let dry_run = reconcile_accepted(harness.control.reconcile_config(Caller::Local, true).await)?;
    assert!(dry_run.dry_run);
    assert_eq!(
        dry_run
            .actions
            .iter()
            .map(|action| (action.service.as_str(), action.action))
            .collect::<Vec<_>>(),
        vec![
            ("x", ReconcileActionKind::Removed),
            ("y", ReconcileActionKind::Changed),
            ("z", ReconcileActionKind::Added),
        ]
    );
    let changed = dry_run
        .actions
        .iter()
        .find(|action| action.service == "y")
        .ok_or_else(|| eyre::eyre!("missing y action"))?;
    for component in ["service spec", "startup mode", "log retention"] {
        assert!(changed.detail.contains(component), "{}", changed.detail);
    }
    assert_eq!(
        harness.reader.service("x").map(|snapshot| (
            snapshot.run_generation,
            snapshot.command,
            snapshot.retired,
        )),
        Some((before_x.run_generation, before_x.command.clone(), None))
    );
    assert_eq!(
        harness.reader.service("y").map(|snapshot| (
            snapshot.run_generation,
            snapshot.command,
            snapshot.retired,
        )),
        Some((before_y.run_generation, before_y.command.clone(), None))
    );
    assert!(harness.reader.service("z").is_none());
    Ok(dry_run)
}

async fn apply_reconcile_and_assert(
    harness: &Harness,
    config_path: &Path,
    before_x: &crate::model::ServiceSnapshot,
    before_y: &crate::model::ServiceSnapshot,
    dry_run: &ReconcileReceipt,
) -> eyre::Result<()> {
    let applied = reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    assert!(!applied.dry_run);
    assert_eq!(applied.actions, dry_run.actions);
    let removed = wait_until(&harness.reader, "x", |snapshot| {
        snapshot.retired == Some(RetiredReason::Removed)
    })
    .await?;
    assert_eq!(removed.desired, Desired::Disabled);
    assert!(removed.retired_at_unix_ms.is_some());
    assert!(
        harness
            .reader
            .logs("x", None)
            .iter()
            .any(|line| line.line.contains("x-old"))
    );
    wait_for_log(&harness.reader, "z", "z-new").await?;
    let stale_y = harness
        .reader
        .service("y")
        .ok_or_else(|| eyre::eyre!("missing y after reconcile"))?;
    assert_eq!(stale_y.run_generation, before_y.run_generation);
    assert_eq!(stale_y.pid, before_y.pid);
    assert!(stale_y.config_stale);
    assert_eq!(stale_y.command, before_y.command);

    accepted(harness.control.restart(Caller::Local, &"y".into()).await)?;
    wait_until(&harness.reader, "y", |snapshot| {
        snapshot.run_generation == before_y.run_generation + 1
            && snapshot.execution == Execution::Running
    })
    .await?;
    wait_for_log(&harness.reader, "y", "y-new").await?;

    fs::write(
        config_path,
        indoc::indoc! {r#"
            version: 1
            services:
              x:
                command: ["sh", "-c", "echo x-revived; sleep 60"]
              y:
                command: ["sh", "-c", "echo y-new; sleep 60"]
                disabled: true
                logs:
                  retained_runs: 2
              z:
                command: ["sh", "-c", "echo z-new; sleep 60"]
        "#},
    )?;
    let implicit_revival = harness
        .control
        .restart(Caller::Local, &"y".into())
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(
        matches!(implicit_revival, Err(CommandRejection::ConfigReload(message)) if message.contains("reconcile_config"))
    );
    let revived = reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    let [revived_action] = revived.actions.as_slice() else {
        eyre::bail!("expected one revival action, got {:?}", revived.actions);
    };
    assert_eq!(revived_action.service, "x");
    assert_eq!(revived_action.action, ReconcileActionKind::Added);
    let revived_x = wait_until(&harness.reader, "x", |snapshot| {
        snapshot.retired.is_none()
            && snapshot.run_generation == before_x.run_generation + 1
            && snapshot.execution == Execution::Running
    })
    .await?;
    assert_eq!(revived_x.origin, OriginKind::Configured);
    wait_for_log(&harness.reader, "x", "x-revived").await
}

#[tokio::test]
async fn reconcile_dry_run_and_apply_cover_add_remove_change_reload_and_revival() -> eyre::Result<()>
{
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    fs::write(
        &config_path,
        indoc::indoc! {r#"
            version: 1
            services:
              x:
                command: ["sh", "-c", "echo x-old; sleep 60"]
              y:
                command: ["sh", "-c", "echo y-old; sleep 60"]
        "#},
    )?;
    let services = services_from_config_path(&config_path)?;
    let harness = spawn_harness(services, Some(reload_config(&config_path)?));
    wait_for_log(&harness.reader, "x", "x-old").await?;
    wait_for_log(&harness.reader, "y", "y-old").await?;
    let before_x = harness
        .reader
        .service("x")
        .ok_or_else(|| eyre::eyre!("missing x"))?;
    let before_y = harness
        .reader
        .service("y")
        .ok_or_else(|| eyre::eyre!("missing y"))?;

    fs::write(
        &config_path,
        indoc::indoc! {r#"
            version: 1
            services:
              y:
                command: ["sh", "-c", "echo y-new; sleep 60"]
                disabled: true
                logs:
                  retained_runs: 2
              z:
                command: ["sh", "-c", "echo z-new; sleep 60"]
        "#},
    )?;
    let dry_run = assert_reconcile_dry_run(&harness, &before_x, &before_y).await?;
    apply_reconcile_and_assert(&harness, &config_path, &before_x, &before_y, &dry_run).await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

fn environment_accepted(
    result: Result<EnvironmentResult, SchedulerStopped>,
) -> eyre::Result<ResolvedEnvironment> {
    result
        .map_err(|_| eyre::eyre!("scheduler stopped"))?
        .map_err(|rejection| eyre::eyre!("unexpected rejection: {rejection}"))
}

fn variables(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
        .collect()
}

fn environment_yaml(inline: &str) -> String {
    indoc::formatdoc!(
        r#"
            version: 1
            services:
              svc:
                name: Display Name
                command: ["sh", "-c", "sleep 60"]
                env_file: svc.env
                environment:
                  INLINE: {inline}
        "#
    )
}

/// Runs `svc` from [`environment_yaml`] in a session that pins `MICROMUX_SESSION` and
/// `SESSION_PORT`, the way it pins allocated ports.
async fn spawn_environment_harness(dir: &Path) -> eyre::Result<Harness> {
    let config_path = dir.join("micromux.yaml");
    // The pinned port shadows the env file's definition.
    fs::write(
        dir.join("svc.env"),
        indoc::indoc! {r"
            FROM_ENV_FILE=from-file
            SESSION_PORT=1
        "},
    )?;
    fs::write(&config_path, environment_yaml("before"))?;
    let session = std::sync::Arc::new(crate::session::SessionContext {
        environment: crate::SessionEnvironment::from_pairs(&[
            ("MICROMUX_SESSION", "test"),
            ("SESSION_PORT", "20001"),
        ]),
        ..crate::session::SessionContext::unconfigured()
    });
    let services = services_from_config_path_in_session(&config_path, &session.environment)?;
    let reload = ReloadConfig {
        config_path,
        config_dir: dir.to_path_buf(),
        strict_override: None,
        session: session.clone(),
    };
    let harness = spawn_harness_with_session(
        services,
        Some(reload),
        dir.to_path_buf(),
        DynamicServicesPolicy::default(),
        session,
    );
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    Ok(harness)
}

/// The session's variables come back as latched, a service's as its live run got them, and a
/// reconciled definition reads as stale until a restart runs it.
#[tokio::test]
async fn environment_reports_session_variables_and_the_live_run_environment() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let harness = spawn_environment_harness(dir.path()).await?;
    let svc = "svc".to_string();

    // Session variables
    let pins = environment_accepted(harness.control.environment(None).await)?;
    assert_eq!(
        pins,
        ResolvedEnvironment {
            variables: variables(&[("MICROMUX_SESSION", "test"), ("SESSION_PORT", "20001")]),
            stale: false,
        }
    );

    // The env file, the inline entries, and the pins, without the spawn-owned `TERM`
    let before = variables(&[
        ("FROM_ENV_FILE", "from-file"),
        ("INLINE", "before"),
        ("MICROMUX_SESSION", "test"),
        ("SESSION_PORT", "20001"),
    ]);
    let running = environment_accepted(harness.control.environment(Some(&svc)).await)?;
    assert_eq!(
        running,
        ResolvedEnvironment {
            variables: before.clone(),
            stale: false,
        }
    );

    // A reconciled definition does not reach the running process, so the old values stay and
    // are marked stale, and the service snapshot agrees although only the environment changed.
    fs::write(dir.path().join("micromux.yaml"), environment_yaml("after"))?;
    reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    let reconciled = environment_accepted(harness.control.environment(Some(&svc)).await)?;
    assert_eq!(
        reconciled,
        ResolvedEnvironment {
            variables: before,
            stale: true,
        }
    );
    wait_until(&harness.reader, "svc", |snapshot| snapshot.config_stale).await?;

    // The restart runs the new definition, which is current again.
    let generation = running_generation(&harness, &svc)?;
    accepted(harness.control.restart(Caller::Local, &svc).await)?;
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.run_generation > generation && snapshot.execution == Execution::Running
    })
    .await?;
    let restarted = environment_accepted(harness.control.environment(Some(&svc)).await)?;
    assert_eq!(
        restarted.variables.get("INLINE").map(String::as_str),
        Some("after")
    );
    assert!(!restarted.stale);
    wait_until(&harness.reader, "svc", |snapshot| !snapshot.config_stale).await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A reconcile re-reads env files, so a change to their contents alone marks the running service
/// stale in its snapshot and in its environment alike.
#[tokio::test]
async fn reconcile_marks_a_changed_env_file_stale() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let harness = spawn_environment_harness(dir.path()).await?;
    let svc = "svc".to_string();

    // Only the env file changes; the config file stays byte for byte the same.
    fs::write(
        dir.path().join("svc.env"),
        indoc::indoc! {r"
            FROM_ENV_FILE=changed
            SESSION_PORT=1
        "},
    )?;
    let receipt = reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    assert_eq!(
        receipt
            .actions
            .iter()
            .map(|action| (action.service.as_str(), action.action))
            .collect::<Vec<_>>(),
        vec![("svc", ReconcileActionKind::Changed)]
    );

    // The running process keeps the old value, and both views call it stale.
    let reconciled = environment_accepted(harness.control.environment(Some(&svc)).await)?;
    assert_eq!(
        reconciled
            .variables
            .get("FROM_ENV_FILE")
            .map(String::as_str),
        Some("from-file")
    );
    assert!(reconciled.stale);
    wait_until(&harness.reader, "svc", |snapshot| snapshot.config_stale).await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// The config of [`spawn_session_env_file_harness`], whose session-wide `env_file` is `env_file`.
fn session_env_file_yaml(env_file: &str) -> String {
    indoc::formatdoc!(
        "
            version: 1
            env_file: {env_file}
            services:
              svc:
                command: [\"sh\", \"-c\", \"sleep 60\"]
        "
    )
}

/// Runs `svc` with the session-wide `env_file` `session.env`, in a session that pins
/// `MICROMUX_SESSION` and `SESSION_PORT` the way it pins allocated ports.
async fn spawn_session_env_file_harness(
    dir: &Path,
    dynamic_policy: DynamicServicesPolicy,
) -> eyre::Result<Harness> {
    let config_path = dir.join("micromux.yaml");
    fs::write(&config_path, session_env_file_yaml("session.env"))?;
    let session = std::sync::Arc::new(crate::session::SessionContext {
        environment: crate::SessionEnvironment::from_pairs(&[
            ("MICROMUX_SESSION", "test"),
            ("SESSION_PORT", "20001"),
        ]),
        ..crate::session::SessionContext::unconfigured()
    });
    let parsed = crate::config::from_str(
        &fs::read_to_string(&config_path)?,
        dir,
        0usize,
        None,
        &mut Vec::new(),
    )?;
    let crate::LoadedServices {
        services,
        session_env_files,
    } = crate::load_services(&parsed, &session.environment)?;
    let reload = ReloadConfig {
        config_path,
        config_dir: dir.to_path_buf(),
        strict_override: None,
        session: session.clone(),
    };
    let harness = spawn_harness_with_session_env_files(
        services,
        Some(reload),
        dir.to_path_buf(),
        dynamic_policy,
        session,
        session_env_files,
    );
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    Ok(harness)
}

/// The session's own environment reads the session-wide env file from disk on every request,
/// so an edit shows without a restart, with the pinned variables on top, while a running
/// service keeps what it started with; a reconcile moves the session to a new file list.
#[tokio::test]
async fn session_environment_reads_the_session_env_file_fresh() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("session.env"),
        indoc::indoc! {r"
            SHARED=one
            SESSION_PORT=1
            URL=http://127.0.0.1:${SESSION_PORT}
        "},
    )?;
    let harness =
        spawn_session_env_file_harness(dir.path(), DynamicServicesPolicy::default()).await?;
    let svc = "svc".to_string();

    let session_environment = environment_accepted(harness.control.session_environment().await)?;
    assert_eq!(
        session_environment,
        ResolvedEnvironment {
            variables: variables(&[
                ("MICROMUX_SESSION", "test"),
                ("SESSION_PORT", "20001"),
                ("SHARED", "one"),
                ("URL", "http://127.0.0.1:20001"),
            ]),
            stale: false,
        }
    );

    // The request for the session's variables alone keeps meaning exactly them, so a client
    // that shows those values never discloses an env file's.
    let session_variables = environment_accepted(harness.control.environment(None).await)?;
    assert_eq!(
        session_variables.variables,
        variables(&[("MICROMUX_SESSION", "test"), ("SESSION_PORT", "20001")])
    );

    // An edit shows at once, a running service keeps what it got.
    fs::write(
        dir.path().join("session.env"),
        indoc::indoc! {r"
        SHARED=two
        ADDED=new
    "},
    )?;
    let edited = environment_accepted(harness.control.session_environment().await)?;
    assert_eq!(
        edited.variables,
        variables(&[
            ("ADDED", "new"),
            ("MICROMUX_SESSION", "test"),
            ("SESSION_PORT", "20001"),
            ("SHARED", "two"),
        ])
    );
    let service = environment_accepted(harness.control.environment(Some(&svc)).await)?;
    assert_eq!(
        service.variables.get("SHARED").map(String::as_str),
        Some("one")
    );

    // A file that cannot be loaded is a rejection that names it.
    fs::remove_file(dir.path().join("session.env"))?;
    let rejection = harness
        .control
        .session_environment()
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(
        matches!(
            &rejection,
            Err(CommandRejection::ConfigReload(message))
                if message.contains("cannot load top-level env_file[0]")
        ),
        "{rejection:?}"
    );

    // A reconcile applies a changed list.
    fs::write(dir.path().join("other.env"), "SHARED=other\n")?;
    fs::write(
        dir.path().join("micromux.yaml"),
        session_env_file_yaml("other.env"),
    )?;
    reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    let reconciled = environment_accepted(harness.control.session_environment().await)?;
    assert_eq!(
        reconciled.variables.get("SHARED").map(String::as_str),
        Some("other")
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A dynamic service started without `from_service` sits on the session-wide env file as the
/// last config load resolved it, like a configured service: its own entries override the file's,
/// and the pinned variables both.
/// Starting it reads no file, so a file whose read would block cannot stall the scheduler.
#[tokio::test]
async fn dynamic_services_sit_on_the_loaded_session_env_file() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("session.env");
    fs::write(
        &file,
        indoc::indoc! {r"
        SHARED=file
        OWN=file
        SESSION_PORT=1
    "},
    )?;
    let harness =
        spawn_session_env_file_harness(dir.path(), enabled_dynamic_policy(dir.path())?).await?;

    // A FIFO nobody writes blocks whoever opens it for reading.
    fs::remove_file(&file)?;
    let status = std::process::Command::new("mkfifo").arg(&file).status()?;
    eyre::ensure!(status.success(), "mkfifo failed: {status}");

    let mut params = dynamic_params("debug", &["sh", "-c", "sleep 60"]);
    params.spec.environment = Some(indexmap::IndexMap::from([
        ("OWN".to_string(), "dynamic".to_string()),
        ("SESSION_PORT".to_string(), "2".to_string()),
    ]));
    dynamic_accepted(
        timeout(
            Duration::from_secs(10),
            harness.control.start_dynamic(Caller::Local, params),
        )
        .await
        .map_err(|_| eyre::eyre!("starting a dynamic service read the session env file"))?,
    )?;

    let environment = environment_accepted(
        harness
            .control
            .environment(Some(&"debug".to_string()))
            .await,
    )?;
    assert_eq!(
        environment.variables,
        variables(&[
            ("MICROMUX_SESSION", "test"),
            ("OWN", "dynamic"),
            ("SESSION_PORT", "20001"),
            ("SHARED", "file"),
        ])
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

fn running_generation(harness: &Harness, service: &str) -> eyre::Result<u64> {
    Ok(harness
        .reader
        .service(service)
        .ok_or_else(|| eyre::eyre!("missing {service}"))?
        .run_generation)
}

/// Without a live run the current definition answers, and only the exact id selects a service.
#[tokio::test]
async fn environment_without_a_live_run_reports_the_current_definition() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let harness = spawn_environment_harness(dir.path()).await?;
    let svc = "svc".to_string();

    accepted(harness.control.disable(Caller::Local, &svc).await)?;
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution != Execution::Running && snapshot.execution != Execution::Stopping
    })
    .await?;
    fs::write(
        dir.path().join("micromux.yaml"),
        environment_yaml("disabled"),
    )?;
    reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    let idle = environment_accepted(harness.control.environment(Some(&svc)).await)?;
    assert_eq!(
        idle.variables.get("INLINE").map(String::as_str),
        Some("disabled")
    );
    assert!(!idle.stale);

    // The display name selects nothing.
    for unknown in ["nope", "Display Name"] {
        let rejected = harness
            .control
            .environment(Some(&unknown.to_string()))
            .await
            .map_err(|_| eyre::eyre!("scheduler stopped"))?;
        assert_eq!(rejected, Err(CommandRejection::UnknownService), "{unknown}");
    }

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// Viewer log settings reach the snapshot on reconcile without restarting the running process.
#[tokio::test]
async fn reconcile_applies_log_display_without_a_restart() -> eyre::Result<()> {
    use crate::{LogDisplay, StructuredLogLevel};

    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    fs::write(
        &config_path,
        indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "echo ready; sleep 60"]
                logs:
                  level: warn
        "#},
    )?;
    let services = services_from_config_path(&config_path)?;
    let harness = spawn_harness(services, Some(reload_config(&config_path)?));
    wait_for_log(&harness.reader, "svc", "ready").await?;
    let before = harness
        .reader
        .service("svc")
        .ok_or_else(|| eyre::eyre!("missing svc"))?;
    // The configured settings are visible from the first snapshot on.
    assert_eq!(before.log_display.level, Some(StructuredLogLevel::Warn));

    fs::write(
        &config_path,
        indoc! {r#"
            version: 1
            logs:
              fields: {filename: hide}
            services:
              svc:
                command: ["sh", "-c", "echo ready; sleep 60"]
                logs:
                  level: info
        "#},
    )?;
    let applied = reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    let [action] = applied.actions.as_slice() else {
        eyre::bail!("expected one reconcile action, got {:?}", applied.actions);
    };
    assert_eq!(action.action, ReconcileActionKind::Changed);
    assert_eq!(action.detail, "changed log display");

    let expected = LogDisplay {
        level: Some(StructuredLogLevel::Info),
        hide_fields: vec!["filename".to_string()],
        ..LogDisplay::default()
    };
    let after = wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.log_display == expected
    })
    .await?;
    // The same process keeps running and is not flagged for a restart.
    assert_eq!(after.run_generation, before.run_generation);
    assert_eq!(after.pid, before.pid);
    assert!(!after.config_stale);

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// Declares `job` as a configured service, which collides with a live dynamic service of that name.
const JOB_COLLISION_CONFIG: &str = indoc::indoc! {r#"
    version: 1
    services:
      svc:
        command: ["sh", "-c", "echo base-running; sleep 60"]
      job:
        command: ["true"]
"#};

#[tokio::test]
async fn reconcile_rejects_dynamic_dependencies_collisions_and_invalid_files_without_mutation()
-> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    fs::write(&config_path, reload_test_yaml("base-running"))?;
    let services = services_from_config_path(&config_path)?;
    let harness = spawn_harness_with_policy(
        services,
        Some(reload_config(&config_path)?),
        dir.path().to_path_buf(),
        enabled_dynamic_policy(dir.path())?,
    );
    wait_for_log(&harness.reader, "svc", "base-running").await?;
    let mut params = dynamic_params("job", &["sh", "-c", "sleep 60"]);
    params.spec.depends_on = Some(vec![crate::DependencySpec {
        service: "svc".to_string(),
        condition: Some(config::DependencyCondition::Started),
    }]);
    dynamic_accepted(harness.control.start_dynamic(Caller::Local, params).await)?;
    wait_until(&harness.reader, "job", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    fs::write(
        &config_path,
        indoc::indoc! {r"
        version: 1
        services: {}
    "},
    )?;
    let depended_on = harness
        .control
        .reconcile_config(Caller::Local, false)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(
        matches!(depended_on, Err(CommandRejection::InvalidSpec(message)) if message.contains("job"))
    );
    assert!(harness.reader.service("svc").is_some());

    fs::write(&config_path, JOB_COLLISION_CONFIG)?;
    let collision = harness
        .control
        .reconcile_config(Caller::Local, false)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(
        matches!(collision, Err(CommandRejection::InvalidSpec(message)) if message.contains("live or retired dynamic service"))
    );
    assert_eq!(harness.reader.services().len(), 2);
    dynamic_accepted(
        harness
            .control
            .stop_dynamic(Caller::Local, &"job".into())
            .await,
    )?;
    wait_until(&harness.reader, "job", |snapshot| {
        snapshot.retired == Some(RetiredReason::Stopped)
    })
    .await?;
    let retired_collision = harness
        .control
        .reconcile_config(Caller::Local, false)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(
        matches!(retired_collision, Err(CommandRejection::InvalidSpec(message)) if message.contains("live or retired dynamic service"))
    );

    let before = harness
        .reader
        .service("svc")
        .ok_or_else(|| eyre::eyre!("missing svc"))?;
    fs::write(
        &config_path,
        indoc::indoc! {r"
            version: 1
            services:
              svc:
                working_dir: ./
        "},
    )?;
    let invalid = harness
        .control
        .reconcile_config(Caller::Local, false)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(invalid, Err(CommandRejection::ConfigReload(_))));
    let after = harness
        .reader
        .service("svc")
        .ok_or_else(|| eyre::eyre!("svc disappeared"))?;
    assert_eq!(after.run_generation, before.run_generation);
    assert_eq!(after.pid, before.pid);
    assert_eq!(harness.reader.services().len(), 2);

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn reconcile_requires_a_reloadable_config_path() -> eyre::Result<()> {
    let harness = spawn_harness(ServiceMap::new(), None);
    let result = harness
        .control
        .reconcile_config(Caller::Local, false)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(
        matches!(result, Err(CommandRejection::ConfigReload(message)) if message.contains("no config path"))
    );
    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn reconcile_add_honors_disabled_startup_mode() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    fs::write(
        &config_path,
        indoc::indoc! {r"
        version: 1
        services: {}
    "},
    )?;
    let services = services_from_config_path(&config_path)?;
    let harness = spawn_harness(services, Some(reload_config(&config_path)?));
    fs::write(
        &config_path,
        indoc::indoc! {r#"
            version: 1
            services:
              parked:
                command: ["sh", "-c", "sleep 60"]
                disabled: true
        "#},
    )?;

    reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    let parked = harness
        .reader
        .service("parked")
        .ok_or_else(|| eyre::eyre!("disabled addition is missing"))?;
    assert_eq!(parked.desired, Desired::Disabled);
    assert_eq!(parked.execution, Execution::Pending);
    assert_eq!(parked.run_generation, 0);
    assert_eq!(parked.pid, None);

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn restart_reloads_latest_service_config_before_spawning() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    fs::write(&config_path, reload_test_yaml("old-config"))?;
    let services = services_from_config_path(&config_path)?;
    let harness = spawn_harness(services, Some(reload_config(&config_path)?));
    let id = "svc".to_string();

    wait_for_log(&harness.reader, "svc", "old-config").await?;
    fs::write(&config_path, reload_test_yaml("new-config"))?;

    let acks = accepted(harness.control.restart(Caller::Local, &id).await)?;
    assert_eq!(acks.first().map(|ack| ack.observed_generation), Some(1));
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.run_generation == 2 && snapshot.execution == Execution::Running
    })
    .await?;
    wait_for_log(&harness.reader, "svc", "new-config").await?;

    let logs = harness.reader.logs("svc", None);
    assert!(logs.iter().any(|line| line.line.contains("new-config")));
    assert!(!logs.iter().any(|line| line.line.contains("old-config")));

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn reload_preserves_dynamic_roster_and_rejects_collisions() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    fs::write(&config_path, reload_test_yaml("old-config"))?;
    let services = services_from_config_path(&config_path)?;
    let harness = spawn_harness_with_policy(
        services,
        Some(reload_config(&config_path)?),
        dir.path().to_path_buf(),
        enabled_dynamic_policy(dir.path())?,
    );
    wait_for_log(&harness.reader, "svc", "old-config").await?;
    dynamic_accepted(
        harness
            .control
            .start_dynamic(
                Caller::Local,
                dynamic_params("debug", &["sh", "-c", "sleep 60"]),
            )
            .await,
    )?;
    wait_until(&harness.reader, "debug", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    fs::write(&config_path, reload_test_yaml("new-config"))?;
    accepted(harness.control.restart(Caller::Local, &"svc".into()).await)?;
    wait_for_log(&harness.reader, "svc", "new-config").await?;
    assert!(
        harness
            .reader
            .service("debug")
            .is_some_and(|snapshot| snapshot.origin == crate::OriginKind::Dynamic)
    );

    fs::write(
        &config_path,
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "sleep 60"]
              debug:
                command: ["true"]
        "#},
    )?;
    let collision = harness
        .control
        .restart(Caller::Local, &"svc".into())
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(
        matches!(collision, Err(CommandRejection::ConfigReload(message)) if message.contains("exists as a dynamic service"))
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn restart_rejects_invalid_reloaded_config_without_killing_current_run() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    fs::write(&config_path, reload_test_yaml("still-running"))?;
    let services = services_from_config_path(&config_path)?;
    let harness = spawn_harness(services, Some(reload_config(&config_path)?));
    let id = "svc".to_string();

    wait_for_log(&harness.reader, "svc", "still-running").await?;
    let before = wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.run_generation == 1 && snapshot.execution == Execution::Running
    })
    .await?;
    fs::write(
        &config_path,
        indoc::indoc! {r#"
            version: "1"
            services:
              svc:
                working_dir: ./
        "#},
    )?;

    let rejected = harness
        .control
        .restart(Caller::Local, &id)
        .await
        .map_err(|_| eyre::eyre!("scheduler stopped"))?;
    assert!(matches!(rejected, Err(CommandRejection::ConfigReload(_))));

    let after = wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.run_generation == 1 && snapshot.execution == Execution::Running
    })
    .await?;
    assert_eq!(after.run_generation, before.run_generation);

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn automatic_restart_reloads_latest_service_config_before_spawning() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    fs::write(
        &config_path,
        auto_reload_test_yaml("echo old-auto; sleep 1; exit 1")?,
    )?;
    let services = services_from_config_path(&config_path)?;
    let harness = spawn_harness(services, Some(reload_config(&config_path)?));

    wait_for_log(&harness.reader, "svc", "old-auto").await?;
    fs::write(
        &config_path,
        auto_reload_test_yaml("echo new-auto; sleep 60")?,
    )?;

    wait_for_log(&harness.reader, "svc", "new-auto").await?;
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.run_generation >= 2 && snapshot.execution == Execution::Running
    })
    .await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn reload_does_not_rewrite_snapshot_for_unrestarted_run() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    fs::write(
        &config_path,
        reload_two_service_yaml("echo old-b; sleep 60", 3000)?,
    )?;
    let services = services_from_config_path(&config_path)?;
    let harness = spawn_harness(services, Some(reload_config(&config_path)?));
    let a = "a".to_string();
    let b = "b".to_string();

    wait_until(&harness.reader, "a", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    let before_b = wait_until(&harness.reader, "b", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    assert_eq!(before_b.advertised_ports, vec![3000]);
    assert_eq!(
        before_b.command,
        vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo old-b; sleep 60".to_string()
        ]
    );

    fs::write(
        &config_path,
        reload_two_service_yaml("echo new-b; sleep 60", 4000)?,
    )?;
    accepted(harness.control.restart(Caller::Local, &a).await)?;
    wait_until(&harness.reader, "a", |snapshot| {
        snapshot.run_generation == 2 && snapshot.execution == Execution::Running
    })
    .await?;

    let still_old_b = harness
        .reader
        .service("b")
        .ok_or_else(|| eyre::eyre!("missing b snapshot"))?;
    assert_eq!(still_old_b.advertised_ports, vec![3000]);
    assert_eq!(still_old_b.command, before_b.command);

    accepted(harness.control.restart(Caller::Local, &b).await)?;
    let restarted_b = wait_until(&harness.reader, "b", |snapshot| {
        snapshot.run_generation == 2 && snapshot.execution == Execution::Running
    })
    .await?;
    assert_eq!(restarted_b.advertised_ports, vec![4000]);
    assert_eq!(
        restarted_b.command,
        vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo new-b; sleep 60".to_string()
        ]
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

async fn recv_event(mut rx: mpsc::Receiver<Event>) -> eyre::Result<(Event, mpsc::Receiver<Event>)> {
    let ev = timeout(Duration::from_secs(5), rx.recv())
        .await
        .map_err(|_| eyre::eyre!("timeout waiting for event"))?
        .ok_or_else(|| eyre::eyre!("event channel closed"))?;
    Ok((ev, rx))
}

fn healthcheck_always_ok() -> config::HealthCheck {
    config::HealthCheck {
        test: (
            spanned_string("sh"),
            vec![spanned_string("-c"), spanned_string("exit 0")],
        ),
        start_delay: None,
        interval: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: Duration::from_millis(25),
        }),
        timeout: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: Duration::from_millis(500),
        }),
        retries: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: 10,
        }),
    }
}

#[tokio::test]
async fn healthcheck_inherits_environment() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut cfg = service_config("svc", ("sh", &["-c", "sleep 60"]));
    cfg.environment
        .insert(spanned_string("HC_FOO"), spanned_string("bar"));
    cfg.healthcheck = Some(config::HealthCheck {
        test: (
            spanned_string("sh"),
            vec![
                spanned_string("-c"),
                spanned_string("[ \"$HC_FOO\" = \"bar\" ]"),
            ],
        ),
        start_delay: None,
        interval: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: Duration::from_millis(25),
        }),
        timeout: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: Duration::from_millis(500),
        }),
        retries: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: 1,
        }),
    });

    let mut services: ServiceMap = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", config_dir, cfg)?);
    let harness = spawn_harness(services, None);

    let attempt = wait_for_finished_health_attempt(&harness.reader, "svc").await?;
    assert_eq!(attempt.result.map(|result| result.success), Some(true));

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn service_exit_stops_and_reaps_its_active_healthcheck() -> eyre::Result<()> {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;

    let dir = unique_tmp_dir("healthcheck-run-owner");
    fs::create_dir_all(&dir)?;
    let pid_path = dir.join("probe.pid");
    let probe = format!("echo $$ > {}; sleep 60", pid_path.to_string_lossy());
    let mut cfg = service_config("svc", ("sh", &["-c", "sleep 0.3"]));
    cfg.healthcheck = Some(config::HealthCheck {
        test: (
            spanned_string("sh"),
            vec![spanned_string("-c"), spanned_string(&probe)],
        ),
        start_delay: None,
        interval: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: Duration::from_mins(1),
        }),
        timeout: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: Duration::from_mins(1),
        }),
        retries: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: 1,
        }),
    });
    let mut services = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", &dir, cfg)?);
    let harness = spawn_harness(services, None);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !pid_path.exists() {
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!("healthcheck did not write its pid");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pid = fs::read_to_string(&pid_path)?.trim().parse::<i32>()?;

    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Exited
    })
    .await?;
    assert!(matches!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH)));

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn healthcheck_inherits_working_dir() -> eyre::Result<()> {
    let dir = unique_tmp_dir("healthcheck-cwd");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("marker.txt"), "ok")?;

    let mut cfg = service_config("svc", ("sh", &["-c", "sleep 60"]));
    cfg.working_dir = Some(spanned_string(dir.to_string_lossy().as_ref()));
    cfg.healthcheck = Some(config::HealthCheck {
        test: (
            spanned_string("sh"),
            vec![spanned_string("-c"), spanned_string("test -f marker.txt")],
        ),
        start_delay: None,
        interval: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: Duration::from_millis(25),
        }),
        timeout: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: Duration::from_millis(500),
        }),
        retries: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: 1,
        }),
    });

    let mut services: ServiceMap = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", &dir, cfg)?);
    let harness = spawn_harness(services, None);

    let attempt = wait_for_finished_health_attempt(&harness.reader, "svc").await?;
    assert_eq!(attempt.result.map(|result| result.success), Some(true));

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// Keeps descriptor-backed probes spawnable after reconciliation replaces a live service.
///
/// Applying a changed config replaces the `Service` and drops its anchored directory
/// descriptor; the running health loop must retain its own anchor or its `/proc/self/fd/N`
/// working directory disappears and every subsequent probe fails to spawn.
#[tokio::test]
async fn healthcheck_keeps_working_dir_anchor_after_config_reconciliation() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let config_path = directory.path().join("micromux.yaml");
    fs::write(directory.path().join("marker.txt"), "ok")?;
    let yaml = |value| {
        indoc::formatdoc!(
            r#"
                version: "1"
                services:
                  svc:
                    command: ["sh", "-c", "sleep 60"]
                    working_dir: "."
                    environment:
                      VALUE: "{value}"
                    healthcheck:
                      test: ["CMD-SHELL", "test -f marker.txt"]
                      interval: "25ms"
                      # Generous relative to the property under test (spawn cwd validity, not
                      # latency): under a loaded parallel test run a probe can take hundreds of
                      # milliseconds just to spawn, and a timeout recorded as failure fails the test.
                      timeout: "5s"
                      retries: 1
            "#
        )
    };
    fs::write(&config_path, yaml("before"))?;

    let services = services_from_config_path(&config_path)?;
    let harness = spawn_harness(services, Some(reload_config(&config_path)?));
    let initial = wait_for_finished_health_attempt(&harness.reader, "svc").await?;
    assert_eq!(initial.result.map(|result| result.success), Some(true));

    fs::write(&config_path, yaml("after"))?;
    let receipt = reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    // The regression only exists if reconciliation replaced the live service; guard against
    // a config diff that stops registering as a change and quietly makes this test vacuous.
    assert!(
        receipt
            .actions
            .iter()
            .any(|action| action.service == "svc" && action.action == ReconcileActionKind::Changed),
        "reconciliation must replace `svc` for this test to exercise the anchor lifetime"
    );

    // Attempts are recorded before their probe spawns, so any attempt past this watermark
    // spawned only after reconciliation dropped the replaced service's directory anchor.
    // Waiting merely for an attempt after `initial` could observe a probe that spawned
    // before the reconcile applied and pass even with a dangling anchor.
    let watermark = harness
        .reader
        .healthchecks("svc")
        .last()
        .map_or(initial.attempt, |attempt| attempt.attempt);
    let reconciled =
        wait_for_finished_health_attempt_after(&harness.reader, "svc", watermark).await?;
    assert_eq!(reconciled.result.map(|result| result.success), Some(true));

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn healthcheck_spawn_error_emits_log_line() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut cfg = service_config("svc", ("sh", &["-c", "sleep 60"]));
    cfg.healthcheck = Some(config::HealthCheck {
        test: (
            spanned_string("definitely-not-a-real-binary"),
            vec![spanned_string("--version")],
        ),
        start_delay: None,
        interval: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: Duration::from_millis(25),
        }),
        timeout: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: Duration::from_millis(500),
        }),
        retries: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: 1,
        }),
    });

    let mut services: ServiceMap = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", config_dir, cfg)?);
    let harness = spawn_harness(services, None);

    let attempt = wait_for_finished_health_attempt(&harness.reader, "svc").await?;
    assert!(
        attempt
            .output
            .iter()
            .any(|line| { line.stream == OutputStream::Stderr && !line.line.is_empty() })
    );
    assert!(
        attempt.result.is_some_and(|result| {
            !result.success && result.exit_code == -1 && !result.cancelled
        })
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn disable_kills_running_service() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            config_dir,
            service_config("svc", ("sh", &["-c", "sleep 60"])),
        )?,
    );

    let shutdown = CancellationToken::new();
    let (test_events_tx, test_events_rx) = mpsc::channel(64);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (commands_tx, commands_rx) = mpsc::channel(64);

    let handle = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            run_test_scheduler(
                &services,
                commands_rx,
                events_rx,
                events_tx,
                test_events_tx,
                shutdown,
            )
            .await
        }
    });

    let (event, mut test_events_rx) = recv_event(test_events_rx).await?;
    assert!(matches!(event, Event::Started { .. }));

    commands_tx
        .send(Command::disable("svc".to_string()))
        .await?;

    loop {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        if matches!(event, Event::Killed(_) | Event::Exited(_, _)) {
            break;
        }
    }

    shutdown.cancel();
    handle.await??;
    Ok(())
}

#[tokio::test]
async fn shutdown_drains_running_service() -> eyre::Result<()> {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;

    let dir = unique_tmp_dir("ui-drop-drain");
    fs::create_dir_all(&dir)?;
    let pid_path = dir.join("pid");
    let command = format!(
        "trap '' TERM; echo $$ > {}; sleep 60",
        pid_path.to_string_lossy()
    );

    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    let mut cfg = service_config("svc", ("sh", &["-c", &command]));
    cfg.stop_grace_period = yaml_spanned::Spanned {
        span: yaml_spanned::spanned::Span::default(),
        inner: Duration::from_millis(100),
    };
    services.insert("svc".to_string(), Service::new("svc", config_dir, cfg)?);

    let shutdown = CancellationToken::new();
    let (test_events_tx, test_events_rx) = mpsc::channel(64);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (_commands_tx, commands_rx) = mpsc::channel(64);

    let handle = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            run_test_scheduler(
                &services,
                commands_rx,
                events_rx,
                events_tx,
                test_events_tx,
                shutdown,
            )
            .await
        }
    });

    let (event, _test_events_rx) = recv_event(test_events_rx).await?;
    assert!(matches!(event, Event::Started { .. }));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let pid = loop {
        // The shell creates the file before it writes the pid, so an empty read means "not yet".
        if let Ok(pid_str) = fs::read_to_string(&pid_path)
            && let Ok(pid) = pid_str.trim().parse::<i32>()
        {
            break pid;
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!("service did not write pid file");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    shutdown.cancel();

    timeout(Duration::from_secs(3), handle)
        .await
        .map_err(|_| eyre::eyre!("scheduler did not drain after shutdown"))???;

    match kill(Pid::from_raw(pid), None) {
        Err(Errno::ESRCH) => {}
        other => {
            eyre::bail!("expected service process to be reaped, got {other:?}");
        }
    }

    Ok(())
}

#[tokio::test]
async fn restart_restarts_service() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            config_dir,
            service_config("svc", ("sh", &["-c", "sleep 60"])),
        )?,
    );

    let shutdown = CancellationToken::new();
    let (test_events_tx, test_events_rx) = mpsc::channel(64);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (commands_tx, commands_rx) = mpsc::channel(64);

    let handle = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            run_test_scheduler(
                &services,
                commands_rx,
                events_rx,
                events_tx,
                test_events_tx,
                shutdown,
            )
            .await
        }
    });

    let (event, mut test_events_rx) = recv_event(test_events_rx).await?;
    assert!(matches!(event, Event::Started { .. }));

    commands_tx
        .send(Command::restart("svc".to_string()))
        .await?;

    let mut saw_second_start = false;
    for _ in 0..10 {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        if matches!(event, Event::Started { .. }) {
            saw_second_start = true;
            break;
        }
    }

    assert!(saw_second_start);
    shutdown.cancel();
    handle.await??;
    Ok(())
}

#[tokio::test]
async fn restart_reaps_service_while_pty_output_is_saturated() -> eyre::Result<()> {
    let mut cfg = service_config("svc", ("sh", &["-c", "exec yes output"]));
    cfg.log_retention = crate::LogRetention {
        memory: crate::MemoryLogRetention {
            max_lines: crate::LogLimit::bounded(64),
            max_bytes: crate::LogLimit::bounded(64 * 1024),
        },
        disk: crate::DiskLogRetention { retained_runs: 0 },
    };
    let mut services = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", Path::new("."), cfg)?);
    let harness = spawn_harness(services, None);

    // Continuous output keeps the terminal queue under pressure while termination waits for the
    // child. The master reader must remain active until the process is reaped.
    let restarted: eyre::Result<()> = async {
        wait_until(&harness.reader, "svc", |snapshot| {
            snapshot.run_generation == 1 && snapshot.execution == Execution::Running
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        accepted(harness.control.restart(Caller::Local, &"svc".into()).await)?;
        wait_until(&harness.reader, "svc", |snapshot| {
            snapshot.run_generation >= 2 && snapshot.execution == Execution::Running
        })
        .await?;
        Ok(())
    }
    .await;

    // Shut down the producer before propagating any failure so the test cannot leak it.
    harness.shutdown.cancel();
    harness.handle.await??;
    restarted?;
    Ok(())
}

mod escaped_session {
    use super::*;
    use color_eyre::eyre::{self, OptionExt as _};
    use std::io::Write as _;

    const HELPER_MODE: &str = "MICROMUX_TEST_ESCAPED_SESSION_HELPER";
    const READY_FILE: &str = "MICROMUX_TEST_ESCAPED_SESSION_READY_FILE";
    const EXITED_FILE: &str = "MICROMUX_TEST_ESCAPED_SESSION_EXITED_FILE";
    const HELPER_TEST: &str = "scheduler::tests::escaped_session::writer_helper";

    #[test]
    fn writer_helper() -> eyre::Result<()> {
        let Ok(mode) = std::env::var(HELPER_MODE) else {
            return Ok(());
        };

        // The service process remains in the original process group while a detached
        // grandchild creates a new session and inherits the slave PTY.
        if mode == "parent" {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", HELPER_TEST, "--nocapture", "--test-threads=1"])
                .env(HELPER_MODE, "spawner")
                .status()?;
            if !status.success() {
                eyre::bail!("escaped-session spawner exited with {status}");
            }
            // Stay alive so termination has to escalate past the ignored SIGTERM; the
            // writer keeps running independently until the PTY is torn down. The bound
            // is a backstop, far longer than the test needs.
            std::thread::sleep(std::time::Duration::from_mins(2));
            return Ok(());
        }

        // Exiting right after the spawn reparents the writer to init, hiding it from the
        // kill-time descendant sweep so release must come from the PTY teardown ladder.
        if mode == "spawner" {
            std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", HELPER_TEST, "--nocapture", "--test-threads=1"])
                .env(HELPER_MODE, "writer")
                .spawn()?;
            return Ok(());
        }

        if mode != "writer" {
            eyre::bail!("unknown escaped-session helper mode `{mode}`");
        }

        nix::unistd::setsid()?;
        // Bound the writer's lifetime independently of the teardown ladder under test.
        // It is detached from every ancestor and its pid is recorded nowhere, so if that
        // ladder ever regresses nothing else can reap it.
        nix::unistd::alarm::set(120);
        let ready_file =
            std::env::var_os(READY_FILE).ok_or_eyre("escaped-session ready file is missing")?;
        let exited_file =
            std::env::var_os(EXITED_FILE).ok_or_eyre("escaped-session exit file is missing")?;
        fs::write(ready_file, b"ready")?;

        let mut stdout = std::io::stdout().lock();
        let output = [b'x'; 4096];
        while stdout.write_all(&output).is_ok() {}
        fs::write(exited_file, b"exited")?;
        Ok(())
    }

    #[tokio::test]
    async fn restart_escalates_and_releases_an_escaped_session_writer() -> eyre::Result<()> {
        let fixture_dir = unique_tmp_dir("escaped-session");
        fs::create_dir_all(&fixture_dir)?;
        let ready_file = fixture_dir.join("ready");
        let exited_file = fixture_dir.join("exited");
        let executable = std::env::current_exe()?.to_string_lossy().into_owned();
        let command_args = [
            "-c",
            "trap '' TERM; exec \"$@\"",
            "sh",
            &executable,
            "--exact",
            HELPER_TEST,
            "--nocapture",
            "--test-threads=1",
        ];
        // Ignoring `SIGTERM` forces the fixture through escalation before the parent can be reaped.
        let mut cfg = service_config("svc", ("sh", &command_args));
        cfg.stop_grace_period = yaml_spanned::Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: Duration::from_millis(750),
        };
        cfg.environment
            .insert(spanned_string(HELPER_MODE), spanned_string("parent"));
        cfg.environment.insert(
            spanned_string(READY_FILE),
            spanned_string(&ready_file.to_string_lossy()),
        );
        cfg.environment.insert(
            spanned_string(EXITED_FILE),
            spanned_string(&exited_file.to_string_lossy()),
        );
        let mut services = ServiceMap::new();
        services.insert("svc".to_string(), Service::new("svc", Path::new("."), cfg)?);
        let harness = spawn_harness(services, None);

        let restarted: eyre::Result<()> = async {
            wait_until(&harness.reader, "svc", |snapshot| {
                snapshot.run_generation == 1 && snapshot.execution == Execution::Running
            })
            .await?;
            // The writer is the third launch of this test binary, which a loaded macOS runner
            // can take seconds to start each time, so the bound only catches a writer that never
            // starts.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !ready_file.exists() {
                if tokio::time::Instant::now() >= deadline {
                    eyre::bail!("escaped-session writer did not become ready");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Give the escaped writer time to keep the terminal queue continuously active.
            tokio::time::sleep(Duration::from_millis(100)).await;

            let restart_requested_at = tokio::time::Instant::now();
            accepted(harness.control.restart(Caller::Local, &"svc".into()).await)?;
            wait_until(&harness.reader, "svc", |snapshot| {
                snapshot.run_generation >= 2 && snapshot.execution == Execution::Running
            })
            .await?;
            // A prompt restart would mean `SIGTERM` killed the parent before escalation ran.
            if restart_requested_at.elapsed() < Duration::from_millis(500) {
                eyre::bail!("fixture restarted before forced termination could run");
            }

            // Release may come from forced PTY hangup, Darwin slave revocation, or the post-exit
            // reader-drain cap.
            //
            // Leave a separate scheduling margin beyond the configured cap.
            let deadline =
                tokio::time::Instant::now() + POST_EXIT_DRAIN_GRACE + Duration::from_secs(5);
            while !exited_file.exists() {
                if tokio::time::Instant::now() >= deadline {
                    eyre::bail!("escaped-session writer retained the slave PTY after restart");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        }
        .await;

        // Tear down both generations before propagating a failure so no escaped writer survives the
        // test process.
        harness.shutdown.cancel();
        let scheduler_result = harness.handle.await;
        // Best-effort: a cleanup error must not mask the outcome under test.
        let _ = fs::remove_dir_all(&fixture_dir);
        scheduler_result??;
        restarted
    }
}

/// Scheduler-level contract for descendants that escape the process group: their
/// SIGKILL is delivered before `Exited`, so neither a restart nor a shutdown drain —
/// both gated on `Exited` — can outrun a live escapee.
mod escaped_descendants {
    use super::*;
    use color_eyre::eyre;

    /// The leader exits promptly on TERM; the background child moves to its own
    /// process group (`set -m`), ignores TERM, and records its pid for the test.
    /// Everything is time-bounded so a regression cannot leak the fixture: the
    /// escapee blocks on a single long sleep rather than respawning short ones,
    /// which would race the sweep's final scan and flake the leak detection.
    const LEADER_SCRIPT: &str = "set -m; \
        bash -c 'trap \"\" TERM; echo $$ > \"$MMX_ESCAPEE_PID\"; \
                 sleep 120 & : > \"$MMX_ESCAPEE_READY\"; wait' & \
        trap 'exit 0' TERM; for ((i=0;i<120;i++)); do sleep 1; done";

    /// Like [`LEADER_SCRIPT`], but the escapee waits for the leader to die and only
    /// then forks a worker, recording its pid. The worker is thus absent from any
    /// snapshot taken while the leader lived, and no walk can reach it through the
    /// dead leader — only the pre-`Exited` expansion from the surviving escapee (or
    /// its recorded group) can. `kill -0` keeps observing the leader while it is an
    /// unreaped zombie, so the fork happens strictly after the scheduler saw the exit.
    const FORKING_LEADER_SCRIPT: &str = "set -m; export MMX_LEADER_PID=$$; \
        bash -c 'trap \"\" TERM; echo $$ > \"$MMX_ESCAPEE_PID\"; : > \"$MMX_ESCAPEE_READY\"; \
                 for ((i=0;i<1200;i++)); do kill -0 \"$$MMX_LEADER_PID\" 2>/dev/null || break; sleep 0.05; done; \
                 sleep 120 & echo $! > \"$MMX_WORKER_PID\"; \
                 for ((i=0;i<120;i++)); do sleep 1; done' & \
        trap 'exit 0' TERM; for ((i=0;i<120;i++)); do sleep 1; done";

    /// Like [`FORKING_LEADER_SCRIPT`], but the leader itself ignores TERM and survives
    /// the whole grace window, driving the deadline escalation instead of the wait-arm
    /// reap. The escapee reacts to the sweep's TERM by forking a worker into its own
    /// (recorded) group and exiting: by the deadline the worker's parent chain is
    /// gone, and only the recorded group can still name it.
    const ESCALATING_LEADER_SCRIPT: &str = "set -m; \
        bash -c 'trap \"sleep 120 & echo \\$! > \\\"$MMX_WORKER_PID\\\"; exit 0\" TERM; \
                 echo $$ > \"$MMX_ESCAPEE_PID\"; : > \"$MMX_ESCAPEE_READY\"; \
                 for ((i=0;i<1200;i++)); do sleep 0.05; done' & \
        trap \"\" TERM; for ((i=0;i<120;i++)); do sleep 1; done";

    /// A leader with no descendants at all: `read` is a builtin, so nothing is forked
    /// until the TERM handler spawns an in-group helper and exits. The helper
    /// post-dates both the (empty) retained snapshot and the graceful `killpg`, and
    /// it inherits the leader's ignored HUP at fork — born immune, so the
    /// PTY-teardown hangup cannot mask the gap — leaving only the leader's own
    /// recorded process group to find it.
    const HELPER_FORKING_LEADER_SCRIPT: &str = "trap '' HUP; \
         trap 'sleep 120 & echo $! > \"$MMX_WORKER_PID\"; exit 0' TERM; \
         echo $$ > \"$MMX_ESCAPEE_PID\"; : > \"$MMX_ESCAPEE_READY\"; read -t 120 _";

    /// Like [`HELPER_FORKING_LEADER_SCRIPT`], but the helper models the leader's
    /// graceful cleanup: it works briefly, writes a completion marker, and exits on
    /// its own. The reap must grant it the remaining grace instead of killing it on
    /// discovery.
    const CLEANUP_HELPER_LEADER_SCRIPT: &str = "trap '' HUP; \
         trap '{ sleep 0.3; : > \"$MMX_WORKER_DONE\"; } & exit 0' TERM; \
         echo $$ > \"$MMX_ESCAPEE_PID\"; : > \"$MMX_ESCAPEE_READY\"; read -t 120 _";

    fn escapee_service(fixture_dir: &Path) -> eyre::Result<Service> {
        // Short grace keeps the test fast; the escapee ignores TERM, so it consumes
        // the whole window before the pre-`Exited` SIGKILL.
        escapee_service_with(fixture_dir, LEADER_SCRIPT, Duration::from_millis(300))
    }

    fn escapee_service_with(
        fixture_dir: &Path,
        script: &str,
        grace: Duration,
    ) -> eyre::Result<Service> {
        let mut config = service_config("svc", ("bash", &["-c", script]));
        config.stop_grace_period = yaml_spanned::Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: grace,
        };
        config.environment.insert(
            spanned_string("MMX_ESCAPEE_PID"),
            spanned_string(&fixture_dir.join("pid").to_string_lossy()),
        );
        config.environment.insert(
            spanned_string("MMX_ESCAPEE_READY"),
            spanned_string(&fixture_dir.join("ready").to_string_lossy()),
        );
        config.environment.insert(
            spanned_string("MMX_WORKER_PID"),
            spanned_string(&fixture_dir.join("worker").to_string_lossy()),
        );
        config.environment.insert(
            spanned_string("MMX_WORKER_DONE"),
            spanned_string(&fixture_dir.join("done").to_string_lossy()),
        );
        Ok(Service::new("svc", Path::new("."), config)?)
    }

    async fn wait_for_escapee(fixture_dir: &Path) -> eyre::Result<i32> {
        let ready = fixture_dir.join("ready");
        let pid_file = fixture_dir.join("pid");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !(ready.exists() && pid_file.exists()) {
            if tokio::time::Instant::now() >= deadline {
                eyre::bail!("escapee fixture did not become ready");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(fs::read_to_string(&pid_file)?.trim().parse()?)
    }

    fn kill_best_effort(pid: i32) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }

    /// Whole-session shutdown must not outrun escapees: by the time the runner
    /// returns, the drain has observed `Exited`, which the escapee's SIGKILL precedes.
    #[tokio::test]
    async fn shutdown_reaps_group_escaped_descendants_before_draining() -> eyre::Result<()> {
        let fixture_dir = unique_tmp_dir("escaped-descendant-shutdown");
        fs::create_dir_all(&fixture_dir)?;
        let mut services = ServiceMap::new();
        services.insert("svc".to_string(), escapee_service(&fixture_dir)?);
        let harness = spawn_harness(services, None);

        let started: eyre::Result<i32> = async {
            wait_until(&harness.reader, "svc", |snapshot| {
                snapshot.run_generation == 1 && snapshot.execution == Execution::Running
            })
            .await?;
            wait_for_escapee(&fixture_dir).await
        }
        .await;

        harness.shutdown.cancel();
        let scheduler_result = harness.handle.await;
        let escapee = started?;
        let gone = wait_until_gone(escapee).await;
        kill_best_effort(escapee);
        let _ = fs::remove_dir_all(&fixture_dir);
        scheduler_result??;
        eyre::ensure!(gone, "escapee {escapee} survived session shutdown");
        Ok(())
    }

    /// A restart must not launch the next generation over the previous generation's
    /// live escapees: generation 2 running implies generation 1's `Exited`, which the
    /// escapee's SIGKILL precedes.
    #[tokio::test]
    async fn restart_reaps_group_escaped_descendants_before_respawn() -> eyre::Result<()> {
        let fixture_dir = unique_tmp_dir("escaped-descendant-restart");
        fs::create_dir_all(&fixture_dir)?;
        let mut services = ServiceMap::new();
        services.insert("svc".to_string(), escapee_service(&fixture_dir)?);
        let harness = spawn_harness(services, None);

        let outcome: eyre::Result<(i32, Option<i32>)> = async {
            wait_until(&harness.reader, "svc", |snapshot| {
                snapshot.run_generation == 1 && snapshot.execution == Execution::Running
            })
            .await?;
            let first = wait_for_escapee(&fixture_dir).await?;
            // Clear the handshake so generation 2's fixture rewrites it.
            fs::remove_file(fixture_dir.join("ready"))?;
            fs::remove_file(fixture_dir.join("pid"))?;

            accepted(harness.control.restart(Caller::Local, &"svc".into()).await)?;
            wait_until(&harness.reader, "svc", |snapshot| {
                snapshot.run_generation >= 2 && snapshot.execution == Execution::Running
            })
            .await?;
            eyre::ensure!(
                wait_until_gone(first).await,
                "generation 1 escapee {first} survived into generation 2"
            );
            // Generation 2's escapee is torn down by the harness shutdown below, but
            // record it for best-effort cleanup should that regress.
            let second = wait_for_escapee(&fixture_dir).await.ok();
            Ok((first, second))
        }
        .await;

        harness.shutdown.cancel();
        let scheduler_result = harness.handle.await;
        let _ = fs::remove_dir_all(&fixture_dir);
        let (first, second) = outcome?;
        kill_best_effort(first);
        if let Some(second) = second {
            kill_best_effort(second);
        }
        scheduler_result??;
        Ok(())
    }

    /// A worker forked by the escapee *after* the leader died is invisible to every
    /// walk rooted at the leader and to the retained stamps. The pre-`Exited`
    /// expansion must recover it — through the still-live escapee and its recorded
    /// group — so shutdown reaps it along with the escapee.
    #[tokio::test]
    async fn shutdown_reaps_workers_forked_after_the_leader_died() -> eyre::Result<()> {
        let fixture_dir = unique_tmp_dir("escaped-descendant-late-fork");
        fs::create_dir_all(&fixture_dir)?;
        let mut services = ServiceMap::new();
        // A wider grace than the sibling tests: the worker must be forked (leader
        // death observed at a 50ms poll) before the deadline's expansion scan runs.
        services.insert(
            "svc".to_string(),
            escapee_service_with(&fixture_dir, FORKING_LEADER_SCRIPT, Duration::from_secs(1))?,
        );
        let harness = spawn_harness(services, None);

        let started: eyre::Result<i32> = async {
            wait_until(&harness.reader, "svc", |snapshot| {
                snapshot.run_generation == 1 && snapshot.execution == Execution::Running
            })
            .await?;
            wait_for_escapee(&fixture_dir).await
        }
        .await;

        harness.shutdown.cancel();
        let scheduler_result = harness.handle.await;
        let escapee = started?;
        // The worker's pid was recorded during the stop, after the leader died; by the
        // time shutdown returns it is either on disk or was never forked at all.
        let worker: Option<i32> = fs::read_to_string(fixture_dir.join("worker"))
            .ok()
            .and_then(|contents| contents.trim().parse().ok());
        let escapee_gone = wait_until_gone(escapee).await;
        kill_best_effort(escapee);
        let worker_gone = match worker {
            Some(worker) => {
                let gone = wait_until_gone(worker).await;
                kill_best_effort(worker);
                gone
            }
            None => false,
        };
        let _ = fs::remove_dir_all(&fixture_dir);
        scheduler_result??;
        eyre::ensure!(escapee_gone, "escapee {escapee} survived session shutdown");
        eyre::ensure!(
            worker.is_some(),
            "the escapee never recorded a late-forked worker; the fixture did not \
             exercise the expansion"
        );
        eyre::ensure!(
            worker_gone,
            "late-forked worker {worker:?} survived session shutdown"
        );
        Ok(())
    }

    /// The deadline escalation must run the same expansion as the wait-arm reap: the
    /// leader survives the whole grace window ignoring TERM, the escapee forks a
    /// worker and dies on the graceful pass, and by the deadline only the escapee's
    /// recorded group still names the reparented worker.
    #[tokio::test]
    async fn escalation_reaps_workers_of_escapees_that_died_during_grace() -> eyre::Result<()> {
        let fixture_dir = unique_tmp_dir("escaped-descendant-escalation");
        fs::create_dir_all(&fixture_dir)?;
        let mut services = ServiceMap::new();
        // A wider grace than the sibling tests: the escapee must observe TERM (a 50ms
        // poll granularity), fork the worker, and exit before the deadline fires.
        services.insert(
            "svc".to_string(),
            escapee_service_with(
                &fixture_dir,
                ESCALATING_LEADER_SCRIPT,
                Duration::from_secs(1),
            )?,
        );
        let harness = spawn_harness(services, None);

        let started: eyre::Result<i32> = async {
            wait_until(&harness.reader, "svc", |snapshot| {
                snapshot.run_generation == 1 && snapshot.execution == Execution::Running
            })
            .await?;
            wait_for_escapee(&fixture_dir).await
        }
        .await;

        harness.shutdown.cancel();
        let scheduler_result = harness.handle.await;
        let escapee = started?;
        let worker: Option<i32> = fs::read_to_string(fixture_dir.join("worker"))
            .ok()
            .and_then(|contents| contents.trim().parse().ok());
        let escapee_gone = wait_until_gone(escapee).await;
        kill_best_effort(escapee);
        let worker_gone = match worker {
            Some(worker) => {
                let gone = wait_until_gone(worker).await;
                kill_best_effort(worker);
                gone
            }
            None => false,
        };
        let _ = fs::remove_dir_all(&fixture_dir);
        scheduler_result??;
        eyre::ensure!(escapee_gone, "escapee {escapee} survived session shutdown");
        eyre::ensure!(
            worker.is_some(),
            "the escapee never recorded a worker; the fixture did not exercise the \
             escalation expansion"
        );
        eyre::ensure!(
            worker_gone,
            "worker {worker:?} of the grace-dead escapee survived the escalation"
        );
        Ok(())
    }

    /// A single-process leader whose TERM handler forks an in-group helper and exits
    /// leaves an empty retained snapshot: the reap must still recover the helper
    /// through the leader's own process group before `Exited` lets the drain finish.
    #[tokio::test]
    async fn shutdown_reaps_helpers_forked_by_a_childless_leader() -> eyre::Result<()> {
        let fixture_dir = unique_tmp_dir("leader-helper-fork");
        fs::create_dir_all(&fixture_dir)?;
        let mut services = ServiceMap::new();
        services.insert(
            "svc".to_string(),
            escapee_service_with(
                &fixture_dir,
                HELPER_FORKING_LEADER_SCRIPT,
                Duration::from_millis(300),
            )?,
        );
        let harness = spawn_harness(services, None);

        let started: eyre::Result<i32> = async {
            wait_until(&harness.reader, "svc", |snapshot| {
                snapshot.run_generation == 1 && snapshot.execution == Execution::Running
            })
            .await?;
            wait_for_escapee(&fixture_dir).await
        }
        .await;

        harness.shutdown.cancel();
        let scheduler_result = harness.handle.await;
        let leader = started?;
        let worker: Option<i32> = fs::read_to_string(fixture_dir.join("worker"))
            .ok()
            .and_then(|contents| contents.trim().parse().ok());
        let worker_gone = match worker {
            Some(worker) => {
                let gone = wait_until_gone(worker).await;
                kill_best_effort(worker);
                gone
            }
            None => false,
        };
        let _ = fs::remove_dir_all(&fixture_dir);
        scheduler_result??;
        eyre::ensure!(
            worker.is_some(),
            "the leader {leader} never recorded its TERM-handler helper; the fixture \
             did not exercise the leader-group recovery"
        );
        eyre::ensure!(
            worker_gone,
            "helper {worker:?} forked by the terminating leader survived session shutdown"
        );
        Ok(())
    }

    /// A helper performing the leader's graceful cleanup must be granted the
    /// remaining grace window: discovery through the leader's group must not
    /// translate into an immediate SIGKILL while the deadline is still ahead.
    #[tokio::test]
    async fn shutdown_grants_discovered_helpers_the_remaining_grace() -> eyre::Result<()> {
        let fixture_dir = unique_tmp_dir("leader-helper-grace");
        fs::create_dir_all(&fixture_dir)?;
        let mut services = ServiceMap::new();
        // The grace comfortably covers the helper's 300ms of cleanup work; a reap
        // that kills discoveries on sight fails this regardless of the window.
        services.insert(
            "svc".to_string(),
            escapee_service_with(
                &fixture_dir,
                CLEANUP_HELPER_LEADER_SCRIPT,
                Duration::from_secs(2),
            )?,
        );
        let harness = spawn_harness(services, None);

        let started: eyre::Result<i32> = async {
            wait_until(&harness.reader, "svc", |snapshot| {
                snapshot.run_generation == 1 && snapshot.execution == Execution::Running
            })
            .await?;
            wait_for_escapee(&fixture_dir).await
        }
        .await;

        harness.shutdown.cancel();
        let scheduler_result = harness.handle.await;
        let leader = started?;
        // The reap waits for the helper before `Exited`, so by the time shutdown
        // returns the marker is either on disk or the helper was killed mid-grace.
        let done = fixture_dir.join("done").exists();
        let _ = fs::remove_dir_all(&fixture_dir);
        scheduler_result??;
        eyre::ensure!(
            done,
            "helper of leader {leader} was killed mid-grace; its cleanup marker never \
             appeared"
        );
        Ok(())
    }
}

#[tokio::test]
async fn restart_timeline_orders_request_spawn_and_exit() -> eyre::Result<()> {
    let mut services = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new("svc", Path::new("."), service_config("svc", ("true", &[])))?,
    );
    let harness = spawn_harness(services, None);
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Exited
    })
    .await?;
    accepted(harness.control.restart(Caller::Local, &"svc".into()).await)?;
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.run_generation >= 2 && snapshot.execution == Execution::Exited
    })
    .await?;

    let kinds = harness
        .reader
        .events("svc", None, None)
        .0
        .into_iter()
        .map(|event| event.kind)
        .collect::<Vec<_>>();
    let request = kinds
        .iter()
        .rposition(|kind| *kind == ServiceEventKind::RestartRequested)
        .ok_or_else(|| eyre::eyre!("restart-requested event missing"))?;
    assert_eq!(
        kinds.get(request..request + 3),
        Some(
            [
                ServiceEventKind::RestartRequested,
                ServiceEventKind::Spawned,
                ServiceEventKind::Exited,
            ]
            .as_slice()
        )
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn crash_timeline_records_backoff_delay() -> eyre::Result<()> {
    let mut cfg = service_config("svc", ("sh", &["-c", "exit 1"]));
    cfg.restart_policy = crate::service::RestartPolicy::Always;
    let mut services = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", Path::new("."), cfg)?);
    let harness = spawn_harness(services, None);
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.run_generation >= 2
    })
    .await?;

    assert!(
        harness
            .reader
            .events("svc", None, None)
            .0
            .iter()
            .any(|event| {
                event.kind == ServiceEventKind::BackoffScheduled
                    && event.delay_ms.is_some_and(|delay| delay > 0)
            })
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn auto_restarts_failing_service_without_manual_command() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut cfg = service_config("svc", ("sh", &["-c", "exit 1"]));
    cfg.restart_policy = crate::service::RestartPolicy::Always;

    let mut services: ServiceMap = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", config_dir, cfg)?);

    let shutdown = CancellationToken::new();
    let (test_events_tx, test_events_rx) = mpsc::channel(256);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (_commands_tx, commands_rx) = mpsc::channel(256);

    let handle = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            run_test_scheduler(
                &services,
                commands_rx,
                events_rx,
                events_tx,
                test_events_tx,
                shutdown,
            )
            .await
        }
    });

    // The service exits non-zero immediately and has no healthcheck or chatty neighbors,
    // so only the backoff timer can wake the scheduler to restart it. Seeing a second
    // Started with no manual Restart command proves the timer fires.
    let mut starts = 0;
    let mut test_events_rx = test_events_rx;
    for _ in 0..100 {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        if matches!(event, Event::Started { .. }) {
            starts += 1;
            if starts >= 2 {
                break;
            }
        }
    }

    assert!(starts >= 2, "expected an automatic restart after a crash");
    shutdown.cancel();
    handle.await??;
    Ok(())
}

#[tokio::test]
async fn stale_log_from_previous_run_is_ignored() -> eyre::Result<()> {
    let dir = unique_tmp_dir("stale-run-log");
    fs::create_dir_all(&dir)?;
    let marker = dir.join("run-count");
    let script = format!(
        "n=$(cat {marker} 2>/dev/null || echo 0); \
             n=$((n + 1)); \
             echo \"$$n\" > {marker}; \
             if [ \"$$n\" = 1 ]; then \
               (trap '' HUP TERM; sleep 0.7; echo stale-from-first-run) & \
               exit 1; \
             else \
               echo second-run; \
               sleep 60; \
             fi",
        marker = marker.to_string_lossy()
    );

    let mut cfg = service_config("svc", ("sh", &["-c", "true"]));
    cfg.command = (
        spanned_string("sh"),
        vec![spanned_string("-c"), spanned_string(&script)],
    );
    cfg.restart_policy = crate::service::RestartPolicy::Always;

    let mut services: ServiceMap = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", &dir, cfg)?);
    let harness = spawn_harness(services, None);

    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.run_generation >= 2 && snapshot.execution == Execution::Running
    })
    .await?;
    wait_for_log(&harness.reader, "svc", "second-run").await?;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(
        !harness
            .reader
            .logs("svc", None)
            .iter()
            .any(|line| { line.line.contains("stale-from-first-run") })
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn pty_append_records_are_lossless_under_load() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut cfg = service_config("svc", ("sh", &["-c", "seq 1 5000"]));
    cfg.log_retention = crate::LogRetention {
        memory: crate::MemoryLogRetention {
            max_lines: crate::LogLimit::Unbounded,
            max_bytes: crate::LogLimit::Unbounded,
        },
        disk: crate::DiskLogRetention::default(),
    };
    let mut services: ServiceMap = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", config_dir, cfg)?);
    let harness = spawn_harness(services, None);

    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Exited
    })
    .await?;

    // Wait for at least the expected count rather than exactly it: stopping at `>=` lets the
    // assertions below describe a surplus record instead of timing out with only a bare count.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let logs = loop {
        let logs = harness.reader.logs("svc", None);
        if logs.len() >= 5000 {
            break logs;
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!("expected 5000 log lines, got {}", logs.len());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    // Losslessness is a property of the record *contents*, so report the first divergence with its
    // neighbours: that distinguishes a split record (a real PTY framing bug) from a spurious blank
    // one, which a bare length mismatch cannot.
    let divergence = logs
        .iter()
        .map(|line| line.line.as_str())
        .zip(1..=5000)
        .enumerate()
        .find(|(_, (actual, expected))| *actual != expected.to_string());
    if let Some((idx, (actual, expected))) = divergence {
        let start = idx.saturating_sub(2);
        let context = logs
            .get(start..(idx + 3).min(logs.len()))
            .unwrap_or_default()
            .iter()
            .map(|line| line.line.as_str())
            .collect::<Vec<_>>();
        eyre::bail!(
            "record {idx} is {actual:?}, expected {expected:?}; records {start}.. are {context:?} \
             ({} records total)",
            logs.len(),
        );
    }
    assert_eq!(
        logs.len(),
        5000,
        "trailing records past the expected 5000: {:?}",
        logs.get(5000..)
            .unwrap_or_default()
            .iter()
            .map(|line| line.line.as_str())
            .collect::<Vec<_>>()
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn repeated_carriage_returns_do_not_emit_blank_records() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    // `a\r\r\n` carries a redundant carriage return: the cursor is already at column 0, so it must
    // not open a second record. macos ptys emit exactly this, duplicating the CR of a CRLF pair
    // when output-queue backpressure splits the write. `b\n\n` must still keep its blank line.
    let cfg = service_config("svc", ("sh", &["-c", "printf 'a\\r\\r\\nb\\n\\nc\\n'"]));
    let mut services: ServiceMap = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", config_dir, cfg)?);
    let harness = spawn_harness(services, None);

    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Exited
    })
    .await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let logs = loop {
        let logs = harness.reader.logs("svc", None);
        if logs.len() >= 4 {
            break logs;
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!(
                "expected 4 records, got {:?}",
                logs.iter()
                    .map(|line| line.line.as_str())
                    .collect::<Vec<_>>()
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };

    assert_eq!(
        logs.iter()
            .map(|line| line.line.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b", "", "c"]
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// Records must match what a terminal would display for every CR/LF permutation. A carriage
/// return at column 0 is a cursor no-op unless a line feed completes it into a blank line — this
/// is what makes the reader robust against BSD/macOS tty drivers re-emitting a CR around an
/// ONLCR-expanded `\r\n` pair, on whichever side of the pair the duplicate lands.
///
/// The scripts run through a real pty, so the line discipline expands each `\n` the child writes
/// into `\r\n` on the wire (ONLCR); the raw `\r`s pass through untouched.
#[tokio::test]
async fn carriage_return_records_match_terminal_semantics() -> eyre::Result<()> {
    let cases: &[(&str, &[&str])] = &[
        // A CR re-emitted after a completed `\r\n` pair must not open a blank record.
        ("printf '559\\n\\r560\\n'", &["559", "560"]),
        // A leading CR at column 0 is a cursor no-op, not a blank line.
        ("printf '\\rfoo\\n'", &["foo"]),
        // Any run of CRs collapses into one record boundary.
        ("printf 'a\\r\\r\\r\\nb\\n'", &["a", "b"]),
        // Progress-bar rewrites stay separate records (lossless capture, not screen-final state).
        ("printf 'x\\ry\\rz\\n'", &["x", "y", "z"]),
        // Genuine blank lines (LF-completed) survive, including consecutive ones.
        ("printf 'a\\n\\n\\nb\\n'", &["a", "", "", "b"]),
        // A blank line written explicitly as CRLF pairs survives too.
        ("printf 'a\\r\\n\\r\\nb\\r\\n'", &["a", "", "b"]),
    ];

    let config_dir = Path::new(".");
    for (script, expected) in cases {
        let cfg = service_config("svc", ("sh", &["-c", script]));
        let mut services: ServiceMap = ServiceMap::new();
        services.insert("svc".to_string(), Service::new("svc", config_dir, cfg)?);
        let harness = spawn_harness(services, None);

        wait_until(&harness.reader, "svc", |snapshot| {
            snapshot.execution == Execution::Exited
        })
        .await?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let logs = harness.reader.logs("svc", None);
            let lines = logs
                .iter()
                .map(|line| line.line.as_str())
                .collect::<Vec<_>>();
            if lines == *expected {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                eyre::bail!("{script}: expected {expected:?}, got {lines:?}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        harness.shutdown.cancel();
        harness.handle.await??;
    }
    Ok(())
}

#[tokio::test]
async fn pty_reader_exits_after_child_exit_when_grandchild_holds_slave() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let service_id = "leaky-pty-reader".to_string();
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        service_id.clone(),
        Service::new(
            &service_id,
            config_dir,
            service_config(
                &service_id,
                (
                    "sh",
                    &["-c", "(trap '' HUP TERM; sleep 2) & sleep 0.1; exit 0"],
                ),
            ),
        )?,
    );

    let shutdown = CancellationToken::new();
    let (test_events_tx, test_events_rx) = mpsc::channel(128);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (_commands_tx, commands_rx) = mpsc::channel(128);

    let handle = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            run_test_scheduler(
                &services,
                commands_rx,
                events_rx,
                events_tx,
                test_events_tx,
                shutdown,
            )
            .await
        }
    });

    let run_id = RunId::new(1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < deadline && !pty::log_reader_active(&service_id, run_id) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(pty::log_reader_active(&service_id, run_id));

    let mut test_events_rx = test_events_rx;
    let mut saw_exit = false;
    for _ in 0..20 {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        if matches!(event, Event::Exited(id, 0) if id == service_id) {
            saw_exit = true;
            break;
        }
    }
    assert!(saw_exit);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && pty::log_reader_active(&service_id, run_id) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !pty::log_reader_active(&service_id, run_id),
        "pty reader stayed alive after the PTY slave closed"
    );

    shutdown.cancel();
    handle.await??;
    Ok(())
}

#[tokio::test]
async fn enable_after_disable_starts_service_again() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            config_dir,
            service_config("svc", ("sh", &["-c", "sleep 60"])),
        )?,
    );

    let shutdown = CancellationToken::new();
    let (test_events_tx, test_events_rx) = mpsc::channel(128);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (commands_tx, commands_rx) = mpsc::channel(128);

    let handle = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            run_test_scheduler(
                &services,
                commands_rx,
                events_rx,
                events_tx,
                test_events_tx,
                shutdown,
            )
            .await
        }
    });

    let (event, mut test_events_rx) = recv_event(test_events_rx).await?;
    assert!(matches!(event, Event::Started { .. }));

    commands_tx
        .send(Command::disable("svc".to_string()))
        .await?;

    loop {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        if matches!(event, Event::Exited(_, _)) {
            break;
        }
    }

    commands_tx.send(Command::enable("svc".to_string())).await?;

    let mut restarted = false;
    for _ in 0..20 {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        if matches!(event, Event::Started { .. }) {
            restarted = true;
            break;
        }
    }

    assert!(restarted);
    shutdown.cancel();
    handle.await??;
    Ok(())
}

#[tokio::test]
async fn enable_after_disable_does_not_clear_logs() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            config_dir,
            service_config("svc", ("sh", &["-c", "echo first-run; sleep 60"])),
        )?,
    );
    let harness = spawn_harness(services, None);

    wait_for_log(&harness.reader, "svc", "first-run").await?;
    accepted(harness.control.disable(Caller::Local, &"svc".into()).await)?;
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.desired == Desired::Disabled && snapshot.execution == Execution::Exited
    })
    .await?;

    accepted(harness.control.enable(Caller::Local, &"svc".into()).await)?;
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.run_generation == 2 && snapshot.execution == Execution::Running
    })
    .await?;
    assert!(
        harness
            .reader
            .logs("svc", None)
            .iter()
            .any(|line| { line.line.contains("first-run") })
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn restart_disabled_service_does_not_reenable_or_clear_logs() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            config_dir,
            service_config("svc", ("sh", &["-c", "sleep 60"])),
        )?,
    );

    let shutdown = CancellationToken::new();
    let (test_events_tx, test_events_rx) = mpsc::channel(128);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (commands_tx, commands_rx) = mpsc::channel(128);

    let handle = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            run_test_scheduler(
                &services,
                commands_rx,
                events_rx,
                events_tx,
                test_events_tx,
                shutdown,
            )
            .await
        }
    });

    let mut test_events_rx = test_events_rx;
    loop {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        if matches!(event, Event::Started { .. }) {
            break;
        }
    }

    commands_tx
        .send(Command::disable("svc".to_string()))
        .await?;
    loop {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        if matches!(event, Event::Exited(_, _)) {
            break;
        }
    }

    commands_tx
        .send(Command::restart("svc".to_string()))
        .await?;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(50), test_events_rx.recv()).await {
            Ok(Some(Event::Started { .. })) => {
                eyre::bail!("restart re-enabled a disabled service");
            }
            Ok(Some(Event::ClearLogs(_))) => {
                eyre::bail!("restart on disabled unexpectedly cleared logs");
            }
            Ok(Some(_)) | Err(_) => {}
            Ok(None) => break,
        }
    }

    shutdown.cancel();
    handle.await??;
    Ok(())
}

#[tokio::test]
async fn restart_all_skips_disabled_services() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "enabled".to_string(),
        Service::new(
            "enabled",
            config_dir,
            service_config("enabled", ("sh", &["-c", "sleep 60"])),
        )?,
    );
    services.insert(
        "disabled".to_string(),
        Service::new(
            "disabled",
            config_dir,
            service_config("disabled", ("sh", &["-c", "sleep 60"])),
        )?,
    );

    let shutdown = CancellationToken::new();
    let (test_events_tx, test_events_rx) = mpsc::channel(256);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (commands_tx, commands_rx) = mpsc::channel(256);

    let handle = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            run_test_scheduler(
                &services,
                commands_rx,
                events_rx,
                events_tx,
                test_events_tx,
                shutdown,
            )
            .await
        }
    });

    let mut test_events_rx = test_events_rx;
    let mut started = std::collections::HashSet::new();
    while started.len() < 2 {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        if let Event::Started { service_id } = event {
            started.insert(service_id);
        }
    }

    commands_tx
        .send(Command::disable("disabled".to_string()))
        .await?;
    loop {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        if matches!(event, Event::Exited(service_id, _) if service_id == "disabled") {
            break;
        }
    }

    commands_tx.send(Command::restart_all()).await?;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
    let mut saw_enabled_restart = false;
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(100), test_events_rx.recv()).await {
            Ok(Some(Event::Started { service_id })) if service_id == "disabled" => {
                eyre::bail!("RestartAll restarted a disabled service");
            }
            Ok(Some(Event::Started { service_id })) if service_id == "enabled" => {
                saw_enabled_restart = true;
            }
            Ok(Some(_)) | Err(_) => {}
            Ok(None) => break,
        }
    }

    assert!(saw_enabled_restart);
    shutdown.cancel();
    handle.await??;
    Ok(())
}

#[tokio::test]
async fn disabling_dependency_blocks_pending_dependents_immediately() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();

    services.insert(
        "dep".to_string(),
        Service::new(
            "dep",
            config_dir,
            service_config("dep", ("sh", &["-c", "trap '' TERM; sleep 5"])),
        )?,
    );

    services.insert(
        "gate".to_string(),
        Service::new(
            "gate",
            config_dir,
            service_config("gate", ("sh", &["-c", "sleep 0.4; exit 0"])),
        )?,
    );

    let mut app_cfg = service_config("app", ("sh", &["-c", "echo app-started; sleep 60"]));
    app_cfg.depends_on = vec![
        config::Dependency {
            name: spanned_string("dep"),
            condition: Some(Spanned {
                span: yaml_spanned::spanned::Span::default(),
                inner: config::DependencyCondition::Started,
            }),
        },
        config::Dependency {
            name: spanned_string("gate"),
            condition: Some(Spanned {
                span: yaml_spanned::spanned::Span::default(),
                inner: config::DependencyCondition::CompletedSuccessfully,
            }),
        },
    ];
    services.insert("app".to_string(), Service::new("app", config_dir, app_cfg)?);

    let shutdown = CancellationToken::new();
    let (test_events_tx, test_events_rx) = mpsc::channel(256);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (commands_tx, commands_rx) = mpsc::channel(256);

    let handle = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            run_test_scheduler(
                &services,
                commands_rx,
                events_rx,
                events_tx,
                test_events_tx,
                shutdown,
            )
            .await
        }
    });

    // `dep` and `gate` launch side by side, so either may start first.
    let mut test_events_rx = test_events_rx;
    loop {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        if matches!(event, Event::Started { service_id } if service_id == "dep") {
            break;
        }
    }

    commands_tx
        .send(Command::disable("dep".to_string()))
        .await?;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(700);
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(100), test_events_rx.recv()).await {
            Ok(Some(Event::Started { service_id })) if service_id == "app" => {
                eyre::bail!("dependent app started after its dependency was disabled");
            }
            Ok(Some(_)) | Err(_) => {}
            Ok(None) => break,
        }
    }

    shutdown.cancel();
    handle.await??;
    Ok(())
}

#[tokio::test]
async fn started_dependencies_schedule_independently_of_declaration_order() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services = ServiceMap::new();
    let mut app_cfg = service_config("app", ("sh", &["-c", "sleep 60"]));
    app_cfg.depends_on = vec![config::Dependency {
        name: spanned_string("dep"),
        condition: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: config::DependencyCondition::Started,
        }),
    }];
    services.insert("app".to_string(), Service::new("app", config_dir, app_cfg)?);
    services.insert(
        "dep".to_string(),
        Service::new(
            "dep",
            config_dir,
            service_config("dep", ("sh", &["-c", "sleep 60"])),
        )?,
    );
    let harness = spawn_harness(services, None);

    wait_until(&harness.reader, "app", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    assert_eq!(
        harness
            .reader
            .service("dep")
            .map(|snapshot| snapshot.execution),
        Some(Execution::Running)
    );
    assert!(
        !harness
            .reader
            .events("app", None, None)
            .0
            .iter()
            .any(|event| event.kind == ServiceEventKind::DependencyBlocked),
        "declaration order surfaced as a transient dependency block"
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A dependent held back by `restart_all` is the case that reads as a bug without either half of
/// this: the sidebar would report the state it happens to be idling in (`Exited`), and its log would
/// simply stop mid-run with nothing to say why.
#[tokio::test]
async fn restart_all_leaves_a_gated_dependent_blocked_with_an_explained_log() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "gate".to_string(),
        Service::new(
            "gate",
            config_dir,
            service_config("gate", ("sh", &["-c", "sleep 60"])),
        )?,
    );
    let mut app_cfg = service_config("app", ("sh", &["-c", "echo app-started; sleep 60"]));
    app_cfg.depends_on = vec![config::Dependency {
        name: spanned_string("gate"),
        condition: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: config::DependencyCondition::Started,
        }),
    }];
    services.insert("app".to_string(), Service::new("app", config_dir, app_cfg)?);
    let harness = spawn_harness(services, None);

    wait_until(&harness.reader, "app", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    wait_for_log(&harness.reader, "app", "app-started").await?;

    // Disabling the gate first makes the block permanent, so the assertions below describe the
    // stalled state itself rather than a race against a dependency that is about to come back.
    accepted(harness.control.disable(Caller::Local, &"gate".into()).await)?;
    accepted(harness.control.restart_all(Caller::Local).await)?;

    let blocked = wait_until(&harness.reader, "app", |snapshot| {
        snapshot.execution == Execution::Blocked
    })
    .await?;
    assert_eq!(blocked.desired, Desired::Enabled);
    assert_eq!(blocked.run_generation, 1);

    let logs = harness
        .reader
        .logs("app", None)
        .into_iter()
        .map(|line| line.line)
        .collect::<Vec<_>>();
    // The pre-restart output is still there — the log is frozen on purpose — but it now ends with
    // the two transitions that explain why nothing further will arrive.
    assert!(logs.iter().any(|line| line.contains("app-started")));
    assert!(logs.iter().any(
        |line| line.contains("service restart requested by restart_all") && line.contains("===")
    ));
    assert!(
        logs.iter()
            .any(|line| line.contains("waiting for gate to start") && line.contains("==="))
    );

    let blocked_on = harness
        .reader
        .events("app", None, None)
        .0
        .into_iter()
        .filter(|event| event.kind == ServiceEventKind::DependencyBlocked)
        .filter_map(|event| event.blocked_on)
        .next_back();
    assert_eq!(blocked_on, Some(vec!["gate".to_string()]));

    // Reviving the gate releases the dependent, and only then does its log turn over to the new run.
    accepted(harness.control.enable(Caller::Local, &"gate".into()).await)?;
    wait_until(&harness.reader, "app", |snapshot| {
        snapshot.execution == Execution::Running && snapshot.run_generation == 2
    })
    .await?;
    wait_for_log(&harness.reader, "app", "app-started").await?;
    assert!(
        !harness
            .reader
            .logs("app", None)
            .iter()
            .any(|line| line.line.contains("waiting for gate to start"))
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn emits_log_lines() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            config_dir,
            service_config("svc", ("sh", &["-c", "echo hello && echo err >&2"])),
        )?,
    );
    let harness = spawn_harness(services, None);

    wait_for_log(&harness.reader, "svc", "hello").await?;
    wait_for_log(&harness.reader, "svc", "err").await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn non_alt_screen_control_sequences_keep_raw_log_records() -> eyre::Result<()> {
    let json = r#"{"timestamp":"2026-07-01T22:22:21.512105Z","level":"INFO","fields":{"message":"connecting to qdrant","connection_uri":"http://localhost:6334"},"target":"demo_api_service::setup","filename":"services/demo-api-service/src/setup.rs","line_number":234}"#;
    let command = format!("printf '\\033[2Kbuilding\\r'; printf '%s\\n' '{json}'");
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            config_dir,
            service_config("svc", ("sh", &["-c", &command])),
        )?,
    );
    let harness = spawn_harness(services, None);

    wait_for_log(&harness.reader, "svc", "connecting to qdrant").await?;
    let line = harness
        .reader
        .logs("svc", None)
        .into_iter()
        .find(|line| line.line.contains("connecting to qdrant"))
        .ok_or_else(|| eyre::eyre!("missing structured log record"))?;
    assert_eq!(line.line, json);
    assert_eq!(line.line.find('\n'), None);

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn alt_screen_transitions_classify_bytes_at_the_transition_point() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            config_dir,
            service_config(
                "svc",
                (
                    "sh",
                    &[
                        "-c",
                        "printf 'before\\n\\033[?1049hinside\\033[?1049lafter\\n'",
                    ],
                ),
            ),
        )?,
    );
    let harness = spawn_harness(services, None);

    wait_for_log(&harness.reader, "svc", "after").await?;
    let logs = harness.reader.logs("svc", None);
    assert!(logs.iter().any(|line| line.line == "before"));
    assert!(logs.iter().any(|line| line.line == "after"));
    assert!(!logs.iter().any(|line| line.line.contains("inside")));
    assert!(!logs.iter().any(|line| line.line.is_empty()));

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn unterminated_ansi_strings_recover_across_line_breaks() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services = ServiceMap::new();
    let line_breaks = pty::ANSI_SEQUENCE_PAYLOAD_MAX_BYTES + 1;
    // Disable newline translation so each emitted byte advances the filter's recovery bound once.
    let script = format!(
        "stty -onlcr; printf '\\033]'; i=0; while [ \"$$i\" -lt {line_breaks} ]; do printf '\\n'; i=$((i + 1)); done; printf 'visible\\n'"
    );
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            config_dir,
            service_config("svc", ("sh", &["-c", script.as_str()])),
        )?,
    );
    let harness = spawn_harness(services, None);

    wait_for_log(&harness.reader, "svc", "visible").await?;
    let logs = harness.reader.logs("svc", None);
    assert!(logs.iter().any(|line| line.line == "visible"));
    assert!(
        !logs.iter().any(|line| line.line.is_empty()),
        "control-sequence line breaks escaped as blank log records"
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn child_sees_tty() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            config_dir,
            service_config(
                "svc",
                (
                    "sh",
                    &["-c", "if tty -s; then echo tty; else echo notty; fi"],
                ),
            ),
        )?,
    );
    let harness = spawn_harness(services, None);

    wait_for_log(&harness.reader, "svc", "tty").await?;
    assert!(
        harness
            .reader
            .logs("svc", None)
            .iter()
            .any(|line| { line.line == "tty" })
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn send_input_reaches_process() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            config_dir,
            service_config("svc", ("sh", &["-c", "read line; echo got:$$line"])),
        )?,
    );
    let harness = spawn_harness(services, None);

    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    let input = harness
        .terminal
        .prepare_input("svc".to_string(), b"hello\r".to_vec())?;
    harness.terminal.try_send(input)?;
    wait_for_log(&harness.reader, "svc", "got:hello").await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// Input bound to a run never reaches the run that replaced it; it is dropped with an event.
#[tokio::test]
async fn input_for_a_replaced_run_is_discarded() -> eyre::Result<()> {
    let mut services: ServiceMap = ServiceMap::new();
    services.insert(
        "svc".to_string(),
        Service::new(
            "svc",
            Path::new("."),
            service_config("svc", ("sh", &["-c", "read line; echo got:$$line"])),
        )?,
    );
    let harness = spawn_harness(services, None);
    let first = wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    accepted(harness.control.restart(Caller::Local, &"svc".into()).await)?;
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Running && snapshot.run_generation > first.run_generation
    })
    .await?;

    let stale = harness
        .terminal
        .prepare_input("svc".to_string(), b"stale\r".to_vec())?
        .for_run(first.run_generation);
    harness.terminal.try_send(stale)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !harness
            .reader
            .events("svc", None, None)
            .0
            .iter()
            .any(|event| event.kind == ServiceEventKind::InputDropped)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let fresh = harness
        .terminal
        .prepare_input("svc".to_string(), b"fresh\r".to_vec())?;
    harness.terminal.try_send(fresh)?;
    wait_for_log(&harness.reader, "svc", "got:fresh").await?;
    assert!(
        !harness
            .reader
            .logs("svc", None)
            .iter()
            .any(|line| line.line.contains("got:stale"))
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn dropped_paste_emits_an_operator_visible_event() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services = ServiceMap::new();
    let mut config = service_config("svc", ("sh", &["-c", "sleep 60"]));
    config.startup_mode = StartupMode::Disabled;
    services.insert("svc".to_string(), Service::new("svc", config_dir, config)?);
    let harness = spawn_harness(services, None);

    let paste = harness
        .terminal
        .prepare_paste("svc".to_string(), vec![b'x'])?;
    harness.terminal.try_send(paste)?;

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if harness
                .reader
                .events("svc", None, Some(1))
                .0
                .last()
                .is_some_and(|event| event.kind == ServiceEventKind::InputDropped)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(
        harness
            .reader
            .logs("svc", None)
            .iter()
            .any(|line| line.line.contains("terminal paste discarded"))
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn depends_on_service_healthy_delays_start() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();

    let mut dep_cfg = service_config("dep", ("sh", &["-c", "sleep 60"]));
    dep_cfg.healthcheck = Some(healthcheck_always_ok());
    services.insert("dep".to_string(), Service::new("dep", config_dir, dep_cfg)?);

    let mut app_cfg = service_config("app", ("sh", &["-c", "sleep 60"]));
    app_cfg.depends_on = vec![config::Dependency {
        name: spanned_string("dep"),
        condition: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: config::DependencyCondition::Healthy,
        }),
    }];
    services.insert("app".to_string(), Service::new("app", config_dir, app_cfg)?);

    let shutdown = CancellationToken::new();
    let (test_events_tx, test_events_rx) = mpsc::channel(256);
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let (_commands_tx, commands_rx) = mpsc::channel(256);

    let handle = tokio::spawn({
        let shutdown = shutdown.clone();
        async move {
            run_test_scheduler(
                &services,
                commands_rx,
                events_rx,
                events_tx,
                test_events_tx,
                shutdown,
            )
            .await
        }
    });

    let (event, mut test_events_rx) = recv_event(test_events_rx).await?;
    assert!(matches!(event, Event::Started { service_id } if service_id == "dep"));

    let mut saw_app_started = false;
    let mut saw_dep_healthy = false;
    for _ in 0..40 {
        let (event, next_rx) = recv_event(test_events_rx).await?;
        test_events_rx = next_rx;
        match event {
            Event::Healthy(service_id) if service_id == "dep" => {
                saw_dep_healthy = true;
            }
            Event::Started { service_id } if service_id == "app" => {
                saw_app_started = true;
                break;
            }
            _ => {}
        }
    }

    assert!(saw_dep_healthy);
    assert!(saw_app_started);

    shutdown.cancel();
    handle.await??;
    Ok(())
}

#[tokio::test]
async fn resize_all_changes_stty_size_for_new_service() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services: ServiceMap = ServiceMap::new();

    services.insert(
        "dep".to_string(),
        Service::new(
            "dep",
            config_dir,
            service_config("dep", ("sh", &["-c", "exit 0"])),
        )?,
    );

    let mut app_cfg = service_config("app", ("sh", &["-c", "stty size; read line; stty size"]));
    app_cfg.depends_on = vec![config::Dependency {
        name: spanned_string("dep"),
        condition: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: config::DependencyCondition::CompletedSuccessfully,
        }),
    }];
    services.insert("app".to_string(), Service::new("app", config_dir, app_cfg)?);
    let harness = spawn_harness(services, None);

    harness
        .commands
        .send(Command::ResizeAll {
            cols: 100,
            rows: 40,
        })
        .await?;
    wait_for_log(&harness.reader, "app", "40 100").await?;
    let input = harness
        .terminal
        .prepare_input("app".to_string(), b"go\r".to_vec())?;
    harness.terminal.try_send(input)?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let count = harness
            .reader
            .logs("app", None)
            .iter()
            .filter(|line| line.line.trim() == "40 100")
            .count();
        if count >= 2 {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!("app did not report the resized PTY twice");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A service and its healthcheck without their own `working_dir` run in the config directory.
#[tokio::test]
async fn services_without_working_dir_run_in_the_config_directory() -> eyre::Result<()> {
    let config_dir = unique_tmp_dir("default-working-dir");
    fs::create_dir_all(&config_dir)?;
    fs::write(config_dir.join("marker.txt"), "ok")?;

    let mut cfg = service_config("svc", ("sh", &["-c", "pwd; sleep 60"]));
    cfg.healthcheck = Some(config::HealthCheck {
        test: (
            spanned_string("sh"),
            vec![spanned_string("-c"), spanned_string("test -f marker.txt")],
        ),
        ..healthcheck_always_ok()
    });
    let mut services: ServiceMap = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", &config_dir, cfg)?);
    let harness = spawn_harness(services, None);

    // The process prints the config directory, and the probe finds the marker next to the config.
    let expected = config_dir.canonicalize()?;
    wait_for_log(&harness.reader, "svc", expected.to_string_lossy().as_ref()).await?;
    let attempt = wait_for_finished_health_attempt(&harness.reader, "svc").await?;
    assert_eq!(attempt.result.map(|result| result.success), Some(true));

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A program with a directory part runs from the working directory, the way a shell runs it.
///
/// On Linux the spawn works in a descriptor-backed directory whose descriptor the PTY child
/// closes before exec, so a program resolved below that path would fail to start.
#[tokio::test]
async fn programs_with_a_directory_part_run_from_the_working_directory() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let config_dir = unique_tmp_dir("relative-program");
    let script = config_dir.join("bin").join("hello.sh");
    fs::create_dir_all(config_dir.join("bin"))?;
    fs::write(
        &script,
        indoc::indoc! {"
        #!/bin/sh
        echo \"hello from $0\"
    "},
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;

    let mut services: ServiceMap = ServiceMap::new();
    for (id, program) in [("dot", "./bin/hello.sh"), ("nested", "bin/hello.sh")] {
        let cfg = service_config(id, (program, &[]));
        services.insert(id.to_string(), Service::new(id, &config_dir, cfg)?);
    }
    let harness = spawn_harness(services, None);

    // Both spellings start the script in the config directory.
    wait_for_log(&harness.reader, "dot", "hello from").await?;
    wait_for_log(&harness.reader, "nested", "hello from").await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn working_dir_is_used_for_spawn() -> eyre::Result<()> {
    let base = unique_tmp_dir("working-dir");
    fs::create_dir_all(&base)?;
    let config_dir = base.join("cfg");
    let work_rel = "work";
    let work_abs = config_dir.join(work_rel);
    fs::create_dir_all(&work_abs)?;

    let mut cfg = service_config("svc", ("sh", &["-c", "pwd"]));
    cfg.working_dir = Some(spanned_string(work_rel));

    let mut services: ServiceMap = ServiceMap::new();
    services.insert("svc".to_string(), Service::new("svc", &config_dir, cfg)?);
    let harness = spawn_harness(services, None);
    let expected = work_abs.canonicalize()?;
    wait_for_log(&harness.reader, "svc", expected.to_string_lossy().as_ref()).await?;
    assert!(
        harness
            .reader
            .logs("svc", None)
            .iter()
            .any(|line| { Path::new(&line.line) == expected })
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A service in `dir` running `command`, whose `cleanup` runs `script` under `sh -c` and keeps
/// its log and lock in `state`.
fn service_with_cleanup(
    dir: &Path,
    command: &str,
    script: &str,
    timeout: Duration,
    state: &Path,
) -> eyre::Result<Service> {
    let mut cfg = service_config("svc", ("sh", &["-c", command]));
    cfg.working_dir = Some(spanned_string(dir.to_string_lossy().as_ref()));
    cfg.environment.insert(
        spanned_string("CLEANUP_MARKER"),
        spanned_string("from-service"),
    );
    cfg.cleanup = Some(config::Cleanup {
        command: (
            spanned_string("sh"),
            vec![spanned_string("-c"), spanned_string(script)],
        ),
        timeout,
    });
    let mut service = Service::new("svc", dir, cfg)?;
    let cleanup = service
        .spec
        .cleanup
        .as_mut()
        .ok_or_else(|| eyre::eyre!("the cleanup did not survive normalization"))?;
    cleanup.files = Some(crate::cleanup::files_in(state, "svc"));
    Ok(service)
}

/// Waits up to `limit` for `predicate` to hold for the snapshot of `svc`.
async fn wait_longer_until<F>(
    reader: &crate::model::SessionModelReader,
    limit: Duration,
    mut predicate: F,
) -> eyre::Result<crate::model::ServiceSnapshot>
where
    F: FnMut(&crate::model::ServiceSnapshot) -> bool,
{
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if let Some(snapshot) = reader.service("svc")
            && predicate(&snapshot)
        {
            return Ok(snapshot);
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!("timed out waiting for a condition on `svc`");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn event_kinds(reader: &crate::model::SessionModelReader) -> Vec<ServiceEventKind> {
    reader
        .events("svc", None, None)
        .0
        .into_iter()
        .map(|event| event.kind)
        .collect()
}

fn pid_from(path: &Path) -> eyre::Result<i32> {
    Ok(fs::read_to_string(path)?.trim().parse()?)
}

/// Polls until the pid no longer names a running process; SIGKILL delivery and the
/// subsequent reap by init are asynchronous.
///
/// A zombie counts as gone where the platform can tell, so the wait depends only on the
/// target handling its own SIGKILL, never on whoever inherited it getting around to reaping.
async fn wait_until_gone(pid: i32) -> bool {
    let gone = || {
        if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
            == Err(nix::errno::Errno::ESRCH)
        {
            return true;
        }
        // Elsewhere `stamp` cannot inspect processes and reports every pid as gone.
        cfg!(any(target_os = "linux", target_os = "macos"))
            && u32::try_from(pid).is_ok_and(|pid| crate::process_tree::stamp(pid).is_none())
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if gone() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Disabling a service runs its cleanup after the process exits and before the service is
/// reported stopped: in the service's environment and working directory, with its output in the
/// run's log and in the cleanup log.
#[tokio::test]
async fn stopping_a_service_runs_its_cleanup_before_reporting_it_stopped() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let service = service_with_cleanup(
        dir.path(),
        "exec sleep 60",
        "echo cleaning $$CLEANUP_MARKER; sleep 0.5; echo $$CLEANUP_MARKER > cleaned",
        Duration::from_secs(30),
        state.path(),
    )?;
    let mut services = ServiceMap::new();
    services.insert("svc".to_string(), service);
    let harness = spawn_harness(services, None);
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    accepted(harness.control.disable(Caller::Local, &"svc".into()).await)?;
    // While the cleanup runs the process is gone, so the run reports no pid, but the service is
    // still stopping.
    let cleaning = wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Stopping && snapshot.pid.is_none()
    })
    .await?;
    assert!(cleaning.last_exit_code.is_some());
    let stopped = wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Exited
    })
    .await?;

    // The cleanup finished before the stop was reported, and saw the service's environment and
    // working directory.
    assert_eq!(
        fs::read_to_string(dir.path().join("cleaned"))?,
        "from-service\n"
    );
    assert_eq!(
        stopped.last_cleanup,
        Some(crate::model::CleanupStatus {
            run_generation: 1,
            success: true,
            exit_code: Some(0),
            timed_out: false,
        })
    );
    // Its output reached the run's log, and the cleanup log frames it with a header and footer.
    assert!(
        harness
            .reader
            .logs("svc", None)
            .iter()
            .any(|line| line.line == "[cleanup] cleaning from-service"),
        "{:?}",
        harness.reader.logs("svc", None)
    );
    let log = fs::read_to_string(state.path().join("svc.log"))?;
    let lines = log.lines().collect::<Vec<_>>();
    assert!(
        lines
            .first()
            .is_some_and(|header| header.contains("after run 1")),
        "{log}"
    );
    assert_eq!(lines.get(1), Some(&"cleaning from-service"));
    assert_eq!(lines.last(), Some(&"micromux: cleanup exited with 0"));
    // The timeline orders the cleanup between the process exit and the reported exit.
    let kinds = event_kinds(&harness.reader);
    let started = kinds
        .iter()
        .position(|kind| *kind == ServiceEventKind::CleanupStarted)
        .ok_or_else(|| eyre::eyre!("cleanup-started event missing: {kinds:?}"))?;
    assert_eq!(
        kinds.get(started..started + 3),
        Some(
            [
                ServiceEventKind::CleanupStarted,
                ServiceEventKind::CleanupFinished,
                ServiceEventKind::Exited,
            ]
            .as_slice()
        )
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A restart starts the next run only after the previous run's cleanup finished.
#[tokio::test]
async fn restarts_wait_for_the_cleanup() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let service = service_with_cleanup(
        dir.path(),
        "if [ -e cleaned ]; then echo cleaned >> starts; else echo fresh >> starts; fi; \
         exec sleep 60",
        "sleep 0.5; touch cleaned",
        Duration::from_secs(30),
        state.path(),
    )?;
    let mut services = ServiceMap::new();
    services.insert("svc".to_string(), service);
    let harness = spawn_harness(services, None);
    let starts = dir.path().join("starts");
    // A run reports Running before its shell has written its line, so wait for the line itself:
    // a restart before it would stop the first run before it records that it ran.
    wait_for_lines(&starts, 1).await?;

    accepted(harness.control.restart(Caller::Local, &"svc".into()).await)?;
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.run_generation == 2 && snapshot.execution == Execution::Running
    })
    .await?;
    wait_for_lines(&starts, 2).await?;

    // The second run found the marker the first run's cleanup left.
    assert_eq!(
        fs::read_to_string(dir.path().join("starts"))?,
        indoc::indoc! {r"
            fresh
            cleaned
        "}
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// Wait until the file at `path` holds at least `lines` lines.
async fn wait_for_lines(path: &Path, lines: usize) -> eyre::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while fs::read_to_string(path).unwrap_or_default().lines().count() < lines {
        eyre::ensure!(
            tokio::time::Instant::now() < deadline,
            "{} never reached {lines} lines",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

/// A process that fails on its own still gets its cleanup, and the run keeps reporting the
/// process's own exit code.
#[tokio::test]
async fn failing_processes_are_cleaned_up_too() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let service = service_with_cleanup(
        dir.path(),
        "exit 3",
        "touch cleaned",
        Duration::from_secs(30),
        state.path(),
    )?;
    let mut services = ServiceMap::new();
    services.insert("svc".to_string(), service);
    let harness = spawn_harness(services, None);

    let exited = wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Exited
    })
    .await?;
    assert_eq!(exited.last_exit_code, Some(3));
    assert_eq!(
        exited
            .last_cleanup
            .map(|cleanup| (cleanup.run_generation, cleanup.success)),
        Some((1, true))
    );
    assert!(dir.path().join("cleaned").exists());
    let exit = harness
        .reader
        .events("svc", None, None)
        .0
        .into_iter()
        .find(|event| event.kind == ServiceEventKind::Exited)
        .ok_or_else(|| eyre::eyre!("exit event missing"))?;
    assert_eq!(exit.exit_code, Some(3));

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A failing cleanup is reported with its exit code and never holds back the next run.
#[tokio::test]
async fn failing_cleanups_are_reported_and_do_not_block_a_restart() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let service = service_with_cleanup(
        dir.path(),
        "exec sleep 60",
        "echo cannot clean up >&2; exit 5",
        Duration::from_secs(30),
        state.path(),
    )?;
    let mut services = ServiceMap::new();
    services.insert("svc".to_string(), service);
    let harness = spawn_harness(services, None);
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    accepted(harness.control.restart(Caller::Local, &"svc".into()).await)?;
    let restarted = wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.run_generation == 2 && snapshot.execution == Execution::Running
    })
    .await?;

    assert_eq!(
        restarted.last_cleanup,
        Some(crate::model::CleanupStatus {
            run_generation: 1,
            success: false,
            exit_code: Some(5),
            timed_out: false,
        })
    );
    let failed = harness
        .reader
        .events("svc", None, None)
        .0
        .into_iter()
        .find(|event| event.kind == ServiceEventKind::CleanupFailed)
        .ok_or_else(|| eyre::eyre!("cleanup-failed event missing"))?;
    assert_eq!(failed.exit_code, Some(5));
    assert_eq!(failed.detail, "cleanup failed with exit code 5");

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A cleanup that ignores the stop signal past its timeout is killed with everything it
/// started, and reported as timed out.
#[tokio::test]
async fn cleanups_past_their_timeout_are_killed() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let service = service_with_cleanup(
        dir.path(),
        "exec sleep 60",
        "trap '' TERM; echo $$ > cleanup.pid; sleep 60 & echo $! > child.pid; wait",
        Duration::from_millis(300),
        state.path(),
    )?;
    let mut services = ServiceMap::new();
    services.insert("svc".to_string(), service);
    let harness = spawn_harness(services, None);
    wait_until(&harness.reader, "svc", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    accepted(harness.control.disable(Caller::Local, &"svc".into()).await)?;
    // The timeout, the stop grace, and slack for a loaded machine.
    let stopped = wait_longer_until(&harness.reader, Duration::from_secs(20), |snapshot| {
        snapshot.execution == Execution::Exited
    })
    .await?;

    assert_eq!(
        stopped.last_cleanup,
        Some(crate::model::CleanupStatus {
            run_generation: 1,
            success: false,
            exit_code: None,
            timed_out: true,
        })
    );
    // The group's SIGKILL lands asynchronously, so the backgrounded sleep, which is not
    // the supervisor's child, may still run for a moment after the run reports `Exited`.
    // An unkilled sleep would outlive the wait by a minute.
    for name in ["cleanup.pid", "child.pid"] {
        let pid = pid_from(&dir.path().join(name))?;
        assert!(
            wait_until_gone(pid).await,
            "{name} survived its cleanup's timeout"
        );
    }
    let log = fs::read_to_string(state.path().join("svc.log"))?;
    assert_eq!(
        log.lines().last(),
        Some("micromux: cleanup timed out after 300ms")
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A slow cleanup does not count as uptime: a crash-looping `on-failure` service whose
/// cleanup outlasts the stability threshold still exhausts its restart budget, while a process
/// that itself ran that long still resets it.
#[tokio::test]
async fn slow_cleanups_do_not_make_crash_loops_look_stable() -> eyre::Result<()> {
    let policy = crate::service::RestartPolicy::OnFailure {
        max_attempts: Some(2),
    };
    let new_runtime = || {
        ServiceRuntime::new(ServiceRuntimeInit {
            restart_policy: &policy,
            startup_mode: StartupMode::Enabled,
        })
    };
    // Moves the run's start into the past, as if `by` passed since, and returns the start.
    let age = |runtime: &mut ServiceRuntime, by: Duration| -> eyre::Result<tokio::time::Instant> {
        let running = runtime
            .running
            .as_mut()
            .ok_or_else(|| eyre::eyre!("no running run"))?;
        let since = running
            .since
            .and_then(|since| since.checked_sub(by))
            .ok_or_else(|| eyre::eyre!("the clock cannot go back {by:?}"))?;
        running.since = Some(since);
        Ok(since)
    };
    let slow = RESTART_BACKOFF_RESET * 3;

    // Processes that crash at once, with cleanups that take longer than the threshold
    let mut crashing = new_runtime();
    for _ in 0..2 {
        start_dummy_run(&mut crashing);
        let started = age(&mut crashing, slow)?;
        crashing.mark_process_exited(1);
        let now = tokio::time::Instant::now();
        crashing.finish_current_run(
            &spec_for(&policy),
            1,
            &mut RunEnd {
                exit_code: Some(1),
                // The process crashed as it started, and its cleanup ran from then until now.
                exited_at: started,
                finished_at: now,
                cleanup: None,
                launch_failed: false,
                log_reader: None,
            },
        );
        // The scheduling pass spends one attempt on the automatic restart.
        assert!(crashing.will_auto_restart(&policy, 1));
        crashing.restart.decrement_failure_restart(&policy);
    }
    assert!(!crashing.will_auto_restart(&policy, 1));

    // Processes that themselves run past the threshold, cleanup or not
    let mut stable = new_runtime();
    for _ in 0..2 {
        start_dummy_run(&mut stable);
        age(&mut stable, slow)?;
        stable.mark_process_exited(1);
        finish_run(&mut stable, &spec_for(&policy), 1);
        stable.restart.decrement_failure_restart(&policy);
    }
    assert!(stable.will_auto_restart(&policy, 1));
    Ok(())
}

/// A service definition with `policy` and defaults elsewhere.
fn spec_for(policy: &crate::service::RestartPolicy) -> crate::ServiceSpec {
    crate::ServiceSpec {
        restart: policy.clone(),
        ..crate::ServiceSpec::default()
    }
}

/// A dynamic service cloned from a configured one never runs the original's cleanup, which would
/// tear down what the original still uses.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_clones_do_not_inherit_the_cleanup() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let state = tempfile::tempdir()?;
    let service = service_with_cleanup(
        dir.path(),
        "exec sleep 60",
        "touch cleaned",
        Duration::from_secs(30),
        state.path(),
    )?;
    let mut services = ServiceMap::new();
    services.insert("svc".to_string(), service);
    let harness = spawn_harness_with_policy(
        services,
        None,
        dir.path().to_path_buf(),
        enabled_dynamic_policy(dir.path())?,
    );
    let mut params = dynamic_params("clone", &["sh", "-c", "exec sleep 60"]);
    params.from_service = Some("svc".to_string());

    dynamic_accepted(harness.control.start_dynamic(Caller::Local, params).await)?;
    wait_until(&harness.reader, "clone", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    dynamic_accepted(
        harness
            .control
            .stop_dynamic(Caller::Local, &"clone".into())
            .await,
    )?;
    let stopped = wait_until(&harness.reader, "clone", |snapshot| {
        snapshot.execution == Execution::Exited
    })
    .await?;

    assert_eq!(stopped.last_cleanup, None);
    assert!(!dir.path().join("cleaned").exists());
    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

fn depends_on(name: &str, condition: config::DependencyCondition) -> config::Dependency {
    config::Dependency {
        name: spanned_string(name),
        condition: Some(Spanned {
            span: yaml_spanned::spanned::Span::default(),
            inner: condition,
        }),
    }
}

/// `seed` succeeds once `marker` exists, `worker` waits for it to complete, and `api` waits for
/// `worker` to start.
fn seed_worker_api(marker: &Path) -> eyre::Result<ServiceMap> {
    let config_dir = Path::new(".");
    let marker_arg = format!("test -f '{}'", marker.display());
    let mut services = ServiceMap::new();
    services.insert(
        "seed".to_string(),
        Service::new(
            "seed",
            config_dir,
            service_config("seed", ("sh", &["-c", &marker_arg])),
        )?,
    );
    let mut worker_cfg = service_config("worker", ("sh", &["-c", "sleep 60"]));
    worker_cfg.depends_on = vec![depends_on(
        "seed",
        config::DependencyCondition::CompletedSuccessfully,
    )];
    services.insert(
        "worker".to_string(),
        Service::new("worker", config_dir, worker_cfg)?,
    );
    let mut api_cfg = service_config("api", ("sh", &["-c", "sleep 60"]));
    api_cfg.depends_on = vec![depends_on("worker", config::DependencyCondition::Started)];
    services.insert("api".to_string(), Service::new("api", config_dir, api_cfg)?);
    Ok(services)
}

/// A dependency that exited and will not restart fails its dependents, and the dependents of
/// those, until a restart revives it; the restart's acknowledgement already clears the failure.
///
/// The test runs the scheduler on another worker thread, so a reply sent before the scheduling
/// pass the restart triggers would let the reads below race that pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dependency_that_will_not_restart_fails_its_dependents_transitively() -> eyre::Result<()>
{
    let dir = unique_tmp_dir("dependency-failure");
    fs::create_dir_all(&dir)?;
    let marker = dir.join("seeded");
    let services = seed_worker_api(&marker)?;
    let harness = spawn_harness(services, None);

    let worker = wait_until(&harness.reader, "worker", |snapshot| {
        snapshot.dependency_failure.is_some()
    })
    .await?;
    assert_eq!(worker.execution, Execution::Blocked);
    assert_eq!(
        worker.dependency_failure,
        Some(crate::DependencyFailure {
            service: "seed".to_string(),
            condition: config::DependencyCondition::CompletedSuccessfully,
            reason: crate::DependencyFailureReason::Exited,
            exit_code: Some(1),
            via: Vec::new(),
        })
    );
    let api = wait_until(&harness.reader, "api", |snapshot| {
        snapshot.dependency_failure.is_some()
    })
    .await?;
    assert_eq!(api.execution, Execution::Blocked);
    assert_eq!(
        api.dependency_failure,
        Some(crate::DependencyFailure {
            service: "seed".to_string(),
            condition: config::DependencyCondition::CompletedSuccessfully,
            reason: crate::DependencyFailureReason::Exited,
            exit_code: Some(1),
            via: vec!["worker".to_string()],
        })
    );
    // The scheduler publishes the snapshot before it appends the event, so the event can trail
    // the snapshot this thread just read.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let failed = loop {
        let failed = harness
            .reader
            .events("api", None, None)
            .0
            .into_iter()
            .filter(|event| event.kind == ServiceEventKind::DependencyFailed)
            .map(|event| event.detail)
            .collect::<Vec<_>>();
        if !failed.is_empty() || tokio::time::Instant::now() >= deadline {
            break failed;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(
        failed,
        vec![
            "dependency `seed` (through `worker`) exited with code 1 and will not restart, so it \
             cannot complete successfully"
                .to_string()
        ]
    );

    // Restarting the blocked `worker` cannot get past `seed`, so `api` stays failed.
    let worker_id = "worker".to_string();
    accepted(harness.control.restart(Caller::Local, &worker_id).await)?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    for service in ["worker", "api"] {
        assert_eq!(
            harness
                .reader
                .service(service)
                .and_then(|snapshot| snapshot.dependency_failure)
                .map(|failure| failure.service),
            Some("seed".to_string()),
            "{service} lost the failure when the blocked worker was restarted"
        );
    }

    fs::write(&marker, "")?;
    accepted(harness.control.restart(Caller::Local, &"seed".into()).await)?;
    assert_eq!(
        harness
            .reader
            .service("seed")
            .map(|snapshot| snapshot.run_generation),
        Some(2),
        "the restart was acknowledged before the pass that starts it"
    );
    for service in ["worker", "api"] {
        assert_eq!(
            harness
                .reader
                .service(service)
                .and_then(|snapshot| snapshot.dependency_failure),
            None,
            "{service} still reported the failure once the restart was acknowledged"
        );
    }
    wait_until(&harness.reader, "api", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

/// A dependency that can still restart on its own is not a failure, and neither is a disabled
/// dependency's dependent once the dependency is enabled again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_dependencies_that_cannot_recover_on_their_own_fail_their_dependents()
-> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services = ServiceMap::new();
    let mut flaky_cfg = service_config("flaky", ("sh", &["-c", "exit 2"]));
    flaky_cfg.restart_policy = RestartPolicy::OnFailure {
        max_attempts: Some(2),
    };
    services.insert(
        "flaky".to_string(),
        Service::new("flaky", config_dir, flaky_cfg)?,
    );
    let mut gate_cfg = service_config("gate", ("sh", &["-c", "sleep 60"]));
    gate_cfg.startup_mode = StartupMode::Disabled;
    services.insert(
        "gate".to_string(),
        Service::new("gate", config_dir, gate_cfg)?,
    );
    let mut app_cfg = service_config("app", ("sh", &["-c", "sleep 60"]));
    app_cfg.depends_on = vec![depends_on(
        "flaky",
        config::DependencyCondition::CompletedSuccessfully,
    )];
    services.insert("app".to_string(), Service::new("app", config_dir, app_cfg)?);
    let mut web_cfg = service_config("web", ("sh", &["-c", "sleep 60"]));
    web_cfg.depends_on = vec![depends_on("gate", config::DependencyCondition::Started)];
    services.insert("web".to_string(), Service::new("web", config_dir, web_cfg)?);
    let harness = spawn_harness(services, None);

    let web = wait_until(&harness.reader, "web", |snapshot| {
        snapshot.dependency_failure.is_some()
    })
    .await?;
    assert_eq!(
        web.dependency_failure
            .as_ref()
            .map(|failure| (failure.service.as_str(), failure.reason)),
        Some(("gate", crate::DependencyFailureReason::Disabled))
    );

    // `flaky` fails only once its restart budget is spent: three runs in all.
    let app = wait_until(&harness.reader, "app", |snapshot| {
        snapshot.dependency_failure.is_some()
    })
    .await?;
    assert_eq!(
        harness
            .reader
            .service("flaky")
            .map(|snapshot| snapshot.run_generation),
        Some(3)
    );
    assert_eq!(
        app.dependency_failure
            .as_ref()
            .map(|failure| (failure.reason, failure.exit_code)),
        Some((crate::DependencyFailureReason::Exited, Some(2)))
    );
    let blocked_while_restarting = harness
        .reader
        .events("app", None, None)
        .0
        .iter()
        .filter(|event| event.kind == ServiceEventKind::DependencyFailed)
        .count();
    assert_eq!(blocked_while_restarting, 1);

    accepted(harness.control.enable(Caller::Local, &"gate".into()).await)?;
    assert_eq!(
        harness
            .reader
            .service("web")
            .and_then(|snapshot| snapshot.dependency_failure),
        None
    );
    wait_until(&harness.reader, "web", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A `healthy` condition on a dependency without a healthcheck can never be met.
#[tokio::test]
async fn a_healthy_condition_on_a_dependency_without_a_healthcheck_fails() -> eyre::Result<()> {
    let config_dir = Path::new(".");
    let mut services = ServiceMap::new();
    services.insert(
        "db".to_string(),
        Service::new(
            "db",
            config_dir,
            service_config("db", ("sh", &["-c", "sleep 60"])),
        )?,
    );
    let mut api_cfg = service_config("api", ("sh", &["-c", "sleep 60"]));
    api_cfg.depends_on = vec![depends_on("db", config::DependencyCondition::Healthy)];
    services.insert("api".to_string(), Service::new("api", config_dir, api_cfg)?);
    let harness = spawn_harness(services, None);

    let api = wait_until(&harness.reader, "api", |snapshot| {
        snapshot.dependency_failure.is_some()
    })
    .await?;
    assert_eq!(
        api.dependency_failure
            .map(|failure| (failure.service, failure.reason)),
        Some((
            "db".to_string(),
            crate::DependencyFailureReason::NoHealthcheck
        ))
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A running dependency keeps the healthcheck it started with, so adding one to its config does
/// not clear the failure until the dependency restarts with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_healthcheck_is_judged_by_the_running_process() -> eyre::Result<()> {
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("micromux.yaml");
    let yaml = |healthcheck: &str| {
        // The healthcheck's keys, which the template indents below `db`, each on a line of its
        // own after the command.
        let healthcheck = healthcheck
            .lines()
            .flat_map(|line| ["\n    ", line])
            .collect::<String>();
        indoc::formatdoc!(
            r#"
                version: "1"
                services:
                  db:
                    command: ["sh", "-c", "sleep 60"]{healthcheck}
                  api:
                    command: ["sh", "-c", "sleep 60"]
                    depends_on:
                      - name: db
                        condition: healthy
            "#
        )
    };
    fs::write(&config_path, yaml(""))?;
    let harness = spawn_harness(
        services_from_config_path(&config_path)?,
        Some(reload_config(&config_path)?),
    );
    let reason = |harness: &Harness| {
        harness
            .reader
            .service("api")
            .and_then(|snapshot| snapshot.dependency_failure)
            .map(|failure| failure.reason)
    };
    wait_until(&harness.reader, "api", |snapshot| {
        snapshot.dependency_failure.is_some()
    })
    .await?;
    assert_eq!(
        reason(&harness),
        Some(crate::DependencyFailureReason::NoHealthcheck)
    );

    fs::write(
        &config_path,
        yaml(indoc::indoc! {r#"
            healthcheck:
              test: ["CMD", "true"]
              interval: 100ms"#}),
    )?;
    reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;
    assert_eq!(
        reason(&harness),
        Some(crate::DependencyFailureReason::NoHealthcheck),
        "the running db has no probe, whatever its config says now"
    );

    accepted(harness.control.restart(Caller::Local, &"db".into()).await)?;
    assert_eq!(reason(&harness), None);
    wait_until(&harness.reader, "api", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

fn job(
    id: &str,
    script: &str,
    configure: impl FnOnce(&mut config::Service),
) -> eyre::Result<Service> {
    let mut cfg = service_config(id, ("sh", &["-c", script]));
    cfg.kind = crate::ServiceKind::Job;
    configure(&mut cfg);
    Ok(Service::new(id, Path::new("."), cfg)?)
}

fn dependent(id: &str, dependencies: Vec<config::Dependency>) -> eyre::Result<Service> {
    let mut cfg = service_config(id, ("sh", &["-c", "sleep 60"]));
    cfg.depends_on = dependencies;
    Ok(Service::new(id, Path::new("."), cfg)?)
}

/// A bare dependency on a job waits for it to complete, and `started` on a job is met once it
/// completed too; the completed job reports `Completed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_completed_job_releases_bare_and_started_dependents() -> eyre::Result<()> {
    let mut services = ServiceMap::new();
    services.insert("seed".to_string(), job("seed", "sleep 0.3", |_| {})?);
    services.insert(
        "api".to_string(),
        dependent(
            "api",
            vec![config::Dependency {
                name: spanned_string("seed"),
                condition: None,
            }],
        )?,
    );
    services.insert(
        "web".to_string(),
        dependent(
            "web",
            vec![depends_on("seed", config::DependencyCondition::Started)],
        )?,
    );
    let harness = spawn_harness(services, None);

    let api = wait_until(&harness.reader, "api", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    let seed = harness
        .reader
        .service("seed")
        .ok_or_else(|| eyre::eyre!("seed vanished"))?;
    assert_eq!(seed.kind, crate::ServiceKind::Job);
    assert_eq!(seed.execution, Execution::Completed);
    assert_eq!(seed.last_exit_code, Some(0));
    assert_eq!(api.run_generation, 1);
    wait_until(&harness.reader, "web", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A job that retries shows `Exited` between attempts and `Failed` once it gave up, which fails
/// its dependents; a job's long runs do not refill its retries.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_fails_once_its_retries_are_spent() -> eyre::Result<()> {
    let mut services = ServiceMap::new();
    services.insert(
        "migrate".to_string(),
        job("migrate", "exit 2", |cfg| {
            cfg.restart_policy = RestartPolicy::OnFailure {
                max_attempts: Some(1),
            };
        })?,
    );
    services.insert(
        "api".to_string(),
        dependent(
            "api",
            vec![config::Dependency {
                name: spanned_string("migrate"),
                condition: None,
            }],
        )?,
    );
    let harness = spawn_harness(services, None);

    let api = wait_until(&harness.reader, "api", |snapshot| {
        snapshot.dependency_failure.is_some()
    })
    .await?;
    let migrate = harness
        .reader
        .service("migrate")
        .ok_or_else(|| eyre::eyre!("migrate vanished"))?;
    assert_eq!(
        (
            migrate.execution,
            migrate.run_generation,
            migrate.last_exit_code
        ),
        (Execution::Failed, 2, Some(2))
    );
    assert_eq!(
        api.dependency_failure.map(|failure| (
            failure.condition,
            failure.reason,
            failure.exit_code
        )),
        Some((
            config::DependencyCondition::CompletedSuccessfully,
            crate::DependencyFailureReason::Exited,
            Some(2)
        ))
    );
    let retried = harness
        .reader
        .events("migrate", None, None)
        .0
        .iter()
        .any(|event| event.kind == ServiceEventKind::BackoffScheduled);
    assert!(retried, "the first failure did not schedule a retry");

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn a_jobs_long_runs_do_not_refill_its_retries() -> eyre::Result<()> {
    let policy = RestartPolicy::OnFailure {
        max_attempts: Some(2),
    };
    let spec = crate::ServiceSpec {
        kind: crate::ServiceKind::Job,
        ..spec_for(&policy)
    };
    let mut runtime = ServiceRuntime::new(ServiceRuntimeInit {
        restart_policy: &policy,
        startup_mode: StartupMode::Enabled,
    });
    for _ in 0..2 {
        start_dummy_run(&mut runtime);
        if let Some(running) = runtime.running.as_mut() {
            running.since = running
                .since
                .and_then(|since| since.checked_sub(RESTART_BACKOFF_RESET * 3));
        }
        finish_run(&mut runtime, &spec, 1);
        runtime.restart.decrement_failure_restart(&policy);
    }
    assert!(!runtime.will_auto_restart(&policy, 1));
    Ok(())
}

/// A manual job waits to be run, which fails its dependents until a restart runs it; neither
/// `restart_all` nor an enable runs it again once it completed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_job_runs_only_when_restarted() -> eyre::Result<()> {
    let mut services = ServiceMap::new();
    services.insert(
        "seed".to_string(),
        job("seed", "true", |cfg| cfg.startup_mode = StartupMode::Manual)?,
    );
    services.insert(
        "api".to_string(),
        dependent(
            "api",
            vec![config::Dependency {
                name: spanned_string("seed"),
                condition: None,
            }],
        )?,
    );
    let harness = spawn_harness(services, None);

    let api = wait_until(&harness.reader, "api", |snapshot| {
        snapshot.dependency_failure.is_some()
    })
    .await?;
    assert_eq!(
        api.dependency_failure.map(|failure| failure.reason),
        Some(crate::DependencyFailureReason::NotRun)
    );
    let seed = harness
        .reader
        .service("seed")
        .ok_or_else(|| eyre::eyre!("seed vanished"))?;
    assert_eq!(
        (seed.manual, seed.execution, seed.run_generation),
        (true, Execution::Pending, 0)
    );

    accepted(harness.control.restart(Caller::Local, &"seed".into()).await)?;
    wait_until(&harness.reader, "api", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    let generation = |harness: &Harness| {
        harness
            .reader
            .service("seed")
            .map(|snapshot| (snapshot.execution, snapshot.run_generation))
    };
    assert_eq!(generation(&harness), Some((Execution::Completed, 1)));

    accepted(harness.control.restart_all(Caller::Local).await)?;
    accepted(harness.control.disable(Caller::Local, &"seed".into()).await)?;
    accepted(harness.control.enable(Caller::Local, &"seed".into()).await)?;
    assert_eq!(generation(&harness), Some((Execution::Completed, 1)));

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// A job that micromux stopped did not complete, even when it exits with status 0 on its stop
/// signal: re-enabled, an on-start job runs again, and its dependents stay blocked meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_stopped_by_micromux_is_not_completed() -> eyre::Result<()> {
    let mut services = ServiceMap::new();
    services.insert(
        "migrate".to_string(),
        job("migrate", "trap 'exit 0' TERM; sleep 60 & wait", |_| {})?,
    );
    services.insert(
        "api".to_string(),
        dependent(
            "api",
            vec![config::Dependency {
                name: spanned_string("migrate"),
                condition: None,
            }],
        )?,
    );
    let harness = spawn_harness(services, None);
    wait_until(&harness.reader, "migrate", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;

    accepted(
        harness
            .control
            .disable(Caller::Local, &"migrate".into())
            .await,
    )?;
    // How the stopped shell exits differs between platforms; a status 0 is pinned below.
    let stopped = wait_until(&harness.reader, "migrate", |snapshot| {
        snapshot.last_exit_code.is_some() && snapshot.execution != Execution::Stopping
    })
    .await?;
    assert_ne!(stopped.execution, Execution::Completed);

    accepted(
        harness
            .control
            .enable(Caller::Local, &"migrate".into())
            .await,
    )?;
    let rerun = wait_until(&harness.reader, "migrate", |snapshot| {
        snapshot.execution == Execution::Running
    })
    .await?;
    assert_eq!(rerun.run_generation, 2);
    assert_ne!(
        harness.reader.service("api").map(|api| api.execution),
        Some(Execution::Running)
    );

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

/// Enabling a job that is already enabled neither starts nor cancels a run of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enabling_an_enabled_job_keeps_its_requested_run() -> eyre::Result<()> {
    let mut services = ServiceMap::new();
    let mut gate_cfg = service_config("gate", ("sh", &["-c", "sleep 60"]));
    gate_cfg.startup_mode = StartupMode::Disabled;
    services.insert(
        "gate".to_string(),
        Service::new("gate", Path::new("."), gate_cfg)?,
    );
    services.insert(
        "reset".to_string(),
        job("reset", "true", |cfg| {
            cfg.startup_mode = StartupMode::Manual;
            cfg.depends_on = vec![depends_on("gate", config::DependencyCondition::Started)];
        })?,
    );
    let harness = spawn_harness(services, None);

    accepted(
        harness
            .control
            .restart(Caller::Local, &"reset".into())
            .await,
    )?;
    accepted(harness.control.enable(Caller::Local, &"reset".into()).await)?;
    assert_eq!(
        harness.reader.service("reset").map(|reset| reset.execution),
        Some(Execution::Blocked)
    );

    accepted(harness.control.enable(Caller::Local, &"gate".into()).await)?;
    let reset = wait_until(&harness.reader, "reset", |snapshot| {
        snapshot.execution == Execution::Completed
    })
    .await?;
    assert_eq!(reset.run_generation, 1);

    harness.shutdown.cancel();
    harness.handle.await??;
    Ok(())
}

#[tokio::test]
async fn a_job_whose_rerun_was_requested_does_not_report_its_last_completion() -> eyre::Result<()> {
    let service = job("seed", "true", |_| {})?;
    let mut runtime = ServiceRuntime::new(ServiceRuntimeInit::from(&service));
    start_dummy_run(&mut runtime);
    finish_run(&mut runtime, &service.spec, 0);
    assert_eq!(
        project_snapshot(&service, &runtime).0.execution,
        Execution::Completed
    );

    runtime.request_restart();
    assert_ne!(
        project_snapshot(&service, &runtime).0.execution,
        Execution::Completed
    );

    let manual = job("reset", "true", |cfg| {
        cfg.startup_mode = StartupMode::Manual;
    })?;
    let mut runtime = ServiceRuntime::new(ServiceRuntimeInit::from(&manual));
    assert_eq!(
        project_snapshot(&manual, &runtime).0.execution,
        Execution::Pending
    );
    runtime.request_restart();
    assert_eq!(
        project_snapshot(&manual, &runtime).0.execution,
        Execution::Starting
    );
    Ok(())
}

#[tokio::test]
async fn a_stopped_job_run_that_exits_zero_is_pending_again() -> eyre::Result<()> {
    let service = job("migrate", "true", |_| {})?;
    let mut runtime = ServiceRuntime::new(ServiceRuntimeInit::from(&service));
    start_dummy_run(&mut runtime);
    if let Some(running) = runtime.running.as_mut() {
        running.cancel();
    }
    finish_run(&mut runtime, &service.spec, 0);

    assert!(matches!(runtime.state, State::Pending));
    assert_eq!(
        project_snapshot(&service, &runtime).0.execution,
        Execution::Pending
    );
    assert!(!schedule::condition_met(
        config::DependencyCondition::CompletedSuccessfully,
        &service,
        &runtime
    ));
    Ok(())
}

mod reservations {
    use super::*;
    use crate::ServiceKind;
    use crate::scheduler::reservations::{POLL_INTERVAL, Standing};
    use crate::session::{Request, ReservationReply, ReservationState, SessionContext};
    use color_eyre::eyre;
    use similar_asserts::assert_eq;
    use std::sync::Arc;

    /// A session registered in `registry` for `<root>/<name>/micromux.yaml`, so it can hold
    /// resources.
    fn registered(
        registry: &crate::PortRegistry,
        root: &Path,
        name: &str,
    ) -> eyre::Result<Arc<SessionContext>> {
        let directory = root.join(name);
        fs::create_dir_all(&directory)?;
        let config = directory.join("micromux.yaml");
        fs::write(&config, "")?;
        Ok(Arc::new(SessionContext::registered(
            registry, &config, name,
        )?))
    }

    fn store(session: &SessionContext) -> eyre::Result<&crate::session::ResourceStore> {
        session
            .resources
            .as_ref()
            .ok_or_else(|| eyre::eyre!("the session cannot hold resources"))
    }

    /// A long-running service that needs `resource`, or none.
    fn sleeper(id: &str, resource: Option<&str>) -> eyre::Result<Service> {
        let mut config = service_config(id, ("sh", &["-c", "sleep 60"]));
        config.resource = resource.map(spanned_string);
        Ok(Service::new(id, Path::new("."), config)?)
    }

    fn roster(services: impl IntoIterator<Item = Service>) -> ServiceMap {
        services
            .into_iter()
            .map(|service| (service.id.clone(), service))
            .collect()
    }

    fn harness(services: ServiceMap, session: Arc<SessionContext>) -> Harness {
        spawn_harness_with_session(
            services,
            None,
            Path::new(".").to_path_buf(),
            DynamicServicesPolicy::default(),
            session,
        )
    }

    async fn running(harness: &Harness, id: &str) -> eyre::Result<ServiceSnapshot> {
        wait_until(&harness.reader, id, |snapshot| {
            snapshot.execution == Execution::Running
        })
        .await
    }

    /// How long a test waits for a grant or a hand-over: the waiting session's poll and the
    /// holder's check each run every two seconds, and a loaded runner is slow to start processes.
    const HANDOVER: Duration = Duration::from_secs(20);

    /// Waits up to `limit` for `predicate` to hold for the snapshot of `id`.
    async fn wait_within<F>(
        reader: &crate::model::SessionModelReader,
        id: &str,
        limit: Duration,
        mut predicate: F,
    ) -> eyre::Result<ServiceSnapshot>
    where
        F: FnMut(&ServiceSnapshot) -> bool,
    {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if let Some(snapshot) = reader.service(id)
                && predicate(&snapshot)
            {
                return Ok(snapshot);
            }
            if tokio::time::Instant::now() >= deadline {
                eyre::bail!("timed out waiting for a condition on `{id}`");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits up to [`HANDOVER`] until `resource`'s holder in `store`'s registry is the session
    /// named `holder`, or nobody for `None`.
    async fn held_by(
        store: &crate::session::ResourceStore,
        resource: &str,
        holder: Option<&str>,
    ) -> eyre::Result<()> {
        let deadline = tokio::time::Instant::now() + HANDOVER;
        loop {
            let owner = store.written_view(resource)?.owner;
            if owner
                .as_ref()
                .map(|owner| owner.claim.session_name.as_str())
                == holder
            {
                return Ok(());
            }
            eyre::ensure!(
                tokio::time::Instant::now() < deadline,
                "`{resource}` is still held by {owner:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn release(harness: &Harness, resource: &str) -> eyre::Result<ReservationReply> {
        harness
            .control
            .release_reservation(Caller::Local, resource)
            .await
            .map_err(|_| eyre::eyre!("scheduler stopped"))?
            .map_err(|rejection| eyre::eyre!("unexpected rejection: {rejection}"))
    }

    async fn stop(harness: Harness) -> eyre::Result<()> {
        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    fn rejected<T: std::fmt::Debug>(
        result: Result<Result<T, CommandRejection>, SchedulerStopped>,
    ) -> eyre::Result<CommandRejection> {
        match result.map_err(|_| eyre::eyre!("scheduler stopped"))? {
            Ok(value) => eyre::bail!("expected a rejection, got {value:?}"),
            Err(rejection) => Ok(rejection),
        }
    }

    /// A tagged service of a session that cannot get its resource at startup is disabled with an
    /// event naming the holder; enabling it queues the session, a clone is refused while it waits,
    /// and the grant starts the service with no further command.
    #[tokio::test]
    async fn a_named_start_queues_and_the_grant_starts_it() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let other = registered(&registry, root.path(), "other")?;
        store(&other)?.admit("desk", Request::default())?;

        let own = registered(&registry, root.path(), "own")?;
        let harness = spawn_harness_with_session(
            roster([sleeper("app", Some("desk"))?]),
            None,
            Path::new(".").to_path_buf(),
            enabled_dynamic_policy(Path::new("."))?,
            Arc::clone(&own),
        );

        let disabled = wait_until(&harness.reader, "app", |snapshot| {
            snapshot.desired == Desired::Disabled
        })
        .await?;
        assert_eq!(disabled.run_generation, 0);
        // One event says why, without a doubled prefix, and how to queue.
        let events = harness.reader.events("app", None, None).0;
        let refusals = events
            .iter()
            .filter(|event| event.detail.contains("session other"))
            .map(|event| event.detail.as_str())
            .collect::<Vec<_>>();
        assert_eq!(refusals.len(), 1, "{events:?}");
        assert!(
            refusals.iter().all(|detail| detail.starts_with(
                "service disabled: resource `desk` is held: queue with `micromux ctl reserve desk`"
            ) && detail.contains("or by enabling the service")),
            "{refusals:?}"
        );

        // Enabling queues one request and records the start, which waits for the grant.
        accepted(harness.control.enable(Caller::Local, &"app".into()).await)?;
        let queued = wait_until(&harness.reader, "app", |app| app.waiting_for_resource).await?;
        assert_eq!(
            (queued.desired, queued.execution, queued.run_generation),
            (Desired::Enabled, Execution::Pending, 0)
        );
        let waiters = store(&other)?.written_view("desk")?.waiters;
        assert_eq!(
            waiters
                .iter()
                .map(|claim| (claim.session_name.as_str(), claim.reason.as_deref()))
                .collect::<Vec<_>>(),
            [("own", Some("requested by enable app"))]
        );
        let events = harness.reader.events("app", None, None).0;
        assert!(
            events
                .iter()
                .any(|event| event.kind == ServiceEventKind::EnableRequested
                    && event.detail.contains("waits for resource `desk`")),
            "{events:?}"
        );

        // A clone takes only a free resource, so it is refused while the session waits.
        let mut clone = dynamic_params("clone", &["sh", "-c", "sleep 60"]);
        clone.from_service = Some("app".to_string());
        clone.idempotency_key = Some("clone-once".to_string());
        let rejection = rejected(
            harness
                .control
                .start_dynamic(Caller::Local, clone.clone())
                .await,
        )?;
        assert_matches!(
            rejection,
            CommandRejection::ResourceUnavailable(message) if message.contains("already waits")
        );
        assert!(harness.reader.service("clone").is_none());

        // Once the holder lets go, the session's own poll notices the grant and starts `app`.
        store(&other)?.remove("desk")?;
        let started = wait_within(&harness.reader, "app", HANDOVER, |app| {
            app.execution == Execution::Running
        })
        .await?;
        assert!(!started.waiting_for_resource);
        let events = harness.reader.events("app", None, None).0;
        assert!(
            events
                .iter()
                .any(|event| event.kind == ServiceEventKind::ResourceGranted),
            "{events:?}"
        );

        // The same clone request now starts it under the grant.
        dynamic_accepted(harness.control.start_dynamic(Caller::Local, clone).await)?;
        let clone = running(&harness, "clone").await?;
        assert_eq!(clone.resource.as_deref(), Some("desk"));

        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    /// A named restart queues even while the service waits for a dependency; a restart of every
    /// service takes only a free resource and is refused as a whole, but leaves a queued start
    /// waiting; a reload may not change the resource of a queued start, a disable gives the
    /// queued request up, and a dependency block stays visible after the grant.
    #[tokio::test]
    async fn named_starts_queue_while_bulk_restarts_need_a_free_resource() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let other = registered(&registry, root.path(), "other")?;
        store(&other)?.admit("desk", Request::default())?;
        let own = registered(&registry, root.path(), "own")?;
        // `db` has no healthcheck, so `app` never becomes ready on its own.
        let config_path = root.path().join("own").join("micromux.yaml");
        let yaml = |resource: &str| {
            indoc::formatdoc!(
                "
                    version: \"1\"
                    services:
                      db:
                        command: [\"sh\", \"-c\", \"sleep 60\"]
                      app:
                        command: [\"sh\", \"-c\", \"sleep 60\"]
                        resource: {resource}
                        depends_on:
                          - name: db
                            condition: healthy
                "
            )
        };
        fs::write(&config_path, yaml("desk"))?;
        let harness = spawn_harness_with_session(
            services_from_config_path(&config_path)?,
            Some(reload_config(&config_path)?),
            root.path().join("own"),
            DynamicServicesPolicy::default(),
            own,
        );
        running(&harness, "db").await?;
        wait_until(&harness.reader, "app", |app| {
            app.dependency_failure.is_some()
        })
        .await?;
        let waiters = || -> eyre::Result<Vec<String>> {
            Ok(store(&other)?
                .written_view("desk")?
                .waiters
                .into_iter()
                .map(|claim| claim.session_name)
                .collect())
        };

        // A restart of everything is refused while another session holds the resource, and
        // restarts and queues nothing.
        let restart_all = rejected(harness.control.restart_all(Caller::Local).await)?;
        assert_matches!(
            restart_all,
            CommandRejection::ResourceUnavailable(message) if message.contains("session other")
        );
        let db = harness.reader.service("db").map(|db| db.run_generation);
        assert_eq!(db, Some(1));
        assert_eq!(waiters()?, Vec::<String>::new());

        // A named restart queues though `app` waits for `db`.
        accepted(harness.control.restart(Caller::Local, &"app".into()).await)?;
        wait_until(&harness.reader, "app", |app| app.waiting_for_resource).await?;
        assert_eq!(waiters()?, ["own"]);

        // A restart of everything now restarts the rest and leaves the queued start waiting.
        let restarted = accepted(harness.control.restart_all(Caller::Local).await)?;
        assert_eq!(
            restarted
                .iter()
                .map(|ack| ack.service.as_str())
                .collect::<Vec<_>>(),
            ["db"]
        );
        assert_eq!(waiters()?, ["own"]);

        // The queued start keeps the resource it queued for.
        fs::write(&config_path, yaml("display"))?;
        let reload = rejected(harness.control.restart(Caller::Local, &"db".into()).await)?;
        assert_matches!(
            reload,
            CommandRejection::ConfigReload(message) if message.contains("disable them first: app")
        );
        fs::write(&config_path, yaml("desk"))?;

        // Disabling the only queued start gives the request up; enabling queues again.
        accepted(harness.control.disable(Caller::Local, &"app".into()).await)?;
        assert_eq!(waiters()?, Vec::<String>::new());
        accepted(harness.control.enable(Caller::Local, &"app".into()).await)?;
        assert_eq!(waiters()?, ["own"]);

        // The grant does not start `app` past its dependency block, which stays visible, and the
        // session keeps the grant for the start to come.
        store(&other)?.remove("desk")?;
        wait_within(&harness.reader, "app", HANDOVER, |app| {
            !app.waiting_for_resource
        })
        .await?;
        let app = harness
            .reader
            .service("app")
            .ok_or_else(|| eyre::eyre!("app disappeared"))?;
        assert_eq!(app.run_generation, 0);
        assert!(app.dependency_failure.is_some(), "{app:?}");
        let owner = store(&other)?.written_view("desk")?.owner;
        assert_eq!(
            owner.map(|owner| owner.claim.session_name),
            Some("own".to_string())
        );

        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    /// A replacement that would bring a resource held elsewhere is refused, and the live run,
    /// revision, and lease stay as they were.
    #[tokio::test]
    async fn a_refused_replacement_keeps_the_live_run() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let other = registered(&registry, root.path(), "other")?;
        store(&other)?.admit("desk", Request::default())?;
        let own = registered(&registry, root.path(), "own")?;
        let harness = spawn_harness_with_session(
            roster([sleeper("app", Some("desk"))?]),
            None,
            Path::new(".").to_path_buf(),
            enabled_dynamic_policy(Path::new("."))?,
            own,
        );
        dynamic_accepted(
            harness
                .control
                .start_dynamic(
                    Caller::Local,
                    dynamic_params("job", &["sh", "-c", "sleep 60"]),
                )
                .await,
        )?;
        let before = running(&harness, "job").await?;

        let mut clone = dynamic_params("job", &["sh", "-c", "sleep 60"]);
        clone.from_service = Some("app".to_string());
        let rejection = rejected(
            harness
                .control
                .replace_dynamic(Caller::Local, &"job".into(), 1, clone)
                .await,
        )?;
        assert_matches!(
            rejection,
            CommandRejection::ResourceUnavailable(message) if message.contains("session other")
        );
        let after = harness
            .reader
            .service("job")
            .ok_or_else(|| eyre::eyre!("job disappeared"))?;
        assert_eq!(
            (
                after.run_generation,
                after.execution,
                after.pid,
                after.resource
            ),
            (1, Execution::Running, before.pid, None)
        );
        assert_eq!(after.dynamic, before.dynamic);

        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    /// Starting a tagged service takes the resource; releasing it stops the run first and only
    /// then hands the resource to the session waiting for it.
    #[tokio::test]
    async fn release_stops_the_run_then_hands_the_resource_to_the_waiter() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let other = registered(&registry, root.path(), "other")?;
        // The service notes when its trap is in place, and on the stop signal takes a moment to
        // stop, then notes that it did.
        let ready_marker = root.path().join("ready");
        let stopped_marker = root.path().join("stopped");
        let script = format!(
            "trap 'sleep 0.3; echo > {}; exit 0' TERM; echo > {}; sleep 60 & wait",
            stopped_marker.display(),
            ready_marker.display()
        );
        let mut config = service_config("app", ("sh", &["-c", &script]));
        config.resource = Some(spanned_string("desk"));
        let app = Service::new("app", Path::new("."), config)?;
        let harness = harness(roster([app]), Arc::clone(&own));
        let snapshot = running(&harness, "app").await?;
        assert_eq!(snapshot.resource.as_deref(), Some("desk"));

        // The other session is refused, naming the holder, and queues.
        let refused = store(&other)?.admit("desk", Request::default());
        let Err(err) = refused else {
            eyre::bail!("expected the resource to be held");
        };
        assert!(err.to_string().contains("session own"), "{err}");
        let waiting = store(&other)?.reserve("desk", Request::default())?;
        assert_eq!(waiting.state, ReservationState::Waiting { position: 1 });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !ready_marker.exists() {
            eyre::ensure!(
                tokio::time::Instant::now() < deadline,
                "the service never installed its trap"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let released = harness
            .control
            .release_reservation(Caller::Local, "desk")
            .await
            .map_err(|_| eyre::eyre!("scheduler stopped"))?
            .map_err(|rejection| eyre::eyre!("unexpected rejection: {rejection}"))?;
        // The run may have stopped before the reply.
        assert!(
            matches!(
                released.state,
                ReservationState::Releasing | ReservationState::Released
            ),
            "{released:?}"
        );

        // The waiter gets the resource only once the run is gone.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while store(&other)?.poll("desk")?.state != ReservationState::Granted {
            eyre::ensure!(
                tokio::time::Instant::now() < deadline,
                "the resource never passed on"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            stopped_marker.exists(),
            "the resource passed on before the run stopped"
        );
        let stopped = harness
            .reader
            .service("app")
            .ok_or_else(|| eyre::eyre!("app disappeared"))?;
        assert_eq!(stopped.desired, Desired::Disabled);
        assert_eq!(stopped.pid, None);

        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    /// A scheduler for `services` in `session` whose loop never runs, so a test drives it step by
    /// step.
    fn unscheduled(
        services: &ServiceMap,
        session: &Arc<SessionContext>,
    ) -> (SchedulerRuntime, mpsc::UnboundedReceiver<ProcessEvent>) {
        let (_reader, writer) = crate::model::new(crate::initial_model_entries(services));
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (test_events_tx, _test_events_rx) = mpsc::channel(8);
        let runtime = SchedulerRuntime::new(
            services,
            SchedulerResources {
                reload_config: None,
                events_tx,
                test_events: TestEventSink::new(test_events_tx),
                writer,
                shutdown: CancellationToken::new(),
                config_dir: PathBuf::new(),
                session_env_files: crate::SessionEnvFiles::default(),
                dynamic_policy: DynamicServicesPolicy::default(),
                session: Arc::clone(session),
                session_status: unrouted_session_status(),
                default_log_retention: LogRetention::default(),
                default_log_display: crate::LogDisplay::default(),
            },
        );
        (runtime, events_rx)
    }

    /// A start under a grant the session holds uses it as it is: no store transaction, and the
    /// same deadline.
    #[tokio::test]
    async fn a_held_grant_admits_without_the_store() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let services = roster([sleeper("app", Some("desk"))?]);
        let (mut runtime, mut events_rx) = unscheduled(&services, &own);
        // A deadline an hour out that the store never recorded.
        let granted = Standing::Granted {
            renew_by_unix_ms: unix_now_ms().unwrap_or_default() + 3_600_000,
            judged_until: tokio::time::Instant::now(),
        };
        runtime.claims.insert("desk".to_string(), granted);

        let reason = "taken by restart app".to_string();
        runtime
            .admit(&services, &mut events_rx, "desk", reason)
            .await?;
        assert_eq!(runtime.claims.get("desk"), Some(&granted));
        // The store never saw the session take the resource.
        assert_eq!(store(&own)?.written_view("desk")?.owner, None);
        Ok(())
    }

    /// A session that stops gracefully removes its claims once its services stopped, so the
    /// resource passes to the waiting session.
    #[tokio::test]
    async fn a_graceful_stop_removes_the_claims() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let other = registered(&registry, root.path(), "other")?;
        let harness = harness(roster([sleeper("app", Some("desk"))?]), own);
        running(&harness, "app").await?;
        let waiting = store(&other)?.reserve("desk", Request::default())?;
        assert_eq!(waiting.state, ReservationState::Waiting { position: 1 });

        harness.shutdown.cancel();
        harness.handle.await??;
        assert_eq!(
            store(&other)?.poll("desk")?.state,
            ReservationState::Granted
        );
        Ok(())
    }

    /// Moves the deadline of the grant of `resource` in `root`'s registry into the past, as a
    /// suspended machine wakes up to find it.
    fn make_overdue(root: &Path, resource: &str) -> eyre::Result<()> {
        let path = root
            .join("registry/resources")
            .join(format!("{resource}.json"));
        let mut file: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        let renew_by = file
            .pointer_mut("/owner/claim/renew_by_unix_ms")
            .ok_or_else(|| eyre::eyre!("{resource} has no owner"))?;
        *renew_by = serde_json::json!(1);
        fs::write(&path, serde_json::to_vec(&file)?)?;
        Ok(())
    }

    /// A grant past its deadline goes on while nobody waits, and renew, reserve and starts agree
    /// on it; once a session waits, the holder hands it over: its services stop, renewing is
    /// refused, and the resource passes on only after their runs exited.
    #[tokio::test]
    async fn an_overdue_grant_lapses_only_when_contested() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let other = registered(&registry, root.path(), "other")?;
        let services = roster([sleeper("app", Some("desk"))?]);
        let (mut runtime, mut events_rx) = unscheduled(&services, &own);

        // The session holds the resource with a live run.
        store(&own)?.admit("desk", Request::default())?;
        let held = store(&own)?.poll("desk")?;
        let renew_by = held
            .own_claim()
            .map(|claim| claim.renew_by_unix_ms)
            .ok_or_else(|| eyre::eyre!("the grant is missing"))?;
        // Judged long ago, so the timer asks the store once the wall clock is past the deadline.
        let overdue_standing = Standing::Granted {
            renew_by_unix_ms: 1,
            judged_until: tokio::time::Instant::now(),
        };
        runtime.claims.insert(
            "desk".to_string(),
            Standing::Granted {
                renew_by_unix_ms: renew_by,
                judged_until: tokio::time::Instant::now(),
            },
        );
        let app = runtime
            .services
            .get_mut("app")
            .ok_or_else(|| eyre::eyre!("app runtime is missing"))?;
        start_dummy_run(app);
        if let Some(running) = &mut app.running {
            running.resource = Some("desk".to_string());
        }

        // Before the deadline the timer needs no store.
        assert!(!runtime.check_due_grants(&services, &mut events_rx).await);

        // Overdue but uncontested, the grant goes on, and a renewal extends it.
        make_overdue(root.path(), "desk")?;
        runtime.claims.insert("desk".to_string(), overdue_standing);
        assert!(runtime.check_due_grants(&services, &mut events_rx).await);
        assert!(
            runtime
                .claims
                .get("desk")
                .is_some_and(|standing| standing.may_start())
        );
        let renew = ReservationRequest::Renew {
            resource: "desk".to_string(),
            claim: None,
        };
        let renewed = runtime
            .reservation(&services, &mut events_rx, &Caller::Local, renew.clone())
            .await?;
        assert_eq!(renewed.state, ReservationState::Granted);

        // Overdue with a waiter, the timer's judgement makes the session hand it over.
        make_overdue(root.path(), "desk")?;
        runtime.claims.insert("desk".to_string(), overdue_standing);
        store(&other)?.reserve("desk", Request::default())?;
        assert!(runtime.check_due_grants(&services, &mut events_rx).await);
        let app = runtime
            .services
            .get("app")
            .ok_or_else(|| eyre::eyre!("app runtime is missing"))?;
        assert_eq!(app.desired, DesiredState::Disabled);
        assert!(app.running.as_ref().is_some_and(|run| run.stop_requested));
        assert_eq!(runtime.claims.get("desk"), Some(&Standing::Releasing));
        let admitted = runtime.admit(&services, &mut events_rx, "desk", "test".to_string());
        assert_matches!(
            admitted.await,
            Err(CommandRejection::ResourceUnavailable(message)) if message.contains("being handed over")
        );
        let renewed = runtime.reservation(&services, &mut events_rx, &Caller::Local, renew);
        assert_matches!(
            renewed.await,
            Err(CommandRejection::ResourceUnavailable(message)) if message.contains("being handed over")
        );

        // The resource stays while the run is live, and passes on once it exited.
        runtime.give_up_claims(&services, &mut events_rx).await;
        assert_eq!(
            store(&other)?.poll("desk")?.state,
            ReservationState::Waiting { position: 1 }
        );
        let spec = services
            .get("app")
            .map(|service| service.spec.clone())
            .ok_or_else(|| eyre::eyre!("app is missing"))?;
        if let Some(app) = runtime.services.get_mut("app") {
            finish_run(app, &spec, 0);
        }
        runtime.give_up_claims(&services, &mut events_rx).await;
        assert_eq!(runtime.claims.get("desk"), None);
        assert_eq!(
            store(&other)?.poll("desk")?.state,
            ReservationState::Granted
        );
        Ok(())
    }

    /// Only the session's own process or project may control a service that needs a resource,
    /// reserve for the session, or shut it down; other services stay open to everyone.
    #[tokio::test]
    async fn only_the_own_project_controls_tagged_services() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let own_project = Caller::Project(store(&own)?.session_id().to_string());
        let foreign = Caller::Project("someone-else".to_string());
        let harness = harness(
            roster([sleeper("app", Some("desk"))?, sleeper("plain", None)?]),
            own,
        );
        running(&harness, "app").await?;
        running(&harness, "plain").await?;
        let app = "app".to_string();

        // Callers from elsewhere are refused for everything the resource protects.
        for rejection in [
            rejected(harness.control.restart(Caller::Unknown, &app).await)?,
            rejected(harness.control.disable(foreign.clone(), &app).await)?,
            rejected(
                harness
                    .control
                    .reserve(Caller::Unknown, "desk", None, None)
                    .await,
            )?,
            rejected(harness.control.shutdown(foreign.clone()).await)?,
        ] {
            assert_matches!(rejection, CommandRejection::PolicyDenied(_));
        }
        // A client that names no project learns how to name one.
        let unnamed = rejected(harness.control.restart(Caller::Unknown, &app).await)?;
        assert_matches!(
            unnamed,
            CommandRejection::PolicyDenied(message) if message.contains("did not name its project")
        );

        // The own project, the own process, and anyone for an untagged service pass.
        accepted(
            harness
                .control
                .restart(Caller::Unknown, &"plain".into())
                .await,
        )?;
        accepted(harness.control.restart(own_project.clone(), &app).await)?;
        accepted(harness.control.disable(Caller::Local, &app).await)?;
        harness
            .control
            .shutdown(own_project)
            .await
            .map_err(|_| eyre::eyre!("scheduler stopped"))??;
        assert!(harness.shutdown.is_cancelled());
        harness.handle.await??;
        Ok(())
    }

    /// Another project may stop a session that holds, waits for, and runs nothing, even when its
    /// config names a resource; the accepted stop cancels the session before the reply.
    #[tokio::test]
    async fn a_session_that_uses_no_resource_may_be_stopped_from_elsewhere() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let other = registered(&registry, root.path(), "other")?;
        store(&other)?.admit("desk", Request::default())?;
        let own = registered(&registry, root.path(), "own")?;
        let harness = harness(roster([sleeper("app", Some("desk"))?]), own);
        wait_until(&harness.reader, "app", |app| {
            app.desired == Desired::Disabled
        })
        .await?;

        let foreign = Caller::Project("someone-else".to_string());
        harness
            .control
            .shutdown(foreign)
            .await
            .map_err(|_| eyre::eyre!("scheduler stopped"))??;
        assert!(harness.shutdown.is_cancelled());
        harness.handle.await??;
        Ok(())
    }

    /// A restart of every service from another project is refused as a whole when one of them
    /// needs a resource, so none restarts.
    #[tokio::test]
    async fn restart_all_is_refused_before_anything_restarts() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let harness = harness(
            roster([sleeper("plain", None)?, sleeper("app", Some("desk"))?]),
            own,
        );
        running(&harness, "plain").await?;
        running(&harness, "app").await?;

        let rejection = rejected(harness.control.restart_all(Caller::Unknown).await)?;
        assert_matches!(rejection, CommandRejection::PolicyDenied(_));
        let plain = harness
            .reader
            .service("plain")
            .ok_or_else(|| eyre::eyre!("plain disappeared"))?;
        assert_eq!(
            (plain.run_generation, plain.execution),
            (1, Execution::Running)
        );

        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    /// Neither a restart's reload nor a reconcile may give a running service another resource.
    #[tokio::test]
    async fn reloads_refuse_a_resource_change_on_a_live_run() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("micromux.yaml");
        let yaml = |resource: &str| {
            indoc::formatdoc!(
                "
                    version: \"1\"
                    services:
                      app:
                        command: [\"sh\", \"-c\", \"sleep 60\"]
                    {resource}"
            )
        };
        fs::write(&config_path, yaml(""))?;
        let services = services_from_config_path(&config_path)?;
        let harness = spawn_harness(services, Some(reload_config(&config_path)?));
        running(&harness, "app").await?;

        fs::write(&config_path, yaml("    resource: desk\n"))?;
        let restart = rejected(harness.control.restart(Caller::Local, &"app".into()).await)?;
        let reconcile = rejected(harness.control.reconcile_config(Caller::Local, false).await)?;
        for rejection in [restart, reconcile] {
            assert_matches!(
                rejection,
                CommandRejection::ConfigReload(message) if message.contains("disable them first: app")
            );
        }
        let app = harness
            .reader
            .service("app")
            .ok_or_else(|| eyre::eyre!("app disappeared"))?;
        assert_eq!((app.run_generation, app.resource), (1, None));

        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    /// A dynamic clone keeps the resource of the service it was cloned from, only the own project
    /// renews its lease, and a replacement that would bring another resource is refused.
    #[tokio::test]
    async fn dynamic_clones_keep_the_resource_of_their_source() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let harness = spawn_harness_with_session(
            roster([
                sleeper("app", Some("desk"))?,
                sleeper("viewer", Some("display"))?,
            ]),
            None,
            Path::new(".").to_path_buf(),
            enabled_dynamic_policy(Path::new("."))?,
            own,
        );
        running(&harness, "app").await?;

        let mut clone = dynamic_params("clone", &["sh", "-c", "sleep 60"]);
        clone.from_service = Some("app".to_string());
        dynamic_accepted(harness.control.start_dynamic(Caller::Local, clone).await)?;
        let snapshot = running(&harness, "clone").await?;
        assert_eq!(snapshot.resource.as_deref(), Some("desk"));

        // The clone's lease, like the clone, is the own project's to renew.
        let renewal = rejected(
            harness
                .control
                .renew_dynamic(Caller::Unknown, &"clone".into(), 1, None)
                .await,
        )?;
        assert_matches!(renewal, CommandRejection::PolicyDenied(_));

        let mut other = dynamic_params("clone", &["sh", "-c", "sleep 60"]);
        other.from_service = Some("viewer".to_string());
        let rejection = rejected(
            harness
                .control
                .replace_dynamic(Caller::Local, &"clone".into(), 1, other)
                .await,
        )?;
        assert_matches!(
            rejection,
            CommandRejection::InvalidSpec(message) if message.contains("`display`")
        );

        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    /// Applying a reconcile that touches a service that needs a resource is reserved for the
    /// session's own project, while anyone may preview it.
    #[tokio::test]
    async fn only_the_own_project_applies_a_reconcile_of_tagged_services() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let config_path = root.path().join("micromux.yaml");
        let yaml = |command: &str| {
            indoc::formatdoc!(
                "
                    version: \"1\"
                    services:
                      app:
                        command: [\"sh\", \"-c\", \"{command}\"]
                        resource: desk
                "
            )
        };
        fs::write(&config_path, yaml("sleep 60"))?;
        let harness = spawn_harness_with_session(
            services_from_config_path(&config_path)?,
            Some(reload_config(&config_path)?),
            root.path().to_path_buf(),
            DynamicServicesPolicy::default(),
            own,
        );
        running(&harness, "app").await?;

        fs::write(&config_path, yaml("sleep 61"))?;
        let rejection = rejected(
            harness
                .control
                .reconcile_config(Caller::Unknown, false)
                .await,
        )?;
        assert_matches!(rejection, CommandRejection::PolicyDenied(_));
        reconcile_accepted(
            harness
                .control
                .reconcile_config(Caller::Unknown, true)
                .await,
        )?;
        reconcile_accepted(harness.control.reconcile_config(Caller::Local, false).await)?;

        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    /// A service that needs one resource and depends on a service that needs another starts in
    /// the same scheduling pass as its dependency, which takes both resources.
    #[tokio::test]
    async fn admission_follows_a_dependency_chain_within_one_pass() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let mut top = service_config("top", ("sh", &["-c", "sleep 60"]));
        top.resource = Some(spanned_string("display"));
        top.depends_on = vec![config::Dependency {
            name: spanned_string("base"),
            condition: None,
        }];
        let top = Service::new("top", Path::new("."), top)?;
        let harness = harness(
            roster([top, sleeper("base", Some("desk"))?]),
            Arc::clone(&own),
        );

        // Nothing but the initial pass wakes the scheduler, so `top` starts only if that pass
        // admitted `display` after `base` started.
        running(&harness, "base").await?;
        running(&harness, "top").await?;
        // Each grant records how it was taken.
        for (resource, service) in [("desk", "base"), ("display", "top")] {
            let owner = store(&own)?.written_view(resource)?.owner;
            assert_eq!(
                owner.map(|owner| (owner.claim.session_name, owner.claim.reason)),
                Some(("own".to_string(), Some(format!("taken to start {service}"))))
            );
        }

        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    /// A service `app` of session `name` that needs `desk` and appends its lifecycle to `log`:
    /// `start <name>` as it starts, `stop <name>` once its teardown on the stop signal ended, and
    /// `cleaned <name>` once its cleanup, which takes a moment, ended.
    fn logged_app(name: &str, log: &Path, state: &Path) -> eyre::Result<Service> {
        let log = log.display();
        let script = format!(
            "trap 'sleep 0.2; echo stop {name} >> {log}; exit 0' TERM; echo start {name} >> \
             {log}; sleep 60 & wait"
        );
        let mut config = service_config("app", ("sh", &["-c", &script]));
        config.resource = Some(spanned_string("desk"));
        let cleanup = format!("sleep 0.2; echo cleaned {name} >> {log}");
        config.cleanup = Some(config::Cleanup {
            command: (
                spanned_string("sh"),
                vec![spanned_string("-c"), spanned_string(&cleanup)],
            ),
            timeout: Duration::from_secs(10),
        });
        let mut service = Service::new("app", Path::new("."), config)?;
        if let Some(cleanup) = service.spec.cleanup.as_mut() {
            cleanup.files = Some(crate::cleanup::files_in(state, "app"));
        }
        Ok(service)
    }

    /// Waits up to [`HANDOVER`] until `log` has the line `line`, which a service of
    /// [`logged_app`] writes once its trap is in place.
    async fn logged(log: &Path, line: &str) -> eyre::Result<()> {
        let deadline = tokio::time::Instant::now() + HANDOVER;
        while !fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .any(|logged| logged == line)
        {
            eyre::ensure!(
                tokio::time::Instant::now() < deadline,
                "`{line}` never appeared in the log"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    /// A session that held the resource hands it over without touching its completed setup job,
    /// and a fresh reservation later starts its service once granted, but neither reruns the
    /// job, starts a service with `disabled: true`, nor revives a retired clone.
    #[tokio::test]
    async fn a_granted_fresh_reservation_starts_only_what_starts_with_the_session()
    -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let other = registered(&registry, root.path(), "other")?;
        let tagged = |id: &str, kind, startup_mode, command: &str| -> eyre::Result<Service> {
            let mut config = service_config(id, ("sh", &["-c", command]));
            config.kind = kind;
            config.startup_mode = startup_mode;
            config.resource = Some(spanned_string("desk"));
            Ok(Service::new(id, Path::new("."), config)?)
        };
        let harness = spawn_harness_with_session(
            roster([
                sleeper("app", Some("desk"))?,
                tagged(
                    "off",
                    ServiceKind::Service,
                    StartupMode::Disabled,
                    "sleep 60",
                )?,
                tagged("setup", ServiceKind::Job, StartupMode::Enabled, "true")?,
            ]),
            None,
            Path::new(".").to_path_buf(),
            enabled_dynamic_policy(Path::new("."))?,
            Arc::clone(&own),
        );
        running(&harness, "app").await?;
        wait_until(&harness.reader, "setup", |setup| {
            setup.execution == Execution::Completed
        })
        .await?;
        let mut clone = dynamic_params("clone", &["sh", "-c", "sleep 60"]);
        clone.from_service = Some("app".to_string());
        dynamic_accepted(harness.control.start_dynamic(Caller::Local, clone).await)?;
        running(&harness, "clone").await?;
        dynamic_accepted(
            harness
                .control
                .stop_dynamic(Caller::Local, &"clone".into())
                .await,
        )?;

        // The session hands over to a waiter; its completed job keeps its outcome.
        store(&other)?.reserve("desk", Request::default())?;
        release(&harness, "desk").await?;
        held_by(store(&other)?, "desk", Some("other")).await?;
        let snapshot = |id: &str| {
            harness
                .reader
                .service(id)
                .ok_or_else(|| eyre::eyre!("{id} disappeared"))
        };
        assert_eq!(snapshot("app")?.desired, Desired::Disabled);
        let setup = snapshot("setup")?;
        assert_eq!(
            (setup.desired, setup.execution, setup.run_generation),
            (Desired::Enabled, Execution::Completed, 1)
        );

        // A fresh reservation queues behind the holder and starts `app` once granted.
        let reserved = harness
            .control
            .reserve(Caller::Local, "desk", None, None)
            .await
            .map_err(|_| eyre::eyre!("scheduler stopped"))?
            .map_err(|rejection| eyre::eyre!("unexpected rejection: {rejection}"))?;
        assert_eq!(reserved.state, ReservationState::Waiting { position: 1 });
        store(&other)?.remove("desk")?;
        let app = wait_within(&harness.reader, "app", HANDOVER, |app| {
            app.execution == Execution::Running
        })
        .await?;
        assert_eq!(app.run_generation, 2);
        let setup = snapshot("setup")?;
        assert_eq!(
            (setup.execution, setup.run_generation),
            (Execution::Completed, 1)
        );
        let off = snapshot("off")?;
        assert_eq!((off.desired, off.run_generation), (Desired::Disabled, 0));
        assert!(snapshot("clone")?.retired.is_some());

        stop(harness).await
    }

    /// A holder that stops gracefully hands the resource to the session that waits for it only
    /// once its service stopped and its cleanup ended, and the successor's service starts on its
    /// own.
    #[tokio::test]
    async fn a_stopping_holder_hands_over_after_its_cleanup() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let log = root.path().join("log");
        let session = |name: &str| -> eyre::Result<Harness> {
            let state = root.path().join(format!("{name}-state"));
            fs::create_dir_all(&state)?;
            Ok(harness(
                roster([logged_app(name, &log, &state)?]),
                registered(&registry, root.path(), name)?,
            ))
        };
        let one = session("one")?;
        logged(&log, "start one").await?;
        let two = session("two")?;
        wait_until(&two.reader, "app", |app| app.desired == Desired::Disabled).await?;
        accepted(two.control.enable(Caller::Local, &"app".into()).await)?;

        stop(one).await?;
        logged(&log, "start two").await?;
        let lines = fs::read_to_string(&log)?;
        assert_eq!(
            lines.lines().collect::<Vec<_>>(),
            ["start one", "stop one", "cleaned one", "start two"]
        );
        stop(two).await
    }

    /// A start that waits for its resource still shows when its dependencies became ready, so a
    /// wait for it does not report a dependency failure that no longer holds.
    #[tokio::test]
    async fn a_queued_start_shows_its_dependencies_ready() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let other = registered(&registry, root.path(), "other")?;
        store(&other)?.admit("desk", Request::default())?;
        let own = registered(&registry, root.path(), "own")?;
        let mut app = service_config("app", ("sh", &["-c", "sleep 60"]));
        app.resource = Some(spanned_string("desk"));
        app.depends_on = vec![config::Dependency {
            name: spanned_string("db"),
            condition: None,
        }];
        let app = Service::new("app", Path::new("."), app)?;
        let mut db = service_config("db", ("sh", &["-c", "sleep 60"]));
        db.startup_mode = StartupMode::Disabled;
        let db = Service::new("db", Path::new("."), db)?;
        let harness = harness(roster([app, db]), own);

        // `app` queues while its dependency is disabled, which it cannot start past.
        wait_until(&harness.reader, "app", |app| {
            app.dependency_failure.is_some()
        })
        .await?;
        accepted(harness.control.enable(Caller::Local, &"app".into()).await)?;
        wait_until(&harness.reader, "app", |app| app.waiting_for_resource).await?;

        // Once `db` runs, `app` only waits for its turn.
        accepted(harness.control.enable(Caller::Local, &"db".into()).await)?;
        running(&harness, "db").await?;
        let app = wait_until(&harness.reader, "app", |app| {
            app.dependency_failure.is_none() && app.execution == Execution::Pending
        })
        .await?;
        assert!(app.waiting_for_resource);
        assert_eq!(app.run_generation, 0);
        stop(harness).await
    }

    /// A holder hands the resource over to two queued sessions in queue order, and each successor
    /// starts the service it enabled before its turn on its own, only once the previous holder's
    /// service stopped and its cleanup ended.
    #[tokio::test]
    async fn a_holder_hands_over_to_queued_sessions_in_order() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let log = root.path().join("log");
        let session = |name: &str| -> eyre::Result<Harness> {
            let state = root.path().join(format!("{name}-state"));
            fs::create_dir_all(&state)?;
            Ok(harness(
                roster([logged_app(name, &log, &state)?]),
                registered(&registry, root.path(), name)?,
            ))
        };
        let one = session("one")?;
        running(&one, "app").await?;

        // The others start while `one` holds the resource, so their `app` is disabled; enabling
        // it queues them, `two` first.
        let two = session("two")?;
        let three = session("three")?;
        for queued in [&two, &three] {
            wait_until(&queued.reader, "app", |app| {
                app.desired == Desired::Disabled
            })
            .await?;
            accepted(queued.control.enable(Caller::Local, &"app".into()).await)?;
            wait_until(&queued.reader, "app", |app| app.waiting_for_resource).await?;
        }

        // Each release passes the resource to the head of the queue, whose `app` starts with no
        // further command, while the session behind it keeps waiting.
        logged(&log, "start one").await?;
        release(&one, "desk").await?;
        logged(&log, "start two").await?;
        let waiting = three
            .reader
            .service("app")
            .map(|app| app.waiting_for_resource);
        assert_eq!(waiting, Some(true));
        release(&two, "desk").await?;
        logged(&log, "start three").await?;

        // Every successor started only after its predecessor's teardown and cleanup ended.
        let lines = fs::read_to_string(&log)?;
        assert_eq!(
            lines.lines().collect::<Vec<_>>(),
            [
                "start one",
                "stop one",
                "cleaned one",
                "start two",
                "stop two",
                "cleaned two",
                "start three"
            ]
        );

        for harness in [one, two, three] {
            stop(harness).await?;
        }
        Ok(())
    }

    /// A fresh reservation requests a start of the configured services that need the resource
    /// and start with the session, so neither one with `disabled: true`, a manual job, nor a job
    /// whose run finished; a repeated reservation only renews, and one that would start nothing
    /// is refused.
    #[tokio::test]
    async fn a_fresh_reservation_requests_what_starts_with_the_session() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let other = registered(&registry, root.path(), "other")?;
        store(&other)?.admit("desk", Request::default())?;
        let own = registered(&registry, root.path(), "own")?;
        let tagged = |id: &str, kind, startup_mode, resource: &str| -> eyre::Result<Service> {
            let mut config = service_config(id, ("sh", &["-c", "sleep 60"]));
            config.kind = kind;
            config.startup_mode = startup_mode;
            config.resource = Some(spanned_string(resource));
            Ok(Service::new(id, Path::new("."), config)?)
        };
        let services = roster([
            sleeper("app", Some("desk"))?,
            tagged("off", ServiceKind::Service, StartupMode::Disabled, "desk")?,
            tagged("setup", ServiceKind::Job, StartupMode::Enabled, "desk")?,
            tagged("manual", ServiceKind::Job, StartupMode::Manual, "desk")?,
            tagged("seed", ServiceKind::Job, StartupMode::Enabled, "printer")?,
        ]);
        let (mut runtime, mut events_rx) = unscheduled(&services, &own);
        // `app` was refused at startup, and both jobs on `setup` and `printer` ran to completion
        // before the session was disabled.
        for (id, runtime) in &mut runtime.services {
            match id.as_str() {
                "app" => runtime.disable(),
                "setup" | "seed" => {
                    runtime.last_exit_code = Some(0);
                    runtime.state = State::Exited { exit_code: 0 };
                    runtime.disable();
                }
                _ => {}
            }
        }
        let reserve = |resource: &str| ReservationRequest::Reserve {
            resource: resource.to_string(),
            estimate_secs: Some(600),
            reason: Some("demo".to_string()),
        };

        // A fresh reservation queues and requests only `app`'s start; the finished job is enabled
        // again with its outcome kept.
        let reply = runtime
            .reservation(&services, &mut events_rx, &Caller::Local, reserve("desk"))
            .await?;
        assert_eq!(reply.state, ReservationState::Waiting { position: 1 });
        let pending = |runtime: &SchedulerRuntime, id: &str| {
            let service = services.get(id)?;
            let state = runtime.services.get(id)?;
            Some((state.desired, schedule::has_pending_start(service, state)))
        };
        assert_eq!(
            pending(&runtime, "app"),
            Some((DesiredState::Enabled, true))
        );
        assert_eq!(
            pending(&runtime, "off"),
            Some((DesiredState::Disabled, false))
        );
        assert_eq!(
            pending(&runtime, "setup"),
            Some((DesiredState::Enabled, false))
        );
        assert_eq!(
            pending(&runtime, "manual"),
            Some((DesiredState::Enabled, false))
        );

        // A repeated reservation renews the same request and leaves a service disabled during
        // the turn alone.
        if let Some(app) = runtime.services.get_mut("app") {
            app.disable();
        }
        let again = runtime
            .reservation(&services, &mut events_rx, &Caller::Local, reserve("desk"))
            .await?;
        assert_eq!(again.claim, reply.claim);
        assert_eq!(
            pending(&runtime, "app"),
            Some((DesiredState::Disabled, false))
        );

        // A disabled job whose failed run its policy retries is work to start.
        if let Some(seed) = runtime.services.get_mut("seed") {
            seed.last_exit_code = Some(1);
        }
        let mut retried = services.clone();
        if let Some(seed) = retried.get_mut("seed") {
            seed.spec.restart = crate::RestartPolicy::OnFailure { max_attempts: None };
        }
        assert_eq!(runtime.reservation_group(&retried, "printer")?, ["seed"]);
        if let Some(seed) = runtime.services.get_mut("seed") {
            seed.last_exit_code = Some(0);
        }

        // A reservation that would start nothing is refused and claims nothing.
        for resource in ["printer", "display"] {
            let refused = runtime
                .reservation(&services, &mut events_rx, &Caller::Local, reserve(resource))
                .await;
            assert_matches!(
                refused,
                Err(CommandRejection::InvalidState(message)) if message.contains("start nothing")
            );
            assert_eq!(
                store(&own)?.status(resource)?.state,
                ReservationState::Released
            );
        }
        Ok(())
    }

    /// Disabling one of two queued services keeps the request, and disabling the last one gives
    /// it up, also once the store promoted it but the session has not noticed yet, so the
    /// service never starts and the next session gets the resource.
    #[tokio::test]
    async fn disabling_the_last_queued_start_gives_the_request_up() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let other = registered(&registry, root.path(), "other")?;
        store(&other)?.admit("desk", Request::default())?;
        let own = registered(&registry, root.path(), "own")?;
        let third = registered(&registry, root.path(), "third")?;
        let services = roster([
            sleeper("app", Some("desk"))?,
            sleeper("helper", Some("desk"))?,
        ]);
        let (mut runtime, mut events_rx) = unscheduled(&services, &own);
        runtime
            .queue_for(&services, &mut events_rx, "desk", "test".to_string())
            .await?;
        store(&third)?.reserve("desk", Request::default())?;
        let waiters = || -> eyre::Result<Vec<String>> {
            Ok(store(&other)?
                .written_view("desk")?
                .waiters
                .into_iter()
                .map(|claim| claim.session_name)
                .collect())
        };

        // `app` still waits, so the request stays.
        accepted(Ok(runtime.apply_disable(
            &services,
            &Caller::Local,
            &"helper".into(),
        )))?;
        while runtime.start_ready(&services, &mut events_rx).await {}
        assert_eq!(waiters()?, ["own", "third"]);
        assert!(
            runtime
                .services
                .get("app")
                .is_some_and(|app| app.waiting_for_resource)
        );

        // The holder lets go, and the store promotes the request before the session polls.
        store(&other)?.remove("desk")?;
        let owner = store(&other)?.written_view("desk")?.owner;
        assert_eq!(
            owner.map(|owner| owner.claim.session_name),
            Some("own".to_string())
        );

        // Disabling the last start gives the promoted request up before anything spawned.
        accepted(Ok(runtime.apply_disable(
            &services,
            &Caller::Local,
            &"app".into(),
        )))?;
        while runtime.start_ready(&services, &mut events_rx).await {}
        assert!(
            runtime
                .services
                .values()
                .all(|app| app.last_run_id.is_none())
        );
        assert_eq!(runtime.claims.get("desk"), None);
        let owner = store(&other)?.written_view("desk")?.owner;
        assert_eq!(
            owner.map(|owner| owner.claim.session_name),
            Some("third".to_string())
        );
        Ok(())
    }

    /// A disable that waits for the scheduler while its poll notices the grant applies before the
    /// grant starts anything, so the service never spawns and the request is given up.
    #[tokio::test]
    async fn a_disable_waiting_when_the_grant_arrives_prevents_the_start() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let other = registered(&registry, root.path(), "other")?;
        store(&other)?.admit("desk", Request::default())?;
        let own = registered(&registry, root.path(), "own")?;
        let third = registered(&registry, root.path(), "third")?;
        let own = harness(roster([sleeper("app", Some("desk"))?]), own);
        wait_until(&own.reader, "app", |app| app.desired == Desired::Disabled).await?;
        accepted(own.control.enable(Caller::Local, &"app".into()).await)?;
        store(&third)?.reserve("desk", Request::default())?;

        // Holding the registry lock, the holder's claim vanishes from the file, so the next
        // transaction promotes the session; its poll then waits for the lock.
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.path().join("registry/registry.lock"))?;
        lock.lock()?;
        let path = root.path().join("registry/resources/desk.json");
        let mut file: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        if let Some(object) = file.as_object_mut() {
            object.remove("owner");
        }
        fs::write(&path, serde_json::to_vec(&file)?)?;
        tokio::time::sleep(POLL_INTERVAL + Duration::from_millis(500)).await;

        // The disable reaches the scheduler while the poll still waits for the store.
        let control = own.control.clone();
        let disable =
            tokio::spawn(async move { control.disable(Caller::Local, &"app".into()).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        lock.unlock()?;
        accepted(disable.await?)?;

        let app = own
            .reader
            .service("app")
            .ok_or_else(|| eyre::eyre!("app disappeared"))?;
        assert_eq!((app.desired, app.run_generation), (Desired::Disabled, 0));
        held_by(store(&other)?, "desk", Some("third")).await?;
        stop(own).await
    }

    /// A scheduling pass starts what is ready before it takes a resource and ends at that store
    /// transaction, so a disable that arrives meanwhile applies before a later pass starts the
    /// service the resource was taken for, and the unneeded grant is given up.
    #[tokio::test]
    async fn a_pass_starts_nothing_after_taking_a_resource() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        // The session already holds `app`'s resource, and `first` needs one it takes in the pass.
        let services = roster([
            sleeper("first", Some("gpu"))?,
            sleeper("app", Some("desk"))?,
        ]);
        let (mut runtime, mut events_rx) = unscheduled(&services, &own);
        runtime
            .admit(&services, &mut events_rx, "desk", "test".to_string())
            .await?;
        let spawned = |runtime: &SchedulerRuntime, id: &str| {
            runtime
                .services
                .get(id)
                .is_some_and(|service| service.last_run_id.is_some() || service.running.is_some())
        };

        // The pass starts `app`, then ends at taking `gpu` for `first`.
        assert!(runtime.start_ready(&services, &mut events_rx).await);
        assert!(spawned(&runtime, "app"));
        assert!(!spawned(&runtime, "first"));
        assert!(runtime.claims.contains_key("gpu"));

        // The disable that arrived during the transaction applies before the next pass.
        accepted(Ok(runtime.apply_disable(
            &services,
            &Caller::Local,
            &"first".into(),
        )))?;
        while runtime.start_ready(&services, &mut events_rx).await {}
        assert!(!spawned(&runtime, "first"));
        assert_eq!(runtime.claims.get("gpu"), None);
        runtime.cancel_all_running();
        Ok(())
    }

    /// A restart of everything handled right after an enable that queued, before any pass,
    /// leaves the queued start waiting and restarts the rest.
    #[tokio::test]
    async fn restart_all_leaves_a_start_queued_in_the_same_batch_waiting() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let other = registered(&registry, root.path(), "other")?;
        store(&other)?.admit("desk", Request::default())?;
        let own = registered(&registry, root.path(), "own")?;
        let mut services = roster([sleeper("db", None)?, sleeper("app", Some("desk"))?]);
        let (mut runtime, mut events_rx) = unscheduled(&services, &own);

        accepted(Ok(runtime
            .apply_enable(&mut services, &mut events_rx, &Caller::Local, &"app".into())
            .await))?;
        let restarted = accepted(Ok(runtime
            .apply_restart_all(&mut services, &mut events_rx, &Caller::Local)
            .await))?;
        assert_eq!(
            restarted
                .iter()
                .map(|ack| ack.service.as_str())
                .collect::<Vec<_>>(),
            ["db"]
        );
        assert_eq!(runtime.claims.get("desk"), Some(&Standing::Waiting));
        Ok(())
    }

    /// A pass that ends at taking a resource still visits every service first, so the reply to a
    /// command, sent after that pass, shows a dependent past it with its dependency failure
    /// cleared, and the pass after the dependency's start admits it.
    #[tokio::test]
    async fn a_reply_sees_every_dependent_although_the_pass_takes_a_resource() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let on_db = |id: &str, resource: Option<&str>| -> eyre::Result<Service> {
            let mut config = service_config(id, ("sh", &["-c", "sleep 60"]));
            config.resource = resource.map(spanned_string);
            config.depends_on = vec![config::Dependency {
                name: spanned_string("db"),
                condition: None,
            }];
            Ok(Service::new(id, Path::new("."), config)?)
        };
        let mut db = service_config("db", ("sh", &["-c", "sleep 60"]));
        db.startup_mode = StartupMode::Disabled;
        // `cache` comes before `api` and needs a free resource the pass takes after `db` started.
        let mut services = roster([
            Service::new("db", Path::new("."), db)?,
            on_db("cache", Some("gpu"))?,
            on_db("api", None)?,
        ]);
        let (mut runtime, mut events_rx) = unscheduled(&services, &own);
        while runtime.start_ready(&services, &mut events_rx).await {}
        let api_failure = |runtime: &SchedulerRuntime| {
            runtime
                .services
                .get("api")
                .and_then(|api| api.dependency_failure.clone())
        };
        assert!(api_failure(&runtime).is_some());

        // The one pass after `enable db`, which a reply follows, admits `db`.
        accepted(Ok(runtime
            .apply_enable(&mut services, &mut events_rx, &Caller::Local, &"db".into())
            .await))?;
        runtime.start_ready(&services, &mut events_rx).await;
        let cleared = api_failure(&runtime);
        // The pass after `db` started ends at taking `gpu` for `cache`, and admits `api` past it.
        loop {
            let event = timeout(Duration::from_secs(10), events_rx.recv())
                .await?
                .ok_or_else(|| eyre::eyre!("the scheduler's queue closed"))?;
            let started =
                matches!(&event, ProcessEvent::Started { service_id, .. } if service_id == "db");
            runtime.handle_event(&services, event);
            if started {
                break;
            }
        }
        let took = runtime.start_ready(&services, &mut events_rx).await;

        assert_eq!(cleared, None);
        assert!(took, "the pass did not take the resource");
        assert!(
            runtime
                .services
                .get("api")
                .is_some_and(|api| api.running.is_some()),
            "the pass that took the resource did not admit `api` past it"
        );
        runtime.cancel_all_running();
        Ok(())
    }

    /// Disabling the last service of a holder stops it and gives the resource up once its run
    /// ended, though nobody waits.
    #[tokio::test]
    async fn disabling_the_last_service_of_a_holder_gives_the_resource_up() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let harness = harness(roster([sleeper("app", Some("desk"))?]), Arc::clone(&own));
        running(&harness, "app").await?;
        held_by(store(&own)?, "desk", Some("own")).await?;

        accepted(harness.control.disable(Caller::Local, &"app".into()).await)?;
        held_by(store(&own)?, "desk", None).await?;
        stop(harness).await
    }

    /// Releasing while nobody waits keeps the same claim and run, a clone included; a session that
    /// queues later makes the holder hand the resource over within seconds, long before the
    /// grant's deadline, and its service starts on its own.
    #[tokio::test]
    async fn an_uncontested_release_keeps_the_run_until_someone_queues() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let holder = spawn_harness_with_session(
            roster([sleeper("app", Some("desk"))?]),
            None,
            Path::new(".").to_path_buf(),
            enabled_dynamic_policy(Path::new("."))?,
            Arc::clone(&own),
        );
        let app = running(&holder, "app").await?;
        let mut clone = dynamic_params("clone", &["sh", "-c", "sleep 60"]);
        clone.from_service = Some("app".to_string());
        dynamic_accepted(holder.control.start_dynamic(Caller::Local, clone).await)?;
        let clone = running(&holder, "clone").await?;
        let granted = store(&own)?.status("desk")?;

        // The release leaves the same claim, processes and run generations, and makes the grant
        // due now.
        let released = release(&holder, "desk").await?;
        assert_eq!(released.state, ReservationState::Granted);
        assert_eq!(released.claim, granted.claim);
        let due = released
            .own_claim()
            .map(|claim| claim.renew_by_unix_ms)
            .ok_or_else(|| eyre::eyre!("the grant is gone"))?;
        assert!(due <= unix_now_ms().unwrap_or_default());
        tokio::time::sleep(POLL_INTERVAL * 2).await;
        for before in [&app, &clone] {
            let after = holder
                .reader
                .service(&before.id)
                .ok_or_else(|| eyre::eyre!("{} disappeared", before.id))?;
            assert_eq!(
                (after.execution, after.pid, after.run_generation),
                (Execution::Running, before.pid, before.run_generation)
            );
        }

        // Another session queues by enabling its own copy, and gets the resource after the
        // holder stopped both its runs.
        let queued = harness(
            roster([sleeper("app", Some("desk"))?]),
            registered(&registry, root.path(), "other")?,
        );
        wait_until(&queued.reader, "app", |app| {
            app.desired == Desired::Disabled
        })
        .await?;
        accepted(queued.control.enable(Caller::Local, &"app".into()).await)?;
        wait_within(&queued.reader, "app", HANDOVER, |app| {
            app.execution == Execution::Running
        })
        .await?;
        for id in ["app", "clone"] {
            let stopped = holder
                .reader
                .service(id)
                .ok_or_else(|| eyre::eyre!("{id} disappeared"))?;
            assert_eq!((stopped.desired, stopped.pid), (Desired::Disabled, None));
        }

        stop(holder).await?;
        stop(queued).await
    }

    /// A waiter that is gone, dead, or expired before the yielded holder's check leaves the run
    /// alone; once a live waiter makes the holder hand over, the hand-over completes even when
    /// that waiter cancels, and the resource ends up free.
    #[tokio::test]
    async fn only_a_live_waiter_at_the_check_makes_a_yielded_holder_hand_over() -> eyre::Result<()>
    {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let own = registered(&registry, root.path(), "own")?;
        let other = registered(&registry, root.path(), "other")?;
        let services = roster([sleeper("app", Some("desk"))?]);
        let (mut runtime, mut events_rx) = unscheduled(&services, &own);
        store(&own)?.admit("desk", Request::default())?;
        runtime.claims.insert(
            "desk".to_string(),
            Standing::Granted {
                renew_by_unix_ms: u64::MAX,
                judged_until: tokio::time::Instant::now(),
            },
        );
        let app = runtime
            .services
            .get_mut("app")
            .ok_or_else(|| eyre::eyre!("app runtime is missing"))?;
        start_dummy_run(app);
        if let Some(running) = &mut app.running {
            running.resource = Some("desk".to_string());
        }
        let release = ReservationRequest::Release {
            resource: "desk".to_string(),
        };
        let released = runtime
            .reservation(&services, &mut events_rx, &Caller::Local, release)
            .await?;
        assert_eq!(released.state, ReservationState::Granted);
        // Each check below asks the store, as one does past the last judgement.
        let overdue = Standing::Granted {
            renew_by_unix_ms: 1,
            judged_until: tokio::time::Instant::now(),
        };
        let stopping = |runtime: &SchedulerRuntime| {
            runtime
                .services
                .get("app")
                .is_some_and(|app| app.desired == DesiredState::Disabled)
        };

        // A waiter that cancelled before the check
        store(&other)?.reserve("desk", Request::default())?;
        store(&other)?.remove("desk")?;
        runtime.claims.insert("desk".to_string(), overdue);
        runtime.check_due_grants(&services, &mut events_rx).await;
        assert!(!stopping(&runtime));

        // A waiter whose session is gone
        let ghost = crate::session::ResourceStore::new(
            &registry,
            crate::session::Holder {
                session_id: "0123456789abcdef".to_string(),
                instance: "gone".to_string(),
                session_name: "ghost".to_string(),
                config_path: "/projects/ghost/micromux.yaml".to_string(),
            },
        )?;
        ghost.reserve("desk", Request::default())?;
        runtime.claims.insert("desk".to_string(), overdue);
        runtime.check_due_grants(&services, &mut events_rx).await;
        assert!(!stopping(&runtime));

        // A waiter whose request expired
        store(&other)?.reserve("desk", Request::default())?;
        let path = root.path().join("registry/resources/desk.json");
        let mut file: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        if let Some(renew_by) = file.pointer_mut("/waiters/0/renew_by_unix_ms") {
            *renew_by = serde_json::json!(1);
        }
        fs::write(&path, serde_json::to_vec(&file)?)?;
        runtime.claims.insert("desk".to_string(), overdue);
        runtime.check_due_grants(&services, &mut events_rx).await;
        assert!(!stopping(&runtime));
        assert_eq!(store(&other)?.written_view("desk")?.waiters, Vec::new());

        // A live waiter starts the hand-over, which its cancellation does not stop.
        store(&other)?.reserve("desk", Request::default())?;
        runtime.claims.insert("desk".to_string(), overdue);
        runtime.check_due_grants(&services, &mut events_rx).await;
        assert!(stopping(&runtime));
        assert_eq!(runtime.claims.get("desk"), Some(&Standing::Releasing));
        store(&other)?.remove("desk")?;
        let spec = services
            .get("app")
            .map(|service| service.spec.clone())
            .ok_or_else(|| eyre::eyre!("app is missing"))?;
        if let Some(app) = runtime.services.get_mut("app") {
            finish_run(app, &spec, 0);
        }
        runtime.poll_reservations(&services, &mut events_rx).await;
        assert_eq!(runtime.claims.get("desk"), None);
        assert_eq!(
            store(&other)?.written_view("desk")?,
            crate::session::ResourceView {
                name: "desk".to_string(),
                owner: None,
                waiters: Vec::new(),
            }
        );
        Ok(())
    }

    /// A stopping session gives its queued requests and unused grants up before its services
    /// stop, so no holder hands a resource over to it, and keeps a grant a live run needs.
    #[tokio::test]
    async fn a_stopping_session_gives_idle_claims_up_first() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry = crate::PortRegistry::at(root.path().join("registry"));
        let other = registered(&registry, root.path(), "other")?;
        store(&other)?.admit("desk", Request::default())?;
        let own = registered(&registry, root.path(), "own")?;
        let services = roster([
            sleeper("app", Some("desk"))?,
            sleeper("viewer", Some("display"))?,
        ]);
        let (mut runtime, mut events_rx) = unscheduled(&services, &own);
        runtime
            .queue_for(&services, &mut events_rx, "desk", "test".to_string())
            .await?;
        runtime
            .admit(&services, &mut events_rx, "display", "test".to_string())
            .await?;
        let viewer = runtime
            .services
            .get_mut("viewer")
            .ok_or_else(|| eyre::eyre!("viewer runtime is missing"))?;
        start_dummy_run(viewer);
        if let Some(running) = &mut viewer.running {
            running.resource = Some("display".to_string());
        }

        runtime.remove_idle_claims_on_stop().await;
        assert_eq!(store(&other)?.written_view("desk")?.waiters, Vec::new());
        let display = store(&own)?.written_view("display")?.owner;
        assert_eq!(
            display.map(|owner| owner.claim.session_name),
            Some("own".to_string())
        );
        Ok(())
    }

    /// A dependency that starts and exits while the scheduling pass that admitted it waits for
    /// the reservation store still starts its dependent, though the pass changed nothing in the
    /// store and leaves the scheduler to pick its next wake from the queued exit.
    #[tokio::test]
    async fn a_start_taken_in_by_a_store_await_gets_its_scan_first() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let registry_dir = root.path().join("registry");
        let own = registered(&crate::PortRegistry::at(&registry_dir), root.path(), "own")?;
        let go = root.path().join("go");
        // `holder` needs `desk` until it completes, which admits `blip`, which exits at once,
        // and `app` waits for `blip` to start.
        // A descendant keeps `blip`'s terminal open for a while, so its reader ends after its
        // exit, and the exit is the first run event the scheduler takes after the start.
        let script = format!("while [ ! -e {} ]; do sleep 0.05; done", go.display());
        let mut holder = service_config("holder", ("sh", &["-c", &script]));
        holder.resource = Some(spanned_string("desk"));
        let mut blip = service_config("blip", ("sh", &["-c", "trap '' HUP; sleep 2 & exit 0"]));
        blip.depends_on = vec![depends_on(
            "holder",
            config::DependencyCondition::CompletedSuccessfully,
        )];
        let mut app = service_config("app", ("sh", &["-c", "sleep 60"]));
        app.depends_on = vec![depends_on("blip", config::DependencyCondition::Started)];
        let harness = harness(
            roster([
                Service::new("holder", Path::new("."), holder)?,
                Service::new("blip", Path::new("."), blip)?,
                Service::new("app", Path::new("."), app)?,
            ]),
            Arc::clone(&own),
        );
        running(&harness, "holder").await?;
        held_by(store(&own)?, "desk", Some("own")).await?;

        // With the registry locked, the pass after `holder` completed admits `blip`, then waits
        // the lock's timeout out to give `desk` up, meanwhile taking in `blip`'s start but not
        // its exit, and ends having changed nothing.
        let registry_lock = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(registry_dir.join("registry.lock"))?;
        registry_lock.lock()?;
        fs::write(&go, "")?;
        // The owed scan runs as soon as that pass ended, about five seconds from now, not at the
        // reservation poll two seconds later, after which the next try times out first.
        let started = wait_within(&harness.reader, "app", Duration::from_secs(9), |app| {
            app.execution == Execution::Running
        })
        .await;
        drop(registry_lock);

        started?;
        stop(harness).await
    }
}

/// A run's task launches it, so a launch that is slow or stuck holds up nothing else, and a run's
/// start counts for its dependents only while that run is still wanted.
mod launches {
    use super::*;
    use similar_asserts::assert_eq;

    fn roster(services: impl IntoIterator<Item = Service>) -> ServiceMap {
        services
            .into_iter()
            .map(|service| (service.id.clone(), service))
            .collect()
    }

    fn sleeper(id: &str) -> eyre::Result<Service> {
        Ok(Service::new(
            id,
            Path::new("."),
            service_config(id, ("sh", &["-c", "sleep 60"])),
        )?)
    }

    /// A service that writes its pid to `pid_file`, then sleeps, and stops within a short grace.
    fn recorded(id: &str, pid_file: &Path) -> eyre::Result<Service> {
        let script = format!("echo $$ > {}; exec sleep 60", pid_file.display());
        let mut config = service_config(id, ("sh", &["-c", &script]));
        config.stop_grace_period.inner = Duration::from_millis(100);
        Ok(Service::new(id, Path::new("."), config)?)
    }

    /// `app`, which waits for `dependency` to start.
    fn started_dependent(dependency: &str) -> eyre::Result<Service> {
        let mut app = service_config("app", ("sh", &["-c", "sleep 60"]));
        app.depends_on = vec![depends_on(dependency, config::DependencyCondition::Started)];
        Ok(Service::new("app", Path::new("."), app)?)
    }

    /// Waits for the pid that a process writes to `path`.
    async fn pid_in(path: &Path) -> eyre::Result<i32> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pid) = fs::read_to_string(path)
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

    /// A scheduler of `services` that a test drives by hand, with the receiver of its process
    /// events.
    fn scheduler(
        services: &ServiceMap,
    ) -> (SchedulerRuntime, mpsc::UnboundedReceiver<ProcessEvent>) {
        let (_reader, writer) = crate::model::new(crate::initial_model_entries(services));
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (test_events_tx, _test_events_rx) = mpsc::channel(16);
        let runtime = SchedulerRuntime::new(
            services,
            SchedulerResources {
                reload_config: None,
                events_tx,
                test_events: TestEventSink::new(test_events_tx),
                writer,
                shutdown: CancellationToken::new(),
                config_dir: PathBuf::new(),
                session_env_files: crate::SessionEnvFiles::default(),
                dynamic_policy: DynamicServicesPolicy::default(),
                session: std::sync::Arc::new(crate::session::SessionContext::unconfigured()),
                session_status: unrouted_session_status(),
                default_log_retention: crate::LogRetention::default(),
                default_log_display: crate::LogDisplay::default(),
            },
        );
        (runtime, events_rx)
    }

    /// Takes the scheduler's process events until one of `id` that `matches` accepts was handled.
    async fn handle_until(
        runtime: &mut SchedulerRuntime,
        services: &ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
        id: &str,
        matches: impl Fn(&ProcessEvent) -> bool,
    ) -> eyre::Result<()> {
        loop {
            let event = timeout(Duration::from_secs(10), events_rx.recv())
                .await?
                .ok_or_else(|| eyre::eyre!("the scheduler's queue closed"))?;
            let found = event.service_id() == id && matches(&event);
            runtime.handle_event(services, event);
            if found {
                return Ok(());
            }
        }
    }

    /// While one launch is stuck, on a runtime with a single blocking thread, other services
    /// start, exit and stop, commands get their replies, and the session stops within its drain,
    /// after which the stuck launch's process is gone once the launch ends.
    #[test]
    fn a_stalled_launch_holds_up_nothing_else() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("stalled");
        let mut blip = service_config("blip", ("sh", &["-c", "sleep 0.2"]));
        blip.startup_mode = StartupMode::Disabled;
        let mut other = service_config("other", ("sh", &["-c", "sleep 60"]));
        other.startup_mode = StartupMode::Disabled;
        let services = roster([
            recorded("stalled", &pid_file)?,
            Service::new("blip", Path::new("."), blip)?,
            Service::new("other", Path::new("."), other)?,
        ]);
        let stall = pty::stalls::stall("stalled", pty::stalls::Stage::Spawned);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()?;
        let pid = runtime.block_on(async {
            let harness = spawn_harness(services, None);
            // The stuck launch spawned its process already, as during a slow `exec`.
            let pid = pid_in(&pid_file).await?;

            for id in ["other", "blip"] {
                let enabled = timeout(
                    Duration::from_secs(5),
                    harness.control.enable(Caller::Local, &id.into()),
                )
                .await
                .map_err(|_| eyre::eyre!("a command waited for a stuck launch"))?;
                accepted(enabled)?;
            }
            wait_until(&harness.reader, "other", |snapshot| {
                snapshot.execution == Execution::Running
            })
            .await?;
            wait_until(&harness.reader, "blip", |snapshot| {
                snapshot.last_exit_code == Some(0)
            })
            .await?;
            accepted(
                timeout(
                    Duration::from_secs(5),
                    harness.control.disable(Caller::Local, &"other".into()),
                )
                .await?,
            )?;
            wait_until(&harness.reader, "other", |snapshot| {
                snapshot.execution == Execution::Exited
            })
            .await?;
            assert_eq!(
                harness
                    .reader
                    .service("stalled")
                    .map(|snapshot| snapshot.execution),
                Some(Execution::Starting)
            );

            // The drain grants the stuck run its stop grace plus fixed margins, about six
            // seconds here.
            harness.shutdown.cancel();
            timeout(Duration::from_secs(10), harness.handle)
                .await
                .map_err(|_| eyre::eyre!("the session did not stop during a stuck launch"))???;
            // No run's task outlives the scheduler, though the runtime keeps running.
            let metrics = tokio::runtime::Handle::current().metrics();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while metrics.num_alive_tasks() > 0 && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(metrics.num_alive_tasks(), 0);
            eyre::Ok(pid)
        })?;
        drop(runtime);

        // The launch gets through only after its run's task is gone, so its process has no
        // owner left but the reaper.
        drop(stall);
        assert!(
            wait_reaped(pid),
            "the stuck launch's process {pid} outlived its run"
        );
        Ok(())
    }

    /// Waits up to `limit` for an event of `id` that `predicate` accepts.
    async fn wait_for_event(
        reader: &crate::model::SessionModelReader,
        id: &str,
        limit: Duration,
        mut predicate: impl FnMut(&ServiceEvent) -> bool,
    ) -> eyre::Result<ServiceEvent> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if let Some(event) = reader
                .events(id, None, None)
                .0
                .into_iter()
                .find(&mut predicate)
            {
                return Ok(event);
            }
            eyre::ensure!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for an event of `{id}`"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A launch that outlasts its deadline fails at once, while its run keeps its slot and the
    /// process the launch started late, and once the launch gets through, the run kills and reaps
    /// that process and closes with the failed start's backoff.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_launch_past_its_deadline_fails_at_once_and_reaps_its_late_process()
    -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("late");
        let mut service = recorded("late", &pid_file)?;
        service.spec.restart = crate::service::RestartPolicy::Always;
        let stall = pty::stalls::stall("late", pty::stalls::Stage::Spawned);
        let harness = spawn_harness(roster([service]), None);
        // The launch is stuck right after its spawn, so its process runs meanwhile; the pid is
        // read before any retry could write its own.
        let pid = pid_in(&pid_file).await?;

        // The deadline fails the launch while it is still stuck; the run and its process stay.
        let spawn_failed = wait_for_event(
            &harness.reader,
            "late",
            pty::LAUNCH_TIMEOUT + Duration::from_secs(5),
            |event| event.kind == ServiceEventKind::SpawnFailed,
        )
        .await?;
        let pinned = harness
            .reader
            .service("late")
            .ok_or_else(|| eyre::eyre!("late vanished"))?;
        let alive_after_failure =
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
        assert_eq!(
            spawn_failed.detail,
            format!(
                "failed to spawn service: the service did not start within {:?}",
                pty::LAUNCH_TIMEOUT
            )
        );
        assert_eq!(
            (
                pinned.execution,
                pinned.run_generation,
                pinned.last_exit_code
            ),
            (Execution::Stopping, 1, None)
        );
        assert!(
            alive_after_failure,
            "the failed launch let its process go early"
        );

        // The late process is torn down, and the attempt closes and backs off.
        drop(stall);
        let exited = wait_for_event(&harness.reader, "late", Duration::from_secs(5), |event| {
            event.kind == ServiceEventKind::Exited
        })
        .await?;
        assert!(
            wait_reaped(pid),
            "the attempt closed while its process was left"
        );
        assert_eq!(
            (
                exited.run_generation,
                exited.exit_code,
                exited.detail.as_str()
            ),
            (1, Some(-1), "service spawn failed")
        );
        wait_for_event(&harness.reader, "late", Duration::from_secs(5), |event| {
            event.kind == ServiceEventKind::BackoffScheduled && event.run_generation == 1
        })
        .await?;

        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    /// A cleanup log that is a FIFO, which holds up whoever opens it for writing until the test
    /// opens it too, as a hung filesystem would.
    struct BlockedLog {
        files: crate::spec::CleanupFiles,
    }

    impl BlockedLog {
        fn new(dir: &Path, service_id: &str) -> eyre::Result<Self> {
            let files = crate::cleanup::files_in(dir, service_id);
            let made = std::process::Command::new("mkfifo")
                .arg(&files.log)
                .status()?;
            eyre::ensure!(made.success(), "cannot make the log a FIFO");
            Ok(Self { files })
        }

        /// Opens the log for reading and writing without waiting, which lets every open of it
        /// through, and returns the end that reads what the cleanup writes.
        fn open(&self) -> eyre::Result<fs::File> {
            use std::os::unix::fs::OpenOptionsExt as _;

            Ok(fs::File::options()
                .read(true)
                .write(true)
                .custom_flags(nix::libc::O_NONBLOCK)
                .open(&self.files.log)?)
        }
    }

    /// Reads `log`, opened by [`BlockedLog::open`], until it holds `wanted`, for up to ten
    /// seconds, and returns all it read.
    fn read_until(log: &mut fs::File, wanted: &str) -> eyre::Result<String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut read = Vec::new();
        loop {
            // What is written stays queued until read, and the test's own end keeps the log from
            // ever reading as ended.
            if let Err(err) = std::io::Read::read_to_end(log, &mut read)
                && err.kind() != std::io::ErrorKind::WouldBlock
            {
                return Err(err.into());
            }
            let text = String::from_utf8_lossy(&read);
            if text.contains(wanted) {
                return Ok(text.into_owned());
            }
            eyre::ensure!(
                std::time::Instant::now() < deadline,
                "the log never got `{wanted}`: {text}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits up to ten seconds for `pid` to be reaped, which a zombie is not.
    async fn reaped(pid: i32) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
            != Err(nix::errno::Errno::ESRCH)
        {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    }

    /// A dependency whose process exited is no longer ready, though its teardown, here the open
    /// of its cleanup's log on a hung filesystem, holds up its run's end: a dependent enabled
    /// meanwhile does not start.
    #[tokio::test]
    async fn an_exited_dependency_starts_no_dependent_during_its_teardown() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("dep");
        let mut dep = recorded("dep", &pid_file)?;
        let log = BlockedLog::new(dir.path(), "dep")?;
        dep.spec.cleanup = Some(crate::spec::CleanupSpec {
            command: vec!["true".to_string()],
            timeout: Duration::from_secs(5),
            files: Some(log.files.clone()),
        });
        let mut app = service_config("app", ("sh", &["-c", "sleep 60"]));
        app.depends_on = vec![depends_on("dep", config::DependencyCondition::Started)];
        app.startup_mode = StartupMode::Disabled;
        let services = roster([dep, Service::new("app", Path::new("."), app)?]);
        let (mut runtime, mut events_rx) = scheduler(&services);
        runtime.start_ready(&services, &mut events_rx).await;
        handle_until(&mut runtime, &services, &mut events_rx, "dep", |event| {
            matches!(event, ProcessEvent::Started { .. })
        })
        .await?;

        // The process exits on its own, after which its cleanup waits to open its log.
        // The run's task reaps it and reports the exit in one step, which this runtime's one
        // thread cannot see apart.
        let pid = pid_in(&pid_file).await?;
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        )?;
        eyre::ensure!(reaped(pid).await, "the process was never reaped");
        while let Ok(event) = events_rx.try_recv() {
            runtime.handle_event(&services, event);
        }
        accepted(Ok(runtime
            .apply_enable(
                &mut services.clone(),
                &mut events_rx,
                &Caller::Local,
                &"app".into(),
            )
            .await))?;
        runtime.start_ready(&services, &mut events_rx).await;
        let app_started = runtime
            .services
            .get("app")
            .is_some_and(|app| app.running.is_some());

        // The filesystem recovers, and the dependency's run ends.
        let opened = log.open()?;
        handle_until(&mut runtime, &services, &mut events_rx, "dep", |event| {
            matches!(event, ProcessEvent::Exited { .. })
        })
        .await?;
        drop(opened);

        assert!(
            !app_started,
            "app started against a dependency that had exited"
        );
        runtime.cancel_all_running();
        runtime.drain_on_shutdown(&services, &mut events_rx).await;
        Ok(())
    }

    /// A run whose teardown blocks, here on opening its cleanup's log as on a hung filesystem,
    /// holds up no abandon of its run once a drain ran out, and its cleanup still runs once the
    /// filesystem recovers, exactly once, though its run's task is gone.
    #[tokio::test]
    async fn a_blocked_teardown_holds_up_no_abandon() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("svc");
        let cleaned = dir.path().join("cleaned");
        let mut service = recorded("svc", &pid_file)?;
        let log = BlockedLog::new(dir.path(), "svc")?;
        service.spec.cleanup = Some(crate::spec::CleanupSpec {
            command: vec![
                "sh".to_string(),
                "-c".to_string(),
                format!("echo cleaned >> {}", cleaned.display()),
            ],
            timeout: Duration::from_secs(5),
            files: Some(log.files.clone()),
        });
        let services = roster([service]);
        let (mut runtime, mut events_rx) = scheduler(&services);
        runtime.start_ready(&services, &mut events_rx).await;
        handle_until(&mut runtime, &services, &mut events_rx, "svc", |event| {
            matches!(event, ProcessEvent::Started { .. })
        })
        .await?;
        let pid = pid_in(&pid_file).await?;

        // The stop ends the process, after which the run's cleanup waits to open its log.
        let stopped_at = tokio::time::Instant::now();
        runtime.cancel_all_running();
        let gone = reaped(pid).await;
        runtime.abandon_runs().await;
        let elapsed = stopped_at.elapsed();
        let task_ended = runtime
            .services
            .get("svc")
            .and_then(|svc| svc.running.as_ref())
            .is_some_and(|running| running.task.is_finished());

        // The filesystem recovers, and the cleanup runs, which nothing waits for any more.
        let footer = crate::cleanup::footer(&crate::cleanup::Ending::Exited(0));
        let written = read_until(&mut log.open()?, &footer)?;

        assert!(gone, "the process outlived its stop");
        assert!(
            elapsed < Duration::from_secs(5),
            "the teardown held up the abandon for {elapsed:?}"
        );
        assert!(task_ended, "the run's task outlived the abandon");
        // The cleanup ran once, to its end.
        assert_eq!(fs::read_to_string(&cleaned)?, "cleaned\n");
        assert_eq!(written.matches(&footer).count(), 1);
        Ok(())
    }

    /// A cleanup that blocks, here on writing its log's footer to a FIFO that nobody reads, as
    /// on a hung filesystem, holds up no thread of the session's runtime: on a runtime with a
    /// single thread, its timers keep firing meanwhile.
    #[tokio::test]
    async fn a_blocked_cleanup_holds_up_no_runtime() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("svc");
        let mut service = recorded("svc", &pid_file)?;
        let log = BlockedLog::new(dir.path(), "svc")?;
        // The cleanup fills its log, which nobody reads yet, and then waits, so it runs past its
        // timeout however late the log is let go, after which the footer waits for room.
        // It writes plainly, since a pipe takes far more than its size of spliced zero pages.
        let timeout = Duration::from_millis(200);
        service.spec.cleanup = Some(crate::spec::CleanupSpec {
            command: [
                "sh",
                "-c",
                "dd if=/dev/zero bs=4096 count=256; exec sleep 60",
            ]
            .map(String::from)
            .to_vec(),
            timeout,
            files: Some(log.files.clone()),
        });
        let services = roster([service]);
        let footer = crate::cleanup::footer(&crate::cleanup::Ending::TimedOut(timeout));
        // A runtime that the cleanup held up could not let the log go, so a thread drains it once
        // the test dropped its end of `release`, or after a bound in place of a held-up test.
        let (release, released) = std::sync::mpsc::channel::<()>();
        let mut opened = log.open()?;
        let drain = std::thread::spawn(move || {
            let waited = released.recv_timeout(Duration::from_secs(10));
            let written = read_until(&mut opened, &footer)?;
            eyre::ensure!(
                waited == Err(std::sync::mpsc::RecvTimeoutError::Disconnected),
                "the test never let the log go"
            );
            Ok(written)
        });
        let (mut runtime, mut events_rx) = scheduler(&services);
        runtime.start_ready(&services, &mut events_rx).await;
        handle_until(&mut runtime, &services, &mut events_rx, "svc", |event| {
            matches!(event, ProcessEvent::Started { .. })
        })
        .await?;

        // The stop ends the process, after which its cleanup fills the log and times out.
        runtime.cancel_all_running();
        let held = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let elapsed = held.elapsed();
        drop(release);
        handle_until(&mut runtime, &services, &mut events_rx, "svc", |event| {
            matches!(event, ProcessEvent::Exited { .. })
        })
        .await?;
        let drained = drain
            .join()
            .map_err(|_panic| eyre::eyre!("the drain panicked"))?;
        let cleanup = runtime
            .services
            .get("svc")
            .and_then(|svc| svc.last_cleanup.as_ref())
            .map(|cleanup| cleanup.timed_out);

        assert!(
            elapsed < Duration::from_secs(4),
            "the cleanup held the runtime for {elapsed:?}"
        );
        drained?;
        assert_eq!(cleanup, Some(true));
        Ok(())
    }

    /// The environment variable that has [`abandoning_session`] run a session, which the test
    /// sets only for its process of its own.
    const ABANDONING_SESSION: &str = "MICROMUX_TEST_ABANDONING_SESSION";

    /// A session that starts a direct service, which ignores its stop and its terminal's hangup,
    /// abandons its run, and exits right away, as a host that exits once its session stopped
    /// does.
    ///
    /// It runs only in the process of [`an_abandoned_direct_process_dies_with_its_session`],
    /// which names the file the service writes its pid to.
    #[tokio::test]
    async fn abandoning_session() -> eyre::Result<()> {
        let Some(pid_file) = std::env::var_os(ABANDONING_SESSION) else {
            return Ok(());
        };
        let script = format!(
            "trap '' TERM HUP; echo $$ > {}; exec sleep 60",
            Path::new(&pid_file).display()
        );
        let service = Service::new(
            "svc",
            Path::new("."),
            service_config("svc", ("sh", &["-c", &script])),
        )?;
        let services = roster([service]);
        let (mut runtime, mut events_rx) = scheduler(&services);
        runtime.start_ready(&services, &mut events_rx).await;
        handle_until(&mut runtime, &services, &mut events_rx, "svc", |event| {
            matches!(event, ProcessEvent::Started { .. })
        })
        .await?;
        pid_in(Path::new(&pid_file)).await?;
        runtime.abandon_runs().await;
        std::process::exit(0);
    }

    /// A direct process whose run its session abandoned is killed before the abandon returns, so a
    /// host that exits right after leaves nothing behind, though the process ignores its stop and
    /// its terminal's hangup.
    #[test]
    fn an_abandoned_direct_process_dies_with_its_session() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("svc");
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "scheduler::tests::launches::abandoning_session",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(ABANDONING_SESSION, &pid_file)
            .status()?;
        let pid = fs::read_to_string(&pid_file)?.trim().parse::<i32>()?;
        let gone = wait_reaped(pid);
        if !gone {
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            )?;
        }

        assert!(status.success(), "the session failed: {status}");
        assert!(gone, "the abandoned process {pid} outlived its session");
        Ok(())
    }

    /// Waits up to ten seconds for `pid` to be gone and reaped.
    fn wait_reaped(pid: i32) -> bool {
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

    /// A dependency that exits right after its start still starts a dependent that waits for it
    /// to start, though the scheduler takes the start and the exit within one store await.
    #[tokio::test]
    async fn a_dependency_that_exits_at_once_still_starts_its_dependent() -> eyre::Result<()> {
        let services = roster([
            Service::new(
                "blip",
                Path::new("."),
                service_config("blip", ("sh", &["-c", "exit 0"])),
            )?,
            started_dependent("blip")?,
        ]);
        let (mut runtime, mut events_rx) = scheduler(&services);

        // The first pass admits `blip`, whose start and exit then queue up.
        runtime.start_ready(&services, &mut events_rx).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while events_rx.len() < 2 {
            eyre::ensure!(
                tokio::time::Instant::now() < deadline,
                "blip never started and exited"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // A command's store await handles the queued events.
        runtime
            .await_handling_events(
                &services,
                &mut events_rx,
                tokio::time::sleep(Duration::from_millis(50)),
            )
            .await;
        runtime.start_ready(&services, &mut events_rx).await;

        assert!(
            runtime
                .services
                .get("app")
                .is_some_and(|app| app.running.is_some()),
            "the dependent never saw its dependency start"
        );
        runtime.cancel_all_running();
        runtime.drain_on_shutdown(&services, &mut events_rx).await;
        Ok(())
    }

    /// A dependency disabled while its launch is stuck starts no dependent, whose block names the
    /// disabled dependency at once, and a restarted one starts no dependent until its next run
    /// started.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dependency_stopped_during_its_launch_starts_no_dependent() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("dep");
        let services = roster([recorded("dep", &pid_file)?, started_dependent("dep")?]);
        let (mut runtime, mut events_rx) = scheduler(&services);
        let app_running = |runtime: &SchedulerRuntime| {
            runtime
                .services
                .get("app")
                .is_some_and(|app| app.running.is_some())
        };

        // Disabled while its launch is stuck right after the spawn
        let stall = pty::stalls::stall("dep", pty::stalls::Stage::Spawned);
        runtime.start_ready(&services, &mut events_rx).await;
        pid_in(&pid_file).await?;
        accepted(Ok(runtime.apply_disable(
            &services,
            &Caller::Local,
            &"dep".into(),
        )))?;
        runtime.start_ready(&services, &mut events_rx).await;
        let failure = runtime
            .services
            .get("app")
            .and_then(|app| app.dependency_failure.clone())
            .map(|failure| (failure.service, failure.reason));
        drop(stall);
        handle_until(&mut runtime, &services, &mut events_rx, "dep", |event| {
            matches!(event, ProcessEvent::Exited { .. })
        })
        .await?;
        runtime.start_ready(&services, &mut events_rx).await;
        assert_eq!(
            failure,
            Some((
                "dep".to_string(),
                crate::model::DependencyFailureReason::Disabled
            ))
        );
        assert!(!app_running(&runtime), "a disabled dependency started app");

        // Restarted while its launch is stuck: the run it replaces started, the replacement not yet
        accepted(Ok(runtime
            .apply_enable(
                &mut services.clone(),
                &mut events_rx,
                &Caller::Local,
                &"dep".into(),
            )
            .await))?;
        runtime.start_ready(&services, &mut events_rx).await;
        handle_until(&mut runtime, &services, &mut events_rx, "dep", |event| {
            matches!(event, ProcessEvent::Started { .. })
        })
        .await?;
        let stall = pty::stalls::stall("dep", pty::stalls::Stage::Spawned);
        accepted(Ok(runtime
            .apply_restart(
                &mut services.clone(),
                &mut events_rx,
                &Caller::Local,
                &"dep".into(),
            )
            .await))?;
        handle_until(&mut runtime, &services, &mut events_rx, "dep", |event| {
            matches!(event, ProcessEvent::Exited { .. })
        })
        .await?;
        runtime.start_ready(&services, &mut events_rx).await;
        let replacement = runtime
            .services
            .get("dep")
            .and_then(ServiceRuntime::current_run_id);
        let started_early = app_running(&runtime);
        drop(stall);
        handle_until(&mut runtime, &services, &mut events_rx, "dep", |event| {
            matches!(event, ProcessEvent::Started { .. })
        })
        .await?;
        runtime.start_ready(&services, &mut events_rx).await;

        assert_eq!(replacement, Some(RunId::new(3)));
        assert!(!started_early, "a replacement run inherited the start");
        assert!(
            app_running(&runtime),
            "the replacement's start did not start app"
        );
        runtime.cancel_all_running();
        runtime.drain_on_shutdown(&services, &mut events_rx).await;
        Ok(())
    }

    /// A start that arrives after the scheduler stopped its run, as a held scheduler sees it,
    /// leaves the run stopping and starts no dependent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_after_a_stop_leaves_the_run_stopping() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let services = roster([
            recorded("dep", &dir.path().join("dep"))?,
            started_dependent("dep")?,
        ]);
        let (mut runtime, mut events_rx) = scheduler(&services);
        runtime.start_ready(&services, &mut events_rx).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while events_rx.is_empty() {
            eyre::ensure!(tokio::time::Instant::now() < deadline, "dep never started");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // The start is queued when the stop comes.
        let restarted = runtime
            .services
            .get_mut("dep")
            .ok_or_else(|| eyre::eyre!("dep is missing"))?;
        restarted.request_restart();
        handle_until(&mut runtime, &services, &mut events_rx, "dep", |event| {
            matches!(event, ProcessEvent::Started { .. })
        })
        .await?;
        let state = runtime
            .services
            .get("dep")
            .map(|dep| format!("{:?}", dep.state));
        runtime.start_ready(&services, &mut events_rx).await;

        assert_eq!(state.as_deref(), Some("Killed"));
        assert!(
            runtime
                .services
                .get("app")
                .is_some_and(|app| app.running.is_none()),
            "a stopped run started its dependent"
        );
        runtime.cancel_all_running();
        runtime.drain_on_shutdown(&services, &mut events_rx).await;
        Ok(())
    }

    /// A dependent of a service that starts with it waits without reporting a block, since its
    /// dependency's launch was in flight all along.
    #[tokio::test]
    async fn a_normal_startup_reports_no_dependency_block() -> eyre::Result<()> {
        let harness = spawn_harness(roster([sleeper("db")?, started_dependent("db")?]), None);
        wait_until(&harness.reader, "app", |snapshot| {
            snapshot.execution == Execution::Running
        })
        .await?;

        let kinds = harness
            .reader
            .events("app", None, None)
            .0
            .into_iter()
            .map(|event| event.kind)
            .filter(|kind| {
                matches!(
                    kind,
                    ServiceEventKind::DependencyBlocked | ServiceEventKind::DependencyReady
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(kinds, []);
        harness.shutdown.cancel();
        harness.handle.await??;
        Ok(())
    }

    /// A scheduler held up while a run starts, is stopped and exits finds the process gone once
    /// it resumes, and takes the run's uptime and its restart backoff from when the run's task
    /// saw each, not from when it handles them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_held_scheduler_takes_a_runs_times_from_its_task() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let pid_file = dir.path().join("svc");
        let mut service = recorded("svc", &pid_file)?;
        service.spec.restart = crate::service::RestartPolicy::Always;
        let services = roster([service]);
        let (mut runtime, mut events_rx) = scheduler(&services);
        runtime.start_ready(&services, &mut events_rx).await;
        let pid = pid_in(&pid_file).await?;
        let terminate = runtime
            .services
            .get("svc")
            .and_then(|runtime| runtime.running.as_ref())
            .map(|running| running.terminate.clone())
            .ok_or_else(|| eyre::eyre!("svc was not admitted"))?;

        // The scheduler takes nothing while the run starts, is stopped and exits.
        while events_rx.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        terminate.cancel();
        let gone = wait_until_gone(pid).await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        // The start, then the exit
        let mut since = None;
        let mut finished_at = None;
        while let Ok(event) = events_rx.try_recv() {
            match &event {
                ProcessEvent::Started { since: started, .. } => since = Some(*started),
                ProcessEvent::Exited { end, .. } => finished_at = Some(end.finished_at),
                _ => {}
            }
            runtime.handle_event(&services, event);
            let svc = runtime
                .services
                .get("svc")
                .ok_or_else(|| eyre::eyre!("svc vanished"))?;
            if let (Some(since), Some(uptime_started_at)) = (since, svc.uptime_started_at) {
                assert_eq!(uptime_started_at, since.into_std());
            }
        }
        let backoff_until = runtime
            .services
            .get("svc")
            .and_then(|svc| svc.restart.backoff_until);

        assert!(gone, "the process outlived the run");
        assert!(since.is_some(), "the run never started");
        let finished_at = finished_at.ok_or_else(|| eyre::eyre!("the run never ended"))?;
        assert_eq!(backoff_until, Some(finished_at + RESTART_BACKOFF_BASE));
        Ok(())
    }

    /// A reader that ends after its run did matches only its own run, the reader of a failed
    /// start included, so it never ends the reservation of a later run.
    #[tokio::test]
    async fn a_late_reader_end_never_matches_a_later_run() -> eyre::Result<()> {
        let services = roster([sleeper("svc")?]);
        let (mut runtime, _events_rx) = scheduler(&services);
        let reader_finished = |run_id: u64| ProcessEvent::LogReaderFinished {
            service_id: "svc".to_string(),
            run_id: RunId::new(run_id),
        };
        let failed_start = |run_id: u64| {
            let now = tokio::time::Instant::now();
            ProcessEvent::Exited {
                service_id: "svc".to_string(),
                run_id: RunId::new(run_id),
                end: RunEnd {
                    exit_code: None,
                    exited_at: now,
                    finished_at: now,
                    cleanup: None,
                    launch_failed: true,
                    log_reader: Some(pty::LogReaderHandle::test_dummy()),
                },
            }
        };
        let draining = |runtime: &SchedulerRuntime| {
            runtime.services.get("svc").map(|svc| {
                svc.draining_log_readers
                    .iter()
                    .map(|draining| draining.run_id.get())
                    .collect::<Vec<_>>()
            })
        };
        let svc = runtime
            .services
            .get_mut("svc")
            .ok_or_else(|| eyre::eyre!("svc is missing"))?;
        admit_dummy_run(svc);

        // The first run failed to start, and its reader keeps draining past it.
        runtime.handle_event(&services, failed_start(1));
        let after_failure = draining(&runtime);
        // A second run is admitted, and the first run's reader ends late.
        if let Some(svc) = runtime.services.get_mut("svc") {
            admit_dummy_run(svc);
        }
        runtime.handle_event(&services, reader_finished(1));
        let after_late_end = draining(&runtime);
        let second_reserved = runtime
            .services
            .get("svc")
            .and_then(|svc| svc.running.as_ref())
            .is_some_and(|running| !running.reader_finished);
        runtime.handle_event(&services, failed_start(2));

        assert_eq!(after_failure, Some(vec![1]));
        assert_eq!(after_late_end, Some(vec![]));
        assert!(second_reserved, "the late end matched the later run");
        assert_eq!(draining(&runtime), Some(vec![2]));
        Ok(())
    }
}
