cfg_select! {
    unix => {
        mod unix;
        use unix as platform;
    }
    _ => {
        mod unsupported;
        use unsupported as platform;
    }
}

use std::path::{Path, PathBuf};
use std::time::Duration;

use micromux_control::{
    ControlEndpoint, EndpointProbeResult, SessionInfo, endpoint_owner_lock_held, probe_endpoints,
    unique_answering_session_probes,
};

use crate::StartSessionResult;
use crate::select::ToolError;

pub(crate) use platform::{ProcessExitWatch, spawn_detached_serve};

/// How long `stop_session` waits to confirm the session process actually exited.
pub(crate) const STOP_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `start_session` waits for a freshly spawned session's control plane to come up.
pub(crate) const START_READY_TIMEOUT: Duration = Duration::from_secs(15);
/// After a spawned `serve` exits (e.g. it lost the lifetime-lock race to a concurrent start), how
/// long to keep polling for a session to become reachable before reporting failure — long enough for
/// the race winner (which binds within milliseconds) to come up, short enough to fail a bad config
/// quickly.
pub(crate) const CHILD_EXIT_GRACE: Duration = Duration::from_secs(3);

pub(crate) struct SpawnedServe {
    pub(crate) child: tokio::process::Child,
    pub(crate) stderr_path: PathBuf,
}

/// Delete the stderr capture once a session is up. The long-lived `serve` keeps the unlinked
/// file open, so anything it writes to stderr later lands in an invisible inode — acceptable
/// because tracing goes to the log file and stderr stays essentially silent after startup.
pub(crate) fn remove_captured_stderr(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// What a spawned session's captured stderr says about its start.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReportedStart {
    /// How long the session waits for a previous session's cleanups, each time it said so.
    pub(crate) previous_cleanup_waits: Vec<Duration>,
    /// The session's error when another session for its config is already starting or running.
    pub(crate) already_starting: Option<String>,
}

impl ReportedStart {
    /// Reads what the session reported in its captured stderr at `stderr_path`.
    ///
    /// A session reports these before it starts any service, so they are near the start.
    pub(crate) fn read(stderr_path: &Path) -> Self {
        use std::io::Read as _;

        const STDERR_HEAD: u64 = 64 * 1024;
        let mut head = Vec::new();
        if std::fs::File::open(stderr_path)
            .and_then(|file| file.take(STDERR_HEAD).read_to_end(&mut head))
            .is_err()
        {
            return Self::default();
        }
        Self::parse(&strip_ansi_escapes::strip_str(String::from_utf8_lossy(
            &head,
        )))
    }

    fn parse(stderr: &str) -> Self {
        Self {
            previous_cleanup_waits: micromux::reported_previous_cleanup_waits(stderr),
            already_starting: stderr
                .lines()
                .find(|line| line.contains(micromux_control::SESSION_ALREADY_STARTING))
                .map(|line| line.trim().to_string()),
        }
    }
}

/// Whether the session an "already starting" error names may still run: it names none, or its
/// process exists.
pub(crate) fn holder_may_run(pid: Option<u32>) -> bool {
    pid.is_none_or(platform::process_alive)
}

/// The process id an "already starting" error names, if it names one.
pub(crate) fn already_starting_pid(error: &str) -> Option<u32> {
    let (_, rest) = error.split_once("(pid ")?;
    rest.split(')').next()?.parse().ok()
}

