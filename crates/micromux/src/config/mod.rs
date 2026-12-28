//! Configuration parsing and types.
//!
//! This module provides:
//!
//! - [`from_str`]: parse a YAML configuration into a typed [`ConfigFile`].
//! - [`find_config_file`]: locate the config file of the project a directory belongs to.
//! - A set of configuration types (e.g. [`Service`], [`HealthCheck`]) and diagnostics-friendly
//!   errors ([`ConfigError`]).

pub mod user;
pub mod v1;

use crate::diagnostics::{DiagnosticExt, Span, ToDiagnostics};
use crate::model::LogRetention;
use crate::service::{RestartPolicy, StartupMode};
use crate::structured_log::LogDisplay;
use codespan_reporting::diagnostic::{Diagnostic, Label};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use yaml_spanned::{Spanned, Value};

/// Maximum buffered size of one configuration file, bounding validation and reload memory.
pub const MAX_CONFIG_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Read a configuration file without allowing an unexpectedly large file to pin memory.
///
/// # Errors
///
/// Returns an I/O error when the file cannot be read, exceeds [`MAX_CONFIG_FILE_BYTES`], or is not
/// valid UTF-8.
pub fn read_config_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read as _;

    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take((MAX_CONFIG_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    decode_config_bytes(bytes)
}

/// Asynchronously read a configuration file with the same bound as [`read_config_file`].
///
/// # Errors
///
/// Returns an I/O error when the file cannot be read, exceeds [`MAX_CONFIG_FILE_BYTES`], or is not
/// valid UTF-8.
pub async fn read_config_file_async(path: &Path) -> std::io::Result<String> {
    use tokio::io::AsyncReadExt as _;

    let file = tokio::fs::File::open(path).await?;
    let mut bytes = Vec::new();
    file.take((MAX_CONFIG_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    decode_config_bytes(bytes)
}

fn decode_config_bytes(bytes: Vec<u8>) -> std::io::Result<String> {
    if bytes.len() > MAX_CONFIG_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("configuration exceeds the {MAX_CONFIG_FILE_BYTES} byte limit"),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

/// Parse a value into a typed, spanned value.
///
/// # Errors
///
/// Returns [`ConfigError::Serde`] if `value` cannot be deserialized into `T`.
pub fn parse<T: serde::de::DeserializeOwned>(
    value: &yaml_spanned::Spanned<Value>,
) -> Result<Spanned<T>, ConfigError> {
    let inner: T = yaml_spanned::from_value(value).map_err(|source| ConfigError::Serde {
        source,
        span: value.span().into(),
    })?;
    Ok(Spanned::new(value.span, inner))
}

/// Parse an optional value into a typed, spanned value.
///
/// # Errors
///
/// Returns the same errors as [`parse`] if the value is present but cannot be parsed.
pub fn parse_optional<T: serde::de::DeserializeOwned>(
    value: Option<&yaml_spanned::Spanned<Value>>,
) -> Result<Option<Spanned<T>>, ConfigError> {
    value.map(|value| parse(value)).transpose()
}

/// Parse an optional duration.
///
/// The duration must be provided as a string compatible with [`humantime::parse_duration`]
/// (e.g. `"30s"`, `"2min"`).
///
/// # Errors
///
/// Returns an error if the value is not a string ([`ConfigError::UnexpectedType`]) or if the
/// duration cannot be parsed ([`ConfigError::InvalidDuration`]).
pub fn parse_duration(
    value: Option<&yaml_spanned::Spanned<Value>>,
) -> Result<Option<Spanned<std::time::Duration>>, ConfigError> {
    value
        .map(|value| {
            let raw_duration = value.as_str().ok_or_else(|| ConfigError::UnexpectedType {
                message: "duration must be a string".to_string(),
                found: value.kind(),
                expected: vec![yaml_spanned::value::Kind::String],
                span: value.span().into(),
            })?;
            let duration = humantime::parse_duration(raw_duration).map_err(|source| {
                ConfigError::InvalidDuration {
                    duration: value.to_string(),
                    span: value.span().into(),
                    source,
                }
            })?;
            Ok(Spanned {
                inner: duration,
                span: *value.span(),
            })
        })
        .transpose()
}

/// The names a configuration file may have, in lookup order.
const CONFIG_FILE_NAMES: [&str; 4] = [
    "micromux.yaml",
    ".micromux.yaml",
    "micromux.yml",
    ".micromux.yml",
];

/// A configuration file found by [`find_config_file`].
#[derive(Debug, PartialEq, Eq)]
pub struct FoundConfig {
    /// The project directory the file was found in.
    pub directory: PathBuf,
    /// The canonical path of the file, which lies outside `directory` when the file is a symlink.
    pub path: PathBuf,
}

/// Find the configuration file of the project that `dir` belongs to.
///
/// The search starts in `dir` and walks up to the first directory that holds a configuration
/// file.
/// It ends after the home directory, or at the root for a `dir` outside it.
///
/// # Errors
///
/// Returns an error if `dir` does not exist, or if the first configuration file cannot be used:
/// its path does not resolve, or, on Unix, it lies above `dir` and belongs to another user than the
/// one running micromux.
pub async fn find_config_file(dir: &Path) -> std::io::Result<Option<FoundConfig>> {
    let home = match directories::BaseDirs::new() {
        Some(dirs) => tokio::fs::canonicalize(dirs.home_dir()).await.ok(),
        None => None,
    };
    find_config_file_up_to(dir, home.as_deref()).await
}

async fn find_config_file_up_to(
    dir: &Path,
    home: Option<&Path>,
) -> std::io::Result<Option<FoundConfig>> {
    // A relative path has no ancestors to walk, and a symlinked one would miss `home`.
    let dir = canonicalize(dir).await?;
    for directory in dir.ancestors() {
        for name in CONFIG_FILE_NAMES {
            let candidate = directory.join(name);
            // The candidate itself is checked, not what it links to, so a dangling symlink is an
            // error instead of giving way to the config of another project further up.
            let metadata = match tokio::fs::symlink_metadata(&candidate).await {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(path_error(&candidate, &err)),
            };
            // A session runs the commands in its config, so one that another user left in a shared
            // directory such as `/tmp` must not run for a project below it.
            // Like the check above, this is about the candidate itself: whoever owns a symlink
            // chose what it links to.
            if directory != dir && !owned_by_current_user(&metadata) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "{} belongs to another user; pass it with --config to use it",
                        candidate.display()
                    ),
                ));
            }
            return Ok(Some(FoundConfig {
                directory: directory.to_path_buf(),
                path: canonicalize(&candidate).await?,
            }));
        }
        if home == Some(directory) {
            break;
        }
    }
    Ok(None)
}

