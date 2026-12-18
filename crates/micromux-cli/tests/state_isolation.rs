//! `MICROMUX_STATE_DIR` isolation, exercised through the real binary.
#![cfg(unix)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

use color_eyre::eyre;
use googletest::prelude::*;
use similar_asserts::assert_eq;

mod common;

/// A session that uses every piece of per-user state: an allocated port in the registry, a
/// cleanup, and a route through the shared proxy.
fn config(proxy_port: u16) -> String {
    indoc::formatdoc!(
        r#"
            version: 1
            allocate_ports: [ISOLATED_PORT]
            proxy:
              port: {proxy_port}
            routes:
              - host: app
                port: ${{ISOLATED_PORT}}
            services:
              svc:
                command: ["sh", "-c", "exec sleep 300"]
                cleanup:
                  command: ["sh", "-c", "echo cleaned"]
        "#
    )
}

fn run(directory: &Path, args: &[&str]) -> eyre::Result<Output> {
    Ok(common::micromux(directory)
        .args(args)
        .current_dir(directory)
        .stdin(Stdio::null())
        .output()?)
}

/// A port nothing listens on right now.
fn free_port() -> eyre::Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

/// Sends one proxy protocol message over `socket` and returns the reply.
fn ask_proxy(socket: &Path, message: &str) -> eyre::Result<serde_json::Value> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    writeln!(stream, "{message}")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

/// Stops the isolated proxy when the test ends, however it ends.
///
/// The proxy outlives the session that started it by a minute, and this one belongs to the test.
struct StopProxy(PathBuf);

impl Drop for StopProxy {
    fn drop(&mut self) {
        // The session's registration ends with its connection, so the proxy turns idle shortly
        // after the session stopped.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match ask_proxy(&self.0, r#"{"type":"stop_if_idle"}"#) {
                Ok(reply)
                    if reply.get("type").and_then(serde_json::Value::as_str) == Some("busy") =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => return,
            }
        }
    }
}

/// Stops the session when the test ends, however it ends.
struct Session {
    directory: PathBuf,
    supervisor: Child,
}

impl Session {
    fn stop(&mut self) -> eyre::Result<()> {
        let _ = run(&self.directory, &["ctl", "stop"]);
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.supervisor.try_wait()?.is_none() {
            // An error, unlike a panic, lets the drop kill a session that never stopped.
            // ast-grep-ignore: no-eyre-ensure-in-test-files
            eyre::ensure!(Instant::now() < deadline, "the session never stopped");
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.stop().is_err() {
            let _ = self.supervisor.kill();
            let _ = self.supervisor.wait();
        }
    }
}

/// With `MICROMUX_STATE_DIR` set, everything a session shares per user lands in that directory:
/// its port record and the registry lock, its control socket and session lock, the shared proxy
/// it registers its routes with, its cleanup files, its run-log spool, and its logs.
///
/// Nothing reaches the user's own registry, sessions, or proxy, which the session would otherwise
/// share with every session the developer runs.
#[test]
fn a_session_keeps_all_its_state_in_the_state_directory() -> eyre::Result<()> {
    assert_session_state(ProxyPortSource::Config)
}

#[test]
fn proxy_port_environment_overrides_config() -> eyre::Result<()> {
    assert_session_state(ProxyPortSource::Environment)
}

#[test]
fn proxy_port_flag_overrides_environment_and_config() -> eyre::Result<()> {
    assert_session_state(ProxyPortSource::Flag)
}

#[test]
fn proxy_port_override_keeps_configured_fallback() -> eyre::Result<()> {
    assert_session_state(ProxyPortSource::Fallback)
}

#[derive(Clone, Copy)]
enum ProxyPortSource {
    Config,
    Environment,
    Flag,
    Fallback,
}

impl ProxyPortSource {
    fn prepare(
        self,
        command: &mut std::process::Command,
        proxy_port: u16,
        occupied_port: u16,
    ) -> String {
        let configured_port = if matches!(self, ProxyPortSource::Config) {
            proxy_port
        } else {
            occupied_port
        };
        let mut yaml = config(configured_port);
        if matches!(self, ProxyPortSource::Fallback) {
            yaml = yaml.replace(
                &format!("port: {configured_port}"),
                &indoc::formatdoc!(
                    r"
                    port: {configured_port}
                      fallback_port: {proxy_port}"
                ),
            );
        }

        command.arg("serve").env_remove("MICROMUX_PROXY_PORT");
        match self {
            ProxyPortSource::Config => {}
            ProxyPortSource::Environment => {
                command.env("MICROMUX_PROXY_PORT", proxy_port.to_string());
            }
            ProxyPortSource::Flag => {
                command
                    .env("MICROMUX_PROXY_PORT", occupied_port.to_string())
                    .args(["--proxy-port", &proxy_port.to_string()]);
            }
            ProxyPortSource::Fallback => {
                command.args(["--proxy-port", &occupied_port.to_string()]);
            }
        }
        yaml
    }
}

/// A session that answers `ctl ls`, in a project of its own.
///
/// Fields drop in order: the session stops before its proxy, and the project goes last.
struct Started {
    session: Session,
    #[expect(dead_code, reason = "stops the session's proxy when the test ends")]
    proxy: StopProxy,
    #[expect(
        dead_code,
        reason = "keeps the port of the overridden proxy port settings taken for the whole test"
    )]
    occupied: TcpListener,
    project: tempfile::TempDir,
    proxy_port: u16,
    yaml: String,
}

