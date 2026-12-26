//! Tests that run real sessions and talk to them over their Unix control sockets.

use std::sync::Arc;

use googletest::prelude::*;
use micromux::{DynamicServiceParams, HealthcheckSpec, Lease, PartialServiceSpec, SpecField};
use rmcp::handler::server::wrapper::{Json, Parameters};
use similar_asserts::assert_eq;

use super::*;
use crate::{
    DynamicServiceArgs, EnsureAction, EnsureActionKind, EnsureReadyArgs, LogFilterArgs, LogsArgs,
    ReconcileConfigArgs, RenewDynamicServiceArgs, ReplaceDynamicServiceArgs, RestartAndWaitArgs,
    ServiceArgs, ServiceEventsArgs, ServiceEventsResult, SessionArgs, SessionEnvArgs,
    SessionServiceEventsResult, StartDynamicAndWaitArgs, WaitArgs, WaitForExitArgs, WaitStatus,
    capture_mutation_cursor,
};

#[tokio::test]
async fn mutation_cursor_capture_is_bounded_by_its_own_timeout() -> eyre::Result<()> {
    let dir = tempfile::Builder::new()
        .prefix("micromux-mcp-cursor-")
        .tempdir_in("/tmp")?;
    let endpoint = micromux_control::ControlEndpoint::Unix(dir.path().join("unresponsive.sock"));
    let micromux_control::ControlEndpoint::Unix(path) = &endpoint else {
        eyre::bail!("expected Unix control endpoint");
    };
    let listener = tokio::net::UnixListener::bind(path)?;
    let peer = tokio::spawn(async move {
        // Accept the cursor request but never answer it, modelling a wedged control read.
        if let Ok((stream, _)) = listener.accept().await {
            let _stream = stream;
            std::future::pending::<()>().await;
        }
    });
    let started = tokio::time::Instant::now();

    let cursor = capture_mutation_cursor(&endpoint, "api").await;

    assert_eq!(cursor, None);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "optional cursor capture delayed the mutation path"
    );
    peer.abort();
    let _ = peer.await;
    Ok(())
}

struct RunningMcpSession {
    /// The private runtime directory the session's control socket lives in.
    runtime_dir: std::path::PathBuf,
    shutdown: micromux::CancellationToken,
    runner: Option<tokio::task::JoinHandle<Result<(), micromux::Error>>>,
    server: Option<tokio::task::JoinHandle<Result<(), micromux_control::ControlError>>>,
}

impl RunningMcpSession {
    /// A server that discovers sessions only in this session's private runtime directory.
    fn server(&self) -> McpServer {
        McpServer {
            discovery: crate::select::Discovery::in_runtime_dirs(vec![self.runtime_dir.clone()]),
            ..McpServer::new()
        }
    }

    async fn finish(mut self) -> eyre::Result<()> {
        self.shutdown.cancel();
        if let Some(runner) = self.runner.take() {
            runner.await??;
        }
        if let Some(server) = self.server.take() {
            server.await??;
        }
        Ok(())
    }
}

