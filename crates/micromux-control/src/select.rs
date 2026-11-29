//! Session selection from live control endpoints.

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::Serialize;

use crate::{
    CanonicalConfigPath, ControlEndpoint, ControlError, EndpointProbe, EndpointProbeResult,
    PROTOCOL_VERSION, ProtocolVersion, RuntimeDirStatus, SessionInfo, endpoint_for,
    endpoint_from_hash, endpoint_hash, probe_endpoints, probe_runtime_dirs, runtime_dir_statuses,
    unique_answering_session_probes, usable_runtime_dirs,
};

/// A session selector accepted by the control-plane resolver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSelector {
    /// Resolve the config selected by the current directory or an explicit config override.
    Current,
    /// Match the session's configured display name.
    Name(String),
    /// Match the session process id.
    Pid(u32),
    /// Match the deterministic endpoint hash for a config path.
    ConfigHash(String),
}

impl SessionSelector {
    /// Parse selector syntax without rejecting malformed prefixed values.
    ///
    /// Invalid prefixed forms such as `pid:x` remain usable as literal session names.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        if raw.is_empty() || raw.eq_ignore_ascii_case("current") {
            Self::Current
        } else if let Some(pid) = raw.strip_prefix("pid:") {
            pid.trim()
                .parse()
                .map_or_else(|_| Self::Name(raw.to_string()), Self::Pid)
        } else if let Some(hash) = raw.strip_prefix("hash:") {
            Self::ConfigHash(hash.trim().to_string())
        } else if let Some(name) = raw.strip_prefix("name:") {
            Self::Name(name.trim().to_string())
        } else {
            Self::Name(raw.to_string())
        }
    }
}

/// Usability details for one candidate runtime directory.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RuntimeDirDetail {
    /// Runtime directory path.
    pub path: String,
    /// Whether the directory can host or discover control endpoints.
    pub usable: bool,
    /// Why the directory is unusable.
    pub error: Option<String>,
}

/// Probe details for one derived or discovered control endpoint.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SocketProbeDetail {
    /// Display form of the endpoint.
    pub endpoint: String,
    /// Probe classification.
    pub status: SocketProbeStatus,
    /// Transport or compatibility detail.
    pub message: Option<String>,
    /// Protocol version advertised by the session, when one was decoded.
    pub peer_protocol_version: Option<ProtocolVersion>,
    /// Protocol version spoken by this client.
    pub client_protocol_version: Option<ProtocolVersion>,
    /// Live session identity when the endpoint answered successfully.
    pub session: Option<SessionInfo>,
}

/// Result class for a control endpoint probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SocketProbeStatus {
    /// The endpoint answered with a compatible session description.
    Session,
    /// Nothing live answered at the endpoint.
    Absent,
    /// The endpoint answered with an incompatible protocol version.
    ProtocolMismatch,
    /// Something was listening but could not answer a usable request.
    Unreachable,
}

/// Most probes that found nothing live which diagnostics list one by one; the rest are counted.
pub const LISTED_ABSENT_PROBES: usize = 3;

/// Probe diagnostics that stay bounded however many dead endpoints a scan finds.
///
/// Probes that found a session, an incompatible protocol, or an unusable endpoint are all listed,
/// since a caller can act on each.
/// Probes that found nothing live are summarized as a count with a few examples.
#[derive(Debug, Clone, Default)]
pub struct SocketProbeDetails {
    /// Every probe that found something listening, then the first [`LISTED_ABSENT_PROBES`] that
    /// found nothing live, in probe order.
    pub socket_probes: Vec<SocketProbeDetail>,
    /// How many probes found nothing live, including those listed in `socket_probes`.
    pub absent_probe_count: usize,
}

impl SocketProbeDetails {
    /// Converts probes into bounded diagnostics, keeping their order within each group.
    #[must_use]
    pub fn from_probes(probes: impl IntoIterator<Item = EndpointProbe>) -> Self {
        let mut socket_probes = Vec::new();
        let mut absent_examples = Vec::new();
        let mut absent_probe_count = 0;
        for probe in probes {
            if matches!(probe.result, EndpointProbeResult::Absent(_)) {
                absent_probe_count += 1;
                if absent_examples.len() < LISTED_ABSENT_PROBES {
                    absent_examples.push(probe_detail(probe));
                }
            } else {
                socket_probes.push(probe_detail(probe));
            }
        }
        socket_probes.extend(absent_examples);
        Self {
            socket_probes,
            absent_probe_count,
        }
    }
}