/// Whether the user running micromux owns a file, which holds for every file on a platform without
/// user ids.
fn owned_by_current_user(metadata: &std::fs::Metadata) -> bool {
    cfg_select! {
        unix => {
            std::os::unix::fs::MetadataExt::uid(metadata) == nix::unistd::geteuid().as_raw()
        }
        _ => {
            let _ = metadata;
            true
        }
    }
}

async fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    tokio::fs::canonicalize(path)
        .await
        .map_err(|err| path_error(path, &err))
}

/// Names the path in an I/O error, which carries none.
fn path_error(path: &Path, err: &std::io::Error) -> std::io::Error {
    std::io::Error::new(err.kind(), format!("{}: {err}", path.display()))
}

/// Configuration file format version.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
pub enum Version {
    /// Version 1 of the configuration format.
    #[serde(rename = "1", alias = "v1", alias = "V1")]
    V1,
    /// Alias for the latest supported version.
    #[serde(rename = "latest")]
    Latest,
}

/// Only the `ui` section of the project config `raw`, as a TUI attached to a running session
/// reads it.
///
/// The rest of the file does not matter there: it may have changed since the session loaded it,
/// or depend on the session's environment, and either would hide the `ui` settings.
///
/// # Errors
///
/// Returns an error when the file is not YAML or its `ui` section is malformed.
pub fn parse_ui_section(raw: &str) -> Result<UiConfig, ConfigError> {
    let root = yaml_spanned::from_str(raw).map_err(ConfigError::Yaml)?;
    if matches!(root.inner, Value::Null) {
        return Ok(UiConfig::default());
    }
    v1::parse_ui_config(&root, 0usize, false, &mut Vec::new())
}

/// User-interface related configuration.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UiConfig {
    /// The width the TUI's sidebar starts with, in columns, or `None` to fit the services.
    pub width: Option<Spanned<u16>>,
    /// Render structured JSON logs as compact colored log lines in the TUI.
    pub pretty_json_logs: bool,
    /// What the TUI may do with the mouse; the parts this config leaves open come from the user
    /// config.
    pub mouse: MouseConfig,
    /// Whether finishing a mouse selection copies it, or `None` to leave the choice to the user
    /// config.
    pub copy_on_select: Option<bool>,
}

/// What the TUI may do with the mouse, from `ui.mouse`, each part `None` where the file is
/// silent.
///
/// `mouse: true` and `mouse: false` set every part, and a mapping only the parts it names.
/// The TUI captures the mouse when any part is on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MouseConfig {
    /// Whether a drag, a double or a triple click selects text in one pane, and a right click
    /// copies it, or the URL it lands on.
    pub select: Option<bool>,
    /// Whether a click focuses panes, selects services, presses hints, opens URLs and picks
    /// levels.
    pub navigate: Option<bool>,
    /// Whether the wheel scrolls the pane, list or popup under the pointer.
    pub scroll: Option<bool>,
}

impl MouseConfig {
    /// Every part set to `enabled`, as `mouse: true` or `mouse: false` says.
    #[must_use]
    pub const fn all(enabled: bool) -> Self {
        Self {
            select: Some(enabled),
            navigate: Some(enabled),
            scroll: Some(enabled),
        }
    }

    /// The parts of `self`, with those it leaves open taken from `below`.
    #[must_use]
    pub fn or(self, below: Self) -> Self {
        Self {
            select: self.select.or(below.select),
            navigate: self.navigate.or(below.navigate),
            scroll: self.scroll.or(below.scroll),
        }
    }

    /// Whether every part is set, so a layer below has nothing left to add.
    #[must_use]
    pub const fn is_complete(self) -> bool {
        self.select.is_some() && self.navigate.is_some() && self.scroll.is_some()
    }
}

/// Agent-control configuration latched for the lifetime of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlConfig {
    /// Whether the local control endpoint is enabled.
    pub enabled: bool,
    /// Policy for runtime-created services.
    pub dynamic_services: DynamicServicesPolicy,
}

/// Limits applied atomically by the scheduler to runtime-created services.
///
/// The policy is resolved against the config directory and latched when a [`crate::Micromux`]
/// session is constructed. Config reloads reconcile configured services but do not mutate this
/// session capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicServicesPolicy {
    /// Whether runtime creation and replacement are permitted.
    pub enabled: bool,
    /// Working-directory roots dynamic services may use.
    ///
    /// Policy checks canonicalize each root and candidate before comparison.
    pub allowed_working_roots: Vec<PathBuf>,
    /// Maximum number of non-retired dynamic services.
    pub max_services: usize,
    /// Maximum and default lease duration, or `None` to permit session-lifetime leases.
    pub max_lifetime: Option<Duration>,
}

impl Default for DynamicServicesPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            allowed_working_roots: vec![PathBuf::from(".")],
            max_services: 4,
            max_lifetime: Some(Duration::from_hours(12)),
        }
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            width: None,
            pretty_json_logs: true,
            mouse: MouseConfig::default(),
            copy_on_select: None,
        }
    }
}

/// Parsed configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_field_names,
    reason = "`ui_config` predates this lint and is public API"
)]
pub struct Config {
    /// Whether to fetch Git context, or `None` to inherit the user setting (enabled by default).
    pub git_metadata: Option<bool>,
    /// Optional session name, surfaced as the session identity to agents. Falls back to
    /// `basename(working_dir)` when unset.
    pub name: Option<String>,
    /// Configuration for the UI.
    pub ui_config: UiConfig,
    /// Agent-control and dynamic-service policy.
    pub control: ControlConfig,
    /// Retention limits for service logs exposed to the TUI/control plane/MCP.
    pub log_retention: LogRetention,
    /// Default viewer presentation for service logs, inherited by services and dynamic services.
    pub log_display: LogDisplay,
    /// Default restart policy inherited by services that do not set `restart`.
    pub restart_policy: RestartPolicy,
    /// Default healthcheck timing inherited by services that configure a healthcheck test.
    pub healthcheck_defaults: HealthCheckDefaults,
    /// Session identity and allocated ports, latched when a session starts.
    pub session: SessionConfig,
    /// The session-wide `env_file`, which every service loads beneath its own `env_file` and
    /// `environment`, and which the session's own environment includes.
    pub env_file: Vec<EnvFile>,
    /// Service definitions keyed by service name.
    pub services: IndexMap<Spanned<String>, Service>,
}

