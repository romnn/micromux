//! End-to-end control-plane tests: boot a real core, bind an endpoint, drive it over the socket.

#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use color_eyre::eyre;
use googletest::prelude::*;
use micromux::CancellationToken;
use micromux_control::{
    Client, ControlEndpoint, ControlServer, EndpointProbeResult, ErrorCode, Request, Response,
    SessionIdentity, bind, endpoint_owner_lock_held, probe_runtime_dir,
};
use similar_asserts::assert_eq;

fn unique_dir(prefix: &str) -> eyre::Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new()
        .prefix(&format!("micromux-control-{prefix}-"))
        .tempdir_in(socket_test_base())?)
}

/// Base directory for endpoint sockets in tests. macOS caps `AF_UNIX` paths at `SUN_LEN` (104
/// bytes) and its default temp dir (`/var/folders/…`) is long enough that the appended
/// `<hash>.sock` overflows it, so root sockets under the short, always-present `/tmp`.
fn socket_test_base() -> std::path::PathBuf {
    let tmp = std::path::PathBuf::from("/tmp");
    if tmp.is_dir() {
        tmp
    } else {
        std::env::temp_dir()
    }
}

struct Session {
    endpoint: ControlEndpoint,
    reader: micromux::SessionModelReader,
    /// The live summary the TUI reads in process.
    status: micromux::SessionStatus,
    /// The terminal capability the session's own TUI would hold.
    terminal: micromux::TerminalControl,
    shutdown: CancellationToken,
    _runner: tokio::task::JoinHandle<Result<(), micromux::Error>>,
}

fn build_session(dir: &Path, command: &str) -> eyre::Result<Session> {
    let yaml = indoc::formatdoc!(
        r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "{command}"]
        "#
    );
    build_session_yaml(dir, &yaml)
}

fn build_session_yaml(dir: &Path, yaml: &str) -> eyre::Result<Session> {
    build_session_with(dir, yaml, |config| {
        Ok(micromux::Micromux::with_session(
            config,
            micromux::Session::establish(config, &private_registry(dir))?,
        )?
        .with_cache_directory(dir.join("cache")))
    })
}

/// Builds a session with routes, which needs a latched proxy port; nothing registers the routes
/// with a proxy, so no proxy has to run.
fn build_routed_session(dir: &Path, yaml: &str) -> eyre::Result<Session> {
    build_session_with(dir, yaml, |config| {
        let mut session = micromux::Session::establish(config, &private_registry(dir))?;
        session.set_proxy_port(8080);
        Ok(micromux::Micromux::with_session(config, session)?
            .with_cache_directory(dir.join("cache")))
    })
}

/// A port registry of the test's own, so its sessions never register with the user's.
fn private_registry(dir: &Path) -> micromux::PortRegistry {
    micromux::PortRegistry::at(dir.join("registry"))
}

fn build_session_with(
    dir: &Path,
    yaml: &str,
    mux: impl FnOnce(&micromux::ConfigFile<usize>) -> eyre::Result<micromux::Micromux>,
) -> eyre::Result<Session> {
    let mut diagnostics = vec![];
    let mut config = micromux::from_str(yaml, dir, 0usize, None, &mut diagnostics)
        .map_err(|err| eyre::eyre!("parse config: {err}"))?;
    let config_path = dir.join("micromux.yaml");
    std::fs::write(&config_path, yaml)?;
    // Mirror production startup: the endpoint is derived from the canonical config path (the
    // `CanonicalConfigPath` signature makes any other input a compile error).
    let config_path = micromux_control::CanonicalConfigPath::new(&config_path)?;
    config.config_path = Some(config_path.as_path().to_path_buf());
    let mux = Arc::new(mux(&config)?);

    let shutdown = CancellationToken::new();
    let (runner, handles) = mux.clone().start(shutdown.clone());
    let runner = tokio::spawn(runner);

    let endpoint = micromux_control::endpoint_for(dir, &config_path);
    let guard = bind(&endpoint)?.ok_or_else(|| eyre::eyre!("failed to acquire endpoint lock"))?;
    let identity = SessionIdentity::new("test".to_string(), dir, &config_path);
    let server = Arc::new(
        ControlServer::new(
            handles.reader.clone(),
            handles.service_control(),
            identity,
            handles.dynamic_services.clone(),
        )
        .with_session_status(handles.session.clone())
        .with_terminal(handles.terminal.clone()),
    );
    tokio::spawn({
        let shutdown = shutdown.clone();
        async move { server.serve(guard, shutdown).await }
    });

    Ok(Session {
        endpoint,
        reader: handles.reader,
        status: handles.session,
        terminal: handles.terminal,
        shutdown,
        _runner: runner,
    })
}