pub(crate) fn start_failure_message(base: &str, stderr_path: &Path) -> String {
    const STDERR_TAIL: u64 = 4 * 1024;
    const MAX_MESSAGE: usize = 6 * 1024;

    // Read only the tail: after 15s of readiness polling a spewing child can leave megabytes.
    let stderr = std::fs::File::open(stderr_path)
        .and_then(|mut file| {
            use std::io::{Read, Seek, SeekFrom};
            let len = file.seek(SeekFrom::End(0))?;
            file.seek(SeekFrom::Start(len.saturating_sub(STDERR_TAIL)))?;
            let mut tail = Vec::new();
            file.read_to_end(&mut tail)?;
            Ok(tail)
        })
        .unwrap_or_default();
    let stderr = String::from_utf8_lossy(&stderr);
    let stderr = strip_ansi_escapes::strip_str(&stderr);
    let log_hint = micromux::cache_directory().map_or_else(
        || "session log directory could not be resolved".to_string(),
        |directory| format!("session logs directory: {}", directory.display()),
    );
    let mut message = indoc::formatdoc!(
        r"
            {base}
            captured stderr file: {}
            {log_hint}",
        stderr_path.display()
    );
    if !stderr.trim().is_empty() {
        message.push_str(indoc::indoc! {r"

            --- captured stderr (tail) ---
        "});
        message.push_str(stderr.trim());
    }
    if message.len() > MAX_MESSAGE {
        let keep = MAX_MESSAGE.saturating_sub("…\n".len());
        let mut start = message.len().saturating_sub(keep);
        while start < message.len() && !message.is_char_boundary(start) {
            start += 1;
        }
        message = indoc::formatdoc!(
            r"
                …
                {}",
            message.get(start..).unwrap_or_default()
        );
    }
    message
}

pub(crate) async fn already_running_any(
    endpoints: &[ControlEndpoint],
    config_path: &Path,
) -> Result<Option<StartSessionResult>, ToolError> {
    let probes = probe_endpoints(endpoints).await;
    let sessions = unique_answering_session_probes(&probes);
    if sessions.len() > 1 {
        return Err(ambiguous_start_session(config_path, sessions.len()));
    }
    if let Some((_endpoint, info)) = sessions.into_iter().next() {
        return Ok(Some(already_running_report(&info)));
    }

    for probe in probes {
        let reason = match probe.result {
            EndpointProbeResult::ProtocolMismatch { peer, ours } => {
                format!("control protocol version mismatch: peer={peer}, ours={ours}")
            }
            EndpointProbeResult::Unreachable(reason) => reason,
            EndpointProbeResult::Session(_) | EndpointProbeResult::Absent(_) => continue,
        };
        if endpoint_owner_lock_held(&probe.endpoint).unwrap_or(false) {
            return Ok(Some(StartSessionResult {
                started: false,
                already_running: Some(true),
                reachable: Some(false),
                config_path: config_path.display().to_string(),
                session: None,
                id: None,
                pid: None,
                endpoint: Some(probe.endpoint.to_string()),
                reason: Some(reason),
                urls: None,
            }));
        }
    }

    Ok(None)
}

pub(crate) async fn reachable_session_for_start(
    endpoints: &[ControlEndpoint],
    config_path: &Path,
    child_pid: Option<u32>,
) -> Result<Option<(bool, SessionInfo)>, ToolError> {
    let probes = probe_endpoints(endpoints).await;
    let sessions = unique_answering_session_probes(&probes);
    if sessions.len() > 1 {
        return Err(ambiguous_start_session(config_path, sessions.len()));
    }
    let Some((_endpoint, info)) = sessions.into_iter().next() else {
        return Ok(None);
    };
    Ok(Some((child_pid == Some(info.pid), info)))
}

pub(crate) fn start_session_report(info: &SessionInfo, started: bool) -> StartSessionResult {
    if started {
        StartSessionResult {
            started: true,
            already_running: None,
            reachable: None,
            config_path: info.config_path.clone(),
            session: Some(info.name.clone()),
            id: Some(info.id.clone()),
            pid: Some(info.pid),
            endpoint: None,
            reason: None,
            urls: info.session.as_deref().cloned(),
        }
    } else {
        already_running_report(info)
    }
}

fn already_running_report(info: &SessionInfo) -> StartSessionResult {
    StartSessionResult {
        started: false,
        already_running: Some(true),
        reachable: None,
        config_path: info.config_path.clone(),
        session: Some(info.name.clone()),
        id: Some(info.id.clone()),
        pid: Some(info.pid),
        endpoint: None,
        reason: None,
        urls: info.session.as_deref().cloned(),
    }
}

fn ambiguous_start_session(config_path: &Path, sessions: usize) -> ToolError {
    ToolError::Ambiguous(format!(
        "config {} matched {sessions} live sessions; use list_sessions and stop the duplicate before starting another",
        config_path.display(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    // An end-to-end start_session failure test (spawn a real serve against a broken config and
    // assert the tool error quotes its stderr) is deliberately absent: `spawn_detached_serve`
    // execs the running image, which under `cargo test` is the test binary, not micromux. The
    // message shaping below is the unit-testable half; the spawn path is covered manually.

    /// The lines a spawned session prints while it waits, or when another session holds its
    /// config, are read off its stderr, and nothing else is.
    #[cfg(unix)]
    #[test]
    fn reads_what_a_starting_session_reports() {
        use similar_asserts::assert_eq;

        assert_eq!(
            ReportedStart::parse("listening\n"),
            ReportedStart::default()
        );

        let cleanup = micromux::PreviousCleanupWait {
            services: vec!["infra".to_string()],
            bound: Duration::from_secs(85),
        };
        assert_eq!(
            ReportedStart::parse(&format!("{cleanup}\n")),
            ReportedStart {
                previous_cleanup_waits: vec![Duration::from_secs(85)],
                already_starting: None,
            }
        );

        let held = micromux_control::ClaimError::Held { pid: Some(31337) }.to_string();
        let reported = ReportedStart::parse(&format!("Error: {held}\n"));
        assert_eq!(reported.already_starting, Some(format!("Error: {held}")));
        assert_eq!(
            reported
                .already_starting
                .as_deref()
                .and_then(already_starting_pid),
            Some(31337)
        );
    }

    #[test]
    fn startup_failure_includes_bounded_ansi_free_stderr_tail() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("serve.stderr");
        let noisy = format!(
            "{}\u{1b}[31mactual config failure\u{1b}[0m\n",
            "x".repeat(5000)
        );
        std::fs::write(&path, noisy)?;

        let message = start_failure_message("serve exited", &path);
        assert!(message.contains("actual config failure"));
        assert!(message.contains(&path.display().to_string()));
        assert!(message.contains("session logs directory"));
        assert!(!message.contains("\u{1b}[31m"));
        assert!(message.len() <= 6 * 1024);
        Ok(())
    }
}