/// Structured transport facts collected while resolving a selector.
#[derive(Debug, Clone)]
pub struct ProbeReport {
    /// Human summary of the failed resolution.
    pub summary: String,
    /// Canonical config path when resolution reached one.
    pub config_path: Option<String>,
    /// Candidate runtime directories.
    pub runtime_dirs: Vec<RuntimeDirDetail>,
    /// Every probe that found something listening, then a few that found nothing live (see
    /// [`SocketProbeDetails`]).
    pub socket_probes: Vec<SocketProbeDetail>,
    /// How many probes found nothing live, including those listed in `socket_probes`.
    pub absent_probe_count: usize,
}

/// A live session selected together with the endpoint that drives it.
pub struct ResolvedSession {
    /// The control endpoint to connect to.
    pub endpoint: ControlEndpoint,
    /// Live session identity returned by the endpoint.
    pub info: SessionInfo,
}

/// Details for a selector that matched more than one live session.
#[derive(Debug)]
pub struct AmbiguousSelection {
    /// Human-readable explanation and disambiguation hint.
    pub message: String,
    /// The live candidates, used by interactive clients to print concrete selectors.
    pub candidates: Vec<SessionInfo>,
}

/// Failures produced while selecting a live session.
#[derive(Debug, thiserror::Error)]
pub enum SelectError {
    /// No live session matched.
    #[error("no session: {}", .0.summary)]
    NoSession(Box<ProbeReport>),
    /// More than one live session matched.
    #[error("ambiguous selector: {}", .0.message)]
    Ambiguous(Box<AmbiguousSelection>),
    /// A possibly matching endpoint existed but was unusable.
    #[error("session busy: {0}")]
    Busy(String),
    /// The control transport is unavailable on this platform.
    #[error("the micromux control plane is not supported on this platform")]
    Unsupported,
    /// Endpoint discovery or probing failed.
    #[error(transparent)]
    Control(ControlError),
}

impl From<ControlError> for SelectError {
    fn from(error: ControlError) -> Self {
        match error {
            ControlError::Unsupported => Self::Unsupported,
            ControlError::Timeout => {
                Self::Busy("the micromux session did not answer in time".to_string())
            }
            other => Self::Control(other),
        }
    }
}

/// Resolve a selector to exactly one live session across all usable runtime directories.
///
/// `None` selects [`SessionSelector::Current`]. A config override participates only in current
/// selection; explicit name, pid, and hash selectors ignore it.
///
/// # Errors
///
/// Returns [`SelectError::NoSession`] when nothing answers, [`SelectError::Ambiguous`] when more
/// than one session matches, or [`SelectError::Unsupported`] without a control transport.
pub async fn resolve_selector(
    cwd: &Path,
    selector: Option<SessionSelector>,
    config_override: Option<&Path>,
) -> Result<ResolvedSession, SelectError> {
    if !crate::transport_supported() {
        return Err(SelectError::Unsupported);
    }
    resolve_selector_with_statuses(&runtime_dir_statuses(), cwd, selector, config_override).await
}

/// Resolve a selector across the usable directories among `dir_statuses`.
///
/// It is [`resolve_selector`] for a client that chooses its own runtime directories, such as a
/// test that runs its sessions in a private one.
///
/// # Errors
///
/// Returns the same errors as [`resolve_selector`].
pub async fn resolve_selector_with_statuses(
    dir_statuses: &[RuntimeDirStatus],
    cwd: &Path,
    selector: Option<SessionSelector>,
    config_override: Option<&Path>,
) -> Result<ResolvedSession, SelectError> {
    if !crate::transport_supported() {
        return Err(SelectError::Unsupported);
    }
    let runtime_dirs = usable_runtime_dirs(dir_statuses);
    if runtime_dirs.is_empty() {
        return Err(SelectError::NoSession(Box::new(probe_report(
            "no runtime directory could be resolved".to_string(),
            None,
            dir_statuses,
            SocketProbeDetails::default(),
        ))));
    }
    resolve_selector_in_runtime_dirs(&runtime_dirs, dir_statuses, cwd, selector, config_override)
        .await
}