/// `Describe` reports the session's name and allocated ports, which MCP's `list_sessions` and
/// `get_session_urls` pass on to agents.
#[tokio::test]
async fn describe_reports_the_session_name_and_allocated_ports() -> eyre::Result<()> {
    let dir = unique_dir("describe-session")?;
    let session = build_session_yaml(
        dir.path(),
        indoc::indoc! {r"
            version: 1
            session: { name: described }
            allocate_ports: [APP_PORT]
            services: {}
        "},
    )?;

    let mut client = Client::connect(&session.endpoint).await?;
    let Response::Description(info) = client.request(Request::Describe).await? else {
        eyre::bail!("expected a description");
    };
    let summary = info
        .session
        .ok_or_else(|| eyre::eyre!("the description carries no session"))?;

    assert_eq!(summary.name, "described");
    assert_eq!(summary.domain, "described.localhost");
    let port = summary
        .allocated_ports
        .get("APP_PORT")
        .ok_or_else(|| eyre::eyre!("APP_PORT is missing"))?;
    assert!((20000..=32767).contains(port), "{port}");
    assert_eq!(summary.routing, None);

    session.shutdown.cancel();
    Ok(())
}

/// `GetEnvironment` returns the session's variables, or a service's `env_file` and inline
/// entries with those variables pinned over them, and types an unknown service.
#[tokio::test]
async fn environment_crosses_the_socket() -> eyre::Result<()> {
    let dir = unique_dir("environment")?;
    std::fs::write(dir.path().join("svc.env"), "FROM_ENV_FILE=from-file\n")?;
    let session = build_session_yaml(
        dir.path(),
        indoc::indoc! {r#"
            version: 1
            allocate_ports: [ENVIRONMENT_TEST_PORT]
            services:
              svc:
                name: Display Name
                command: ["sh", "-c", "sleep 60"]
                env_file: svc.env
                environment:
                  INLINE: "inline ${FROM_ENV_FILE}"
                  ENVIRONMENT_TEST_PORT: "1"
        "#},
    )?;
    let mut client = Client::connect(&session.endpoint).await?;

    let Response::Environment(pins) = client
        .request(Request::GetEnvironment { service: None })
        .await?
    else {
        eyre::bail!("expected the session's environment");
    };
    let port = pins
        .variables
        .get("ENVIRONMENT_TEST_PORT")
        .ok_or_else(|| eyre::eyre!("the allocated port is missing"))?
        .clone();
    assert_eq!(
        pins.variables
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "ENVIRONMENT_TEST_PORT",
            "MICROMUX_HOST_SUFFIX",
            "MICROMUX_PROXY_PORT",
            "MICROMUX_SESSION",
            "MICROMUX_SESSION_DOMAIN",
        ]
    );
    // An unnamed session is named after its directory, which keeps parallel tests apart.
    let directory_name = dir
        .path()
        .file_name()
        .ok_or_else(|| eyre::eyre!("the test directory has no name"))?
        .to_string_lossy();
    assert_eq!(
        pins.variables.get("MICROMUX_SESSION"),
        Some(&micromux::session::slugify(&directory_name))
    );
    assert!(!pins.stale);

    // The service's own entries resolve, and the allocated port wins over its inline definition.
    let Response::Environment(service) = client
        .request(Request::GetEnvironment {
            service: Some("svc".to_string()),
        })
        .await?
    else {
        eyre::bail!("expected the service's environment");
    };
    assert_eq!(
        service.variables.get("FROM_ENV_FILE").map(String::as_str),
        Some("from-file")
    );
    assert_eq!(
        service.variables.get("INLINE").map(String::as_str),
        Some("inline from-file")
    );
    assert_eq!(service.variables.get("ENVIRONMENT_TEST_PORT"), Some(&port));
    assert!(!service.variables.contains_key("TERM"));
    assert!(!service.stale);

    // Only the exact id selects a service; the display name does not.
    for unknown in ["nope", "Display Name"] {
        let response = client
            .request(Request::GetEnvironment {
                service: Some(unknown.to_string()),
            })
            .await?;
        assert!(
            matches!(
                response,
                Response::Error {
                    code: micromux_control::ErrorCode::UnknownService,
                    ..
                }
            ),
            "{unknown}: {response:?}"
        );
    }

    session.shutdown.cancel();
    Ok(())
}

/// Only `GetSessionEnvironment` adds the session-wide `env_file`, whose values may be secrets,
/// to the session's variables; `GetEnvironment` without a service keeps returning them alone,
/// because older clients show those values unasked.
#[tokio::test]
async fn only_the_session_environment_carries_the_session_env_file() -> eyre::Result<()> {
    let dir = unique_dir("session-environment")?;
    std::fs::write(dir.path().join("session.env"), "SESSION_SECRET=s3cr3t\n")?;
    let session = build_session_yaml(
        dir.path(),
        indoc::indoc! {r#"
            version: 1
            env_file: session.env
            services:
              svc:
                command: ["sh", "-c", "sleep 60"]
        "#},
    )?;
    let mut client = Client::connect(&session.endpoint).await?;

    let Response::Environment(variables) = client
        .request(Request::GetEnvironment { service: None })
        .await?
    else {
        eyre::bail!("expected the session's variables");
    };
    assert!(!variables.variables.contains_key("SESSION_SECRET"));

    let Response::Environment(own) = client.request(Request::GetSessionEnvironment).await? else {
        eyre::bail!("expected the session's own environment");
    };
    let mut without_the_file = own.variables.clone();
    assert_eq!(
        without_the_file.remove("SESSION_SECRET").as_deref(),
        Some("s3cr3t")
    );
    assert_eq!(without_the_file, variables.variables);

    session.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn health_history_is_oldest_first_and_unknown_services_are_typed() -> eyre::Result<()> {
    let dir = unique_dir("health-history")?;
    let session = build_session_yaml(
        dir.path(),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "sleep 60"]
                healthcheck:
                  test: ["CMD-SHELL", "echo unhealthy; exit 1"]
                  start_delay: "10ms"
                  interval: "100ms"
                  timeout: "1s"
                  retries: 20
        "#},
    )?;

    let response = request_until(
        &session.endpoint,
        Request::GetHealthHistory {
            service: "svc".to_string(),
        },
        |response| matches!(response, Response::HealthHistory { attempts } if attempts.len() >= 2),
    )
    .await?;
    let Response::HealthHistory { attempts } = response else {
        eyre::bail!("expected health history, got {response:?}");
    };
    let model_attempts = session.reader.healthchecks("svc");
    assert!(attempts.len() >= 2);
    assert!(
        attempts
            .windows(2)
            .all(|pair| pair[0].attempt < pair[1].attempt)
    );
    assert_eq!(
        attempts
            .iter()
            .map(|attempt| attempt.attempt)
            .collect::<Vec<_>>(),
        model_attempts
            .iter()
            .take(attempts.len())
            .map(|attempt| attempt.attempt)
            .collect::<Vec<_>>()
    );

    let mut client = Client::connect(&session.endpoint).await?;
    let unknown = client
        .request(Request::GetHealthHistory {
            service: "nope".to_string(),
        })
        .await?;
    assert!(matches!(
        unknown,
        Response::Error {
            code: micromux_control::ErrorCode::UnknownService,
            ..
        }
    ));

    session.shutdown.cancel();
    Ok(())
}

fn dynamic_params(id: &str, command: &[&str]) -> micromux::DynamicServiceParams {
    let spec = micromux::PartialServiceSpec {
        command: Some(command.iter().map(|part| (*part).to_string()).collect()),
        environment: Some(
            [("PRIVATE_VALUE".to_string(), "secret".to_string())]
                .into_iter()
                .collect(),
        ),
        ..micromux::PartialServiceSpec::default()
    };
    micromux::DynamicServiceParams {
        service: id.to_string(),
        spec,
        from_service: None,
        extra_args: Vec::new(),
        expires_after: Some(micromux::Lease::After(Duration::from_secs(30))),
        owner: Some("integration-test".to_string()),
        idempotency_key: None,
    }
}

async fn dynamic_caps(client: &mut Client) -> eyre::Result<micromux_control::DynamicServicesCaps> {
    client
        .describe()
        .await?
        .capabilities
        .and_then(|capabilities| capabilities.dynamic_services)
        .ok_or_else(|| eyre::eyre!("dynamic capability missing"))
}

async fn request_until<F>(
    endpoint: &ControlEndpoint,
    request: Request,
    mut predicate: F,
) -> eyre::Result<Response>
where
    F: FnMut(&Response) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(mut client) = Client::connect(endpoint).await {
            let response = client.request(request.clone()).await?;
            if predicate(&response) {
                return Ok(response);
            }
        }
        assert_that!(
            tokio::time::Instant::now(),
            lt(deadline),
            "timed out waiting for a matching response"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn has_log_line(reader: &micromux::SessionModelReader, expected: &str) -> bool {
    reader
        .logs("svc", None)
        .iter()
        .any(|line| line.line.trim() == expected)
}

/// Sends `request` over `client` until the service logs `expected`, because input written before
/// a resize the scheduler has not applied yet, or before the service runs, cannot produce it.
async fn send_until_logged(
    client: &mut Client,
    reader: &micromux::SessionModelReader,
    request: Request,
    expected: &str,
) -> eyre::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        // A service that has not started yet refuses input; anything else is a failure.
        match client.request(request.clone()).await? {
            Response::TerminalQueued
            | Response::Error {
                code: ErrorCode::InvalidState,
                ..
            } => {}
            other => eyre::bail!("unexpected response: {other:?}"),
        }
        let poll_until = tokio::time::Instant::now() + Duration::from_millis(200);
        while tokio::time::Instant::now() < poll_until {
            if has_log_line(reader, expected) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_that!(
            tokio::time::Instant::now(),
            lt(deadline),
            "the service never logged {expected:?}"
        );
    }
}

/// An attached client types into a service's PTY and resizes it over the socket, and the last
/// resize from any client, the session's own TUI included, sets the size.
#[tokio::test]
async fn input_and_resizes_reach_the_service_pty_over_the_socket() -> eyre::Result<()> {
    let dir = unique_dir("terminal")?;
    let session = build_session(
        dir.path(),
        "while read line; do echo got:$$line; stty size; done",
    )?;
    let mut first = Client::connect(&session.endpoint).await?;
    let mut second = Client::connect(&session.endpoint).await?;
    let enter = |text: &str, paste: bool| Request::SendInput {
        service: "svc".to_string(),
        data: micromux_control::InputBytes::from(format!("{text}\r").into_bytes()),
        paste,
    };

    // Key input and a paste both arrive as the service's stdin.
    send_until_logged(
        &mut first,
        &session.reader,
        enter("typed", false),
        "got:typed",
    )
    .await?;
    send_until_logged(
        &mut second,
        &session.reader,
        enter("pasted", true),
        "got:pasted",
    )
    .await?;

    // An attached client's resize applies to the running PTY.
    let resized = first
        .request(Request::ResizeTerminal {
            cols: 120,
            rows: 33,
        })
        .await?;
    assert!(matches!(resized, Response::TerminalQueued), "{resized:?}");
    send_until_logged(&mut first, &session.reader, enter("a", false), "33 120").await?;

    // The session's own TUI resizing later wins over the attached client.
    assert!(session.terminal.try_resize(100, 25));
    send_until_logged(&mut first, &session.reader, enter("b", false), "25 100").await?;

    // A key batch keeps its size limit over the socket.
    let oversized = first
        .request(Request::SendInput {
            service: "svc".to_string(),
            data: micromux_control::InputBytes::from(vec![
                b'x';
                micromux::MAX_PTY_INPUT_BATCH_BYTES + 1
            ]),
            paste: false,
        })
        .await?;
    assert!(
        matches!(
            oversized,
            Response::Error {
                code: ErrorCode::LimitExceeded,
                ..
            }
        ),
        "{oversized:?}"
    );

    // And another attached client resizing after that wins again.
    let resized = second
        .request(Request::ResizeTerminal { cols: 90, rows: 21 })
        .await?;
    assert!(matches!(resized, Response::TerminalQueued), "{resized:?}");
    send_until_logged(&mut first, &session.reader, enter("c", false), "21 90").await?;

    session.shutdown.cancel();
    Ok(())
}

/// Input for a service that has exited is refused with a reason, rather than queued and dropped
/// where an attached client cannot see it.
#[tokio::test]
async fn input_for_an_exited_service_is_refused() -> eyre::Result<()> {
    let dir = unique_dir("terminal-exited")?;
    let session = build_session(dir.path(), "exit 0")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !session
        .reader
        .service("svc")
        .is_some_and(|snapshot| snapshot.execution.has_exited())
    {
        assert_that!(
            tokio::time::Instant::now(),
            lt(deadline),
            "the service never exited"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let mut client = Client::connect(&session.endpoint).await?;
    let response = client
        .request(Request::SendInput {
            service: "svc".to_string(),
            data: micromux_control::InputBytes::from(b"lost\r".to_vec()),
            paste: true,
        })
        .await?;

    assert!(
        matches!(
            &response,
            Response::Error {
                code: ErrorCode::InvalidState,
                message,
            } if message == "terminal paste discarded: svc is not running"
        ),
        "{response:?}"
    );
    session.shutdown.cancel();
    Ok(())
}

/// Descriptions used by MCP follow branch changes without restarting the supervisor.
#[tokio::test]
async fn descriptions_include_live_git_context() -> eyre::Result<()> {
    let directory = unique_dir("git")?;
    let initialized = tokio::process::Command::new("git")
        .args(["init", "--quiet", "--initial-branch=feature/first"])
        .arg(directory.path())
        .status()
        .await?;
    assert!(initialized.success());
    let session = build_session_yaml(
        directory.path(),
        indoc::indoc! {r"
        version: 1
        services: {}
    "},
    )?;
    let mut client = Client::connect(&session.endpoint).await?;
    let git = client
        .describe()
        .await?
        .session
        .and_then(|session| session.git)
        .ok_or_else(|| eyre::eyre!("missing git context"))?;
    assert_eq!(git.branch, "feature/first");
    assert_eq!(git.pull_request, None);

    std::fs::write(
        directory.path().join(".git/HEAD"),
        "ref: refs/heads/feature/second\n",
    )?;
    let git = client
        .describe()
        .await?
        .session
        .and_then(|session| session.git)
        .ok_or_else(|| eyre::eyre!("missing updated git context"))?;
    assert_eq!(git.branch, "feature/second");

    std::fs::write(
        directory.path().join(".git/HEAD"),
        "0000000000000000000000000000000000000001\n",
    )?;
    assert_eq!(
        client
            .describe()
            .await?
            .session
            .and_then(|session| session.git),
        None
    );
    session.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn describe_list_logs_and_restart_over_the_socket() -> eyre::Result<()> {
    let dir = unique_dir("e2e")?;
    let session = build_session(dir.path(), "echo hello-from-svc; sleep 60")?;

    // Describe carries identity + the configured service.
    let mut client = Client::connect(&session.endpoint).await?;
    let info = client.describe().await?;
    assert_eq!(info.name, "test");
    assert_eq!(
        info.id,
        micromux_control::endpoint_hash(&micromux_control::CanonicalConfigPath::new(
            dir.path().join("micromux.yaml"),
        )?)
    );
    assert_eq!(info.services.len(), 1);
    assert!(!info.services_truncated);
    assert_eq!(
        info.services.first().map(|s| s.id.clone()),
        Some("svc".to_string())
    );

    // The service eventually reports Running.
    let services = request_until(&session.endpoint, Request::ListServices, |response| {
        matches!(response, Response::Services(services)
            if services.first().is_some_and(|s| matches!(s.execution, micromux::Execution::Running)))
    })
    .await?;
    assert!(matches!(services, Response::Services(_)));
    let service = client
        .request(Request::GetService {
            service: "svc".to_string(),
        })
        .await?;
    assert!(matches!(service, Response::Service(service) if service.id == "svc"));

    // Logs flow through the model to the socket.
    request_until(
        &session.endpoint,
        Request::GetLogs {
            service: "svc".to_string(),
            run_generation: None,
            tail: None,
        },
        |response| {
            matches!(response, Response::Logs { lines, .. }
                if lines.iter().any(|line| line.line.contains("hello-from-svc")))
        },
    )
    .await?;

    // Restart is Accepted and carries the pre-restart generation.
    let restart = client
        .request(Request::Restart {
            service: "svc".to_string(),
        })
        .await?;
    match restart {
        Response::Accepted { services } => {
            assert_eq!(services.first().map(|a| a.observed_generation), Some(1));
        }
        other => {
            eyre::bail!("expected Accepted, got {other:?}");
        }
    }

    // An unknown service is a typed error, not a panic.
    let unknown = client
        .request(Request::Restart {
            service: "nope".to_string(),
        })
        .await?;
    assert!(matches!(
        unknown,
        Response::Error {
            code: micromux_control::ErrorCode::UnknownService,
            ..
        }
    ));

    let unknown_logs = client
        .request(Request::GetLogs {
            service: "nope".to_string(),
            run_generation: None,
            tail: None,
        })
        .await?;
    assert!(matches!(
        unknown_logs,
        Response::Error {
            code: micromux_control::ErrorCode::UnknownService,
            ..
        }
    ));

    let unknown_health = client
        .request(Request::GetHealth {
            service: "nope".to_string(),
        })
        .await?;
    assert!(matches!(
        unknown_health,
        Response::Error {
            code: micromux_control::ErrorCode::UnknownService,
            ..
        }
    ));

    session.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn reconcile_dry_run_and_apply_cross_the_socket() -> eyre::Result<()> {
    let dir = unique_dir("reconcile")?;
    let session = build_session(dir.path(), "sleep 60")?;
    let config_path = dir.path().join("micromux.yaml");
    std::fs::write(
        &config_path,
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "sleep 60"]
              added:
                command: ["sh", "-c", "sleep 60"]
        "#},
    )?;
    let mut client = Client::connect(&session.endpoint).await?;

    let dry_run = client
        .request(Request::ReconcileConfig { dry_run: true })
        .await?;
    let Response::Reconcile(dry_run) = dry_run else {
        eyre::bail!("expected reconcile receipt, got {dry_run:?}");
    };
    assert!(dry_run.dry_run);
    assert_eq!(dry_run.actions.len(), 1);
    assert_eq!(dry_run.actions[0].service, "added");
    assert_eq!(
        dry_run.actions[0].action,
        micromux::ReconcileActionKind::Added
    );
    let before_apply = client.request(Request::ListServices).await?;
    assert!(matches!(before_apply, Response::Services(services) if services.len() == 1));

    let applied = client
        .request(Request::ReconcileConfig { dry_run: false })
        .await?;
    let Response::Reconcile(applied) = applied else {
        eyre::bail!("expected reconcile receipt, got {applied:?}");
    };
    assert!(!applied.dry_run);
    assert_eq!(applied.actions, dry_run.actions);
    request_until(&session.endpoint, Request::ListServices, |response| {
        matches!(response, Response::Services(services)
        if services.iter().any(|service| {
            service.id == "added" && service.execution == micromux::Execution::Running
        }))
    })
    .await?;

    session.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn reconcile_order_is_visible_over_the_socket_without_new_runs() -> eyre::Result<()> {
    let dir = unique_dir("reconcile-order")?;
    let yaml = indoc::indoc! {r#"
        version: 1
        services:
          api: {command: ["sh", "-c", "sleep 60"]}
          worker: {command: ["sh", "-c", "sleep 60"]}
          query: {command: ["sh", "-c", "sleep 60"]}
    "#};
    let session = build_session_yaml(dir.path(), yaml)?;
    let Response::Services(before) = request_until(&session.endpoint, Request::ListServices, |response| {
        matches!(response, Response::Services(services) if services.iter().all(|service| service.execution == micromux::Execution::Running))
    }).await? else {
        eyre::bail!("expected services");
    };
    std::fs::write(
        dir.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              api: {command: ["sh", "-c", "sleep 60"]}
              query: {command: ["sh", "-c", "sleep 60"]}
              worker: {command: ["sh", "-c", "sleep 60"]}
        "#},
    )?;
    let mut client = Client::connect(&session.endpoint).await?;
    let Response::Reconcile(preview) = client
        .request(Request::ReconcileConfig { dry_run: true })
        .await?
    else {
        eyre::bail!("expected reconciliation preview");
    };
    assert_eq!(preview.actions.len(), 2);
    let Response::Services(unchanged) = client.request(Request::ListServices).await? else {
        eyre::bail!("expected services");
    };
    assert_eq!(
        unchanged
            .iter()
            .map(|service| service.id.as_str())
            .collect::<Vec<_>>(),
        ["api", "worker", "query"]
    );
    let Response::Reconcile(applied) = client
        .request(Request::ReconcileConfig { dry_run: false })
        .await?
    else {
        eyre::bail!("expected reconciliation receipt");
    };
    assert_eq!(applied.actions, preview.actions);
    let Response::Services(after) = client.request(Request::ListServices).await? else {
        eyre::bail!("expected services");
    };
    assert_eq!(
        after
            .iter()
            .map(|service| service.id.as_str())
            .collect::<Vec<_>>(),
        ["api", "query", "worker"]
    );
    for current in after {
        let previous = before
            .iter()
            .find(|service| service.id == current.id)
            .ok_or_else(|| eyre::eyre!("missing {}", current.id))?;
        assert_eq!(current.pid, previous.pid);
        assert_eq!(current.run_generation, previous.run_generation);
    }
    session.shutdown.cancel();
    Ok(())
}

/// Each route's host, port and owning service, in config order.
fn routed_owners(routes: &[micromux::Route]) -> Vec<(&str, u16, Option<&str>)> {
    routes
        .iter()
        .map(|route| (route.host.as_str(), route.port, route.service.as_deref()))
        .collect()
}

/// Routes `app` to `web`, `api` to `api`, and `admin` to a port no service lists.
const ROUTED_BEFORE: &str = indoc::indoc! {r#"
    version: 1
    routes:
      - host: app
        port: 41001
      - host: api
        port: 41002
      - host: admin
        port: 41003
    services:
      web:
        command: ["sh", "-c", "sleep 60"]
        ports: [41001]
      api:
        command: ["sh", "-c", "sleep 60"]
        ports: [41002]
"#};

/// Removes `api`, moves port 41001 from `web` to the new `frontend`, and adds `admin` for the
/// port nothing listed before.
const ROUTED_AFTER: &str = indoc::indoc! {r#"
    version: 1
    routes:
      - host: app
        port: 41001
      - host: api
        port: 41002
      - host: admin
        port: 41003
    services:
      web:
        command: ["sh", "-c", "sleep 60"]
        ports: [41004]
      frontend:
        command: ["sh", "-c", "sleep 60"]
        ports: [41001]
      admin:
        command: ["sh", "-c", "sleep 60"]
        ports: [41003]
"#};

/// After a reconcile, `Describe` (behind `ctl describe` and MCP `get_session_urls`) and the
/// in-process summary the TUI reads name each route's new owner, exactly as a session started
/// with the new config would: an added owner, a removed one, and one that moved to another
/// service.
#[tokio::test]
async fn reconcile_republishes_route_owners() -> eyre::Result<()> {
    let dir = unique_dir("route-owners")?;
    let session = build_routed_session(dir.path(), ROUTED_BEFORE)?;
    let mut client = Client::connect(&session.endpoint).await?;
    let describe = async |client: &mut Client| -> eyre::Result<Vec<micromux::Route>> {
        let Response::Description(info) = client.request(Request::Describe).await? else {
            eyre::bail!("expected a description");
        };
        Ok(info
            .session
            .ok_or_else(|| eyre::eyre!("the description carries no session"))?
            .routes)
    };

    // The startup owners
    let before = describe(&mut client).await?;
    assert_eq!(
        routed_owners(&before),
        vec![
            ("app", 41001, Some("web")),
            ("api", 41002, Some("api")),
            ("admin", 41003, None),
        ]
    );

    // A dry run changes nothing.
    std::fs::write(dir.path().join("micromux.yaml"), ROUTED_AFTER)?;
    client
        .request(Request::ReconcileConfig { dry_run: true })
        .await?;
    assert_eq!(describe(&mut client).await?, before);

    // The applied reconcile moves `app`, drops the retired `api`, and gives `admin` an owner.
    let applied = client
        .request(Request::ReconcileConfig { dry_run: false })
        .await?;
    assert!(
        matches!(applied, Response::Reconcile(ref receipt) if !receipt.dry_run),
        "{applied:?}"
    );
    let expected = vec![
        ("app", 41001, Some("frontend")),
        ("api", 41002, None),
        ("admin", 41003, Some("admin")),
    ];
    let after = describe(&mut client).await?;
    assert_eq!(routed_owners(&after), expected);
    assert_eq!(routed_owners(&session.status.current().routes), expected);

    // `restart_all` reloads the config too, so swapping the ports back moves `app` back to `web`.
    std::fs::write(
        dir.path().join("micromux.yaml"),
        ROUTED_AFTER.replace("[41004]", "[41001]").replace(
            indoc::indoc! {r"
                ports: [41001]
                  admin"},
            indoc::indoc! {r"
                ports: [41004]
                  admin"},
        ),
    )?;
    let restarted = client.request(Request::RestartAll).await?;
    assert!(
        matches!(restarted, Response::Accepted { .. }),
        "{restarted:?}"
    );
    assert_eq!(
        routed_owners(&describe(&mut client).await?),
        vec![
            ("app", 41001, Some("web")),
            ("api", 41002, None),
            ("admin", 41003, Some("admin")),
        ]
    );

    // The reconciled owners match those of a session started with the reconciled config.
    session.shutdown.cancel();
    let fresh_dir = unique_dir("route-owners-fresh")?;
    let fresh = build_routed_session(fresh_dir.path(), ROUTED_AFTER)?;
    assert_eq!(routed_owners(&fresh.status.current().routes), expected);
    fresh.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn dynamic_service_lifecycle_and_capabilities_cross_the_socket() -> eyre::Result<()> {
    let dir = unique_dir("dynamic")?;
    let session = build_session_yaml(
        dir.path(),
        indoc::indoc! {r#"
            version: 1
            control:
              dynamic_services:
                enabled: true
                allowed_working_roots: [.]
                max_services: 2
                max_lifetime: 1h
            services:
              svc:
                command: ["sh", "-c", "sleep 60"]
                environment:
                  CLONED_SECRET: hidden
        "#},
    )?;
    let mut client = Client::connect(&session.endpoint).await?;
    let before_caps = dynamic_caps(&mut client).await?;
    assert_eq!(before_caps.max_services, 2);
    assert_eq!(before_caps.live_services, 0);

    let mut params = dynamic_params("debug", &["sh", "-c", "echo debug; sleep 60"]);
    params.from_service = Some("svc".to_string());
    params.extra_args.push("clone-arg".to_string());
    let created = client
        .request(Request::StartDynamicService { params })
        .await?;
    let Response::DynamicService(created) = created else {
        eyre::bail!("expected dynamic-service receipt, got {created:?}");
    };
    assert_eq!(created.revision, 1);
    // Every service carries the session variables next to its own.
    assert_eq!(
        created.env_keys,
        vec![
            "CLONED_SECRET",
            "MICROMUX_HOST_SUFFIX",
            "MICROMUX_PROXY_PORT",
            "MICROMUX_SESSION",
            "MICROMUX_SESSION_DOMAIN",
            "PRIVATE_VALUE"
        ]
    );
    assert_eq!(
        created.command.last().map(String::as_str),
        Some("clone-arg")
    );
    assert!(!serde_json::to_string(&created)?.contains("secret"));

    request_until(&session.endpoint, Request::ListServices, |response| {
        matches!(response, Response::Services(services)
        if services.iter().any(|service| {
            service.id == "debug"
                && service.origin == micromux::OriginKind::Dynamic
                && service.execution == micromux::Execution::Running
        }))
    })
    .await?;
    assert_eq!(dynamic_caps(&mut client).await?.live_services, 1);

    let replaced = client
        .request(Request::ReplaceDynamicService {
            service: "debug".to_string(),
            expected_revision: 1,
            params: dynamic_params("debug", &["sh", "-c", "echo replaced; sleep 60"]),
        })
        .await?;
    let Response::DynamicService(replaced) = replaced else {
        eyre::bail!("expected dynamic-service receipt, got {replaced:?}");
    };
    assert_eq!(replaced.revision, 2);
    assert!(!replaced.idempotent_replay);

    let stopped = client
        .request(Request::StopDynamicService {
            service: "debug".to_string(),
        })
        .await?;
    assert!(matches!(stopped, Response::DynamicService(receipt) if !receipt.already_retired));
    // Stop is idempotent on the wire: a second request acknowledges instead of erroring.
    let stopped_again = client
        .request(Request::StopDynamicService {
            service: "debug".to_string(),
        })
        .await?;
    assert!(matches!(stopped_again, Response::DynamicService(receipt) if receipt.already_retired));
    request_until(&session.endpoint, Request::ListServices, |response| {
        matches!(response, Response::Services(services)
        if services.iter().any(|service| {
            service.id == "debug"
                && service.retired == Some(micromux::RetiredReason::Stopped)
        }))
    })
    .await?;
    assert_eq!(dynamic_caps(&mut client).await?.live_services, 0);

    session.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn renew_preserves_revision_and_guards_stale_replacements_over_the_socket() -> eyre::Result<()>
{
    let dir = unique_dir("renew")?;
    let session = build_session_yaml(
        dir.path(),
        indoc::indoc! {r#"
            version: 1
            control:
              dynamic_services:
                enabled: true
            services:
              svc:
                command: ["sh", "-c", "sleep 60"]
        "#},
    )?;
    let mut client = Client::connect(&session.endpoint).await?;
    let created = client
        .request(Request::StartDynamicService {
            params: dynamic_params("debug", &["sh", "-c", "sleep 60"]),
        })
        .await?;
    std::assert_matches!(
        created,
        Response::DynamicService(_),
        "expected dynamic-service receipt, got {created:?}"
    );

    // Renew must not bump the revision — a later replace still targets revision 1.
    let renewed = client
        .request(Request::RenewDynamicService {
            service: "debug".to_string(),
            expected_revision: 1,
            expires_after: Some(micromux::Lease::After(Duration::from_mins(30))),
        })
        .await?;
    let Response::DynamicService(renewed) = renewed else {
        eyre::bail!("expected dynamic-service receipt, got {renewed:?}");
    };
    assert_eq!(renewed.revision, 1);
    assert!(renewed.expires_at_unix_ms.is_some());

    let stale = client
        .request(Request::ReplaceDynamicService {
            service: "debug".to_string(),
            expected_revision: 0,
            params: dynamic_params("debug", &["true"]),
        })
        .await?;
    assert!(matches!(
        stale,
        Response::Error {
            code: micromux_control::ErrorCode::RevisionMismatch,
            ..
        }
    ));

    session.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn service_events_page_and_bound_over_the_socket() -> eyre::Result<()> {
    let dir = unique_dir("events")?;
    let session = build_session_yaml(
        dir.path(),
        indoc::indoc! {r#"
            version: 1
            control:
              dynamic_services:
                enabled: true
            services:
              svc:
                command: ["sh", "-c", "sleep 60"]
        "#},
    )?;
    let mut client = Client::connect(&session.endpoint).await?;
    let created = client
        .request(Request::StartDynamicService {
            params: dynamic_params("debug", &["sh", "-c", "sleep 60"]),
        })
        .await?;
    std::assert_matches!(
        created,
        Response::DynamicService(_),
        "expected dynamic-service receipt, got {created:?}"
    );

    // Created lands with the insert; Spawned once the scheduler starts the run.
    let full = request_until(
        &session.endpoint,
        Request::GetEvents {
            service: "debug".to_string(),
            after: None,
            tail: Some(micromux::EVENT_HISTORY + 1),
        },
        |response| matches!(response, Response::Events { events, .. } if events.len() >= 2),
    )
    .await?;
    let Response::Events {
        events,
        truncated: false,
    } = full
    else {
        eyre::bail!("expected an untruncated event list, got {full:?}");
    };
    assert!(
        events
            .iter()
            .any(|event| event.kind == micromux::ServiceEventKind::Created)
    );
    let first_seq = events
        .first()
        .map(|event| event.seq)
        .ok_or_else(|| eyre::eyre!("event list was empty"))?;

    // An explicit tail below the event count is clamped and reported as truncated.
    let bounded = client
        .request(Request::GetEvents {
            service: "debug".to_string(),
            after: None,
            tail: Some(1),
        })
        .await?;
    assert!(matches!(bounded, Response::Events { events, truncated: true } if events.len() == 1));

    // The `after` cursor pages strictly past the given seq.
    let paged = client
        .request(Request::GetEvents {
            service: "debug".to_string(),
            after: Some(first_seq),
            tail: None,
        })
        .await?;
    let Response::Events { events: later, .. } = paged else {
        eyre::bail!("expected an event list, got {paged:?}");
    };
    assert_ne!(later, [] as [micromux::ServiceEvent; 0]);
    assert!(later.iter().all(|event| event.seq > first_seq));

    session.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn retained_run_logs_are_queryable_after_restart() -> eyre::Result<()> {
    let dir = unique_dir("run-logs")?;
    let counter = dir.path().join("counter");
    let command = format!(
        "n=$(cat {} 2>/dev/null || echo 0); n=$((n+1)); echo $$n > {}; echo run-$$n; sleep 60",
        counter.display(),
        counter.display()
    );
    let session = build_session(dir.path(), &command)?;

    request_until(
        &session.endpoint,
        Request::GetLogs {
            service: "svc".to_string(),
            run_generation: None,
            tail: None,
        },
        |response| {
            matches!(response, Response::Logs { lines, .. }
                if lines.iter().any(|line| line.line.contains("run-1")))
        },
    )
    .await?;

    let mut client = Client::connect(&session.endpoint).await?;
    let restart = client
        .request(Request::Restart {
            service: "svc".to_string(),
        })
        .await?;
    assert!(matches!(restart, Response::Accepted { .. }));

    request_until(&session.endpoint, Request::ListServices, |response| {
        matches!(response, Response::Services(services)
            if services.first().is_some_and(|svc| svc.run_generation == 2))
    })
    .await?;

    let runs = client
        .request(Request::ListLogRuns {
            service: "svc".to_string(),
        })
        .await?;
    match runs {
        Response::LogRuns { runs } => {
            let generations: Vec<u64> = runs.into_iter().map(|run| run.run_generation).collect();
            assert_eq!(generations, vec![1, 2]);
        }
        other => {
            eyre::bail!("expected LogRuns, got {other:?}");
        }
    }

    let previous = client
        .request(Request::GetLogs {
            service: "svc".to_string(),
            run_generation: Some(1),
            tail: None,
        })
        .await?;
    assert!(matches!(previous, Response::Logs { lines, .. }
        if lines.iter().any(|line| line.line.contains("run-1"))));

    session.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn concurrent_same_config_startup_binds_exactly_once() -> eyre::Result<()> {
    let dir = unique_dir("concurrent")?;
    let endpoint = ControlEndpoint::Unix(dir.path().join("a.sock"));

    let first = bind(&endpoint)?;
    assert!(first.is_some(), "first bind acquires the lock");
    // A second instance on the same config cannot acquire the lock and must not create a socket.
    let second = bind(&endpoint)?;
    assert!(second.is_none(), "second bind runs with control disabled");

    // Releasing the first (process exit) lets a successor reclaim.
    // ast-grep-ignore: no-explicit-drop
    drop(first);
    let third = bind(&endpoint)?;
    assert!(third.is_some(), "successor reclaims after release");

    Ok(())
}

#[tokio::test]
async fn leaked_socket_is_reclaimed() -> eyre::Result<()> {
    let dir = unique_dir("leaked")?;
    let socket_path = dir.path().join("b.sock");
    let endpoint = ControlEndpoint::Unix(socket_path.clone());

    // Simulate a crash-leaked socket: the file exists but no process holds the lock.
    std::fs::write(&socket_path, b"")?;
    assert!(socket_path.exists());

    let guard = bind(&endpoint)?;
    assert!(
        guard.is_some(),
        "a leaked socket with no live owner is reclaimed"
    );

    Ok(())
}

#[tokio::test]
async fn endpoint_owner_lock_probe_is_read_only() -> eyre::Result<()> {
    let dir = unique_dir("owner-lock")?;
    let endpoint = ControlEndpoint::Unix(dir.path().join("owned.sock"));

    assert!(!endpoint_owner_lock_held(&endpoint)?);

    let guard = bind(&endpoint)?.ok_or_else(|| eyre::eyre!("bind failed"))?;
    assert!(endpoint_owner_lock_held(&endpoint)?);

    // Unbinding releases the owner lock.
    // ast-grep-ignore: no-explicit-drop
    drop(guard);
    assert!(!endpoint_owner_lock_held(&endpoint)?);
    Ok(())
}

#[tokio::test]
async fn endpoint_owner_probes_do_not_report_other_probes_as_owners() -> eyre::Result<()> {
    let dir = unique_dir("owner-lock-shared")?;
    let socket_path = dir.path().join("owned.sock");
    let endpoint = ControlEndpoint::Unix(socket_path.clone());
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(socket_path.with_extension("lock"))?;
    fs2::FileExt::try_lock_shared(&lock_file)?;

    assert!(!endpoint_owner_lock_held(&endpoint)?);
    Ok(())
}

#[tokio::test]
async fn endpoint_startup_waits_for_an_overlapping_owner_probe() -> eyre::Result<()> {
    let dir = unique_dir("owner-lock-race")?;
    let socket_path = dir.path().join("owned.sock");
    let endpoint = ControlEndpoint::Unix(socket_path.clone());
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(socket_path.with_extension("lock"))?;
    fs2::FileExt::try_lock_shared(&lock_file)?;
    // A probe that holds its shared lock for a while, as a probe descheduled on a loaded machine
    // does, still never reads as an owner.
    let release = std::thread::spawn(move || {
        // This closure runs on a thread of its own, outside the runtime.
        // ast-grep-ignore: no-thread-sleep-in-async
        std::thread::sleep(std::time::Duration::from_millis(200));
        // The probe's shared lock goes after the pause.
        // ast-grep-ignore: no-explicit-drop
        drop(lock_file);
    });

    let guard = bind(&endpoint)?;
    release
        .join()
        .map_err(|_| eyre::eyre!("owner-probe release thread panicked"))?;

    assert!(guard.is_some(), "a transient owner probe blocked startup");
    Ok(())
}

#[tokio::test]
async fn subscribe_streams_liveness_changes() -> eyre::Result<()> {
    let dir = unique_dir("subscribe")?;
    let session = build_session(dir.path(), "sleep 60")?;

    request_until(&session.endpoint, Request::ListServices, |response| {
        matches!(response, Response::Services(services)
            if services.first().is_some_and(|s| matches!(s.execution, micromux::Execution::Running)))
    })
    .await?;

    let mut subscription = Client::subscribe(&session.endpoint).await?;
    let mut client = Client::connect(&session.endpoint).await?;
    client
        .request(Request::Restart {
            service: "svc".to_string(),
        })
        .await?;

    let change = tokio::time::timeout(Duration::from_secs(2), subscription.recv())
        .await??
        .ok_or_else(|| eyre::eyre!("subscription closed"))?;
    assert_eq!(change.service_id, "svc".to_string());

    session.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn one_unreachable_endpoint_does_not_de_list_healthy_sessions() -> eyre::Result<()> {
    use tokio::io::AsyncWriteExt;

    let dir = unique_dir("discover")?;
    let session = build_session(dir.path(), "sleep 60")?;

    // A live socket that answers with garbage fails `Describe` fast with a *non-hard* error. It must
    // be counted as unreachable — never abort the scan or hide the healthy session.
    // Discovery only probes sockets named like a session's, after an endpoint hash.
    let garbage_path = dir.path().join(format!("{:016x}.sock", 1));
    let listener = tokio::net::UnixListener::bind(&garbage_path)?;
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = stream.write_all(b"not json\n").await;
            let _ = stream.flush().await;
        }
    });

    let closed_path = dir.path().join(format!("{:016x}.sock", 2));
    let listener = tokio::net::UnixListener::bind(&closed_path)?;
    tokio::spawn(async move { while listener.accept().await.is_ok() {} });

    // A live socket not named like a session's, as the shared proxy's when the runtime directory
    // doubles as the coordination directory, is never probed at all.
    let proxy_path = dir.path().join("proxy.sock");
    let listener = tokio::net::UnixListener::bind(&proxy_path)?;
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = stream.write_all(b"not json\n").await;
        }
    });

    let probes = probe_runtime_dir(dir.path()).await?;
    let sessions = probes
        .iter()
        .filter(|probe| matches!(&probe.result, EndpointProbeResult::Session(_)))
        .count();
    let unreachable = probes
        .iter()
        .filter(|probe| matches!(&probe.result, EndpointProbeResult::Unreachable(_)))
        .count();
    assert_eq!(sessions, 1, "the healthy session must still be listed");
    assert_eq!(
        unreachable, 2,
        "live-but-bad endpoints must be counted, not hidden"
    );
    assert!(
        probes
            .iter()
            .all(|probe| probe.endpoint != ControlEndpoint::Unix(proxy_path.clone())),
        "the proxy's socket is not a session"
    );

    session.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn shutdown_request_stops_the_session_and_removes_the_endpoint() -> eyre::Result<()> {
    let dir = unique_dir("shutdown")?;
    let session = build_session(dir.path(), "sleep 300")?;

    // It is serving before the request.
    request_until(&session.endpoint, Request::ListServices, |response| {
        matches!(response, Response::Services(_))
    })
    .await?;

    // Shutdown is acknowledged...
    let mut client = Client::connect(&session.endpoint).await?;
    let response = client.request(Request::Shutdown).await?;
    assert!(matches!(response, Response::ShuttingDown));

    // ...the shared session token is cancelled (so the scheduler/TUI also wind down)...
    tokio::time::timeout(Duration::from_secs(2), session.shutdown.cancelled())
        .await
        .map_err(|_| eyre::eyre!("shutdown token was not cancelled"))?;

    // ...and the endpoint stops answering (the guard unlinked the socket on the way out).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if Client::connect(&session.endpoint).await.is_err() {
            break;
        }
        assert_that!(
            tokio::time::Instant::now(),
            lt(deadline),
            "endpoint still answering after shutdown"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

// Note: the forward-paging fix for a retained run longer than MAX_LOG_TAIL is tested
// deterministically at the model level — `model::tests::run_log_after_pages_from_the_beginning_*` —
// because the PTY/terminal capture samples a fast burst (it does not emit one record per line for
// rapid output), so a service cannot reliably produce >2000 distinct records over the socket.

/// A release while nobody waits keeps the session's service running and its grant due, and a
/// reservation wait then reports the grant without extending it.
#[tokio::test]
async fn a_reservation_wait_confirms_a_grant_without_extending_it() -> eyre::Result<()> {
    let dir = unique_dir("reservation-wait")?;
    let yaml = indoc::indoc! {r#"
        version: 1
        services:
          svc:
            command: ["sh", "-c", "sleep 60"]
            resource: desk
    "#};
    let session = build_session_yaml(dir.path(), yaml)?;
    request_until(&session.endpoint, Request::ListServices, |response| {
        matches!(response, Response::Services(services)
            if services.first().is_some_and(|s| matches!(s.execution, micromux::Execution::Running)))
    })
    .await?;
    let mut client = micromux_control::connect_identified(&session.endpoint, dir.path())
        .await?
        .client;
    let renew_by = |response: &Response| match response {
        Response::Reservation(reply) if reply.state == micromux::ReservationState::Granted => {
            reply.own_claim().map(|claim| claim.renew_by_unix_ms)
        }
        _ => None,
    };

    let released = client
        .request(Request::ReleaseReservation {
            resource: "desk".to_string(),
        })
        .await?;
    let due = renew_by(&released).ok_or_else(|| eyre::eyre!("{released:?}"))?;

    let waited = micromux_control::wait::wait_for_reservation(
        &session.endpoint,
        dir.path(),
        "desk",
        tokio::time::Instant::now() + Duration::from_secs(10),
    )
    .await?;
    std::assert_matches!(
        &waited,
        micromux_control::wait::ReservationWait::Granted(_),
        "{waited:?}"
    );
    let status = client
        .request(Request::ReservationStatus {
            resource: "desk".to_string(),
        })
        .await?;
    assert_eq!(renew_by(&status), Some(due));
    let services = client.request(Request::ListServices).await?;
    std::assert_matches!(&services, Response::Services(services)
            if services.first().is_some_and(|s| matches!(s.execution, micromux::Execution::Running)), "{services:?}");

    session.shutdown.cancel();
    Ok(())
}

/// Only a client that names the session's own project controls a service that needs a
/// resource, types into it, reconciles it, reserves for the session, or stops it; a client that
/// names another project or none is refused, and the session's reservations reach its
/// description.
#[tokio::test]
async fn only_the_own_project_controls_tagged_services_over_the_socket() -> eyre::Result<()> {
    let dir = unique_dir("identify")?;
    let yaml = indoc::indoc! {r#"
        version: 1
        services:
          svc:
            command: ["sh", "-c", "sleep 60"]
            resource: desk
    "#};
    let session = build_session_yaml(dir.path(), yaml)?;
    request_until(&session.endpoint, Request::ListServices, |response| {
        matches!(response, Response::Services(services)
            if services.first().is_some_and(|s| matches!(s.execution, micromux::Execution::Running)))
    })
    .await?;
    let restart = || Request::Restart {
        service: "svc".to_string(),
    };
    let refused = |response: &Response| {
        matches!(
            response,
            Response::Error {
                code: ErrorCode::PolicyDenied,
                ..
            }
        )
    };

    // A client that names no project is refused everything the resource protects.
    let mut client = Client::connect(&session.endpoint).await?;
    for request in [
        restart(),
        Request::SendInput {
            service: "svc".to_string(),
            data: micromux_control::InputBytes::from(b"x".to_vec()),
            paste: false,
        },
        Request::ReleaseReservation {
            resource: "desk".to_string(),
        },
        Request::Shutdown,
    ] {
        let response = client.request(request).await?;
        assert_that!(refused(&response), eq(true), "{response:?}");
    }

    // Naming another project changes nothing.
    let other = client
        .request(Request::Identify {
            project: "0123456789abcdef".to_string(),
        })
        .await?;
    std::assert_matches!(other, Response::Identified, "{other:?}");
    let response = client.request(restart()).await?;
    assert_that!(refused(&response), eq(true), "{response:?}");

    // An edit of the tagged service on disk is applied only for the own project.
    std::fs::write(
        dir.path().join("micromux.yaml"),
        yaml.replace("sleep 60", "sleep 61"),
    )?;
    let reconcile = Request::ReconcileConfig { dry_run: false };
    let response = client.request(reconcile.clone()).await?;
    assert_that!(refused(&response), eq(true), "{response:?}");

    // A client working in the session's project may, and sees the grant it renewed.
    let mut client = micromux_control::connect_identified(&session.endpoint, dir.path())
        .await?
        .client;
    let response = client.request(reconcile).await?;
    std::assert_matches!(&response, Response::Reconcile(receipt)
            if receipt.actions.iter().any(|action| action.service == "svc"), "{response:?}");
    let response = client.request(restart()).await?;
    std::assert_matches!(response, Response::Accepted { .. }, "{response:?}");
    let response = client
        .request(Request::RenewReservation {
            resource: "desk".to_string(),
            claim: None,
        })
        .await?;
    std::assert_matches!(&response, Response::Reservation(reply)
            if reply.state == micromux::ReservationState::Granted, "{response:?}");
    let reservations = client
        .describe()
        .await?
        .session
        .map(|session| session.reservations)
        .unwrap_or_default();
    assert_eq!(
        reservations
            .iter()
            .map(|view| (view.name.as_str(), view.owner.is_some()))
            .collect::<Vec<_>>(),
        [("desk", true)]
    );

    session.shutdown.cancel();
    Ok(())
}