/// Session identity and port-allocation settings from the `session` and `allocate_ports` keys.
///
/// These settings are read once when a session starts.
/// A config reload that changes them is rejected, because running services already received the
/// values derived from them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionConfig {
    /// Explicit session name, already validated as a hostname label.
    pub name: Option<Spanned<String>>,
    /// Explicit parent domain, already validated as a hostname.
    pub domain: Option<Spanned<String>>,
    /// Environment variables that each receive a session-allocated TCP port, in config order.
    pub allocate_ports: Vec<AllocatedPortConfig>,
    /// Hostname routes registered with the shared proxy while the session runs.
    pub routes: Vec<RouteConfig>,
    /// Port preference for the shared proxy.
    pub proxy: ProxyConfig,
    /// Ports `allocate_ports` draws from, when not the default range.
    pub port_range: Option<PortRangeConfig>,
}

/// One `allocate_ports` entry: an environment variable that receives a session-allocated TCP port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllocatedPortConfig {
    /// Environment variable name, already validated as an allocation name.
    pub name: Spanned<String>,
    /// Port the variable takes whenever it is available, before falling back to
    /// `session.port_range`.
    ///
    /// It may lie outside the range, is at least 1024, and is never a proxy port or the preferred
    /// port of another entry.
    pub prefer: Option<Spanned<u16>>,
}

/// The `session.port_range` mapping: the inclusive range `allocate_ports` draws from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortRangeConfig {
    /// Lowest port of the range.
    pub start: Spanned<u16>,
    /// Highest port of the range.
    pub end: Spanned<u16>,
}

/// One `routes` entry: a hostname under the session domain, optionally narrowed to a path
/// prefix, and the local port serving it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteConfig {
    /// Hostname labels below the session domain, such as `app` or `email.internal`, or `*`
    /// for the catch-all.
    pub host: Spanned<String>,
    /// Path prefix the route serves, starting with `/`; `None` serves every path of the host.
    pub path: Option<Spanned<String>>,
    /// Whether the proxy removes `path` from the request path before forwarding.
    pub strip_prefix: bool,
    /// Upstream port on `127.0.0.1` or `[::1]`, before interpolation.
    pub port: Spanned<String>,
}

/// The `proxy` mapping: which port the shared proxy listens on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyConfig {
    /// Preferred listening port, 80 when unset.
    pub port: Option<Spanned<u16>>,
    /// Port used instead when `port` cannot be bound.
    pub fallback_port: Option<Spanned<u16>>,
}

impl ProxyConfig {
    /// The preferred listening port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port.as_ref().map_or(80, |port| port.inner)
    }

    /// The fallback listening port, if any.
    #[must_use]
    pub fn fallback_port(&self) -> Option<u16> {
        self.fallback_port.as_ref().map(|port| port.inner)
    }
}

impl SessionConfig {
    /// The inclusive range `allocate_ports` draws from.
    #[must_use]
    pub fn port_range(&self) -> std::ops::RangeInclusive<u16> {
        self.port_range
            .as_ref()
            .map_or(crate::session::DEFAULT_PORT_RANGE, |range| {
                range.start.inner..=range.end.inner
            })
    }

    /// Whether two settings would produce the same session, ignoring source locations.
    #[must_use]
    pub fn same_settings(&self, other: &Self) -> bool {
        let inner =
            |value: &Option<Spanned<String>>| value.as_ref().map(|value| value.inner.clone());
        let allocations = |allocations: &[AllocatedPortConfig]| {
            allocations
                .iter()
                .map(|allocation| {
                    (
                        allocation.name.inner.clone(),
                        allocation.prefer.as_ref().map(|prefer| prefer.inner),
                    )
                })
                .collect::<Vec<_>>()
        };
        let routes = |routes: &[RouteConfig]| {
            routes
                .iter()
                .map(|route| {
                    (
                        route.host.inner.clone(),
                        route.path.as_ref().map(|path| path.inner.clone()),
                        route.strip_prefix,
                        route.port.inner.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        inner(&self.name) == inner(&other.name)
            && inner(&self.domain) == inner(&other.domain)
            && allocations(&self.allocate_ports) == allocations(&other.allocate_ports)
            && routes(&self.routes) == routes(&other.routes)
            && self.proxy.port() == other.proxy.port()
            && self.proxy.fallback_port() == other.proxy.fallback_port()
            && self.port_range() == other.port_range()
    }

    /// Whether the settings need the config's file path, which keys allocated ports and route
    /// registrations across restarts.
    #[must_use]
    pub fn needs_config_path(&self) -> bool {
        !self.allocate_ports.is_empty() || !self.routes.is_empty()
    }
}

/// A parsed config file together with its origin metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFile<F> {
    /// File identifier used in diagnostics.
    pub file_id: F,
    /// Path of the loaded config file, when it came from disk.
    pub config_path: Option<PathBuf>,
    /// Directory the config was loaded from.
    pub config_dir: PathBuf,
    /// Strict-mode override supplied by the caller (for example CLI `--strict`).
    pub strict_override: Option<bool>,
    /// Parsed config contents.
    pub config: Config,
}

/// Condition that must be satisfied before a dependent service is considered ready.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema,
)]
pub enum DependencyCondition {
    /// Dependency must have started.
    #[default]
    #[serde(
        rename = "service_started",
        alias = "service-started",
        alias = "ServiceStarted",
        alias = "started"
    )]
    Started,
    /// Dependency must be healthy.
    #[serde(
        rename = "service_healthy",
        alias = "service-healthy",
        alias = "ServiceHealthy",
        alias = "healthy"
    )]
    Healthy,
    /// Dependency must have completed successfully.
    #[serde(
        rename = "service_completed_successfully",
        alias = "service-completed-successfully",
        alias = "ServiceCompletedSuccessfully",
        alias = "completed"
    )]
    CompletedSuccessfully,
}

/// A dependency on another service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    /// Name of the dependent service.
    pub name: Spanned<String>,
    /// Optional condition that must be met.
    pub condition: Option<Spanned<DependencyCondition>>,
}

/// A `.env` file reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvFile {
    /// Path to the `.env` file (relative to `config_dir` unless absolute).
    pub path: Spanned<String>,
    /// Whether a missing file is skipped instead of failing the service.
    /// A present file still participates fully, including parse errors.
    pub optional: bool,
}