impl Drop for RunningMcpSession {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn boot_dynamic_mcp_session(
    project_dir: &std::path::Path,
) -> eyre::Result<(RunningMcpSession, String)> {
    let yaml = indoc::indoc! {r#"
        version: 1
        control:
          dynamic_services:
            enabled: true
            allowed_working_roots: [.]
            max_services: 2
            max_lifetime: 1m
        services:
          base:
            command: ["sh", "-c", "sleep 60"]
          disabled:
            command: ["sh", "-c", "sleep 60"]
            disabled: true
    "#};
    boot_mcp_session_with_yaml(project_dir, "mcp-dynamic-test", yaml)
}

fn boot_mcp_session_with_yaml(
    project_dir: &std::path::Path,
    name: &str,
    yaml: &str,
) -> eyre::Result<(RunningMcpSession, String)> {
    let config_path = project_dir.join("micromux.yaml");
    std::fs::write(&config_path, yaml)?;
    let config_path = micromux_control::CanonicalConfigPath::new(config_path)?;
    let mut diagnostics = Vec::new();
    let mut config = micromux::from_str(yaml, project_dir, 0usize, None, &mut diagnostics)
        .map_err(|err| eyre::eyre!("parse config: {err}"))?;
    config.config_path = Some(config_path.as_path().to_path_buf());

    // A port registry of the test's own, so the session never registers with the user's.
    let registry = micromux::PortRegistry::at(project_dir.join("registry"));
    let mux = Arc::new(
        micromux::Micromux::with_session(
            &config,
            micromux::Session::establish(&config, &registry)?,
        )?
        .with_cache_directory(project_dir.join("cache")),
    );
    let shutdown = micromux::CancellationToken::new();
    let (runner, handles) = mux.clone().start(shutdown.clone());
    let runner = tokio::spawn(runner);

    // A runtime directory of the test's own, so the session never shows up in the user's.
    let runtime_dir = project_dir.join("run");
    {
        use std::os::unix::fs::DirBuilderExt as _;

        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&runtime_dir)?;
    }
    let endpoint = micromux_control::endpoint_for(&runtime_dir, &config_path);
    let guard = micromux_control::bind(&endpoint)?
        .ok_or_else(|| eyre::eyre!("control endpoint is already owned"))?;
    let identity =
        micromux_control::SessionIdentity::new(name.to_string(), project_dir, &config_path);
    let selector = format!("hash:{}", identity.id);
    let server = Arc::new(micromux_control::ControlServer::new(
        handles.reader.clone(),
        handles.service_control(),
        identity,
        handles.dynamic_services.clone(),
    ));
    let server = tokio::spawn({
        let shutdown = shutdown.clone();
        async move { server.serve(guard, shutdown).await }
    });

    Ok((
        RunningMcpSession {
            runtime_dir,
            shutdown,
            runner: Some(runner),
            server: Some(server),
        },
        selector,
    ))
}

fn dynamic_params_for(
    service: &str,
    command: &[&str],
    idempotency_key: Option<&str>,
) -> DynamicServiceParams {
    DynamicServiceParams {
        service: service.to_string(),
        spec: PartialServiceSpec {
            command: Some(command.iter().map(|part| (*part).to_string()).collect()),
            ..PartialServiceSpec::default()
        },
        from_service: None,
        extra_args: Vec::new(),
        expires_after: Some(Lease::After(Duration::from_secs(30))),
        owner: Some("mcp-integration-test".to_string()),
        idempotency_key: idempotency_key.map(str::to_string),
    }
}

fn dynamic_params(idempotency_key: Option<&str>) -> DynamicServiceParams {
    dynamic_params_for(
        "debug",
        &["sh", "-c", "echo dynamic-mcp-log; sleep 60"],
        idempotency_key,
    )
}

async fn dynamic_log_visible(server: &McpServer, selector: &str) -> eyre::Result<bool> {
    let result = server
        .get_logs(Parameters(LogsArgs {
            service: "debug".to_string(),
            session: Some(selector.to_string()),
            run_generation: None,
            tail: Some(20),
            filters: LogFilterArgs {
                raw: false,
                grep: None,
                exclude: None,
                grep_context: None,
                min_level: None,
                since: None,
                since_unix_ms: None,
                trace_id: None,
                format: crate::logproc::LogFormat::Full,
            },
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    let Json(result) = result;
    Ok(result
        .entries
        .iter()
        .any(|entry| entry.line.contains("dynamic-mcp-log")))
}

async fn assert_dynamic_renewal_and_events(server: &McpServer, selector: &str) -> eyre::Result<()> {
    let Json(renewed) = server
        .renew_dynamic_service(Parameters(RenewDynamicServiceArgs {
            service: "debug".to_string(),
            expected_revision: 1,
            expires_after: Some(Lease::After(Duration::from_secs(45))),
            session: Some(selector.to_string()),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert_eq!(renewed.receipt.revision, 1);

    let Json(events) = server
        .get_service_events(Parameters(ServiceEventsArgs {
            service: "debug".to_string(),
            session: Some(selector.to_string()),
            after_seq: None,
            after: None,
            tail: Some(20),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    let ServiceEventsResult::Single(events) = events else {
        eyre::bail!("single-service event request returned a session-wide page");
    };
    assert!(
        events
            .events
            .iter()
            .any(|event| event.kind == micromux::ServiceEventKind::Created)
    );
    assert!(
        events
            .events
            .iter()
            .any(|event| event.kind == micromux::ServiceEventKind::LeaseRenewed)
    );
    assert!(events.next_seq.is_some());
    assert!(!events.truncated);
    Ok(())
}

async fn start_event_test_services(server: &McpServer, selector: &str) -> eyre::Result<()> {
    for service in ["first", "second"] {
        let idempotency_key = format!("create-{service}");
        server
            .start_dynamic_service(Parameters(DynamicServiceArgs {
                session: Some(selector.to_string()),
                params: dynamic_params_for(
                    service,
                    &["sh", "-c", "sleep 60"],
                    Some(&idempotency_key),
                ),
            }))
            .await
            .map_err(|err| eyre::eyre!(err.message))?;
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    Ok(())
}

async fn renew_event_test_services(
    server: &McpServer,
    selector: &str,
    services: &[&str],
    lease_secs: u64,
) -> eyre::Result<()> {
    for service in services {
        server
            .renew_dynamic_service(Parameters(RenewDynamicServiceArgs {
                service: (*service).to_string(),
                expected_revision: 1,
                expires_after: Some(Lease::After(Duration::from_secs(lease_secs))),
                session: Some(selector.to_string()),
            }))
            .await
            .map_err(|err| eyre::eyre!(err.message))?;
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    Ok(())
}

async fn wildcard_event_page(
    server: &McpServer,
    selector: &str,
    after: Option<BTreeMap<String, u64>>,
) -> eyre::Result<SessionServiceEventsResult> {
    let Json(page) = server
        .get_service_events(Parameters(ServiceEventsArgs {
            service: "*".to_string(),
            session: Some(selector.to_string()),
            after_seq: None,
            after,
            tail: Some(micromux::EVENT_HISTORY),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    let ServiceEventsResult::Session(page) = page else {
        eyre::bail!("wildcard event request returned a single-service page");
    };
    Ok(page)
}

fn assert_initial_event_page(page: &SessionServiceEventsResult) -> eyre::Result<()> {
    assert!(!page.truncated);
    assert!(page.events.windows(2).all(|events| {
        let left = &events[0];
        let right = &events[1];
        (left.event.at_unix_ms, left.service.as_str(), left.event.seq)
            <= (
                right.event.at_unix_ms,
                right.service.as_str(),
                right.event.seq,
            )
    }));
    let lifecycle = page
        .events
        .iter()
        .filter(|event| {
            ["first", "second"].contains(&event.service.as_str())
                && matches!(
                    event.event.kind,
                    micromux::ServiceEventKind::Created | micromux::ServiceEventKind::LeaseRenewed
                )
        })
        .map(|event| (event.service.as_str(), event.event.kind))
        .collect::<Vec<_>>();
    assert_eq!(
        lifecycle,
        vec![
            ("first", micromux::ServiceEventKind::Created),
            ("second", micromux::ServiceEventKind::Created),
            ("first", micromux::ServiceEventKind::LeaseRenewed),
            ("second", micromux::ServiceEventKind::LeaseRenewed),
        ]
    );
    for service in ["first", "second"] {
        let returned_cursor = page
            .events
            .iter()
            .filter(|event| event.service == service)
            .map(|event| event.event.seq)
            .max();
        assert_eq!(page.next.get(service).copied(), returned_cursor);
    }
    let encoded = serde_json::to_value(&page.events)?;
    assert!(
        encoded
            .as_array()
            .is_some_and(
                |events| events.iter().all(|event| event.get("service").is_some()
                    && event.get("seq").is_some()
                    && event.get("event").is_none())
            )
    );
    Ok(())
}

fn assert_incremental_event_page(
    page: &SessionServiceEventsResult,
    previous: &BTreeMap<String, u64>,
) {
    assert!(
        page.events
            .iter()
            .all(|event| { event.event.seq > previous.get(&event.service).copied().unwrap_or(0) })
    );
    let renewed = page
        .events
        .iter()
        .filter(|event| {
            event.event.kind == micromux::ServiceEventKind::LeaseRenewed
                && ["first", "second"].contains(&event.service.as_str())
        })
        .map(|event| event.service.as_str())
        .collect::<Vec<_>>();
    assert_eq!(renewed, vec!["second", "first"]);
    for event in &page.events {
        assert!(
            page.next
                .get(&event.service)
                .is_some_and(|cursor| *cursor >= event.event.seq)
        );
    }
}

#[tokio::test]
async fn session_events_merge_and_page_with_per_service_cursors() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let (session, selector) = boot_dynamic_mcp_session(project.path())?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();

    start_event_test_services(&server, &selector).await?;
    renew_event_test_services(&server, &selector, &["first", "second"], 45).await?;
    let first_page = wildcard_event_page(&server, &selector, None).await?;
    assert_initial_event_page(&first_page)?;

    let previous = first_page.next;
    renew_event_test_services(&server, &selector, &["second", "first"], 50).await?;
    let next_page = wildcard_event_page(&server, &selector, Some(previous.clone())).await?;
    assert_incremental_event_page(&next_page, &previous);

    let invalid = server
        .get_service_events(Parameters(ServiceEventsArgs {
            service: "*".to_string(),
            session: Some(selector),
            after_seq: Some(1),
            after: None,
            tail: None,
        }))
        .await
        .err()
        .ok_or_else(|| eyre::eyre!("wildcard scalar cursor was accepted"))?;
    assert!(invalid.message.contains("after_seq is service-scoped"));

    session.finish().await?;
    Ok(())
}

#[tokio::test]
async fn get_health_history_returns_attempts_oldest_first() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let yaml = indoc::indoc! {r#"
        version: 1
        services:
          svc:
            command: ["sh", "-c", "sleep 60"]
            healthcheck:
              test: ["CMD-SHELL", "echo probe-output; exit 1"]
              start_delay: "10ms"
              interval: "50ms"
              timeout: "1s"
              retries: 50
    "#};
    let (session, selector) =
        boot_mcp_session_with_yaml(project.path(), "mcp-health-history-test", yaml)?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let result = loop {
        let Json(result) = server
            .get_health_history(Parameters(ServiceArgs {
                service: "svc".to_string(),
                session: Some(selector.clone()),
            }))
            .await
            .map_err(|err| eyre::eyre!("get_health_history: {err:?}"))?;
        if result.attempts.len() >= 2 {
            break result;
        }
        assert_that!(
            tokio::time::Instant::now(),
            lt(deadline),
            "healthcheck history did not accumulate two attempts"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    assert_eq!(result.service, "svc");
    assert_eq!(result.snapshot.id, "svc");
    assert!(
        result
            .attempts
            .windows(2)
            .all(|pair| pair[0].attempt < pair[1].attempt)
    );
    let completed = result
        .attempts
        .iter()
        .find(|attempt| attempt.result.is_some())
        .ok_or_else(|| eyre::eyre!("no completed attempt in history"))?;
    assert!(
        completed
            .output
            .iter()
            .any(|line| line.line.contains("probe-output"))
    );
    session.finish().await
}

/// Boots a session whose session-wide and service env files hold secrets, and returns it
/// with its selector.
fn boot_env_session(project: &std::path::Path) -> eyre::Result<(RunningMcpSession, String)> {
    std::fs::write(project.join("svc.env"), "FROM_ENV_FILE=from-file\n")?;
    std::fs::write(project.join("session.env"), "SESSION_SECRET=s3ss10n\n")?;
    let yaml = indoc::indoc! {r#"
        version: 1
        allocate_ports: [MCP_ENV_TEST_PORT]
        env_file: session.env
        services:
          svc:
            command: ["sh", "-c", "sleep 60"]
            env_file: svc.env
            environment:
              SECRET: "s3cr3t"
    "#};
    boot_mcp_session_with_yaml(project, "mcp-env-test", yaml)
}

/// `get_session_env` arguments for the session `selector` names.
fn env_args(selector: &str, service: Option<&str>, names: Option<&[&str]>) -> SessionEnvArgs {
    SessionEnvArgs {
        session: Some(selector.to_string()),
        service: service.map(str::to_string),
        names: names.map(|names| names.iter().map(ToString::to_string).collect()),
    }
}

/// The session's own environment, its env file included, comes back by name only unless
/// the caller asks for names, and every result says which session answered.
#[tokio::test]
async fn get_session_env_discloses_session_values_only_when_asked() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let (session, selector) = boot_env_session(project.path())?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();

    // Names only, so the env file's secret stays out of the transcript
    let Json(names_only) = server
        .get_session_env(Parameters(env_args(&selector, None, None)))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert_eq!(names_only.session_ref.session, "mcp-env-test");
    assert_eq!(
        names_only.session_ref.config_path,
        project
            .path()
            .canonicalize()?
            .join("micromux.yaml")
            .to_string_lossy()
    );
    assert!(!serde_json::to_string(&names_only)?.contains("s3ss10n"));
    assert_eq!(
        (names_only.service, names_only.stale, names_only.variables),
        (None, None, None)
    );
    let names = names_only
        .names
        .ok_or_else(|| eyre::eyre!("session names are missing"))?;
    for name in ["MCP_ENV_TEST_PORT", "MICROMUX_SESSION", "SESSION_SECRET"] {
        assert!(names.iter().any(|listed| listed == name), "{name}");
    }

    // Values for the requested names
    let Json(values) = server
        .get_session_env(Parameters(env_args(
            &selector,
            None,
            Some(&["MCP_ENV_TEST_PORT", "SESSION_SECRET"]),
        )))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    let variables = values
        .variables
        .ok_or_else(|| eyre::eyre!("session values are missing"))?;
    let port = variables
        .get("MCP_ENV_TEST_PORT")
        .ok_or_else(|| eyre::eyre!("the allocated port is missing"))?;
    assert!(port.parse::<u16>().is_ok(), "{port}");
    assert_eq!(
        variables.get("SESSION_SECRET").map(String::as_str),
        Some("s3ss10n")
    );

    session.finish().await
}

/// A release while nobody waits keeps the grant through the MCP tools, and a reservation wait
/// reports it without extending its deadline or listing services to start.
#[tokio::test]
async fn wait_for_reservation_reports_a_released_grant_as_it_is() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    // `viewer` needs the same resource but does not run, which a grant once listed as a
    // service to start.
    let yaml = indoc::indoc! {r#"
        version: 1
        services:
          app:
            command: ["sh", "-c", "sleep 60"]
            resource: desk
          viewer:
            command: ["sh", "-c", "sleep 60"]
            resource: desk
            disabled: true
    "#};
    let (session, _) = boot_mcp_session_with_yaml(project.path(), "mcp-reservation-test", yaml)?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();
    let resource = || crate::ResourceArgs {
        resource: "desk".to_string(),
    };
    // The session takes the free resource as `app` starts.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let released = loop {
        let Json(released) = server
            .release_resource(Parameters(resource()))
            .await
            .map_err(|err| eyre::eyre!(err.message))?;
        if released.reply.state == micromux::ReservationState::Granted {
            break released;
        }
        assert_that!(
            tokio::time::Instant::now(),
            lt(deadline),
            "the session never held the resource: {:?}",
            released.reply
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(released.renew_in_secs.is_some_and(|secs| secs <= 0));

    let Json(waited) = server
        .wait_for_reservation(Parameters(crate::ReservationWaitArgs {
            resource: "desk".to_string(),
            timeout_secs: Some(10),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(
        matches!(waited.status, crate::ReservationWaitStatus::Granted),
        "{:?}",
        waited.detail
    );
    let deadline = |result: &crate::ReservationResult| {
        result.reply.own_claim().map(|claim| claim.renew_by_unix_ms)
    };
    assert_eq!(
        waited.reply.as_ref().and_then(deadline),
        deadline(&released)
    );
    let json = serde_json::to_value(&waited)?;
    let reply = json
        .get("reply")
        .ok_or_else(|| eyre::eyre!("the grant is missing: {json}"))?;
    assert!(reply.get("services").is_none(), "{json}");

    session.finish().await
}

/// A service's environment comes back by name only unless the caller asks for names.
#[tokio::test]
async fn get_session_env_discloses_service_values_only_when_asked() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let (session, selector) = boot_env_session(project.path())?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();

    // Names only, so its secrets stay out of the transcript
    let Json(names_only) = server
        .get_session_env(Parameters(env_args(&selector, Some("svc"), None)))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(!serde_json::to_string(&names_only)?.contains("s3cr3t"));
    assert!(names_only.variables.is_none());
    assert_eq!(names_only.stale, Some(false));
    let names = names_only
        .names
        .ok_or_else(|| eyre::eyre!("service names are missing"))?;
    for name in [
        "FROM_ENV_FILE",
        "MCP_ENV_TEST_PORT",
        "SECRET",
        "SESSION_SECRET",
    ] {
        assert!(names.iter().any(|listed| listed == name), "{name}");
    }

    // Values for the requested names, and the ones that are not set
    let Json(values) = server
        .get_session_env(Parameters(env_args(
            &selector,
            Some("svc"),
            Some(&["SECRET", "NOT_SET"]),
        )))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert_eq!(
        values.variables,
        Some(BTreeMap::from([(
            "SECRET".to_string(),
            "s3cr3t".to_string()
        )]))
    );
    assert_eq!(values.missing, ["NOT_SET"]);
    assert_eq!(values.service.as_deref(), Some("svc"));

    // An unknown service is a typed error.
    let unknown = server
        .get_session_env(Parameters(env_args(&selector, Some("nope"), None)))
        .await;
    assert!(
        unknown
            .as_ref()
            .is_err_and(|err| err.message.contains("UnknownService")),
        "{:?}",
        unknown.map(|_| ())
    );

    session.finish().await
}

#[tokio::test]
async fn reconcile_config_round_trips_through_the_mcp_tool() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let (session, selector) = boot_dynamic_mcp_session(project.path())?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();
    std::fs::write(
        project.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            control:
              dynamic_services:
                enabled: true
                allowed_working_roots: [.]
                max_services: 2
                max_lifetime: 1m
            services:
              base:
                command: ["sh", "-c", "sleep 60"]
              disabled:
                command: ["sh", "-c", "sleep 60"]
                disabled: true
              added:
                command: ["sh", "-c", "sleep 60"]
        "#},
    )?;

    let Json(dry_run) = server
        .reconcile_config(Parameters(ReconcileConfigArgs {
            session: Some(selector.clone()),
            dry_run: true,
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(dry_run.dry_run);
    assert_ne!(dry_run.session_ref.id, "");
    assert_eq!(dry_run.actions.len(), 1);
    assert_eq!(dry_run.actions[0].service, "added");
    assert_eq!(
        dry_run.actions[0].action,
        micromux::ReconcileActionKind::Added
    );
    assert_json_keys(
        &dry_run,
        &["session", "id", "pid", "config_path", "dry_run", "actions"],
    )?;
    let Json(before_apply) = server
        .list_services(Parameters(SessionArgs {
            session: Some(selector.clone()),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(
        before_apply
            .services
            .iter()
            .all(|snapshot| snapshot.id != "added")
    );

    let Json(applied) = server
        .reconcile_config(Parameters(ReconcileConfigArgs {
            session: Some(selector.clone()),
            dry_run: false,
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(!applied.dry_run);
    assert_eq!(applied.actions, dry_run.actions);
    let Json(after_apply) = server
        .list_services(Parameters(SessionArgs {
            session: Some(selector),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(
        after_apply
            .services
            .iter()
            .any(|snapshot| snapshot.id == "added")
    );

    session.finish().await?;
    Ok(())
}

#[tokio::test]
async fn start_dynamic_and_wait_returns_success_failure_and_replay_context() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let (session, selector) = boot_dynamic_mcp_session(project.path())?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();
    let mut healthy_params = dynamic_params_for(
        "healthy-job",
        &[
            "sh",
            "-c",
            "echo bundled-ready; touch bundle.ready; sleep 60",
        ],
        Some("bundle-healthy"),
    );
    healthy_params.spec.healthcheck = SpecField::Value(HealthcheckSpec {
        test: vec![
            "sh".to_string(),
            "-c".to_string(),
            "test -f bundle.ready".to_string(),
        ],
        interval: Duration::from_millis(10),
        timeout: Duration::from_secs(1),
        ..HealthcheckSpec::default()
    });

    let Json(healthy) = server
        .start_dynamic_service_and_wait(Parameters(StartDynamicAndWaitArgs {
            session: Some(selector.clone()),
            params: healthy_params.clone(),
            timeout_secs: Some(5),
            log_limit: Some(20),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(matches!(healthy.outcome.status, WaitStatus::Healthy));
    assert!(
        healthy
            .logs
            .iter()
            .any(|entry| entry.line.contains("bundled-ready"))
    );
    assert!(healthy.diagnosis.is_none());

    let Json(replayed) = server
        .start_dynamic_service_and_wait(Parameters(StartDynamicAndWaitArgs {
            session: Some(selector.clone()),
            params: healthy_params,
            timeout_secs: Some(5),
            log_limit: Some(20),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(replayed.receipt.idempotent_replay);
    assert!(matches!(replayed.outcome.status, WaitStatus::Healthy));

    let failing_params = dynamic_params_for(
        "failing-job",
        &["micromux-definitely-missing-command"],
        None,
    );
    let Json(failed) = server
        .start_dynamic_service_and_wait(Parameters(StartDynamicAndWaitArgs {
            session: Some(selector),
            params: failing_params,
            timeout_secs: Some(5),
            log_limit: Some(20),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(matches!(failed.outcome.status, WaitStatus::Exited));
    assert_eq!(failed.snapshot.last_exit_code, Some(-1));
    assert!(failed.diagnosis.is_some());
    assert!(
        failed
            .events
            .iter()
            .any(|event| event.kind == micromux::ServiceEventKind::SpawnFailed)
    );

    session.finish().await?;
    Ok(())
}

#[tokio::test]
async fn wait_for_exit_returns_job_output_times_out_and_rejects_disabled() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let (session, selector) = boot_dynamic_mcp_session(project.path())?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();
    let params = dynamic_params_for("job", &["sh", "-c", "sleep 0.2; echo done; exit 3"], None);
    let Json(started) = server
        .start_dynamic_service(Parameters(DynamicServiceArgs {
            session: Some(selector.clone()),
            params,
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;

    let Json(exited) = server
        .wait_for_exit(Parameters(WaitForExitArgs {
            service: "job".to_string(),
            session: Some(selector.clone()),
            after_generation: Some(started.receipt.observed_generation),
            timeout_secs: Some(5),
            log_limit: Some(20),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(matches!(exited.status, WaitForExitStatus::Exited));
    assert_eq!(exited.exit_code, Some(3));
    assert!(exited.logs.iter().any(|entry| entry.line.contains("done")));

    let Json(timed_out) = server
        .wait_for_exit(Parameters(WaitForExitArgs {
            service: "base".to_string(),
            session: Some(selector.clone()),
            after_generation: None,
            timeout_secs: Some(1),
            log_limit: Some(20),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(matches!(timed_out.status, WaitForExitStatus::Timeout));
    assert_eq!(timed_out.exit_code, None);

    let disabled = server
        .wait_for_exit(Parameters(WaitForExitArgs {
            service: "disabled".to_string(),
            session: Some(selector),
            after_generation: None,
            timeout_secs: Some(1),
            log_limit: Some(20),
        }))
        .await
        .err()
        .ok_or_else(|| eyre::eyre!("disabled service unexpectedly waited"))?;
    assert!(disabled.message.contains("disabled with no qualifying run"));

    session.finish().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_ready_runs_jobs_to_completion() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let yaml = indoc::indoc! {r#"
        version: 1
        services:
          seed:
            kind: job
            command: ["sh", "-c", "sleep 2"]
          reset:
            kind: job
            run: manual
            command: ["sh", "-c", "true"]
          off:
            kind: job
            disabled: true
            command: ["sh", "-c", "true"]
    "#};
    let (session, selector) = boot_mcp_session_with_yaml(project.path(), "mcp-jobs-test", yaml)?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();

    for (service, expected) in [
        ("seed", &[EnsureActionKind::Waited][..]),
        (
            "reset",
            &[EnsureActionKind::RanJob, EnsureActionKind::Waited][..],
        ),
        (
            "off",
            &[EnsureActionKind::EnabledService, EnsureActionKind::Waited][..],
        ),
    ] {
        let Json(ready) = server
            .ensure_service_ready(Parameters(EnsureReadyArgs {
                service: service.to_string(),
                session: Some(selector.clone()),
                path: None,
                timeout_secs: Some(10),
                log_limit: Some(2),
            }))
            .await
            .map_err(|err| eyre::eyre!(err.message))?;
        assert!(
            matches!(ready.outcome.status, WaitStatus::Completed),
            "{service} did not complete: {:?} {:?}",
            ready.snapshot.execution,
            ready.snapshot.kind
        );
        assert_eq!(ready.snapshot.execution, Execution::Completed);
        let kinds = ready
            .actions
            .iter()
            .map(|action| serde_json::to_value(&action.kind))
            .collect::<Result<Vec<_>, _>>()?;
        let expected = expected
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(kinds, expected, "{service}");
    }

    session.finish().await?;
    Ok(())
}

#[tokio::test]
async fn waits_fail_fast_behind_a_dependency_that_will_not_restart() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let (session, selector) = boot_dynamic_mcp_session(project.path())?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();
    let Json(seed) = server
        .start_dynamic_service(Parameters(DynamicServiceArgs {
            session: Some(selector.clone()),
            params: dynamic_params_for("seed", &["sh", "-c", "exit 4"], None),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    server
        .wait_for_exit(Parameters(WaitForExitArgs {
            service: "seed".to_string(),
            session: Some(selector.clone()),
            after_generation: Some(seed.receipt.observed_generation),
            timeout_secs: Some(5),
            log_limit: Some(1),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    let mut api = dynamic_params_for("api", &["sh", "-c", "sleep 60"], None);
    api.spec.depends_on = Some(vec![micromux::DependencySpec {
        service: "seed".to_string(),
        condition: Some(micromux::DependencyCondition::CompletedSuccessfully),
    }]);
    server
        .start_dynamic_service(Parameters(DynamicServiceArgs {
            session: Some(selector.clone()),
            params: api,
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;

    let started = tokio::time::Instant::now();
    let healthy = server
        .wait_for_healthy(Parameters(WaitArgs {
            service: "api".to_string(),
            session: Some(selector.clone()),
            after_generation: None,
            timeout_secs: Some(30),
        }))
        .await
        .err()
        .ok_or_else(|| eyre::eyre!("a health wait behind a failed dependency resolved"))?;
    let exit = server
        .wait_for_exit(Parameters(WaitForExitArgs {
            service: "api".to_string(),
            session: Some(selector.clone()),
            after_generation: None,
            timeout_secs: Some(30),
            log_limit: Some(1),
        }))
        .await
        .err()
        .ok_or_else(|| eyre::eyre!("an exit wait behind a failed dependency resolved"))?;
    // A bundle reports the failure as its outcome, keeping what its mutation did.
    let Json(bundle) = server
        .restart_service_and_wait(Parameters(RestartAndWaitArgs {
            service: "api".to_string(),
            session: Some(selector.clone()),
            timeout_secs: Some(30),
            log_limit: Some(1),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(matches!(
        bundle.outcome.status,
        WaitStatus::DependencyFailed
    ));
    assert_eq!(
        bundle
            .outcome
            .dependency_failure
            .as_ref()
            .map(|failure| (failure.service.as_str(), failure.exit_code)),
        Some(("seed", Some(4)))
    );
    assert!(
        bundle
            .events
            .iter()
            .any(|event| event.kind == micromux::ServiceEventKind::DependencyFailed)
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    for error in [healthy, exit] {
        assert!(
            error
                .message
                .contains("dependency `seed` exited with code 4 and will not restart"),
            "{}",
            error.message
        );
        assert_eq!(
            error.data.as_ref().and_then(|data| data.get("exit_code")),
            Some(&serde_json::json!(4))
        );
    }

    session.finish().await?;
    Ok(())
}

#[tokio::test]
async fn dynamic_service_lifecycle_crosses_the_mcp_tool_layer() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let (session, selector) = boot_dynamic_mcp_session(project.path())?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();
    let params = dynamic_params(Some("create-debug"));

    let Json(created) = server
        .start_dynamic_service(Parameters(DynamicServiceArgs {
            session: Some(selector.clone()),
            params: params.clone(),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert_eq!(created.receipt.service, "debug");
    assert_eq!(created.receipt.revision, 1);
    assert!(!created.receipt.idempotent_replay);

    let Json(replayed) = server
        .start_dynamic_service(Parameters(DynamicServiceArgs {
            session: Some(selector.clone()),
            params,
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(replayed.receipt.idempotent_replay);
    assert_eq!(replayed.receipt.revision, created.receipt.revision);

    let Json(listed) = server
        .list_services(Parameters(SessionArgs {
            session: Some(selector.clone()),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    let dynamic = listed
        .services
        .iter()
        .find(|snapshot| snapshot.id == "debug")
        .ok_or_else(|| eyre::eyre!("dynamic service is missing from roster"))?;
    assert_eq!(dynamic.origin, micromux::OriginKind::Dynamic);
    assert_eq!(dynamic.dynamic.as_ref().map(|info| info.revision), Some(1));

    assert_dynamic_renewal_and_events(&server, &selector).await?;

    let stale = server
        .replace_dynamic_service(Parameters(ReplaceDynamicServiceArgs {
            expected_revision: 0,
            session: Some(selector.clone()),
            params: dynamic_params(None),
        }))
        .await
        .err()
        .ok_or_else(|| eyre::eyre!("stale replacement was accepted"))?;
    assert!(stale.message.contains("RevisionMismatch"));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !dynamic_log_visible(&server, &selector).await? {
        assert_that!(
            tokio::time::Instant::now(),
            lt(deadline),
            "dynamic service log did not become visible"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let Json(stopped) = server
        .stop_dynamic_service(Parameters(ServiceArgs {
            service: "debug".to_string(),
            session: Some(selector.clone()),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(!stopped.receipt.already_retired);

    let Json(listed) = server
        .list_services(Parameters(SessionArgs {
            session: Some(selector.clone()),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    let retired = listed
        .services
        .iter()
        .find(|snapshot| snapshot.id == "debug")
        .and_then(|snapshot| snapshot.retired);
    assert_eq!(retired, Some(micromux::RetiredReason::Stopped));
    assert!(dynamic_log_visible(&server, &selector).await?);

    session.finish().await?;
    Ok(())
}

#[tokio::test]
async fn ensure_ready_enables_waits_short_circuits_and_enriches_misses() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let (session, selector) = boot_dynamic_mcp_session(project.path())?;
    let mut server = session.server();
    server.cwd = project.path().to_path_buf();

    let Json(enabled) = server
        .ensure_service_ready(Parameters(EnsureReadyArgs {
            service: "disabled".to_string(),
            session: Some(selector.clone()),
            path: None,
            timeout_secs: Some(5),
            log_limit: Some(2),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(matches!(
        enabled.actions.as_slice(),
        [
            EnsureAction {
                kind: EnsureActionKind::EnabledService,
                ..
            },
            EnsureAction {
                kind: EnsureActionKind::Waited,
                ..
            }
        ]
    ));
    assert!(matches!(enabled.outcome.status, WaitStatus::Healthy));

    let Json(already_ready) = server
        .ensure_service_ready(Parameters(EnsureReadyArgs {
            service: "disabled".to_string(),
            session: Some(selector.clone()),
            path: None,
            timeout_secs: Some(5),
            log_limit: Some(2),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(already_ready.actions.is_empty());
    assert!(matches!(already_ready.outcome.status, WaitStatus::Healthy));

    // A client in another directory reaches the session of the project it names.
    let elsewhere = tempfile::tempdir()?;
    server.cwd = elsewhere.path().to_path_buf();
    let Json(named_by_path) = server
        .ensure_service_ready(Parameters(EnsureReadyArgs {
            service: "disabled".to_string(),
            session: None,
            path: Some(project.path().display().to_string()),
            timeout_secs: Some(5),
            log_limit: Some(2),
        }))
        .await
        .map_err(|err| eyre::eyre!(err.message))?;
    assert!(named_by_path.actions.is_empty());

    let missing = server
        .ensure_service_ready(Parameters(EnsureReadyArgs {
            service: "missing".to_string(),
            session: Some(selector),
            path: None,
            timeout_secs: Some(1),
            log_limit: Some(2),
        }))
        .await
        .err()
        .ok_or_else(|| eyre::eyre!("unknown service was accepted"))?;
    assert!(missing.message.contains("UnknownService"));
    assert!(missing.message.contains("missing"));

    session.finish().await?;
    Ok(())
}

mod start {
    use std::time::Duration;

    use color_eyre::eyre;
    use googletest::prelude::*;
    use similar_asserts::assert_eq;

    use crate::tools::sessions::{START_READY_TIMEOUT, SpawnedServe};

    /// A stand-in for a spawned session that never becomes reachable.
    struct StandIn {
        /// Whether it has exited, having written its reports at once, before the wait starts.
        exited: bool,
        /// What it writes to its stderr, and after how long.
        reports: Vec<(Duration, String)>,
    }

    impl StandIn {
        /// A stand-in that keeps running and writes `reports` as it goes.
        fn running(reports: Vec<(Duration, String)>) -> Self {
            Self {
                exited: false,
                reports,
            }
        }
    }

    /// Waits for `stand_in` and returns how long the wait lasted and how it ended.
    async fn wait_for(
        stand_in: StandIn,
    ) -> eyre::Result<(Duration, Result<crate::StartSessionResult, String>)> {
        let directory = tempfile::tempdir()?;
        let config_path = directory.path().join("micromux.yaml");
        std::fs::write(&config_path, "version: 1\n")?;
        let config_path = micromux_control::CanonicalConfigPath::new(&config_path)?;
        let endpoints = [micromux_control::endpoint_for(
            directory.path(),
            &config_path,
        )];
        let stderr_path = directory.path().join("serve.stderr");
        std::fs::write(&stderr_path, "")?;
        let mut child =
            tokio::process::Command::new(if stand_in.exited { "true" } else { "sleep" })
                .args(if stand_in.exited {
                    &[][..]
                } else {
                    &["600"][..]
                })
                .kill_on_drop(true)
                .spawn()?;
        let mut reports = stand_in.reports;
        if stand_in.exited {
            // The paused clock runs ahead of a real process, so the stand-in has exited, and
            // said why, before the wait starts; the exit stays observable once reaped.
            let mut written = String::new();
            for (_, line) in reports.drain(..) {
                written.push_str(&line);
                written.push('\n');
            }
            std::fs::write(&stderr_path, written)?;
            child.wait().await?;
        }
        let report = {
            let stderr_path = stderr_path.clone();
            async move {
                let mut written = String::new();
                for (after, line) in reports {
                    tokio::time::sleep(after).await;
                    written.push_str(&line);
                    written.push('\n');
                    std::fs::write(&stderr_path, &written)?;
                }
                Ok::<_, std::io::Error>(())
            }
        };
        let started = tokio::time::Instant::now();
        let (result, reported) = tokio::join!(
            crate::await_spawned_session(
                SpawnedServe { child, stderr_path },
                &endpoints,
                &config_path,
            ),
            report
        );
        reported?;
        Ok((
            started.elapsed(),
            result.map_err(|err| err.message.to_string()),
        ))
    }

    /// The line a session prints while it waits for a previous session's cleanups.
    fn previous_cleanup(bound: Duration) -> String {
        micromux::PreviousCleanupWait {
            services: vec!["infra".to_string()],
            bound,
        }
        .to_string()
    }

    /// A spawned session gets the ordinary start time, and, once it says it waits for a previous
    /// session's cleanups, that wait plus an ordinary start, even when it says so at the last
    /// moment; a session that never comes up is stopped then.
    #[tokio::test(start_paused = true)]
    async fn a_waiting_start_gets_the_time_its_waits_need() -> eyre::Result<()> {
        let cleanup = Duration::from_secs(200);
        // Each check of the session takes a poll of 150 ms.
        let slack = Duration::from_secs(1);
        // Announced just before the ordinary start runs out
        let late = START_READY_TIMEOUT.saturating_sub(Duration::from_millis(100));
        let cases = [
            ("no wait", vec![], START_READY_TIMEOUT),
            (
                "previous cleanup",
                vec![(Duration::ZERO, previous_cleanup(cleanup))],
                cleanup + START_READY_TIMEOUT,
            ),
            (
                "late previous cleanup",
                vec![(late, previous_cleanup(cleanup))],
                late + cleanup + START_READY_TIMEOUT,
            ),
        ];
        for (case, reports, budget) in cases {
            let (waited, result) = wait_for(StandIn::running(reports)).await?;
            assert!(
                waited >= budget && waited < budget + slack,
                "{case}: waited {waited:?}, expected {budget:?}"
            );
            assert!(
                matches!(&result, Err(message) if message.contains("did not become reachable")),
                "{case}: {result:?}"
            );
        }
        Ok(())
    }

    /// A spawned session that finds another session of its config already starting exits, and the
    /// tool then gives that other session an ordinary start and reports it as still starting,
    /// rather than failing or stopping anything; one whose process is gone by then is reported
    /// as failed.
    #[tokio::test(start_paused = true)]
    async fn a_start_in_progress_is_reported_as_still_starting() -> eyre::Result<()> {
        // This test process stands in for the session that is starting.
        let holder = std::process::id();
        let held = micromux_control::ClaimError::Held { pid: Some(holder) }.to_string();
        let (waited, result) = wait_for(StandIn {
            exited: true,
            reports: vec![(Duration::ZERO, format!("Error: {held}"))],
        })
        .await?;
        let report = result.map_err(|message| eyre::eyre!(message))?;
        assert!(!report.started);
        assert_eq!(report.reachable, Some(false));
        assert_eq!(report.pid, Some(holder));
        assert!(
            report
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains(micromux_control::SESSION_ALREADY_STARTING)),
            "{:?}",
            report.reason
        );
        assert!(
            waited >= START_READY_TIMEOUT && waited < START_READY_TIMEOUT + Duration::from_secs(1),
            "{waited:?}"
        );

        // A holder whose process has exited
        let mut gone = tokio::process::Command::new("true").spawn()?;
        let gone_pid = gone
            .id()
            .ok_or_else(|| eyre::eyre!("the process has no pid"))?;
        gone.wait().await?;
        let held = micromux_control::ClaimError::Held {
            pid: Some(gone_pid),
        }
        .to_string();
        let (_, result) = wait_for(StandIn {
            exited: true,
            reports: vec![(Duration::ZERO, format!("Error: {held}"))],
        })
        .await?;
        assert!(
            matches!(&result, Err(message) if message.contains("exited before it became reachable")),
            "{result:?}"
        );
        Ok(())
    }
}