/// Starts `micromux serve` in a new project whose proxy port `source` sets, and waits until the
/// session answers `ctl ls`.
///
/// Returns `None` when the session exits because another program took the proxy port, which
/// [`free_port`] only found free.
fn start(source: ProxyPortSource) -> eyre::Result<Option<Started>> {
    let project = tempfile::tempdir()?;
    let directory = project.path();
    let proxy_port = free_port()?;
    let occupied = TcpListener::bind("127.0.0.1:0")?;
    let occupied_port = occupied.local_addr()?.port();
    let mut command = common::micromux(directory);
    let yaml = source.prepare(&mut command, proxy_port, occupied_port);
    std::fs::write(directory.join("micromux.yaml"), &yaml)?;

    let coordination_dir =
        micromux_control::coordination_dir_in(&common::state_directory(directory));
    let proxy = StopProxy(coordination_dir.join("proxy.sock"));
    let stderr_path = directory.join("serve.stderr");
    let supervisor = command
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&stderr_path)?)
        .process_group(0)
        .spawn()?;
    let mut session = Session {
        directory: directory.to_path_buf(),
        supervisor,
    };
    let stderr = || std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !run(directory, &["ctl", "ls"])?.status.success() {
        if session.supervisor.try_wait()?.is_some() {
            let stderr = stderr();
            if stderr.contains(&format!("cannot listen on port {proxy_port}:")) {
                return Ok(None);
            }
            // The guard first lets a session that lost its port through, which an assertion
            // cannot do.
            // ast-grep-ignore: no-eyre-bail-assertion-in-test-files
            eyre::bail!("the session exited before it answered `ctl ls`: {stderr}");
        }
        assert_that!(
            Instant::now(),
            lt(deadline),
            "the session never answered `ctl ls`: {}",
            stderr()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(Some(Started {
        session,
        proxy,
        occupied,
        project,
        proxy_port,
        yaml,
    }))
}

fn assert_session_state(source: ProxyPortSource) -> eyre::Result<()> {
    // Another test can take the free proxy port before the proxy binds it, so a session that
    // lost its port starts over with a new one.
    let mut started = None;
    for _ in 0..3 {
        started = start(source)?;
        if started.is_some() {
            break;
        }
    }
    let Some(mut started) = started else {
        eyre::bail!("the proxy lost its free port three times");
    };
    let directory = started.project.path();
    let proxy_port = started.proxy_port;
    let session = &mut started.session;
    let state = common::state_directory(directory);
    let config_path = directory.join("micromux.yaml").canonicalize()?;
    let key = micromux::session::config_path_key(&config_path);
    let runtime_dir = micromux_control::runtime_dir_in(&state);
    let coordination_dir = micromux_control::coordination_dir_in(&state);

    assert_port_registry(directory, proxy_port)?;

    // The control socket and the session lock live in the state directory too, and so does the
    // session's run-log spool.
    assert!(runtime_dir.join(format!("{key}.sock")).exists());
    assert!(
        coordination_dir
            .join(format!("{key}.session.lock"))
            .exists()
    );
    let spool_prefix = format!("{}-", session.supervisor.id());
    let spools = std::fs::read_dir(state.join("cache").join("session-run-logs"))?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(&spool_prefix)
        })
        .count();
    assert_eq!(spools, 1);

    // The session started a proxy of its own on the configured port and registered with it,
    // rather than joining the developer's proxy.
    let info = ask_proxy(&coordination_dir.join("proxy.sock"), r#"{"type":"hello"}"#)?;
    assert_eq!(info.get("port"), Some(&serde_json::json!(proxy_port)));
    assert_eq!(
        info.pointer("/sessions/0/config_path")
            .and_then(serde_json::Value::as_str),
        config_path.to_str()
    );

    assert_service_proxy_environment(directory, proxy_port)?;

    // A run-local override must not make unchanged YAML look like changed session settings.
    for arguments in [
        vec!["ctl", "reconcile", "--dry-run"],
        vec!["ctl", "reconcile"],
    ] {
        let output = run(directory, &arguments)?;
        assert!(output.status.success(), "{output:?}");
    }
    assert_eq!(std::fs::read_to_string(&config_path)?, started.yaml);

    // Stopping the session runs the cleanup, whose log lands in the state directory, and the
    // session logged there as well.
    session.stop()?;
    let cleanup = micromux::cleanup_directory_in(&state, &config_path);
    let cleanup_log = std::fs::read_to_string(cleanup.join("svc.log"))?;
    assert!(cleanup_log.contains("cleaned"), "{cleanup_log}");
    let logs = std::fs::read_dir(state.join("cache"))?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("micromux.log")
        })
        .count();
    assert!(logs > 0, "the session wrote no log in the state directory");
    Ok(())
}