/// Resolve a selector against caller-supplied runtime directories.
///
/// This lower-level form supports clients that have already prepared or constrained discovery.
///
/// # Errors
///
/// Returns the same errors as [`resolve_selector`].
pub async fn resolve_selector_in_runtime_dirs(
    runtime_dirs: &[PathBuf],
    dir_statuses: &[RuntimeDirStatus],
    cwd: &Path,
    selector: Option<SessionSelector>,
    config_override: Option<&Path>,
) -> Result<ResolvedSession, SelectError> {
    match selector.unwrap_or(SessionSelector::Current) {
        SessionSelector::Current => {
            resolve_current(runtime_dirs, dir_statuses, cwd, config_override).await
        }
        SessionSelector::ConfigHash(hash) => resolve_hash(runtime_dirs, dir_statuses, &hash).await,
        SessionSelector::Name(name) => resolve_name(runtime_dirs, dir_statuses, &name).await,
        SessionSelector::Pid(pid) => resolve_pid(runtime_dirs, dir_statuses, pid).await,
    }
}

async fn verify_any(
    endpoints: Vec<ControlEndpoint>,
    describe: &str,
    absent: impl Fn(SocketProbeDetails) -> ProbeReport,
) -> Result<ResolvedSession, SelectError> {
    let probes = probe_endpoints(&endpoints).await;
    let matches = unique_answering_session_probes(&probes)
        .into_iter()
        .map(|(endpoint, info)| ResolvedSession { endpoint, info })
        .collect::<Vec<_>>();
    classify_probe_matches(
        matches,
        probes,
        describe,
        "use pid: or name: to disambiguate",
        "endpoint(s)",
        absent,
    )
}