/// Service configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// Service name.
    pub name: Spanned<String>,
    /// Whether this is a long-running service or a job that runs to completion.
    pub kind: crate::ServiceKind,
    /// Startup behavior for new sessions.
    pub startup_mode: StartupMode,
    /// Command to execute and its arguments.
    pub command: (Spanned<String>, Vec<Spanned<String>>),
    /// Optional working directory.
    pub working_dir: Option<Spanned<String>>,
    /// Environment files to load.
    pub env_file: Vec<EnvFile>,
    /// Explicit environment variables.
    pub environment: IndexMap<Spanned<String>, Spanned<String>>,
    /// Dependencies on other services.
    pub depends_on: Vec<Dependency>,
    /// Optional healthcheck configuration.
    pub healthcheck: Option<HealthCheck>,
    /// Port mappings / port specs.
    pub ports: Vec<Spanned<String>>,
    /// Raw restart policy configured directly on this service, if any.
    pub restart: Option<RestartPolicy>,
    /// Effective restart policy after applying the global default.
    pub restart_policy: RestartPolicy,
    /// Time allowed for graceful termination before forced termination.
    pub stop_grace_period: Spanned<Duration>,
    /// Signal delivered for the graceful stop request.
    pub stop_signal: Spanned<crate::spec::StopSignal>,
    /// Command run to completion after each of the service's processes exits.
    pub cleanup: Option<Cleanup>,
    /// Whether this service should be rendered in color.
    pub color: Option<Spanned<bool>>,
    /// Effective log retention after applying global defaults and this service's overrides.
    pub log_retention: LogRetention,
    /// Effective viewer presentation after applying global defaults and this service's overrides.
    pub log_display: LogDisplay,
    /// Shared resource the service needs, which one session at a time may run.
    pub resource: Option<Spanned<String>>,
}

/// A service's `cleanup` mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleanup {
    /// Command to execute and its arguments, before interpolation.
    pub command: (Spanned<String>, Vec<Spanned<String>>),
    /// How long the command may run before it is stopped.
    pub timeout: Duration,
}

/// Healthcheck timing defaults shared by services that define a healthcheck test.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthCheckDefaults {
    /// Optional delay before the first healthcheck.
    pub start_delay: Option<Spanned<Duration>>,
    /// Healthcheck interval.
    pub interval: Option<Spanned<Duration>>,
    /// Healthcheck timeout.
    pub timeout: Option<Spanned<Duration>>,
    /// Number of retries before marking unhealthy.
    pub retries: Option<Spanned<usize>>,
}

/// Healthcheck configuration for a service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthCheck {
    /// The healthcheck test.
    ///
    /// For example, `( "pg_isready", ["-U", "postgres"] )`.
    pub test: (Spanned<String>, Vec<Spanned<String>>),
    /// Optional delay before the first healthcheck.
    pub start_delay: Option<Spanned<Duration>>,
    /// Healthcheck interval (e.g. `"30s"`).
    pub interval: Option<Spanned<Duration>>,
    /// Healthcheck timeout (e.g. `"10s"`).
    pub timeout: Option<Spanned<Duration>>,
    /// Number of retries before marking unhealthy.
    pub retries: Option<Spanned<usize>>,
}

/// Reason why a command is invalid.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, thiserror::Error)]
pub enum InvalidCommandReason {
    /// The command string could not be split into an argv-like representation.
    #[error("could not split command")]
    FailedToSplit,
    /// The command is empty.
    #[error("command is empty")]
    EmptyCommand,
}

/// Errors that can occur while parsing configuration.
#[derive(thiserror::Error, Debug)]
pub enum ConfigError {
    /// A command could not be parsed.
    #[error("invalid command {command}: {reason}")]
    InvalidCommand {
        /// Raw command string.
        command: String,
        /// Why the command is invalid.
        reason: InvalidCommandReason,
        /// Span of the command value.
        span: Span,
    },
    /// A duration value could not be parsed.
    #[error("invalid duration {duration}")]
    InvalidDuration {
        /// Raw duration string.
        duration: String,
        /// Span of the duration value.
        span: Span,
        /// Underlying parse error.
        #[source]
        source: humantime::DurationError,
    },
    /// A required mapping key was missing.
    #[error("{message}")]
    MissingKey {
        /// Missing key.
        key: String,
        /// User-facing error message.
        message: String,
        /// Span of the mapping where the key is missing.
        span: Span,
    },
    /// A YAML value had an unexpected type.
    #[error("{message}")]
    UnexpectedType {
        /// User-facing error message.
        message: String,
        /// Expected YAML kinds.
        expected: Vec<yaml_spanned::value::Kind>,
        /// Actual YAML kind.
        found: yaml_spanned::value::Kind,
        /// Span of the offending value.
        span: Span,
    },
    /// A YAML value was syntactically valid but semantically invalid.
    #[error("{message}")]
    InvalidValue {
        /// User-facing error message.
        message: String,
        /// Span of the offending value.
        span: Span,
    },
    /// A serde-based deserialization error occurred.
    #[error("{source}")]
    Serde {
        /// Underlying serde error.
        #[source]
        source: yaml_spanned::error::SerdeError,
        /// Span of the offending value.
        span: Span,
    },
    /// A YAML parser error occurred.
    #[error(transparent)]
    Yaml(#[from] yaml_spanned::Error),
}

impl ToDiagnostics for ConfigError {
    fn to_diagnostics<F: Copy + PartialEq>(&self, file_id: F) -> Vec<Diagnostic<F>> {
        match self {
            Self::InvalidCommand {
                command,
                span,
                reason,
            } => Self::invalid_command_diagnostics(file_id, command, span, reason),
            Self::InvalidDuration { duration, span, .. } => {
                Self::invalid_duration_diagnostics(file_id, duration, span)
            }
            Self::MissingKey {
                message, key, span, ..
            } => Self::missing_key_diagnostics(file_id, key, message, span),
            Self::UnexpectedType {
                expected,
                found,
                span,
                ..
            } => Self::unexpected_type_diagnostics(file_id, self, expected, *found, span),
            Self::InvalidValue { message, span } => {
                Self::invalid_value_diagnostics(file_id, message, span)
            }
            Self::Serde { source, span } => Self::serde_diagnostics(file_id, self, source, span),
            Self::Yaml(source) => {
                use yaml_spanned::error::ToDiagnostics;
                source.to_diagnostics(file_id)
            }
        }
    }
}

impl ConfigError {
    fn invalid_command_diagnostics<F: Copy + PartialEq>(
        file_id: F,
        command: &str,
        span: &Span,
        reason: &InvalidCommandReason,
    ) -> Vec<Diagnostic<F>> {
        let mut labels = vec![];
        match reason {
            InvalidCommandReason::FailedToSplit => {
                labels.push(
                    Label::secondary(file_id, span.clone()).with_message("failed to split command"),
                );
            }
            InvalidCommandReason::EmptyCommand => {
                labels.push(Label::secondary(file_id, span.clone()).with_message("empty command"));
            }
        }

        let mut diagnostics = vec![
            Diagnostic::error()
                .with_message(format!("invalid command `{command}`"))
                .with_labels(labels),
        ];

        match reason {
            InvalidCommandReason::FailedToSplit => {
                diagnostics
                    .push(Diagnostic::help().with_message("try using a sequence".to_string()));
            }
            InvalidCommandReason::EmptyCommand => {
                diagnostics
                    .push(Diagnostic::help().with_message("use a non-empty command".to_string()));
            }
        }

        diagnostics
    }

