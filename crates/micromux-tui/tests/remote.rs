//! End-to-end tests for the remote TUI mirror.

#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use color_eyre::eyre::{self, OptionExt as _};
use googletest::prelude::*;
use micromux::CancellationToken;
use micromux_control::{ControlEndpoint, ControlServer, SessionIdentity, bind};
use micromux_tui::RemoteSource;
use similar_asserts::assert_eq;

struct Session {
    endpoint: ControlEndpoint,
    config_path: micromux_control::CanonicalConfigPath,
    reader: micromux::SessionModelReader,
    shutdown: CancellationToken,
    _runner: tokio::task::JoinHandle<Result<(), micromux::Error>>,
}

const SESSION_YAML: &str = indoc::indoc! {r#"
    version: 1
    services:
      svc:
        command: ["sh", "-c", "echo attached-line-$$; sleep 60"]
"#};

/// An interactive service that reports its PTY size after each line it reads.
const INTERACTIVE_YAML: &str = indoc::indoc! {r#"
    version: 1
    services:
      svc:
        command: ["sh", "-c", "while read line; do echo got:$$line; stty size; done"]
"#};

fn unique_dir(prefix: &str) -> eyre::Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new()
        .prefix(&format!("micromux-tui-{prefix}-"))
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

fn build_session(dir: &Path, yaml: &str) -> eyre::Result<Session> {
    let mut diagnostics = vec![];
    let mut config = micromux::from_str(yaml, dir, 0usize, None, &mut diagnostics)
        .map_err(|err| eyre::eyre!("parse config: {err}"))?;
    let config_path = dir.join("micromux.yaml");
    std::fs::write(&config_path, yaml)?;
    // Mirror production: the session's config path is canonicalized before the endpoint hash is
    // derived, so the selector resolver (which also canonicalizes) computes the same endpoint even
    // when the temp dir sits behind a symlink (macOS `/var` -> `/private/var`). The
    // `CanonicalConfigPath` signatures below make any other input a compile error.
    let config_path = micromux_control::CanonicalConfigPath::new(&config_path)?;
    config.config_path = Some(config_path.as_path().to_path_buf());
    // A port registry of the test's own, so the session never registers with the user's.
    let registry = micromux::PortRegistry::at(dir.join("registry"));
    let mux = Arc::new(
        micromux::Micromux::with_session(
            &config,
            micromux::Session::establish(&config, &registry)?,
        )?
        .with_cache_directory(dir.join("cache")),
    );

    let shutdown = CancellationToken::new();
    let (runner, handles) = mux.start(shutdown.clone());
    let runner = tokio::spawn(runner);
    let endpoint = micromux_control::endpoint_for(dir, &config_path);
    let guard = bind(&endpoint)?.ok_or_else(|| eyre::eyre!("failed to bind endpoint"))?;
    let identity = SessionIdentity::new("attach-test".to_string(), dir, &config_path);
    let service_control = handles.service_control();
    let reader = handles.reader.clone();
    let server = Arc::new(
        ControlServer::new(
            handles.reader,
            service_control,
            identity,
            handles.dynamic_services,
        )
        .with_terminal(handles.terminal),
    );
    tokio::spawn({
        let shutdown = shutdown.clone();
        async move { server.serve(guard, shutdown).await }
    });

    Ok(Session {
        endpoint,
        config_path,
        reader,
        shutdown,
        _runner: runner,
    })
}

async fn wait_for_running(source: &RemoteSource) -> eyre::Result<u64> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(snapshot) = source.service("svc")
            && snapshot.execution == micromux::Execution::Running
        {
            return Ok(snapshot.run_generation);
        }
        assert_that!(
            Instant::now(),
            lt(deadline),
            "remote source did not observe a running service"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn remote_source_observes_logs_and_restart_generation() -> eyre::Result<()> {
    let dir = unique_dir("remote")?;
    let session = build_session(dir.path(), SESSION_YAML)?;
    let source = RemoteSource::connect(session.endpoint.clone(), std::env::current_dir()?).await?;

    let deadline = Instant::now() + Duration::from_secs(3);
    let initial_line = loop {
        if let Some(line) = source
            .logs_since("svc", 0)
            .ok_or_eyre("the service is mirrored")?
            .lines
            .into_iter()
            .find(|line| line.line.contains("attached-line"))
        {
            break line.line;
        }
        assert_that!(
            Instant::now(),
            lt(deadline),
            "remote source did not observe the service log"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    let initial_generation = wait_for_running(&source).await?;
    source.restart("svc".to_string());

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let restarted = source
            .service("svc")
            .is_some_and(|snapshot| snapshot.run_generation > initial_generation);
        let lines = source
            .logs_since("svc", 0)
            .ok_or_eyre("the service is mirrored")?
            .lines;
        let replacement_log = lines
            .iter()
            .any(|line| line.line.contains("attached-line") && line.line != initial_line);
        if restarted && replacement_log {
            assert!(!lines.iter().any(|line| line.line == initial_line));
            break;
        }
        assert_that!(
            Instant::now(),
            lt(deadline),
            "remote source did not observe the restart generation"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    source.cancel();
    session.shutdown.cancel();
    Ok(())
}

/// An attached TUI types into a service and resizes its PTY through the mirror's terminal, and
/// sees the result through the mirror's logs.
#[tokio::test]
async fn remote_terminal_types_into_and_resizes_the_service() -> eyre::Result<()> {
    let dir = unique_dir("remote-terminal")?;
    let session = build_session(dir.path(), INTERACTIVE_YAML)?;
    let source = RemoteSource::connect(session.endpoint.clone(), std::env::current_dir()?).await?;
    let terminal = source.terminal();
    wait_for_running(&source).await?;

    assert!(terminal.try_resize(120, 33));
    // The resize and the input travel separately, so keep typing until a line reports the size.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let input = terminal.prepare_input("svc".to_string(), b"ping\r".to_vec())?;
        terminal.try_send(input)?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let lines = source
            .logs_since("svc", 0)
            .ok_or_eyre("the service is mirrored")?
            .lines;
        let echoed = lines.iter().any(|line| line.line.trim() == "got:ping");
        let resized = lines.iter().any(|line| line.line.trim() == "33 120");
        if echoed && resized {
            break;
        }
        assert_that!(
            Instant::now(),
            lt(deadline),
            "the service did not report the forwarded input and size"
        );
    }

    source.cancel();
    session.shutdown.cancel();
    Ok(())
}

/// Reads the service's mirrored logs until `check` finds what it looks for in them.
async fn wait_for_logs<T>(
    source: &RemoteSource,
    timeout: Duration,
    check: impl Fn(&micromux::LogsSince) -> Option<T>,
) -> eyre::Result<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(found) = source.logs_since("svc", 0).as_ref().and_then(&check) {
            return Ok(found);
        }
        assert_that!(
            Instant::now(),
            lt(deadline),
            "the mirror did not show the expected logs"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Boot a session at the same endpoint, retrying while the previous owner's lock releases.
async fn boot_replacement(dir: &Path) -> eyre::Result<Session> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match build_session(dir, SESSION_YAML) {
            Ok(session) => return Ok(session),
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

/// A reconnect to a replaced session mirrors the replacement's logs as a new stream, which holds
/// none of the old session's lines.
#[tokio::test]
async fn a_replaced_session_instance_is_mirrored_as_a_new_log_stream() -> eyre::Result<()> {
    let dir = unique_dir("replace")?;
    let session = build_session(dir.path(), SESSION_YAML)?;
    let source = RemoteSource::connect(session.endpoint.clone(), std::env::current_dir()?).await?;

    let initial_line = wait_for_logs(&source, Duration::from_secs(3), |logs| {
        logs.lines
            .iter()
            .find(|line| line.line.contains("attached-line"))
            .map(|line| line.line.clone())
    })
    .await?;
    let stream = source
        .logs_since("svc", 0)
        .ok_or_eyre("the service is mirrored")?
        .stream;

    session.shutdown.cancel();
    let replacement = boot_replacement(dir.path()).await?;

    // The replacement's lines arrive under a new stream, without the old session's.
    let lines = wait_for_logs(&source, Duration::from_secs(10), |logs| {
        let replaced = logs.stream != stream
            && logs
                .lines
                .iter()
                .any(|line| line.line.contains("attached-line") && line.line != initial_line);
        replaced.then(|| logs.lines.clone())
    })
    .await?;
    assert!(!lines.iter().any(|line| line.line == initial_line));

    source.cancel();
    replacement.shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn detach_after_resolution_leaves_the_session_running() -> eyre::Result<()> {
    let dir = unique_dir("detach")?;
    let session = build_session(dir.path(), SESSION_YAML)?;
    let runtime_dirs = vec![dir.path().to_path_buf()];
    let dir_statuses = vec![micromux_control::RuntimeDirStatus {
        path: dir.path().to_path_buf(),
        usable: true,
        error: None,
    }];
    let resolved = micromux_control::resolve_selector_in_runtime_dirs(
        &runtime_dirs,
        &dir_statuses,
        dir.path(),
        None,
        Some(&session.config_path),
    )
    .await?;
    let source = RemoteSource::connect(resolved.endpoint, std::env::current_dir()?).await?;
    wait_for_running(&source).await?;

    source.cancel();
    // The source goes, and its connection with it.
    // ast-grep-ignore: no-explicit-drop
    drop(source);
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(session.reader.service("svc").is_some_and(|snapshot| {
        snapshot.execution == micromux::Execution::Running && snapshot.run_generation > 0
    }));
    let mut client = micromux_control::Client::connect(&session.endpoint).await?;
    assert_eq!(client.describe().await?.name, "attach-test");

    session.shutdown.cancel();
    Ok(())
}