async fn resolve_current(
    runtime_dirs: &[PathBuf],
    dir_statuses: &[RuntimeDirStatus],
    cwd: &Path,
    config_override: Option<&Path>,
) -> Result<ResolvedSession, SelectError> {
    let target = config_override.unwrap_or(cwd);
    let config_path = config_for_target(target).await.ok_or_else(|| {
        SelectError::NoSession(Box::new(probe_report(
            if config_override.is_some() {
                format!("no micromux config found at or above {}", target.display())
            } else {
                "no micromux config found from the current directory".to_string()
            },
            None,
            dir_statuses,
            SocketProbeDetails::default(),
        )))
    })?;
    let endpoints = runtime_dirs
        .iter()
        .map(|runtime_dir| endpoint_for(runtime_dir, &config_path))
        .collect();
    match verify_any(endpoints, "the current config", |socket_probes| {
        let dir = config_path.parent().unwrap_or(config_path.as_path());
        probe_report(
            format!(
                "no running micromux session for {}; start one with the start_session tool, or run `micromux` in {}",
                config_path.display(),
                dir.display(),
            ),
            Some(&config_path),
            dir_statuses,
            socket_probes,
        )
    })
    .await
    {
        Ok(resolved) => Ok(resolved),
        Err(error @ SelectError::Busy(_)) => {
            match resolve_current_config_by_scanning(runtime_dirs, &config_path).await? {
                Some(resolved) => Ok(resolved),
                None => Err(error),
            }
        }
        Err(error @ SelectError::NoSession(_)) => {
            let scanned = if config_override.is_some() {
                resolve_current_config_by_scanning(runtime_dirs, &config_path).await?
            } else {
                resolve_current_project_by_scanning(runtime_dirs, cwd, &config_path).await?
            };
            match scanned {
                Some(resolved) => Ok(resolved),
                None => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

async fn resolve_current_config_by_scanning(
    runtime_dirs: &[PathBuf],
    config_path: &CanonicalConfigPath,
) -> Result<Option<ResolvedSession>, SelectError> {
    let probes = probe_runtime_dirs(runtime_dirs).await?;
    resolve_current_config_matches(&probes, config_path)
}

async fn resolve_current_project_by_scanning(
    runtime_dirs: &[PathBuf],
    cwd: &Path,
    config_path: &CanonicalConfigPath,
) -> Result<Option<ResolvedSession>, SelectError> {
    let probes = probe_runtime_dirs(runtime_dirs).await?;
    if let Some(resolved) = resolve_current_config_matches(&probes, config_path)? {
        return Ok(Some(resolved));
    }
    let project_matches =
        current_scan_matches(&probes, |info| session_config_path_is_under(info, cwd));
    resolve_unique_current_scan_matches(project_matches, "a config under the current directory")
}

fn resolve_current_config_matches(
    probes: &[EndpointProbe],
    config_path: &CanonicalConfigPath,
) -> Result<Option<ResolvedSession>, SelectError> {
    let config_matches = current_scan_matches(probes, |info| {
        session_matches_config_path(info, config_path)
    });
    resolve_unique_current_scan_matches(config_matches, "the current config")
}

fn current_scan_matches(
    probes: &[EndpointProbe],
    matches_session: impl Fn(&SessionInfo) -> bool,
) -> Vec<ResolvedSession> {
    unique_answering_session_probes(probes)
        .into_iter()
        .filter(|(_endpoint, info)| matches_session(info))
        .map(|(endpoint, info)| ResolvedSession { endpoint, info })
        .collect()
}

fn resolve_unique_current_scan_matches(
    matches: Vec<ResolvedSession>,
    describe: &str,
) -> Result<Option<ResolvedSession>, SelectError> {
    if matches.len() > 1 {
        return Err(ambiguous_selection(
            format!(
                "{describe} matched {} live sessions; use pid: or name: to disambiguate",
                matches.len()
            ),
            &matches,
        ));
    }
    Ok(matches.into_iter().next())
}

/// Return whether a session's identity hash matches a canonical config path.
#[must_use]
pub fn session_matches_config_path(info: &SessionInfo, config_path: &CanonicalConfigPath) -> bool {
    info.id == endpoint_hash(config_path)
}

/// Return whether a session's canonical config path is inside a directory.
///
/// Deliberately takes a raw [`Path`], not [`CanonicalConfigPath`]: `directory` is an arbitrary
/// user directory (not a config file), and the session side must keep best-effort fallback
/// semantics when its advertised config file no longer exists on disk.
#[must_use]
pub fn session_config_path_is_under(info: &SessionInfo, directory: &Path) -> bool {
    if info.config_path.is_empty() {
        return false;
    }
    let session_config_path = canonicalize_for_match(Path::new(&info.config_path));
    let directory = canonicalize_for_match(directory);
    session_config_path.starts_with(&directory)
}

fn canonicalize_for_match(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

async fn resolve_hash(
    runtime_dirs: &[PathBuf],
    dir_statuses: &[RuntimeDirStatus],
    hash: &str,
) -> Result<ResolvedSession, SelectError> {
    // Any other value names no session's socket, and may even point outside the runtime
    // directories, so nothing is probed for it.
    if !crate::endpoint::is_endpoint_hash(hash) {
        return Err(SelectError::NoSession(Box::new(probe_report(
            format!("no session with hash {hash}"),
            None,
            dir_statuses,
            SocketProbeDetails::default(),
        ))));
    }
    let endpoints = runtime_dirs
        .iter()
        .map(|runtime_dir| endpoint_from_hash(runtime_dir, hash))
        .collect();
    let describe = format!("hash {hash}");
    verify_any(endpoints, &describe, |socket_probes| {
        probe_report(
            format!("no session with hash {hash}"),
            None,
            dir_statuses,
            socket_probes,
        )
    })
    .await
}

async fn resolve_name(
    runtime_dirs: &[PathBuf],
    dir_statuses: &[RuntimeDirStatus],
    name: &str,
) -> Result<ResolvedSession, SelectError> {
    resolve_scanned_selector(
        runtime_dirs,
        dir_statuses,
        &format!("name `{name}`"),
        "use pid: or hash: to disambiguate",
        // The routing name is what services see as `MICROMUX_SESSION`, so it selects too.
        |info| {
            info.name == name
                || info
                    .session
                    .as_ref()
                    .is_some_and(|session| session.name == name)
        },
    )
    .await
}

async fn resolve_pid(
    runtime_dirs: &[PathBuf],
    dir_statuses: &[RuntimeDirStatus],
    pid: u32,
) -> Result<ResolvedSession, SelectError> {
    resolve_scanned_selector(
        runtime_dirs,
        dir_statuses,
        &format!("pid {pid}"),
        "use hash: to disambiguate",
        |info| info.pid == pid,
    )
    .await
}

async fn resolve_scanned_selector(
    runtime_dirs: &[PathBuf],
    dir_statuses: &[RuntimeDirStatus],
    describe: &str,
    disambiguate_hint: &str,
    matches_session: impl Fn(&SessionInfo) -> bool,
) -> Result<ResolvedSession, SelectError> {
    let probes = probe_runtime_dirs(runtime_dirs).await?;
    let matches = unique_answering_session_probes(&probes)
        .into_iter()
        .filter(|(_endpoint, info)| matches_session(info))
        .map(|(endpoint, info)| ResolvedSession { endpoint, info })
        .collect();
    classify_probe_matches(
        matches,
        probes,
        describe,
        disambiguate_hint,
        "session(s)",
        |socket_probes| {
            probe_report(
                format!("no session matched {describe}"),
                None,
                dir_statuses,
                socket_probes,
            )
        },
    )
}

fn classify_probe_matches(
    matches: Vec<ResolvedSession>,
    probes: Vec<EndpointProbe>,
    describe: &str,
    disambiguate_hint: &str,
    busy_unit: &str,
    report: impl FnOnce(SocketProbeDetails) -> ProbeReport,
) -> Result<ResolvedSession, SelectError> {
    if matches.len() > 1 {
        return Err(ambiguous_selection(
            format!(
                "{describe} matched {} live sessions; {disambiguate_hint}",
                matches.len()
            ),
            &matches,
        ));
    }
    if let Some(resolved) = matches.into_iter().next() {
        return Ok(resolved);
    }
    let unusable = unusable_messages(&probes);
    if !unusable.is_empty() {
        return Err(SelectError::Busy(format!(
            "no answering session matched {describe}; {} live {busy_unit} were reachable but unusable and may be the target: {}",
            unusable.len(),
            unusable.join("; ")
        )));
    }
    Err(SelectError::NoSession(Box::new(report(
        SocketProbeDetails::from_probes(probes),
    ))))
}

fn ambiguous_selection(message: String, matches: &[ResolvedSession]) -> SelectError {
    SelectError::Ambiguous(Box::new(AmbiguousSelection {
        message,
        candidates: matches
            .iter()
            .map(|resolved| resolved.info.clone())
            .collect(),
    }))
}

/// Convert an endpoint probe into its transport-level diagnostic representation.
#[must_use]
pub fn probe_detail(probe: EndpointProbe) -> SocketProbeDetail {
    match probe.result {
        EndpointProbeResult::Session(info) => SocketProbeDetail {
            endpoint: probe.endpoint.to_string(),
            status: SocketProbeStatus::Session,
            message: None,
            peer_protocol_version: Some(info.protocol_version),
            client_protocol_version: Some(PROTOCOL_VERSION),
            session: Some(*info),
        },
        EndpointProbeResult::Absent(reason) => SocketProbeDetail {
            endpoint: probe.endpoint.to_string(),
            status: SocketProbeStatus::Absent,
            message: Some(reason),
            peer_protocol_version: None,
            client_protocol_version: Some(PROTOCOL_VERSION),
            session: None,
        },
        EndpointProbeResult::ProtocolMismatch { peer, ours } => SocketProbeDetail {
            endpoint: probe.endpoint.to_string(),
            status: SocketProbeStatus::ProtocolMismatch,
            message: Some(format!(
                "control protocol version mismatch: peer={peer}, ours={ours}"
            )),
            peer_protocol_version: Some(peer),
            client_protocol_version: Some(ours),
            session: None,
        },
        EndpointProbeResult::Unreachable(reason) => SocketProbeDetail {
            endpoint: probe.endpoint.to_string(),
            status: SocketProbeStatus::Unreachable,
            message: Some(reason),
            peer_protocol_version: None,
            client_protocol_version: Some(PROTOCOL_VERSION),
            session: None,
        },
    }
}

fn unusable_messages(probes: &[EndpointProbe]) -> Vec<String> {
    probes
        .iter()
        .filter_map(|probe| match &probe.result {
            EndpointProbeResult::ProtocolMismatch { peer, ours } => Some(format!(
                "{} -> protocol mismatch: peer={peer}, ours={ours}",
                probe.endpoint
            )),
            EndpointProbeResult::Unreachable(reason) => {
                Some(format!("{} -> {reason}", probe.endpoint))
            }
            EndpointProbeResult::Session(_) | EndpointProbeResult::Absent(_) => None,
        })
        .collect()
}

fn probe_report(
    summary: String,
    config_path: Option<&Path>,
    dir_statuses: &[RuntimeDirStatus],
    probes: SocketProbeDetails,
) -> ProbeReport {
    let SocketProbeDetails {
        socket_probes,
        absent_probe_count,
    } = probes;
    ProbeReport {
        summary,
        config_path: config_path.map(|path| path.display().to_string()),
        runtime_dirs: dir_statuses
            .iter()
            .map(|status| RuntimeDirDetail {
                path: status.path.display().to_string(),
                usable: status.usable,
                error: status.error.clone(),
            })
            .collect(),
        socket_probes,
        absent_probe_count,
    }
}

/// Resolve a config target: use a file directly or search upward from a directory.
#[must_use]
pub async fn config_for_target(path: &Path) -> Option<CanonicalConfigPath> {
    if tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file())
    {
        return tokio::fs::canonicalize(path)
            .await
            .ok()
            .map(CanonicalConfigPath::from_canonicalized);
    }
    find_config_upward(path).await
}

/// Walk upward from `start` (stopping after the home directory), returning the first
/// canonicalized micromux config path found.
///
/// Hand-rolled instead of delegating to `micromux::find_config_file`: that function's future
/// captures a path-joining closure, which the rmcp `#[tool]` macro's higher-ranked `'static`
/// bound rejects in the MCP tool futures that await this resolver — this future must stay
/// closure-free.
async fn find_config_upward(start: &Path) -> Option<CanonicalConfigPath> {
    let home = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
    find_config_upward_with_home(start, home.as_deref()).await
}

async fn find_config_upward_with_home(
    start: &Path,
    home: Option<&Path>,
) -> Option<CanonicalConfigPath> {
    let mut directory = start.to_path_buf();
    loop {
        for name in micromux::config_file_names() {
            let candidate = directory.join(name);
            if let Ok(canonical) = tokio::fs::canonicalize(&candidate).await {
                return Some(CanonicalConfigPath::from_canonicalized(canonical));
            }
        }
        if home.is_some_and(|home| directory == home) {
            return None;
        }
        match directory.parent() {
            Some(parent) => directory = parent.to_path_buf(),
            None => return None,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;

    use micromux::CancellationToken;
    use similar_asserts::assert_eq;

    use super::*;
    use crate::{ControlServer, SessionIdentity, bind};
    use color_eyre::eyre;

    struct Running {
        shutdown: CancellationToken,
        _runner: tokio::task::JoinHandle<Result<(), micromux::Error>>,
    }

    fn boot(
        runtime_dir: &Path,
        working_dir: &Path,
        config_path: &CanonicalConfigPath,
    ) -> eyre::Result<Running> {
        let yaml = indoc::indoc! {"
            version: 1
            services:
              svc:
                command: [\"sh\", \"-c\", \"sleep 60\"]
        "};
        let mut diagnostics = Vec::new();
        let config = micromux::from_str(yaml, working_dir, 0usize, None, &mut diagnostics)
            .map_err(|error| eyre::eyre!("parse: {error}"))?;
        let mux = Arc::new(
            micromux::Micromux::new(&config)?.with_cache_directory(runtime_dir.join("cache")),
        );
        let shutdown = CancellationToken::new();
        let (runner, handles) = mux.clone().start(shutdown.clone());
        let runner = tokio::spawn(runner);
        let endpoint = endpoint_for(runtime_dir, config_path);
        let guard = bind(&endpoint)?.ok_or_else(|| eyre::eyre!("bind failed"))?;
        let identity = SessionIdentity::new("selected".to_string(), working_dir, config_path);
        let server = Arc::new(ControlServer::new(
            handles.reader.clone(),
            handles.service_control(),
            identity,
            handles.dynamic_services.clone(),
        ));
        tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                let _ = server.serve(guard, shutdown).await;
            }
        });
        Ok(Running {
            shutdown,
            _runner: runner,
        })
    }

    #[tokio::test]
    async fn upward_config_search_stops_after_checking_home() -> eyre::Result<()> {
        let root = tempfile::Builder::new()
            .prefix("micromux-control-home-boundary-")
            .tempdir()?;
        let home = root.path().join("home/me");
        let project = home.join("repo/subdir");
        std::fs::create_dir_all(&project)?;
        std::fs::write(
            root.path().join("micromux.yaml"),
            indoc::indoc! {r"
                version: 1
                services: {}
            "},
        )?;

        let found = find_config_upward_with_home(&project, Some(&home)).await;

        assert_eq!(found, None);
        Ok(())
    }

    #[tokio::test]
    async fn upward_config_search_outside_home_still_walks_to_root() -> eyre::Result<()> {
        let root = tempfile::Builder::new()
            .prefix("micromux-control-outside-home-")
            .tempdir()?;
        let project = root.path().join("tmp/project");
        std::fs::create_dir_all(&project)?;
        let config = root.path().join("micromux.yaml");
        std::fs::write(
            &config,
            indoc::indoc! {r"
            version: 1
            services: {}
        "},
        )?;

        let found = find_config_upward_with_home(&project, Some(Path::new("/home/me"))).await;

        assert_eq!(
            found.as_deref(),
            Some(std::fs::canonicalize(config)?.as_path())
        );
        Ok(())
    }

    /// Absent probes collapse into a count with a few examples, however many there are, while
    /// every probe that found something listening stays listed.
    #[test]
    fn probe_details_list_every_listener_and_sample_absent_probes() {
        let endpoint =
            |index: usize| ControlEndpoint::Unix(PathBuf::from(format!("/{index}.sock")));
        let mut probes = (0..50)
            .map(|index| EndpointProbe {
                endpoint: endpoint(index),
                result: EndpointProbeResult::Absent("connect: refused".to_string()),
            })
            .collect::<Vec<_>>();
        probes.push(EndpointProbe {
            endpoint: endpoint(50),
            result: EndpointProbeResult::Unreachable("probe timed out".to_string()),
        });
        probes.push(EndpointProbe {
            endpoint: endpoint(51),
            result: EndpointProbeResult::ProtocolMismatch {
                peer: ProtocolVersion::new(PROTOCOL_VERSION.major() + 1, 0),
                ours: PROTOCOL_VERSION,
            },
        });

        let details = SocketProbeDetails::from_probes(probes);

        // Listeners come first, then the first absent probes in probe order.
        let listed = details
            .socket_probes
            .iter()
            .map(|probe| (probe.endpoint.as_str(), probe.status))
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            vec![
                ("/50.sock", SocketProbeStatus::Unreachable),
                ("/51.sock", SocketProbeStatus::ProtocolMismatch),
                ("/0.sock", SocketProbeStatus::Absent),
                ("/1.sock", SocketProbeStatus::Absent),
                ("/2.sock", SocketProbeStatus::Absent),
            ]
        );
        assert_eq!(details.absent_probe_count, 50);
    }

    #[test]
    fn selector_parser_preserves_infallible_grammar() {
        assert_eq!(SessionSelector::parse(""), SessionSelector::Current);
        assert_eq!(SessionSelector::parse("current"), SessionSelector::Current);
        assert_eq!(
            SessionSelector::parse("name:api"),
            SessionSelector::Name("api".to_string())
        );
        assert_eq!(SessionSelector::parse("pid:42"), SessionSelector::Pid(42));
        assert_eq!(
            SessionSelector::parse("pid:x"),
            SessionSelector::Name("pid:x".to_string())
        );
        assert_eq!(
            SessionSelector::parse("hash:abc"),
            SessionSelector::ConfigHash("abc".to_string())
        );
    }

    /// A `hash:` selector that is not an endpoint hash names no session, so it is never turned
    /// into a socket path, not even one of another live socket in the runtime directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hash_selector_that_is_not_an_endpoint_hash_probes_nothing() -> eyre::Result<()> {
        let runtime_dir = tempfile::tempdir()?;
        let _proxy = std::os::unix::net::UnixListener::bind(runtime_dir.path().join("proxy.sock"))?;
        let runtime_dirs = vec![runtime_dir.path().to_path_buf()];
        let dir_statuses = vec![RuntimeDirStatus {
            path: runtime_dir.path().to_path_buf(),
            usable: true,
            error: None,
        }];

        for hash in ["proxy", "../proxy", "3F98F83E6E2C8D23"] {
            let result = resolve_selector_in_runtime_dirs(
                &runtime_dirs,
                &dir_statuses,
                runtime_dir.path(),
                Some(SessionSelector::ConfigHash(hash.to_string())),
                None,
            )
            .await;

            let Err(SelectError::NoSession(report)) = result else {
                eyre::bail!("expected no session for hash {hash}");
            };
            assert_eq!(report.socket_probes.len(), 0, "{hash}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn config_override_selects_a_session_outside_the_cwd() -> eyre::Result<()> {
        let runtime_dir = tempfile::tempdir()?;
        let cwd = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        let config_path = project.path().join("micromux.yaml");
        std::fs::write(
            &config_path,
            indoc::indoc! {"
                version: 1
                services:
                  svc:
                    command: [\"sh\", \"-c\", \"sleep 60\"]
            "},
        )?;
        let config_path = CanonicalConfigPath::new(config_path)?;
        let running = boot(runtime_dir.path(), project.path(), &config_path)?;
        let statuses = vec![RuntimeDirStatus {
            path: runtime_dir.path().to_path_buf(),
            usable: true,
            error: None,
        }];

        let resolved = resolve_selector_in_runtime_dirs(
            &[runtime_dir.path().to_path_buf()],
            &statuses,
            cwd.path(),
            None,
            Some(config_path.as_path()),
        )
        .await?;

        assert_eq!(resolved.info.name, "selected");
        assert_eq!(Path::new(&resolved.info.config_path), config_path.as_path());
        running.shutdown.cancel();
        Ok(())
    }

    /// The session binds under the *canonical* config path; a client whose cwd or `--config`
    /// override reaches that config only through a symlink must still derive the same endpoint.
    /// macOS hits this constantly (`/tmp` and `/var` are symlinks into `/private`); the explicit
    /// symlink makes the divergence deterministic on every unix platform.
    #[tokio::test]
    async fn selector_resolves_through_a_symlinked_project_path() -> eyre::Result<()> {
        let runtime_dir = tempfile::tempdir()?;
        let root = tempfile::tempdir()?;
        let project = root.path().join("real-project");
        std::fs::create_dir(&project)?;
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&project, &alias)?;
        let config_path = project.join("micromux.yaml");
        std::fs::write(
            &config_path,
            indoc::indoc! {"
                version: 1
                services:
                  svc:
                    command: [\"sh\", \"-c\", \"sleep 60\"]
            "},
        )?;
        // Mirror production startup: the endpoint is derived from the canonical config path.
        let canonical = CanonicalConfigPath::new(&config_path)?;
        let running = boot(runtime_dir.path(), &project, &canonical)?;
        let statuses = vec![RuntimeDirStatus {
            path: runtime_dir.path().to_path_buf(),
            usable: true,
            error: None,
        }];

        // Current-directory discovery from inside the symlinked alias.
        let resolved = resolve_selector_in_runtime_dirs(
            &[runtime_dir.path().to_path_buf()],
            &statuses,
            &alias,
            None,
            None,
        )
        .await?;
        assert_eq!(resolved.info.name, "selected");

        // An explicit config override spelled through the symlink.
        let resolved = resolve_selector_in_runtime_dirs(
            &[runtime_dir.path().to_path_buf()],
            &statuses,
            root.path(),
            None,
            Some(&alias.join("micromux.yaml")),
        )
        .await?;
        assert_eq!(resolved.info.name, "selected");

        running.shutdown.cancel();
        Ok(())
    }
}