    fn invalid_duration_diagnostics<F: Copy + PartialEq>(
        file_id: F,
        duration: &str,
        span: &Span,
    ) -> Vec<Diagnostic<F>> {
        vec![
            Diagnostic::error()
                .with_message(format!("invalid duration `{duration}`"))
                .with_labels(vec![
                    Label::secondary(file_id, span.clone())
                        .with_message("cannot parse as duration"),
                ]),
            Diagnostic::help().with_message("Duration must have a valid format like `2min 2s`"),
        ]
    }

    fn missing_key_diagnostics<F: Copy + PartialEq>(
        file_id: F,
        key: &str,
        message: &str,
        span: &Span,
    ) -> Vec<Diagnostic<F>> {
        vec![
            Diagnostic::error()
                .with_message(format!("missing required key `{key}`"))
                .with_labels(vec![
                    Label::secondary(file_id, span.clone()).with_message(message),
                ]),
        ]
    }

    fn unexpected_type_diagnostics<F: Copy + PartialEq>(
        file_id: F,
        this: &Self,
        expected: &[yaml_spanned::value::Kind],
        found: yaml_spanned::value::Kind,
        span: &Span,
    ) -> Vec<Diagnostic<F>> {
        let expected = expected
            .iter()
            .map(|ty| format!("`{ty:?}`"))
            .collect::<Vec<_>>()
            .join(", or ");
        vec![
            Diagnostic::error()
                .with_message(this.to_string())
                .with_labels(vec![
                    Label::primary(file_id, span.clone())
                        .with_message(format!("expected {expected}")),
                ])
                .with_notes(vec![indoc::formatdoc!(
                    "
                        expected type {expected}
                           found type `{found:?}`
                    "
                )]),
        ]
    }

    fn invalid_value_diagnostics<F: Copy + PartialEq>(
        file_id: F,
        message: &str,
        span: &Span,
    ) -> Vec<Diagnostic<F>> {
        vec![
            Diagnostic::error()
                .with_message(message.to_string())
                .with_labels(vec![
                    Label::primary(file_id, span.clone()).with_message(message.to_string()),
                ]),
        ]
    }

    fn serde_diagnostics<F: Copy + PartialEq>(
        file_id: F,
        this: &Self,
        source: &yaml_spanned::error::SerdeError,
        span: &Span,
    ) -> Vec<Diagnostic<F>> {
        vec![
            Diagnostic::error()
                .with_message(this.to_string())
                .with_labels(vec![
                    Label::primary(file_id, span.clone()).with_message(source.to_string()),
                ]),
        ]
    }
}

/// Parse the `version` field of the config.
///
/// # Errors
///
/// Returns an error if the version field exists but cannot be parsed.
pub fn parse_version<F>(
    value: &yaml_spanned::Spanned<Value>,
    file_id: F,
    strict: Option<bool>,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<Version, ConfigError> {
    match value.get("version") {
        None => {
            let diagnostic = Diagnostic::warning_or_error(strict.unwrap_or(false))
                .with_message("missing version")
                .with_labels(vec![
                    Label::primary(file_id, value.span)
                        .with_message("no version is specified - assuming version 1"),
                ]);
            diagnostics.push(diagnostic);
            Ok(Version::Latest)
        }
        Some(yaml_spanned::Spanned {
            inner: Value::Number(n),
            ..
        }) if n.as_f64() == Some(1.0) => Ok(Version::V1),
        Some(value) => {
            let version = parse::<Version>(value)?;
            Ok(version.into_inner())
        }
    }
}

fn parse_strict(value: &yaml_spanned::Spanned<Value>) -> Result<Option<bool>, ConfigError> {
    Ok(parse_optional::<bool>(value.get("strict"))?.map(Spanned::into_inner))
}

fn document_separator_span(raw_config: &str, second_document_start: usize) -> Span {
    let mut offset = 0;
    let mut separator = None;
    for line in raw_config.split_inclusive('\n') {
        if offset > second_document_start {
            break;
        }
        let content = line.trim_start();
        let leading = line.len().saturating_sub(content.len());
        if content
            .strip_prefix("---")
            .is_some_and(|suffix| suffix.trim().is_empty() || suffix.trim_start().starts_with('#'))
        {
            let start = offset.saturating_add(leading);
            separator = Some(start..start.saturating_add(3).min(raw_config.len()));
        }
        offset = offset.saturating_add(line.len());
    }
    separator.unwrap_or_else(|| {
        let start = second_document_start.min(raw_config.len());
        start..start.saturating_add(1).min(raw_config.len())
    })
}

/// Parse a micromux configuration from a YAML string.
///
/// # Errors
///
/// Returns an error if the YAML cannot be parsed or if the resulting value does not match the
/// expected schema.
pub fn from_str<F: Copy + PartialEq>(
    raw_config: &str,
    config_dir: &Path,
    file_id: F,
    strict_override: Option<bool>,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<ConfigFile<F>, ConfigError> {
    let mut documents = yaml_spanned::from_str_all(raw_config).map_err(ConfigError::Yaml)?;
    if documents.len() > 1 {
        let second_document_start = documents.get(1).map_or(0, |document| {
            let span: Span = document.span.into();
            span.start
        });
        return Err(ConfigError::InvalidValue {
            message: "configuration contains a second YAML document; remove the trailing document \
                      separator"
                .to_string(),
            span: document_separator_span(raw_config, second_document_start),
        });
    }
    let value = documents
        .pop()
        .unwrap_or_else(|| Spanned::new(yaml_spanned::spanned::Span::default(), Value::Null));
    let effective_strict = strict_override.or(parse_strict(&value)?);
    let version = parse_version(&value, file_id, effective_strict, diagnostics)?;
    let config = match version {
        Version::Latest | Version::V1 => {
            v1::parse_config(&value, config_dir, file_id, strict_override, diagnostics)?
        }
    };

    Ok(ConfigFile {
        file_id,
        config_path: None,
        config_dir: config_dir.to_path_buf(),
        strict_override,
        config,
    })
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;
    use indoc::indoc;
    use jsonschema::{Draft, Validator};
    use similar_asserts::assert_eq;
    use std::path::Path;

    use super::find_config_file_up_to;

    /// The nearest config above the start wins, and the home directory is the last one searched.
    #[tokio::test]
    async fn the_config_search_walks_up_to_the_home_directory() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = std::fs::canonicalize(directory.path())?;
        let home = root.join("home");
        let project = home.join("project");
        let subdirectory = project.join("crates/api");
        std::fs::create_dir_all(&subdirectory)?;
        let search = async |home: &Path| {
            let found = find_config_file_up_to(&subdirectory, Some(home)).await?;
            Ok::<_, std::io::Error>(found.map(|found| found.path))
        };

        // A config above the home directory is out of reach from inside it.
        let outside = root.join("micromux.yaml");
        std::fs::write(&outside, "")?;
        assert_eq!(search(&home).await?, None);

        // A start outside the home directory searches further up.
        assert_eq!(search(Path::new("/elsewhere")).await?, Some(outside));

        // The home directory itself is searched.
        let in_home = home.join("micromux.yaml");
        std::fs::write(&in_home, "")?;
        assert_eq!(search(&home).await?, Some(in_home));

        // The nearest config wins, whichever of the names it has.
        let nearest = project.join(".micromux.yml");
        std::fs::write(&nearest, "")?;
        assert_eq!(search(&home).await?, Some(nearest));
        Ok(())
    }

    /// A dangling config symlink is an error that names it, so the config of a project above never
    /// runs instead.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_config_search_reports_a_dangling_symlink() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let project = root.path().join("project");
        std::fs::create_dir(&project)?;
        std::fs::write(root.path().join("micromux.yaml"), "")?;
        std::os::unix::fs::symlink("missing.yaml", project.join("micromux.yaml"))?;

        let Err(err) = find_config_file_up_to(&project, None).await else {
            eyre::bail!("the search passed over the dangling symlink");
        };

        assert!(err.to_string().contains("project/micromux.yaml"), "{err}");
        Ok(())
    }

    /// A config reached through a symlink keeps the project directory it was found in.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_config_belongs_to_the_directory_of_the_link() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = std::fs::canonicalize(directory.path())?;
        let project = root.join("project");
        std::fs::create_dir(&project)?;
        let shared = root.join("shared.yaml");
        std::fs::write(&shared, "")?;
        std::os::unix::fs::symlink(&shared, project.join("micromux.yaml"))?;

        let found = find_config_file_up_to(&project, None).await?;

        assert_eq!(
            found,
            Some(super::FoundConfig {
                directory: project,
                path: shared
            })
        );
        Ok(())
    }