fn assert_port_registry(directory: &Path, proxy_port: u16) -> eyre::Result<()> {
    let state = common::state_directory(directory);
    let key = micromux::session::config_path_key(&directory.join("micromux.yaml").canonicalize()?);
    // The registry in the state directory holds the session's port, and its lock names no holder
    // once the session finished allocating.
    let output = run(directory, &["env", "ISOLATED_PORT", "MICROMUX_PROXY_PORT"])?;
    assert_that!(
        output.status.success(),
        eq(true),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = String::from_utf8(output.stdout)?;
    let variable = |name: &str| {
        printed
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}=")))
            .ok_or_else(|| eyre::eyre!("`env` printed no {name}: {printed}"))
    };
    let port = variable("ISOLATED_PORT")?;
    assert_eq!(variable("MICROMUX_PROXY_PORT")?, proxy_port.to_string());
    let record: serde_json::Value = serde_json::from_slice(&std::fs::read(
        state.join("ports").join(format!("{key}.json")),
    )?)?;
    assert_eq!(
        record
            .pointer("/ports/ISOLATED_PORT")
            .ok_or_else(|| eyre::eyre!("missing port record"))?
            .to_string(),
        port
    );
    assert_eq!(
        std::fs::read_to_string(state.join("ports").join("registry.lock"))?,
        ""
    );

    Ok(())
}

fn assert_service_proxy_environment(directory: &Path, proxy_port: u16) -> eyre::Result<()> {
    // Services and URLs use the effective port, including a fallback after an override.
    let output = run(directory, &["env", "--service", "svc", "--format", "json"])?;
    assert!(output.status.success(), "{output:?}");
    let environment: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        environment
            .get("MICROMUX_PROXY_PORT")
            .and_then(serde_json::Value::as_str),
        Some(proxy_port.to_string().as_str())
    );
    let suffix = environment
        .get("MICROMUX_HOST_SUFFIX")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| eyre::eyre!("missing host suffix"))?;
    assert!(suffix.ends_with(&format!(":{proxy_port}")), "{suffix}");

    Ok(())
}

/// A relative state directory would name a different setup in every directory micromux starts
/// in, so micromux refuses it before doing anything.
#[test]
fn a_relative_state_directory_is_refused() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    std::fs::write(
        project.path().join("micromux.yaml"),
        indoc::indoc! {r"
            version: 1
            services: {}
        "},
    )?;

    let output = common::micromux(project.path())
        .env(micromux::STATE_DIR_VARIABLE, "state")
        .args(["ctl", "ls"])
        .current_dir(project.path())
        .stdin(Stdio::null())
        .output()?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("MICROMUX_STATE_DIR must be an absolute path"),
        "{stderr}"
    );
    // Nothing was created under the relative path.
    assert!(!project.path().join("state").exists());
    Ok(())
}