    fn compiled_schema() -> eyre::Result<Validator> {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../micromux.schema.json"))?;
        let schema: &'static serde_json::Value = Box::leak(Box::new(schema));
        Ok(jsonschema::options()
            .with_draft(Draft::Draft7)
            .build(schema)?)
    }

    #[test]
    fn git_metadata_settings_agree_in_project_user_and_schema() -> eyre::Result<()> {
        let validator = compiled_schema()?;
        for enabled in [false, true] {
            let yaml = indoc::formatdoc! {"
                version: 1
                git:
                  metadata: {enabled}
                services:
                  app:
                    command: 'true'
            "};
            let mut diagnostics = Vec::new();
            let project = super::from_str(&yaml, Path::new("."), 0usize, None, &mut diagnostics)?;
            let user = super::user::parse_user_config(
                &indoc::formatdoc!(
                    r"
                    git:
                      metadata: {enabled}
                "
                ),
                0usize,
                &mut diagnostics,
            )?;
            assert_eq!(project.config.git_metadata, Some(enabled));
            assert_eq!(user.git_metadata, Some(enabled));
            assert_eq!(diagnostics, Vec::new());
            assert!(validator.is_valid(&serde_yaml::from_str::<serde_json::Value>(&yaml)?));
        }
        for invalid in [
            "git: false\n",
            indoc::indoc! {r"
            git:
              metadata: sometimes
        "},
        ] {
            let mut diagnostics = Vec::new();
            assert!(
                super::from_str(invalid, Path::new("."), 0usize, None, &mut diagnostics).is_err()
            );
            assert!(super::user::parse_user_config(invalid, 0usize, &mut diagnostics).is_err());
            assert!(!validator.is_valid(&serde_yaml::from_str::<serde_json::Value>(invalid)?));
        }
        Ok(())
    }

    /// The schema takes `ui.mouse` as a bool or a mapping of the known parts, as the parser does.
    #[test]
    fn schema_takes_the_mouse_as_a_bool_or_its_parts() -> eyre::Result<()> {
        let validator = compiled_schema()?;
        let config = |mouse: &str| -> eyre::Result<serde_json::Value> {
            Ok(serde_yaml::from_str(&indoc::formatdoc!(
                r"
                    version: 1
                    ui:
                      mouse: {mouse}
                    services:
                      app:
                        command: 'true'
                "
            ))?)
        };
        for valid in [
            "true",
            "false",
            "{}",
            "{ select: true, navigate: false, scroll: true }",
        ] {
            assert!(validator.is_valid(&config(valid)?), "{valid}");
        }
        for invalid in ["sometimes", "{ hover: true }", "{ select: 1 }"] {
            assert!(!validator.is_valid(&config(invalid)?), "{invalid}");
        }
        Ok(())
    }

    /// An attached TUI reads the project's `ui` settings even where the rest of the file would
    /// not load, as with a key the session predates under `strict` or a broken service.
    #[test]
    fn the_ui_section_reads_without_the_rest_of_the_config() -> eyre::Result<()> {
        let yaml = indoc! {r"
            version: 1
            strict: true
            added_later: true
            ui:
              mouse: false
              copy_on_select: true
            services:
              broken: 5
        "};
        let ui = super::parse_ui_section(yaml)?;
        assert_eq!(
            (ui.mouse, ui.copy_on_select),
            (super::MouseConfig::all(false), Some(true))
        );
        assert_eq!(super::parse_ui_section("")?, super::UiConfig::default());
        assert!(super::parse_ui_section("ui: [1]").is_err());
        Ok(())
    }

    #[test]
    fn parse_config_basic_and_special_cases() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: "1"
            services:
              app:
                # string form command
                command: "./start.sh --flag"
                # env_file can be a string
                env_file: ".env"
                environment:
                  APP_ENV: production
                  APP_DEBUG: "false"
                ports: [8080]
                restart: on-failure=3
                depends_on:
                  - db
                healthcheck:
                  test: ["CMD-SHELL", "curl -f http://localhost/health || exit 1"]
                  interval: "30s"
                  timeout: "10s"
                  retries: 3
              db:
                # array form command
                command: ["CMD", "postgres", "-c", "fsync=off"]
                env_file:
                  - path: "./db.env"
                depends_on:
                  - name: app
                    condition: healthy
                restart: unless-stopped
                healthcheck:
                  test: ["CMD", "pg_isready", "-U", "postgres"]
                  interval: "10s"
                  timeout: "5s"
                  retries: 5
        "#};

        let mut diagnostics = vec![];
        let parsed = super::from_str(yaml, Path::new("."), 0usize, None, &mut diagnostics)?;
        assert_eq!(diagnostics, Vec::new());

        // Find services without indexing (clippy::indexing_slicing is denied)
        let app = parsed
            .config
            .services
            .iter()
            .find(|(name, _svc)| name.as_ref() == "app")
            .map(|(_name, svc)| svc)
            .ok_or_else(|| eyre::eyre!("missing service 'app'"))?;

        let db = parsed
            .config
            .services
            .iter()
            .find(|(name, _svc)| name.as_ref() == "db")
            .map(|(_name, svc)| svc)
            .ok_or_else(|| eyre::eyre!("missing service 'db'"))?;

        // command parsing: string form is split
        assert_eq!(app.command.0.as_ref(), "./start.sh");
        assert!(app.command.1.iter().any(|v| v.as_ref() == "--flag"));

        // env_file parsing: string + mapping forms
        assert_eq!(app.env_file.len(), 1);
        let app_env_file = app
            .env_file
            .first()
            .ok_or_else(|| eyre::eyre!("missing app.env_file entry"))?;
        assert_eq!(app_env_file.path.as_ref(), ".env");
        assert_eq!(db.env_file.len(), 1);
        let db_env_file = db
            .env_file
            .first()
            .ok_or_else(|| eyre::eyre!("missing db.env_file entry"))?;
        assert_eq!(db_env_file.path.as_ref(), "./db.env");

        // depends_on parsing: string + mapping condition alias
        assert_eq!(app.depends_on.len(), 1);
        let app_dep = app
            .depends_on
            .first()
            .ok_or_else(|| eyre::eyre!("missing app.depends_on entry"))?;
        assert_eq!(app_dep.name.as_ref(), "db");
        assert_eq!(db.depends_on.len(), 1);
        let db_dep = db
            .depends_on
            .first()
            .ok_or_else(|| eyre::eyre!("missing db.depends_on entry"))?;
        assert_eq!(db_dep.name.as_ref(), "app");
        assert_eq!(
            db_dep.condition.as_ref().map(|c| *c.as_ref()),
            Some(super::DependencyCondition::Healthy)
        );

        // restart parsing
        match &app.restart {
            Some(crate::service::RestartPolicy::OnFailure { max_attempts }) => {
                assert_eq!(*max_attempts, Some(3));
            }
            other => {
                return Err(eyre::eyre!(format!(
                    "unexpected restart policy for app: {other:?}"
                )));
            }
        }
        assert!(matches!(
            &db.restart,
            Some(crate::service::RestartPolicy::UnlessStopped)
        ));

        Ok(())
    }

    #[test]
    fn parse_config_ui_options() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: "1"
            ui:
              width: 80
              pretty_json_logs: false
              mouse: false
              copy_on_select: true
            services:
              app:
                command: "true"
        "#};

        let mut diagnostics = vec![];
        let parsed = super::from_str(yaml, Path::new("."), 0usize, None, &mut diagnostics)?;

        assert_eq!(diagnostics, Vec::new());
        assert_eq!(parsed.config.ui_config.width.as_deref().copied(), Some(80));
        assert!(!parsed.config.ui_config.pretty_json_logs);
        assert_eq!(
            parsed.config.ui_config.mouse,
            super::MouseConfig::all(false)
        );
        assert_eq!(parsed.config.ui_config.copy_on_select, Some(true));
        Ok(())
    }

    /// A mapping sets only the mouse parts it names, and in a strict config an unknown part is
    /// an error rather than a warning.
    #[test]
    fn parse_config_mouse_parts() -> eyre::Result<()> {
        use codespan_reporting::diagnostic::Severity;

        let config = |strict: bool, mouse: &str| {
            let yaml = indoc::formatdoc!(
                r#"
                    version: 1
                    strict: {strict}
                    ui:
                      mouse: {mouse}
                    services:
                      app:
                        command: "true"
                "#
            );
            let mut diagnostics = vec![];
            let parsed = super::from_str(&yaml, Path::new("."), 0usize, None, &mut diagnostics);
            (parsed, diagnostics)
        };

        let (parsed, diagnostics) = config(true, "{ select: true, navigate: false }");
        assert_eq!(diagnostics, Vec::new());
        assert_eq!(
            parsed?.config.ui_config.mouse,
            super::MouseConfig {
                select: Some(true),
                navigate: Some(false),
                scroll: None,
            }
        );

        // An unknown part warns in a lenient config, and fails a strict one.
        let (parsed, diagnostics) = config(false, "{ hover: true }");
        assert_eq!(
            parsed?.config.ui_config.mouse,
            super::MouseConfig::default()
        );
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].message, "unknown ui.mouse field `hover`");
        assert_eq!(diagnostics[0].severity, Severity::Warning);
        let (parsed, diagnostics) = config(true, "{ hover: true }");
        parsed?;
        let severities = diagnostics
            .iter()
            .map(|diagnostic| diagnostic.severity)
            .collect::<Vec<_>>();
        assert_eq!(severities, vec![Severity::Error]);

        // A part that is not a bool, and a mouse setting that is neither a bool nor a mapping, are
        // errors.
        assert!(config(false, "{ select: sometimes }").0.is_err());
        assert!(config(false, "sometimes").0.is_err());
        Ok(())
    }

    #[test]
    fn parse_config_missing_version_emits_warning_and_defaults_to_v1() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            services:
              app:
                command: "echo hello"
        "#};

        let mut diagnostics = vec![];
        let parsed = super::from_str(yaml, Path::new("."), 0usize, None, &mut diagnostics)?;

        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("missing version"))
        );
        assert!(
            parsed
                .config
                .services
                .iter()
                .any(|(name, _svc)| name.as_ref() == "app")
        );
        Ok(())
    }

    #[test]
    fn config_strict_escalates_early_warnings() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            strict: true
            services:
              app:
                command: "echo hello"
        "#};

        let mut diagnostics = vec![];
        let parsed = super::from_str(yaml, Path::new("."), 0usize, None, &mut diagnostics)?;

        assert!(diagnostics.iter().any(|d| d.severity
            == codespan_reporting::diagnostic::Severity::Error
            && d.message.contains("missing version")));
        assert!(
            parsed
                .config
                .services
                .iter()
                .any(|(name, _svc)| name.as_ref() == "app")
        );
        Ok(())
    }

    #[test]
    fn parse_config_errors_on_missing_command() {
        let yaml = indoc! {r#"
            version: "1"
            services:
              app:
                environment:
                  APP_ENV: production
        "#};

        let mut diagnostics = vec![];
        let result = super::from_str(yaml, Path::new("."), 0usize, None, &mut diagnostics);
        assert!(result.is_err());
    }

    #[test]
    fn schema_validates_complex_config() -> eyre::Result<()> {
        let compiled = compiled_schema()?;

        let yaml = indoc! {r#"
            version: 1
            ui:
              width: 120
              pretty_json_logs: false
              mouse:
                select: true
                navigate: false
              copy_on_select: false
            control:
              enabled: true
              dynamic_services:
                enabled: true
                allowed_working_roots: ["."]
                max_services: 4
                max_lifetime: none
            logs:
              retained_runs: 4
              memory:
                max_lines: 5000
                max_bytes: 2097152
            restart: unless-stopped
            healthcheck:
              interval: "15s"
              timeout: "3s"
              retries: 2
            routes:
              - host: api
                path: /rest/
                port: 8080
              - host: api
                port: 9090
              - host: auth
                path: /auth/v1/
                strip_prefix: true
                port: ${AUTH_PORT}
            services:
              api:
                command: ["CMD", "sh", "-c", "echo api"]
                cwd: ./services/api
                env_file:
                  - "./.env"
                  - path: "./.env.local"
                environment:
                  APP_ENV: production
                  FEATURE_FLAG: true
                  TIMEOUT_MS: 1500
                depends_on:
                  - db
                  - name: cache
                    condition: service_healthy
                ports:
                  - "8080"
                  - 9090
                restart: on-failure:5
                color: false
                healthcheck:
                  test: "CMD-SHELL curl -f http://localhost:8080/health || exit 1"
                  interval: "30s"
                  timeout: "10s"
                  retries: 3
                  initial_delay: "2s"
              db:
                command: "postgres -c fsync=off"
                working_dir: ./services/db
                environment:
                  POSTGRES_PASSWORD: example
                depends_on: []
                ports: []
                restart: unless-stopped
                healthcheck:
                  test: ["CMD", "pg_isready", "-U", "postgres"]
                  interval: "10s"
                  timeout: "5s"
                  retries: 5
        "#};

        let instance: serde_json::Value = serde_yaml::from_str(yaml)?;
        if let Err(err) = compiled.validate(&instance) {
            let message = std::iter::once(err)
                .chain(compiled.iter_errors(&instance))
                .map(|err| err.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            return Err(eyre::eyre!(message));
        }

        Ok(())
    }

    /// The schema, like the parser, refuses `strip_prefix` without a `path` to strip.
    #[test]
    fn schema_rejects_strip_prefix_without_path() -> eyre::Result<()> {
        let compiled = compiled_schema()?;
        let route = |route: serde_json::Value| serde_json::json!({ "version": 1, "routes": [route], "services": {} });

        assert!(
            compiled
                .validate(&route(serde_json::json!({
                    "host": "auth", "strip_prefix": true, "port": 1
                })))
                .is_err()
        );
        for valid in [
            serde_json::json!({ "host": "auth", "strip_prefix": false, "port": 1 }),
            serde_json::json!({ "host": "auth", "path": "/auth/v1/", "strip_prefix": true, "port": 1 }),
        ] {
            assert!(compiled.validate(&route(valid.clone())).is_ok(), "{valid}");
        }
        Ok(())
    }

    #[test]
    fn schema_rejects_missing_command() -> eyre::Result<()> {
        let compiled = compiled_schema()?;

        let yaml = indoc! {r#"
            version: "1"
            services:
              api:
                environment:
                  APP_ENV: production
        "#};
        let instance: serde_json::Value = serde_yaml::from_str(yaml)?;
        assert!(compiled.validate(&instance).is_err());
        Ok(())
    }

    #[test]
    fn parser_points_at_the_trailing_yaml_document_separator() {
        for yaml in [
            indoc! {r#"
                version: 1
                services:
                  app:
                    command: ["true"]
                ---
                services: {}
            "#},
            indoc::indoc! {r"
                version: 1
                services: {}
                ---
            "},
        ] {
            let mut diagnostics = Vec::new();

            let result = super::from_str(yaml, Path::new("."), 0usize, None, &mut diagnostics);

            let Err(super::ConfigError::InvalidValue { message, span }) = result else {
                panic!("trailing YAML document was accepted");
            };
            assert!(message.contains("remove the trailing document separator"));
            assert_eq!(yaml.get(span), Some("---"));
        }
    }

    #[test]
    fn empty_and_comment_only_configs_report_no_services() -> eyre::Result<()> {
        for yaml in ["", "# no services yet\n"] {
            let mut diagnostics = Vec::new();

            let parsed = super::from_str(yaml, Path::new("."), 0usize, None, &mut diagnostics)?;

            assert!(parsed.config.services.is_empty());
            assert!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.message == "no services defined")
            );
        }
        Ok(())
    }

    #[test]
    fn bounded_config_reader_rejects_oversized_files() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("micromux.yaml");
        std::fs::write(&path, vec![b'x'; super::MAX_CONFIG_FILE_BYTES + 1])?;

        let error =
            super::read_config_file(&path).expect_err("oversized configuration should be rejected");

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        Ok(())
    }
}
