//! The micromux MCP server.
//!
//! A thin, near-stateless proxy: it discovers running micromux sessions over their local control
//! endpoints and exposes them as MCP tools. It holds no supervision state — every tool connects to
//! a session endpoint per call (cheap, local) and speaks the [`micromux_control`] protocol. All
//! actions go through the same control plane the human uses in the TUI, so dependency gating, health
//! re-probing, and restart policy are respected.
//!
//! The one tool that does more than connect is `start_session`: it spawns a detached, headless
//! `micromux serve` for a project that has no live session. `stop_session` is its inverse — it asks
//! a session to exit (freeing its ports), useful when switching between git worktrees that bind the
//! same ports.

mod convert;
mod logproc;
mod select;
mod tools;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use micromux::{DependencyFailure, Desired, Execution, Health, HealthAttempt, ServiceSnapshot};
use micromux_control::{
    Client, ControlEndpoint, ControlError, ErrorCode, Request, Response, SessionInfo,
    SocketProbeDetails, endpoint_for, transport_supported, usable_runtime_dirs,
};
use regex::{Regex, RegexBuilder};
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    handler::server::{
        router::tool::ToolRouter,
        tool::ToolCallContext,
        wrapper::{Json, Parameters},
    },
    model::{
        CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        Implementation, JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ServerCapabilities, ServerConfig, Tool,
    },
    service::{MaybeSendFuture, RequestContext},
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::select::ToolError;
use crate::tools::events::{ServiceEventPage, SessionServiceEvent, merge_service_events};
use crate::tools::health::{
    ServiceDiagnosis, SnapshotWait, WaitConclusion, bounded_attempt, dependency_failed_error,
    diagnose_service, health_history, idle_error, latest_health_for_snapshot,
    retired_service_message, service_needs_diagnosis, service_snapshot, timeout_hint,
    unavailable_error, wait_for_health, wait_for_snapshot,
};
use crate::tools::logs::{
    FollowGap, ServiceFollowGap, compact_logs_since, current_cursors, current_service_cursor,
    fetch_and_shape_tail, follow_all_current_logs, follow_gap, next_follow_cursor,
    truncate_wait_matches,
};
use crate::tools::sessions::{
    CHILD_EXIT_GRACE, ProcessExitWatch, ReportedStart, START_READY_TIMEOUT, STOP_CONFIRM_TIMEOUT,
    already_running_any, already_starting_pid, holder_may_run, reachable_session_for_start,
    remove_captured_stderr, spawn_detached_serve, start_failure_message, start_session_report,
};
use micromux_control::wait::{self, WaitFor, WaitVerdict};

type ToolResult<T> = Result<Json<T>, ErrorData>;

const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 60;
const MAX_WAIT_TIMEOUT_SECS: u64 = 600;
const DEFAULT_RESTART_LOG_LIMIT: usize = 100;
const MAX_RESTART_LOG_LIMIT: usize = 1000;
/// Default number of logical log entries returned by `get_logs` when the caller does not pass
/// `tail`.
const DEFAULT_LOG_TAIL: usize = 200;
/// Upper bound on entries fetched from the session per call; also the window scanned when a filter is
/// active, so `grep`/`min_level` can match against more than the returned count.
const MAX_LOG_TAIL: usize = 2000;
const DEFAULT_EVENT_TAIL: usize = 50;
const MAX_EVENT_TAIL: usize = micromux::EVENT_HISTORY;
const DEFAULT_DIAGNOSE_TAIL: usize = 5;
const MAX_DIAGNOSE_TAIL: usize = 20;
const DIAGNOSE_LOG_SCAN: usize = 500;
/// Even if a change notification is missed (the subscription isn't registered server-side until
/// after we connect, so it can drop the first one), re-poll the lossless model at least this often
/// so a quiet, healthcheck-less service that becomes healthy is never stranded until the full
/// timeout.
const WAIT_POLL_FLOOR: Duration = Duration::from_secs(1);
const WAIT_LOG_POLL: Duration = Duration::from_millis(250);
/// Optional cursor capture must not materially delay the mutation it annotates.
const MUTATION_CURSOR_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_SESSION_STARTS_PER_WINDOW: usize = 8;
const SESSION_START_WINDOW: Duration = Duration::from_mins(1);
const GREP_REGEX_SIZE_LIMIT: usize = 256 * 1024;
const GREP_PATTERN_MAX_BYTES: usize = 64 * 1024;

const INSTRUCTIONS: &str = "Discover and control running micromux sessions. When no `session` is \
given, tools target the current project's session. Use `find_service` to locate a service across \
sessions; service-scoped errors also point at matching sibling sessions. Read a session's browser \
URLs and allocated ports from `get_session_urls` instead of guessing them. When you run a dev task \
yourself, such as a migration or a seed against the session's database, read the session's \
environment or a service's resolved environment with `get_session_env`; values come back only for \
the `names` you ask for. `start_dynamic_service` remains the way to run a command under \
the session. Validate a candidate file with `validate_config`; for an active session's on-disk \
edits, call `reconcile_config` with \
`dry_run=true` before applying it. Reconciliation adds, retires, and updates configured services but \
does not restart changed processes. Before creating a runtime service, use `list_sessions` and check \
`capabilities.dynamic_services`. Supply an `idempotency_key` so creation retries are safe. Leases \
are bounded by session policy unless it explicitly permits `expires_after=\"none\"`; use \
`renew_dynamic_service` to extend a live lease without restarting. For servers, use \
`start_dynamic_service_and_wait` for the create/wait/log/events/diagnosis bundle, or compose \
`start_dynamic_service`, `wait_for_healthy(after_generation=observed_generation)`, and \
`follow_logs`. A service with `kind: Job` runs to completion: it reports `Completed` (exit 0) or \
`Failed`, `wait_for_healthy` and `ensure_service_ready` treat completion as ready, and \
`restart_service` runs it again, a `manual` one included; use `wait_for_exit` when you need the \
exit code and output of any one-shot run. \
`ensure_service_ready` can start a missing session, enable a disabled configured service, and wait \
for readiness in one call. Use `get_service_events` for startup forensics; pass `service=\"*\"` \
with its per-service cursor map to follow ordering across the session. `restart_service` and \
`enable_service` return a generation for `wait_for_healthy`; `restart_service_and_wait` bundles the \
usual cursor/restart/wait/log flow. Use `wait_for_log` after external actions, `diagnose` for a \
one-shot failure summary, `get_health_history` when a flapping probe needs more than the latest \
attempt, `list_log_runs` for retained runs, and `log_cursors` plus \
`follow_all_logs` around hot reloads. Log tools strip ANSI by default and support regex, context, \
time, trace-id, compact JSON, and minimum-level filters. Actions go through micromux and retain its \
dependency and restart semantics. Use `start_session` to create a project's headless session; a \
human can run `micromux attach` to observe it. Use `stop_session` to stop it explicitly. A service \
that names a `resource` runs in one session at a time: only the session holding the resource runs \
it, and only clients working in that session's project may control it. For the current project, \
`enable_service` of such a service or `reserve_resource` takes the resource or queues for it, and \
the session starts what waited as soon as it gets the resource, with no further call; \
`wait_for_reservation` reports the grant, `renew_reservation` extends the turn and lists who \
waits, and `release_resource` hands it over once another session queues; `list_sessions` and \
`list_services` show each resource's holder and queue.";

/// The MCP server handler. Cheap to clone; holds no supervision state.
#[derive(Clone)]
pub struct McpServer {
    cwd: PathBuf,
    /// Where tools look for sessions.
    discovery: select::Discovery,
    allow_session_start: bool,
    session_start: Arc<tokio::sync::Semaphore>,
    session_start_budget: Arc<tokio::sync::Semaphore>,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SessionArgs {
    /// Optional session selector: a session name, `name:<n>`, `pid:<n>`, `hash:<h>`, or omitted to
    /// target the micromux running in the current project directory.
    #[serde(default)]
    session: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct SessionEnvArgs {
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// The id of a service whose resolved environment to read; omit for the session's own
    /// environment.
    #[serde(default)]
    service: Option<String>,
    /// Variables to read.
    ///
    /// Without them, only the names come back, because values may hold secrets from env files.
    #[serde(default)]
    names: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReconcileConfigArgs {
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Compute and return the semantic diff without changing the session.
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ServiceArgs {
    /// The id of the target service.
    service: String,
    /// Optional session selector (see `list_sessions`); omit for the current project.
    #[serde(default)]
    session: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ServiceEventsArgs {
    /// The id of the target service, or `*` to merge events from every service.
    service: String,
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Return events with a sequence strictly greater than this cursor.
    #[serde(default)]
    after_seq: Option<u64>,
    /// Per-service cursors for `service="*"`; missing services start before their first event.
    #[serde(default)]
    after: Option<BTreeMap<String, u64>>,
    /// Maximum events to return (default 50, capped at 256).
    #[serde(default)]
    tail: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DynamicServiceArgs {
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Dynamic service definition, clone source, lease, and idempotency key.
    #[serde(flatten)]
    params: micromux::DynamicServiceParams,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReplaceDynamicServiceArgs {
    /// Revision currently observed by the caller.
    expected_revision: u64,
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Replacement definition, clone source, lease, and idempotency key.
    #[serde(flatten)]
    params: micromux::DynamicServiceParams,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RenewDynamicServiceArgs {
    /// Dynamic service id.
    service: String,
    /// Revision currently observed by the caller.
    expected_revision: u64,
    /// Replacement lease; omit to renew with the session policy default.
    #[serde(default)]
    expires_after: Option<micromux::Lease>,
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FindServiceArgs {
    /// The service id or human name to locate across every running session.
    service: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LogFilterArgs {
    /// Keep ANSI color escapes instead of stripping them. Default false (stripped) to save tokens.
    #[serde(default)]
    raw: bool,
    /// Keep only entries matching this regex, in Rust `regex` syntax: no look-around or
    /// backreferences. Applied after ANSI stripping.
    #[serde(default)]
    #[schemars(length(max = 65536))]
    grep: Option<String>,
    /// Drop entries matching this regex, in the same syntax as `grep`, before `grep_context`
    /// counts neighbors.
    #[serde(default)]
    #[schemars(length(max = 65536))]
    exclude: Option<String>,
    /// Include this many neighboring entries before and after each grep match (like grep -C).
    /// Has no effect unless `grep` is set. Capped at 20.
    #[serde(default)]
    grep_context: Option<usize>,
    /// Keep only structured-JSON log entries at or above this level
    /// (`trace`<`debug`<`info`<`warn`<`error`<`fatal`). Entries that are not JSON with a level field
    /// are dropped when this is set, so only use it for services that emit JSON logs.
    #[serde(default)]
    min_level: Option<String>,
    /// Keep only entries at or after this time. Accepts RFC3339, Unix seconds/ms/us/ns, or relative
    /// durations like `30s`, `2m`, `1h`, `500ms`.
    #[serde(default)]
    since: Option<String>,
    /// Keep only entries at or after this Unix millisecond timestamp.
    #[serde(default)]
    since_unix_ms: Option<u64>,
    /// Keep only entries containing this trace/correlation id.
    #[serde(default)]
    trace_id: Option<String>,
    /// Output format. `compact` turns structured JSON records into token-efficient text plus typed
    /// `message`/`fields`; `full` returns the cleaned logical record.
    #[serde(default)]
    format: logproc::LogFormat,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LogsArgs {
    /// The id of the target service, or `*` to merge the current visible logs from all services.
    service: String,
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Optional run generation. Omit to read the bounded visible log stream; pass a retained run
    /// generation to read a bounded tail from that disk-backed run.
    #[serde(default)]
    run_generation: Option<u64>,
    /// Number of most recent logical log entries to return (default 200, capped at 2000).
    #[serde(default)]
    tail: Option<usize>,
    #[serde(flatten)]
    filters: LogFilterArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FollowArgs {
    /// The id of the target service.
    service: String,
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Optional run generation. Omit to follow the bounded visible log stream; pass a retained run
    /// generation to page through that disk-backed run.
    #[serde(default)]
    run_generation: Option<u64>,
    /// Return only log entries after this cursor. Pass the `next_seq` from the previous call to
    /// resume without gaps or duplicates; pass 0 to start before the first entry. For the current
    /// visible stream, omit to return its latest tail; for a retained run, omit to start at the
    /// beginning.
    #[serde(default)]
    after_seq: Option<u64>,
    #[serde(flatten)]
    filters: LogFilterArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct FollowAllArgs {
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Per-service cursors from the previous `follow_all_logs` call. Cursor 0 means "before this
    /// service's first entry". Omit the whole map to return the latest merged tail; use
    /// `log_cursors` before an action to capture a "since now" cursor map. A service missing from
    /// a non-empty map is new to the caller and is read from its first entry, so pass the whole
    /// map; use `follow_logs` to follow a single service.
    #[serde(default)]
    after: BTreeMap<String, u64>,
    /// Maximum merged entries to return (default 200, capped at 2000).
    #[serde(default)]
    limit: Option<usize>,
    #[serde(flatten)]
    filters: LogFilterArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StartArgs {
    /// Project directory or config file to start a session for. A directory is searched upward for a
    /// micromux config; omit to use the MCP server's working directory.
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ValidateConfigArgs {
    /// Project directory or config file to validate. A directory is searched upward; omit to use
    /// the MCP server's working directory.
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EnsureReadyArgs {
    /// The id of the service to make ready.
    service: String,
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Project directory or config file whose session to use, started if none is running; omit for
    /// the current project.
    #[serde(default)]
    path: Option<String>,
    /// Maximum seconds to wait (default 60, capped at 600).
    #[serde(default)]
    timeout_secs: Option<u64>,
    /// Maximum likely-cause log entries used by follow-up diagnosis (default 5, capped at 20).
    #[serde(default)]
    log_limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitArgs {
    /// The id of the target service.
    service: String,
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Resolve only once a run with generation greater than this exists. Pass the `generation`
    /// returned by `restart_service`/`enable_service` to wait for the new run, not the old one.
    #[serde(default)]
    after_generation: Option<u64>,
    /// Maximum seconds to wait (default 60, capped at 600).
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitForExitArgs {
    /// The id of the target service.
    service: String,
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Resolve only once a run with generation greater than this exits.
    #[serde(default)]
    after_generation: Option<u64>,
    /// Maximum seconds to wait (default 60, capped at 600).
    #[serde(default)]
    timeout_secs: Option<u64>,
    /// Maximum compact log entries to return (default 100, capped at 1000).
    #[serde(default)]
    log_limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct RestartAndWaitArgs {
    /// The id of the target service.
    service: String,
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Maximum seconds to wait (default 60, capped at 600).
    #[serde(default)]
    timeout_secs: Option<u64>,
    /// Maximum compact log entries to return (default 100, capped at 1000).
    #[serde(default)]
    log_limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StartDynamicAndWaitArgs {
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Dynamic service definition, clone source, lease, and idempotency key.
    #[serde(flatten)]
    params: micromux::DynamicServiceParams,
    /// Maximum seconds to wait (default 60, capped at 600).
    #[serde(default)]
    timeout_secs: Option<u64>,
    /// Maximum compact log entries to return (default 100, capped at 1000).
    #[serde(default)]
    log_limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct DiagnoseArgs {
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Maximum likely-cause log entries per diagnosed service (default 5, capped at 20).
    #[serde(default)]
    tail_per_service: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct WaitLogArgs {
    /// The id of the target service, or `*` to wait across all current visible service logs.
    service: String,
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Single-service cursor. Omit to start waiting from the current end of that service's visible
    /// log stream.
    #[serde(default)]
    after_seq: Option<u64>,
    /// Cross-service cursors from `log_cursors` or `follow_all_logs.next`. Used only when
    /// `service="*"`. Omit to start waiting from the current end of every service.
    #[serde(default)]
    after: BTreeMap<String, u64>,
    /// Maximum seconds to wait (default 60, capped at 600).
    #[serde(default)]
    timeout_secs: Option<u64>,
    /// Maximum matching entries to return once a match is found (default 20, capped at 2000).
    #[serde(default)]
    limit: Option<usize>,
    #[serde(flatten)]
    filters: LogFilterArgs,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct LogFilePathArgs {
    /// The id of the target service.
    service: String,
    /// Optional session selector; omit for the current project.
    #[serde(default)]
    session: Option<String>,
    /// Run generation to resolve. Omit to return the current retained run's file path.
    #[serde(default)]
    run_generation: Option<u64>,
}

/// Common session identity flattened into every mutation receipt.
///
/// Receipts name two known generations `previous_generation` and `run_generation`; when
/// only the pre-action latch is known, they use `generation`.
#[derive(Serialize, JsonSchema)]
struct SessionRef {
    session: String,
    id: String,
    pid: u32,
    config_path: String,
}

impl From<&SessionInfo> for SessionRef {
    fn from(info: &SessionInfo) -> Self {
        Self {
            session: info.name.clone(),
            id: info.id.clone(),
            pid: info.pid,
            config_path: info.config_path.clone(),
        }
    }
}

#[derive(Serialize, JsonSchema)]
struct MutationResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    accepted: Vec<micromux::ServiceCommandAck>,
    service: String,
    generation: Option<u64>,
    /// The service's last visible log seq, when it could be captured before the mutation was sent.
    ///
    /// Pass it to `follow_logs` as `after_seq` to read exactly the output this action caused.
    log_cursor: Option<u64>,
}

#[derive(Serialize, JsonSchema)]
struct DynamicMutationResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    #[serde(flatten)]
    receipt: micromux_control::DynamicServiceAck,
}

struct DynamicMutation {
    resolved: select::Resolved,
    receipt: micromux_control::DynamicServiceAck,
}

impl DynamicMutation {
    fn into_result(self) -> DynamicMutationResult {
        DynamicMutationResult {
            session_ref: SessionRef::from(&self.resolved.info),
            receipt: self.receipt,
        }
    }
}

#[derive(Serialize, JsonSchema)]
struct RestartAndWaitResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    service: String,
    previous_generation: u64,
    run_generation: u64,
    outcome: WaitResult,
    snapshot: ServiceSnapshot,
    logs: Vec<logproc::ProcessedEntry>,
    logs_truncated: bool,
    /// Lifecycle timeline events for the restart (from the pre-restart generation onward), so a
    /// failed wait explains itself (blocked dependency, backoff, spawn failure) without another call.
    events: Vec<micromux::ServiceEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnosis: Option<ServiceDiagnosis>,
}

#[derive(Serialize, JsonSchema)]
struct StartDynamicAndWaitResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    #[serde(flatten)]
    receipt: micromux_control::DynamicServiceAck,
    outcome: WaitResult,
    snapshot: ServiceSnapshot,
    logs: Vec<logproc::ProcessedEntry>,
    logs_truncated: bool,
    events: Vec<micromux::ServiceEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnosis: Option<ServiceDiagnosis>,
}

#[derive(Serialize, JsonSchema)]
struct SessionListResult {
    sessions: Vec<SessionInfo>,
    diagnostics: select::DiscoveryDiagnostics,
}

#[derive(Serialize, JsonSchema)]
struct ServiceListResult {
    config_path: String,
    session: String,
    /// A copy-pasteable selector (`hash:<id>`) that resolves back to this exact session; pass it as
    /// `session` on follow-up calls to avoid re-disambiguating.
    session_selector: String,
    services: Vec<ServiceSnapshot>,
    /// Holder and queue of every resource the session uses.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reservations: Vec<ResourceViewResult>,
    /// The session left its reservations out of a description too large to send, so
    /// `reservations` is empty though the session may use resources.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    reservations_truncated: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReserveArgs {
    /// The resource, as services name it in `resource`.
    resource: String,
    /// How long you expect to hold it, in seconds; shown to other sessions.
    #[serde(default)]
    estimate_secs: Option<u64>,
    /// Why you need it, at most 200 characters; shown to other sessions.
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ResourceArgs {
    /// The resource, as services name it in `resource`.
    resource: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReservationWaitArgs {
    /// The resource, as services name it in `resource`.
    resource: String,
    /// Maximum seconds to wait (default 60, capped at 600); call again to keep waiting.
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Serialize, JsonSchema)]
struct ReservationResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    #[serde(flatten)]
    reply: micromux::ReservationReply,
    /// Seconds until the session's own request is due: a grant then passes on as soon as another
    /// request waits, and a queued request is renewed by the session itself; negative once due.
    #[serde(skip_serializing_if = "Option::is_none")]
    renew_in_secs: Option<i64>,
    /// Seconds until the resource's holder is due; negative once due.
    #[serde(skip_serializing_if = "Option::is_none")]
    holder_renew_in_secs: Option<i64>,
}

impl ReservationResult {
    fn new(session: &SessionInfo, reply: micromux::ReservationReply) -> Self {
        Self {
            session_ref: SessionRef::from(session),
            renew_in_secs: reply
                .own_claim()
                .map(|claim| renew_in_secs(claim.renew_by_unix_ms)),
            holder_renew_in_secs: reply
                .view
                .owner
                .as_ref()
                .map(|owner| renew_in_secs(owner.claim.renew_by_unix_ms)),
            reply,
        }
    }
}

/// A resource's holder and queue, with how long its holder has left to renew.
#[derive(Serialize, JsonSchema)]
struct ResourceViewResult {
    #[serde(flatten)]
    view: micromux::ResourceView,
    /// Seconds until the holder must renew; negative once it is overdue.
    #[serde(skip_serializing_if = "Option::is_none")]
    holder_renew_in_secs: Option<i64>,
}

impl From<micromux::ResourceView> for ResourceViewResult {
    fn from(view: micromux::ResourceView) -> Self {
        Self {
            holder_renew_in_secs: view
                .owner
                .as_ref()
                .map(|owner| renew_in_secs(owner.claim.renew_by_unix_ms)),
            view,
        }
    }
}

/// Seconds from now until `renew_by_unix_ms`, negative once it passed.
fn renew_in_secs(renew_by_unix_ms: u64) -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| i64::try_from(now.as_millis()).unwrap_or(i64::MAX));
    (i64::try_from(renew_by_unix_ms).unwrap_or(i64::MAX) - now) / 1000
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ReservationWaitStatus {
    /// The session holds the resource.
    Granted,
    /// The request can no longer be granted; `detail` says why.
    Ended,
    /// The timeout elapsed while the request waits; it stays queued.
    Timeout,
}

#[derive(Serialize, JsonSchema)]
struct ReservationWaitResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    status: ReservationWaitStatus,
    /// The grant, or after a timeout the request's last position and the holder.
    #[serde(skip_serializing_if = "Option::is_none")]
    reply: Option<ReservationResult>,
    /// Why the request can no longer be granted.
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct FindServiceResult {
    service: String,
    matches: Vec<ServiceLocation>,
}

#[derive(Serialize, JsonSchema)]
struct ServiceLocation {
    /// The session's name.
    session: String,
    /// A copy-pasteable selector (`hash:<id>`) that targets this session.
    session_selector: String,
    /// The session's process id.
    pid: u32,
    /// The session's config path.
    config_path: String,
    /// The directory the session works in: the project directory its config was found in, or the
    /// launch directory when the config was given explicitly.
    working_dir: String,
    /// The matching service's current snapshot (state, health, run generation, command, advertised
    /// ports), or `None` if the session did not return a snapshot for it (it stopped answering,
    /// returned an error, or no longer supervises the service).
    snapshot: Option<ServiceSnapshot>,
}

#[derive(Serialize, JsonSchema)]
struct LogsResult {
    service: String,
    run_generation: Option<u64>,
    config_path: String,
    entries: Vec<logproc::ProcessedEntry>,
    truncated: bool,
}

#[derive(Serialize, JsonSchema)]
struct LogRunsResult {
    service: String,
    config_path: String,
    runs: Vec<micromux::LogRunSummary>,
}

#[derive(Serialize, JsonSchema)]
struct LogFilePathResult {
    service: String,
    config_path: String,
    run_generation: u64,
    path: String,
}

#[derive(Serialize, JsonSchema)]
struct SessionMutationResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    accepted: Vec<micromux::ServiceCommandAck>,
}

#[derive(Serialize, JsonSchema)]
struct ReconcileConfigResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    dry_run: bool,
    actions: Vec<micromux::ReconcileAction>,
}

#[derive(Serialize, JsonSchema)]
struct StopSessionResult {
    stopped: bool,
    #[serde(flatten)]
    session_ref: SessionRef,
    note: Option<&'static str>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct StartSessionResult {
    started: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    already_running: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reachable: Option<bool>,
    config_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// The started session's browser URLs and allocated ports.
    #[serde(skip_serializing_if = "Option::is_none")]
    urls: Option<micromux::SessionSummary>,
}

#[derive(Serialize, JsonSchema)]
struct SessionUrlsResult {
    config_path: String,
    /// The session's name, browser URLs, allocated ports, and routing status; absent for a
    /// session too old to report them.
    session: Option<micromux::SessionSummary>,
}

#[derive(Serialize, JsonSchema)]
struct SessionEnvResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    /// The service whose environment this is; absent for the session's own environment.
    #[serde(skip_serializing_if = "Option::is_none")]
    service: Option<String>,
    /// For a service, whether its definition changed since its running process started; the
    /// variables are then those of the running process, not of its next run.
    #[serde(skip_serializing_if = "Option::is_none")]
    stale: Option<bool>,
    /// The variables with their values, sorted by name; absent when only names are returned.
    #[serde(skip_serializing_if = "Option::is_none")]
    variables: Option<BTreeMap<String, String>>,
    /// The variable names, sorted, when the values are withheld.
    #[serde(skip_serializing_if = "Option::is_none")]
    names: Option<Vec<String>>,
    /// Requested names that are not set.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<&'static str>,
}

#[derive(Serialize, JsonSchema)]
struct FollowLogsResult {
    service: String,
    run_generation: Option<u64>,
    entries: Vec<logproc::ProcessedEntry>,
    next_seq: Option<u64>,
    gap: Option<FollowGap>,
    truncated: bool,
}

#[derive(Serialize, JsonSchema)]
struct FollowAllLogsResult {
    config_path: String,
    entries: Vec<logproc::ProcessedEntry>,
    next: BTreeMap<String, u64>,
    gaps: Vec<ServiceFollowGap>,
    truncated: bool,
}

#[derive(Serialize, JsonSchema)]
struct WaitForLogResult {
    status: WaitForLogStatus,
    service: String,
    config_path: String,
    entries: Vec<logproc::ProcessedEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_seq: Option<u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    next: BTreeMap<String, u64>,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    waited_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<&'static str>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WaitForLogStatus {
    Matched,
    Timeout,
}

#[derive(Serialize, JsonSchema)]
struct LogCursorsResult {
    config_path: String,
    cursors: BTreeMap<String, u64>,
}

#[derive(Serialize, JsonSchema)]
struct HealthResult {
    config_path: String,
    service: String,
    snapshot: ServiceSnapshot,
    latest_healthcheck: Option<HealthAttempt>,
}

#[derive(Serialize, JsonSchema)]
struct HealthHistoryResult {
    config_path: String,
    service: String,
    snapshot: ServiceSnapshot,
    /// Retained probe attempts for the current or latest run, oldest first.
    attempts: Vec<HealthAttempt>,
}

#[derive(Serialize, JsonSchema)]
struct SingleServiceEventsResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    service: String,
    /// Lifecycle timeline events, oldest first.
    events: Vec<micromux::ServiceEvent>,
    /// Highest event seq returned; pass as `after_seq` to follow incrementally.
    next_seq: Option<u64>,
    /// Whether older events were dropped by the tail bound or ring eviction.
    truncated: bool,
}

#[derive(Serialize, JsonSchema)]
struct SessionServiceEventsResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    service: String,
    /// Lifecycle timeline events from every service, oldest first.
    events: Vec<SessionServiceEvent>,
    /// Per-service cursors; pass this map as `after` to follow incrementally.
    next: BTreeMap<String, u64>,
    /// Whether older events were dropped by the shared tail bound or ring eviction.
    truncated: bool,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
enum ServiceEventsResult {
    Single(SingleServiceEventsResult),
    Session(SessionServiceEventsResult),
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum EnsureActionKind {
    StartedSession,
    EnabledService,
    /// Ran a manual job that had not run, by restarting it.
    RanJob,
    Waited,
}

#[derive(Serialize, JsonSchema)]
struct EnsureAction {
    /// What the tool did on the caller's behalf.
    kind: EnsureActionKind,
    detail: String,
}

#[derive(Serialize, JsonSchema)]
struct EnsureServiceReadyResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    service: String,
    /// Every state change this call performed, in order; empty when already ready.
    actions: Vec<EnsureAction>,
    outcome: WaitResult,
    snapshot: ServiceSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnosis: Option<ServiceDiagnosis>,
}

#[derive(Serialize, JsonSchema)]
struct DiagnoseResult {
    config_path: String,
    /// The resolved session's name.
    session: String,
    /// A copy-pasteable selector (`hash:<id>`) for the diagnosed session.
    session_selector: String,
    /// Current disk-log read capacity, when advertised by the session.
    #[serde(skip_serializing_if = "Option::is_none")]
    disk_log_reads: Option<micromux_control::DiskLogReadHealth>,
    services: Vec<ServiceDiagnosis>,
}

#[derive(Serialize, JsonSchema)]
#[serde(transparent)]
struct Nullable<T>(Option<T>);

#[derive(Serialize, JsonSchema)]
struct WaitResult {
    status: WaitStatus,
    service: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<Nullable<i32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    waited_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution: Option<Execution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    healthcheck_configured: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    health: Option<Nullable<Health>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uptime_secs: Option<Nullable<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_healthcheck: Option<Nullable<HealthAttempt>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dependency_failure: Option<DependencyFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<&'static str>,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WaitStatus {
    Healthy,
    /// A job's run completed with exit status 0.
    Completed,
    Exited,
    DependencyFailed,
    Timeout,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WaitForExitStatus {
    Exited,
    Timeout,
}

#[derive(Serialize, JsonSchema)]
struct WaitForExitResult {
    #[serde(flatten)]
    session_ref: SessionRef,
    service: String,
    status: WaitForExitStatus,
    exit_code: Option<i32>,
    run_generation: u64,
    snapshot: ServiceSnapshot,
    logs: Vec<logproc::ProcessedEntry>,
    /// Whether the log tail was cut by the limit; fetch the rest with `follow_logs`.
    logs_truncated: bool,
    waited_secs: u64,
}

impl WaitResult {
    fn from_conclusion(service: String, timeout: Duration, conclusion: &WaitConclusion) -> Self {
        match conclusion {
            WaitConclusion::Healthy(snapshot) => Self::healthy(service, snapshot.run_generation),
            WaitConclusion::Completed(snapshot) => {
                let mut result = Self::healthy(service, snapshot.run_generation);
                result.status = WaitStatus::Completed;
                result.exit_code = Some(Nullable(Some(0)));
                result
            }
            WaitConclusion::Exited(snapshot) => {
                Self::exited(service, snapshot.last_exit_code, snapshot.run_generation)
            }
            WaitConclusion::DependencyFailed { snapshot, failure } => {
                Self::dependency_failed(service, snapshot, failure.clone())
            }
            WaitConclusion::Timeout {
                snapshot,
                latest_healthcheck,
            } => Self::timeout(
                service,
                timeout.as_secs(),
                snapshot,
                latest_healthcheck.clone(),
            ),
        }
    }

    fn healthy(service: String, generation: u64) -> Self {
        Self {
            status: WaitStatus::Healthy,
            service,
            generation: Some(generation),
            exit_code: None,
            waited_secs: None,
            execution: None,
            run_generation: None,
            healthcheck_configured: None,
            health: None,
            uptime_secs: None,
            latest_healthcheck: None,
            dependency_failure: None,
            hint: None,
        }
    }

    fn exited(service: String, exit_code: Option<i32>, run_generation: u64) -> Self {
        Self {
            status: WaitStatus::Exited,
            service,
            generation: None,
            exit_code: Some(Nullable(exit_code)),
            waited_secs: None,
            execution: None,
            run_generation: Some(run_generation),
            healthcheck_configured: None,
            health: None,
            uptime_secs: None,
            latest_healthcheck: None,
            dependency_failure: None,
            hint: Some("the run exited before becoming healthy — inspect get_logs for why"),
        }
    }

    fn dependency_failed(
        service: String,
        snapshot: &ServiceSnapshot,
        failure: DependencyFailure,
    ) -> Self {
        Self {
            status: WaitStatus::DependencyFailed,
            service,
            generation: None,
            exit_code: None,
            waited_secs: None,
            execution: Some(snapshot.execution),
            run_generation: Some(snapshot.run_generation),
            healthcheck_configured: None,
            health: None,
            uptime_secs: None,
            latest_healthcheck: None,
            dependency_failure: Some(failure),
            hint: Some(
                "the service is blocked behind a dependency that cannot meet its condition — \
                 restart or enable the dependency named in dependency_failure",
            ),
        }
    }

    fn timeout(
        service: String,
        waited_secs: u64,
        snapshot: &ServiceSnapshot,
        latest_healthcheck: Option<HealthAttempt>,
    ) -> Self {
        Self {
            status: WaitStatus::Timeout,
            service,
            generation: None,
            exit_code: None,
            waited_secs: Some(waited_secs),
            execution: Some(snapshot.execution),
            run_generation: Some(snapshot.run_generation),
            healthcheck_configured: Some(snapshot.healthcheck_configured),
            health: Some(Nullable(snapshot.health)),
            uptime_secs: Some(Nullable(snapshot.uptime.map(|uptime| uptime.as_secs()))),
            latest_healthcheck: Some(Nullable(latest_healthcheck)),
            dependency_failure: None,
            hint: Some(timeout_hint(snapshot)),
        }
    }
}

async fn send_request(endpoint: &ControlEndpoint, request: Request) -> Result<Response, ToolError> {
    let mut client = Client::connect(endpoint).await?;
    Ok(client.request(request).await?)
}

/// Sends a mutation on a connection that names the project the MCP server runs in, `cwd`.
async fn send_mutation(
    endpoint: &ControlEndpoint,
    cwd: &Path,
    request: Request,
) -> Result<Response, ToolError> {
    let mut connection = micromux_control::connect_identified(endpoint, cwd).await?;
    Ok(connection.client.request(request).await?)
}

struct SessionConn {
    endpoint: ControlEndpoint,
    client: Client,
    /// The project the connection names for its mutations, named again after a reconnect.
    project: Option<PathBuf>,
}

impl SessionConn {
    async fn connect(endpoint: &ControlEndpoint) -> Result<Self, ToolError> {
        Ok(Self {
            endpoint: endpoint.clone(),
            client: Client::connect(endpoint).await?,
            project: None,
        })
    }

    /// A connection for mutations, which names the project the MCP server runs in, `cwd`.
    async fn connect_identified(endpoint: &ControlEndpoint, cwd: &Path) -> Result<Self, ToolError> {
        Ok(Self {
            endpoint: endpoint.clone(),
            client: micromux_control::connect_identified(endpoint, cwd)
                .await?
                .client,
            project: Some(cwd.to_path_buf()),
        })
    }

    async fn request(&mut self, request: Request) -> Result<Response, ToolError> {
        let retry_safe = request.is_retry_safe();
        match self.client.request(request.clone()).await {
            Ok(response) => Ok(response),
            Err(ControlError::Io(_) | ControlError::Closed) if retry_safe => {
                self.client = match &self.project {
                    Some(cwd) => {
                        micromux_control::connect_identified(&self.endpoint, cwd)
                            .await?
                            .client
                    }
                    None => Client::connect(&self.endpoint).await?,
                };
                Ok(self.client.request(request).await?)
            }
            Err(err) => Err(err.into()),
        }
    }
}

/// A copy-pasteable session selector (`hash:<id>`) that resolves back to this exact session.
fn session_selector(info: &SessionInfo) -> String {
    format!("hash:{}", info.id)
}

/// Whether `info` supervises a service matching `service` by stable id or human name. Used by
/// `find_service`, where discovery by human name is intended.
fn session_has_service(info: &SessionInfo, service: &str) -> bool {
    info.services
        .iter()
        .any(|brief| brief.id == service || brief.name == service)
}

fn matching_service(services: Vec<ServiceSnapshot>, selector: &str) -> Option<ServiceSnapshot> {
    let index = services
        .iter()
        .position(|snapshot| snapshot.id == selector)
        .or_else(|| {
            services
                .iter()
                .position(|snapshot| snapshot.name == selector)
        })?;
    services.into_iter().nth(index)
}

async fn service_in_session(resolved: &select::Resolved, service: &str) -> Option<ServiceSnapshot> {
    // Older peers do not understand the targeted request. Their unbounded description contained
    // the complete service index, so only use the legacy roster request after that index matches.
    if resolved.info.protocol_version.minor() >= 5 {
        if !resolved.info.services_truncated && !session_has_service(&resolved.info, service) {
            return None;
        }
        return send_request(
            &resolved.endpoint,
            Request::GetService {
                service: service.to_string(),
            },
        )
        .await
        .ok()
        .and_then(|response| convert::service(response).ok());
    }

    if !session_has_service(&resolved.info, service) {
        return None;
    }
    send_request(&resolved.endpoint, Request::ListServices)
        .await
        .ok()
        .and_then(|response| convert::services(response).ok())
        .and_then(|services| matching_service(services, service))
}

/// Enrich a bare `UnknownService` error with the sibling sessions that *do* resolve the service, so
/// the agent can retarget instead of guessing. Any other error passes through untouched. Best-effort:
/// a discovery failure leaves the error as-is rather than masking it.
async fn enrich_unknown_service(
    discovery: &select::Discovery,
    service: &str,
    mut err: ToolError,
) -> ToolError {
    let ToolError::Remote {
        code: ErrorCode::UnknownService,
        message,
    } = &mut err
    else {
        return err;
    };
    let siblings = discovery
        .answering_sessions()
        .await
        .unwrap_or_default()
        .into_iter();
    let mut matching_siblings = Vec::new();
    for resolved in siblings {
        if service_in_session(&resolved, service)
            .await
            .is_some_and(|snapshot| snapshot.id == service)
        {
            matching_siblings.push(resolved);
        }
    }
    let siblings = matching_siblings;
    if !siblings.is_empty() {
        let locations = siblings
            .iter()
            .map(|resolved| {
                format!(
                    "{} (config {})",
                    session_selector(&resolved.info),
                    resolved.info.config_path
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        *message = format!(
            "{message}. `{service}` was not found in the selected session but exists in {} other \
             answering session(s); retarget by passing one as `session`: {locations}",
            siblings.len()
        );
    }
    err
}

/// Map a single-service control result into a tool result, enriching an `UnknownService` error with
/// the sibling sessions that do have the service so the agent can retarget in one hop.
/// Recent lifecycle events for one service, bounded by the model's retention.
async fn service_events_tail(
    discovery: &select::Discovery,
    conn: &mut SessionConn,
    service: &str,
) -> Result<Vec<micromux::ServiceEvent>, ErrorData> {
    let response = conn
        .request(Request::GetEvents {
            service: service.to_string(),
            after: None,
            tail: Some(micromux::EVENT_HISTORY),
        })
        .await
        .map_err(error_data)?;
    let (events, _) = service_result(discovery, service, convert::events(response)).await?;
    Ok(events)
}

async fn service_result<T>(
    discovery: &select::Discovery,
    service: &str,
    result: Result<T, ToolError>,
) -> Result<T, ErrorData> {
    match result {
        Ok(value) => Ok(value),
        Err(err) => Err(error_data(
            enrich_unknown_service(discovery, service, err).await,
        )),
    }
}

struct LogFilters {
    grep: Option<Regex>,
    exclude: Option<Regex>,
    grep_context: usize,
    min_level: Option<logproc::Level>,
    since_unix_ms: Option<u64>,
    trace_id: Option<String>,
    format: logproc::LogFormat,
}

impl LogFilters {
    fn from_args(args: &LogFilterArgs) -> Result<Self, ErrorData> {
        Ok(Self {
            grep: compile_grep("grep", args.grep.as_deref())?,
            exclude: compile_grep("exclude", args.exclude.as_deref())?,
            grep_context: args.grep_context.unwrap_or(0).min(20),
            min_level: parse_min_level(args.min_level.as_deref())?,
            since_unix_ms: parse_since(args.since.as_deref(), args.since_unix_ms)?,
            trace_id: args.trace_id.clone(),
            format: args.format,
        })
    }

    fn shape(&self, raw: bool, limit: Option<usize>) -> logproc::Shape<'_> {
        logproc::Shape {
            raw,
            grep: self.grep.as_ref(),
            exclude: self.exclude.as_ref(),
            context: self.grep_context,
            min_level: self.min_level,
            since_unix_ms: self.since_unix_ms,
            trace_id: self.trace_id.as_deref(),
            limit,
            format: self.format,
        }
    }

    fn filters_records(&self) -> bool {
        self.grep.is_some()
            || self.exclude.is_some()
            || self.min_level.is_some()
            || self.since_unix_ms.is_some()
            || self.trace_id.is_some()
    }
}

impl McpServer {
    /// Create a new server, capturing the working directory used for `Current` session resolution.
    #[must_use]
    pub fn new() -> Self {
        Self::with_session_start(false)
    }

    /// Create a server and explicitly configure whether agents may spawn detached sessions.
    #[must_use]
    pub fn with_session_start(allow_session_start: bool) -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            cwd,
            discovery: select::Discovery::default(),
            allow_session_start,
            session_start: Arc::new(tokio::sync::Semaphore::new(1)),
            session_start_budget: Arc::new(tokio::sync::Semaphore::new(
                MAX_SESSION_STARTS_PER_WINDOW,
            )),
            tool_router: closed_schemas(Self::tool_router()),
        }
    }

    /// The session of the project the MCP server runs in.
    ///
    /// A reservation belongs to that project, so `MICROMUX_SESSION` never redirects it.
    async fn reservation_session(&self) -> Result<select::Resolved, ErrorData> {
        self.discovery
            .resolve_project(&self.cwd)
            .await
            .map_err(error_data)
    }

    /// Sends a reservation request for the current project's session, on a connection that names
    /// the project.
    async fn reservation(&self, request: Request) -> ToolResult<ReservationResult> {
        let resolved = self.reservation_session().await?;
        let micromux_control::IdentifiedConnection {
            mut client,
            session,
        } = micromux_control::connect_identified(&resolved.endpoint, &self.cwd)
            .await
            .map_err(|err| error_data(err.into()))?;
        let response = client
            .request(request)
            .await
            .map_err(|err| error_data(err.into()))?;
        let reply = convert::reservation(response).map_err(error_data)?;
        Ok(Json(ReservationResult::new(&session, reply)))
    }

    async fn mutate(
        &self,
        session: Option<String>,
        request: Request,
        service: &str,
    ) -> ToolResult<MutationResult> {
        let resolved = self
            .discovery
            .resolve(&self.cwd, session)
            .await
            .map_err(error_data)?;
        let log_cursor = capture_mutation_cursor(&resolved.endpoint, service).await;
        let mut conn = SessionConn::connect_identified(&resolved.endpoint, &self.cwd)
            .await
            .map_err(error_data)?;
        let response = conn.request(request).await.map_err(error_data)?;
        let acks = service_result(&self.discovery, service, convert::accepted(response)).await?;
        let generation = acks
            .iter()
            .find(|ack| ack.service == service)
            .map(|ack| ack.observed_generation);
        Ok(Json(MutationResult {
            session_ref: SessionRef::from(&resolved.info),
            accepted: acks,
            service: service.to_string(),
            generation,
            log_cursor,
        }))
    }

    async fn start_for_target(&self, target: PathBuf) -> Result<StartSessionResult, ErrorData> {
        if !self.allow_session_start {
            return Err(ErrorData::invalid_params(
                "session startup is disabled; launch `micromux mcp --allow-session-start` to permit process spawning",
                None,
            ));
        }
        let _serial = Arc::clone(&self.session_start)
            .try_acquire_owned()
            .map_err(|_| {
                ErrorData::invalid_params("another session-start request is in progress", None)
            })?;
        let budget = Arc::clone(&self.session_start_budget)
            .try_acquire_owned()
            .map_err(|_| {
                ErrorData::invalid_params(
                    "session-start rate limit reached; wait before spawning another session",
                    None,
                )
            })?;
        tokio::spawn(async move {
            // The task holds the start's slot in the budget for the window.
            let _budget = budget;
            tokio::time::sleep(SESSION_START_WINDOW).await;
        });
        self.start_for_target_unchecked(target).await
    }

    async fn start_for_target_unchecked(
        &self,
        target: PathBuf,
    ) -> Result<StartSessionResult, ErrorData> {
        if !transport_supported() {
            return Err(error_data(ToolError::Unsupported));
        }
        let config_path = select::config_for_target(&target)
            .await
            .map_err(|err| ErrorData::invalid_params(err.to_string(), None))?
            .ok_or_else(|| {
                ErrorData::invalid_params(
                    format!("no micromux config found at or above {}", target.display()),
                    None,
                )
            })?;
        let dir_statuses = self.discovery.runtime_dir_statuses();
        let runtime_dirs = usable_runtime_dirs(&dir_statuses);
        if runtime_dirs.is_empty() {
            let diagnostics = select::discovery_diagnostics(
                &self.cwd,
                "no runtime directory could be resolved".to_string(),
                Some(&config_path),
                &dir_statuses,
                SocketProbeDetails::default(),
            );
            return Err(ErrorData::internal_error(
                "no runtime directory could be resolved",
                serde_json::to_value(diagnostics).ok(),
            ));
        }
        let endpoints = runtime_dirs
            .iter()
            .map(|runtime_dir| endpoint_for(runtime_dir, &config_path))
            .collect::<Vec<_>>();

        // If a session answers, this is a no-op. Otherwise let `serve` try the lifetime lock: that
        // keeps duplicate prevention in one place and lets it reclaim stale/bad socket files.
        if let Some(report) = already_running_any(&endpoints, &config_path)
            .await
            .map_err(error_data)?
        {
            return Ok(report);
        }

        let spawned = spawn_detached_serve(&config_path).map_err(|err| {
            // On a platform without the control transport, surface the canonical unsupported error
            // rather than a generic spawn failure.
            if err.kind() == std::io::ErrorKind::Unsupported {
                error_data(ToolError::Unsupported)
            } else {
                ErrorData::internal_error(format!("failed to spawn `micromux serve`: {err}"), None)
            }
        })?;
        await_spawned_session(spawned, &endpoints, &config_path).await
    }

    fn require_dynamic_capability(info: &SessionInfo) -> Result<(), ErrorData> {
        let enabled = info
            .capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.dynamic_services.as_ref())
            .is_some();
        if enabled {
            Ok(())
        } else {
            Err(ErrorData::invalid_params(
                format!(
                    "PolicyDenied: dynamic services are disabled for this session; set \
                     control.dynamic_services.enabled: true in {} and restart the session",
                    info.config_path
                ),
                None,
            ))
        }
    }

    /// Shared pipeline for the three dynamic-service tools: resolve, capability pre-flight (a
    /// courtesy — the session enforces regardless), send, convert, wrap with the session ref.
    async fn dynamic_mutation(
        &self,
        session: Option<String>,
        service: &str,
        request: Request,
    ) -> Result<DynamicMutation, ErrorData> {
        let resolved = self
            .discovery
            .resolve(&self.cwd, session)
            .await
            .map_err(error_data)?;
        Self::require_dynamic_capability(&resolved.info)?;
        let response = send_mutation(&resolved.endpoint, &self.cwd, request)
            .await
            .map_err(error_data)?;
        let receipt =
            service_result(&self.discovery, service, convert::dynamic_service(response)).await?;
        Ok(DynamicMutation { resolved, receipt })
    }
}

/// Captures the optional pre-mutation cursor on a disposable connection.
///
/// A timed-out read can leave a late response in the framing buffer. Keeping this observation
/// separate ensures neither its result nor its transport state can prevent or corrupt the
/// mutation.
async fn capture_mutation_cursor(endpoint: &ControlEndpoint, service: &str) -> Option<u64> {
    let capture = async {
        let mut conn = SessionConn::connect(endpoint).await?;
        current_service_cursor(&mut conn, service).await
    };
    if let Ok(cursor) = tokio::time::timeout(MUTATION_CURSOR_TIMEOUT, capture).await {
        return best_effort_mutation_cursor(service, cursor);
    }
    tracing::warn!(
        service,
        timeout_ms = %MUTATION_CURSOR_TIMEOUT.as_millis(),
        "timed out capturing the pre-mutation log cursor"
    );
    None
}

fn best_effort_mutation_cursor(service: &str, cursor: Result<u64, ToolError>) -> Option<u64> {
    match cursor {
        Ok(cursor) => Some(cursor),
        Err(err) => {
            tracing::warn!(
                service,
                error = %err,
                "could not capture the pre-mutation log cursor"
            );
            None
        }
    }
}

#[tool_router(router = tool_router)]
impl McpServer {
    #[tool(
        description = "List all micromux sessions currently running for this user, with their \
        name, pid, config path, working directory, advertised capabilities, discovery \
        diagnostics, and under `session` their browser URLs (`routes[].url`), allocated ports, \
        routing status, optional Git branch and cached open PR number (`session.git`), and the \
        holder and queue of each resource the session uses (`session.reservations`)."
    )]
    async fn list_sessions(&self) -> ToolResult<SessionListResult> {
        let list = self.discovery.list_sessions().await.map_err(error_data)?;
        Ok(Json(SessionListResult {
            sessions: list.sessions,
            diagnostics: list.diagnostics,
        }))
    }

    #[tool(
        description = "Show a session's browser URLs, allocated ports, and whether the shared \
        proxy serves its routes right now, plus optional Git branch and cached open PR context. \
        Open the URLs (such as http://app.<session>.localhost) \
        in a browser or Playwright; services reach each other on 127.0.0.1:<port> instead, since \
        only browsers resolve *.localhost everywhere. Read URLs from here instead of guessing them."
    )]
    async fn get_session_urls(
        &self,
        args: Parameters<SessionArgs>,
    ) -> ToolResult<SessionUrlsResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        Ok(Json(SessionUrlsResult {
            config_path: resolved.info.config_path,
            session: resolved.info.session.map(|session| *session),
        }))
    }

    #[tool(
        description = "Read a running session's environment, to run a dev task yourself with \
        exactly what its services get, such as a migration or seed against the session's \
        database. Without `service`, returns the session's own environment: the top-level \
        env_file, read from disk now, with the session variables over it (MICROMUX_SESSION, \
        MICROMUX_SESSION_DOMAIN, MICROMUX_PROXY_PORT, MICROMUX_HOST_SUFFIX, and every allocated \
        port). With `service` (its id), returns that service's resolved env_file and \
        environment entries with the session variables applied, as its running process got \
        them; `stale` says whether its config changed since. Values may hold secrets from env \
        files, so it returns only names unless you pass `names`. Requested names that are not \
        set are listed in `missing`. The result names the session and config it read from."
    )]
    async fn get_session_env(
        &self,
        args: Parameters<SessionEnvArgs>,
    ) -> ToolResult<SessionEnvResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let request = match &args.service {
            None => Request::GetSessionEnvironment,
            Some(service) => Request::GetEnvironment {
                service: Some(service.clone()),
            },
        };
        let response = send_request(&resolved.endpoint, request)
            .await
            .map_err(error_data)?;
        let environment = match &args.service {
            Some(service) => {
                service_result(&self.discovery, service, convert::environment(response)).await?
            }
            None => convert::environment(response).map_err(error_data)?,
        };
        let micromux::ResolvedEnvironment {
            mut variables,
            stale,
        } = environment;
        let mut result = SessionEnvResult {
            session_ref: SessionRef::from(&resolved.info),
            stale: args.service.as_ref().map(|_| stale),
            service: args.service,
            variables: None,
            names: None,
            missing: Vec::new(),
            hint: None,
        };
        if let Some(names) = args.names {
            result.missing = names
                .iter()
                .filter(|name| !variables.contains_key(*name))
                .cloned()
                .collect();
            variables.retain(|key, _| names.contains(key));
            result.variables = Some(variables);
        } else {
            result.names = Some(variables.into_keys().collect());
            result.hint = Some("pass `names` to read values");
        }
        Ok(Json(result))
    }

    #[tool(
        description = "Validate a micromux config without starting a session. Runs the same parse, \
        service normalization, environment-file/interpolation, port, and dependency-graph checks \
        used at startup and returns structured plus ANSI-free rendered diagnostics. A `${VAR}` \
        reference that cannot be resolved is an error naming the service, field, and variable, \
        and every optional env file that was skipped is reported as a note. Interpolation uses \
        the MCP process environment, so unset-variable errors and which optional env files are \
        found can differ from the eventual session environment."
    )]
    async fn validate_config(
        &self,
        args: Parameters<ValidateConfigArgs>,
    ) -> ToolResult<micromux::ValidationReport> {
        let Parameters(args) = args;
        let target = args
            .path
            .as_deref()
            .map_or_else(|| self.cwd.clone(), PathBuf::from);
        let config_path = select::config_for_target(&target)
            .await
            .map_err(|err| ErrorData::invalid_params(err.to_string(), None))?
            .ok_or_else(|| {
                ErrorData::invalid_params(
                    format!("no micromux config found at or above {}", target.display()),
                    None,
                )
            })?;
        let report = tokio::task::spawn_blocking(move || {
            // `None` lets the config's own `strict:` key decide, matching session startup.
            micromux::validate_config_file(&config_path, None)
        })
        .await
        .map_err(|err| ErrorData::internal_error(format!("validation task failed: {err}"), None))?
        .map_err(|err| ErrorData::invalid_params(err.to_string(), None))?;
        Ok(Json(report))
    }

    #[tool(
        description = "Reconcile a running session's configured services with its on-disk \
        micromux.yaml. Run with dry_run=true first to inspect the semantic add/remove/change diff; \
        validate_config provides a no-session pre-flight. Changed services are not restarted, so \
        follow with restart_service or restart_service_and_wait when the new definition should run."
    )]
    async fn reconcile_config(
        &self,
        args: Parameters<ReconcileConfigArgs>,
    ) -> ToolResult<ReconcileConfigResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let response = send_mutation(
            &resolved.endpoint,
            &self.cwd,
            Request::ReconcileConfig {
                dry_run: args.dry_run,
            },
        )
        .await
        .map_err(error_data)?;
        let receipt = convert::reconcile(response).map_err(error_data)?;
        Ok(Json(ReconcileConfigResult {
            session_ref: SessionRef::from(&resolved.info),
            dry_run: receipt.dry_run,
            actions: receipt.actions,
        }))
    }

    #[tool(
        description = "List the services in a session with their desired/execution state, health, \
        advertised ports, pid, start time, config drift, uptime, restart state/policy, last exit \
        code, run generation, configured/dynamic origin and revision, resolved command (argv), \
        working directory, and the shared `resource` a service needs, plus the holder and queue \
        of each resource the session uses. The result carries a copy-pasteable session_selector."
    )]
    async fn list_services(&self, args: Parameters<SessionArgs>) -> ToolResult<ServiceListResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let response = send_request(&resolved.endpoint, Request::ListServices)
            .await
            .map_err(error_data)?;
        let services = convert::services(response).map_err(error_data)?;
        let session_selector = session_selector(&resolved.info);
        Ok(Json(ServiceListResult {
            config_path: resolved.info.config_path,
            session: resolved.info.name,
            session_selector,
            services,
            reservations_truncated: resolved.info.reservations_truncated,
            reservations: resolved
                .info
                .session
                .map(|session| {
                    session
                        .reservations
                        .into_iter()
                        .map(ResourceViewResult::from)
                        .collect()
                })
                .unwrap_or_default(),
        }))
    }

    #[tool(
        description = "Locate a service by id or name across every running micromux session. \
        Returns each matching session's copy-pasteable selector, config path, working directory, \
        and the service's current snapshot (state, health, run generation, command, advertised \
        ports and configured/dynamic origin), so dynamic services appear like every other roster \
        entry and can be targeted without the list_sessions -> pick a hash -> list_services dance."
    )]
    async fn find_service(
        &self,
        args: Parameters<FindServiceArgs>,
    ) -> ToolResult<FindServiceResult> {
        let Parameters(args) = args;
        // Source sessions directly so a hard discovery error (e.g. unsupported platform) is
        // surfaced rather than masked as "no matches"; match by id or name for discovery.
        let sessions = self
            .discovery
            .answering_sessions()
            .await
            .map_err(error_data)?;
        let mut matches = Vec::new();
        for resolved in sessions {
            let Some(snapshot) = service_in_session(&resolved, &args.service).await else {
                continue;
            };
            let session_selector = session_selector(&resolved.info);
            let info = resolved.info;
            matches.push(ServiceLocation {
                session: info.name,
                session_selector,
                pid: info.pid,
                config_path: info.config_path,
                working_dir: info.working_dir,
                snapshot: Some(snapshot),
            });
        }
        Ok(Json(FindServiceResult {
            service: args.service,
            matches,
        }))
    }

    #[tool(
        description = "Read recent log entries for one service, or pass service=\"*\" to merge the \
        current visible logs from all services with timestamp-guided, cursor-safe ordering. Omit \
        run_generation for the visible bounded log stream; pass a retained run_generation from list_log_runs to inspect a \
        bounded tail of a current or previous disk-backed run (single-service only). Use follow_logs to page through a \
        retained run with a cursor. ANSI color is stripped by default (raw=true keeps it), terminal \
        padding is trimmed, and tail counts logical log entries, not wrapped terminal rows. Filter \
        with grep (regex), exclude, grep_context, since, trace_id, or, for JSON-log services, min_level. Use \
        format=\"compact\" for token-efficient structured JSON logs; entries carry micromux \
        ingestion timestamps, a detected `level`, optional parsed service timestamp, and parsed \
        `message`/`fields` for structured JSON logs."
    )]
    async fn get_logs(&self, args: Parameters<LogsArgs>) -> ToolResult<LogsResult> {
        let Parameters(args) = args;
        let filters = LogFilters::from_args(&args.filters)?;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let filtering = filters.filters_records();
        // A retained disk run defaults to a wide window (matching the session's own default); the
        // bounded visible stream defaults to 200.
        let default_tail = if args.run_generation.is_some() {
            MAX_LOG_TAIL
        } else {
            DEFAULT_LOG_TAIL
        };
        let requested_tail = args.tail.unwrap_or(default_tail).min(MAX_LOG_TAIL);
        // When filtering, scan the whole window so matches aren't limited to the last `tail` lines.
        let fetch_tail = if filtering {
            MAX_LOG_TAIL
        } else {
            requested_tail
        };
        if args.service == "*" {
            if args.run_generation.is_some() {
                return Err(ErrorData::invalid_params(
                    "service=\"*\" only supports the current visible log stream; retained \
                     run_generation is service-scoped",
                    None,
                ));
            }
            let mut conn = SessionConn::connect(&resolved.endpoint)
                .await
                .map_err(error_data)?;
            let response = conn
                .request(Request::ListServices)
                .await
                .map_err(error_data)?;
            let services = convert::services(response).map_err(error_data)?;
            let mut entries = Vec::new();
            let mut truncated = false;
            for service in services {
                let (mut shaped, window_full, server_truncated) = fetch_and_shape_tail(
                    &self.discovery,
                    &mut conn,
                    &service.id,
                    None,
                    fetch_tail,
                    &filters,
                    args.filters.raw,
                )
                .await?;
                truncated |= server_truncated || (window_full && filtering);
                for entry in &mut shaped {
                    entry.service = Some(service.id.clone());
                }
                entries.extend(shaped);
            }
            let mut entries = logproc::merge_preserving_service_order(entries);
            if entries.len() > requested_tail {
                truncated |=
                    logproc::tail_preserving_record_boundaries(&mut entries, requested_tail);
            }
            return Ok(Json(LogsResult {
                service: args.service,
                run_generation: args.run_generation,
                config_path: resolved.info.config_path,
                entries,
                truncated,
            }));
        }
        let mut conn = SessionConn::connect(&resolved.endpoint)
            .await
            .map_err(error_data)?;
        let (mut entries, window_full, server_truncated) = fetch_and_shape_tail(
            &self.discovery,
            &mut conn,
            &args.service,
            args.run_generation,
            fetch_tail,
            &filters,
            args.filters.raw,
        )
        .await?;
        // A full fetched window that was filtered, or that yielded fewer entries than asked, may
        // hide older matches/entries beyond the scan — don't report a capped scan as complete.
        let mut truncated =
            server_truncated || (window_full && (filtering || entries.len() < requested_tail));
        // Tail here rather than inside shape so that a record splitting into more entries than
        // requested_tail is reported as truncated instead of silently dropping older records.
        if entries.len() > requested_tail {
            truncated |= logproc::tail_preserving_record_boundaries(&mut entries, requested_tail);
        }
        Ok(Json(LogsResult {
            service: args.service,
            run_generation: args.run_generation,
            config_path: resolved.info.config_path,
            entries,
            truncated,
        }))
    }

    #[tool(
        description = "List retained log runs for a service, including run generations and \
        sequence ranges. Use a returned run_generation with get_logs/follow_logs to inspect or \
        page through disk-backed run logs."
    )]
    async fn list_log_runs(&self, args: Parameters<ServiceArgs>) -> ToolResult<LogRunsResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let response = send_request(
            &resolved.endpoint,
            Request::ListLogRuns {
                service: args.service.clone(),
            },
        )
        .await
        .map_err(error_data)?;
        let runs =
            service_result(&self.discovery, &args.service, convert::log_runs(response)).await?;
        Ok(Json(LogRunsResult {
            service: args.service,
            config_path: resolved.info.config_path,
            runs,
        }))
    }

    #[tool(
        description = "Return the disk JSONL file path for a retained service run. Omit \
        run_generation to return the current retained run. This is intended as a fallback for \
        shell-based inspection when MCP log tools are unavailable."
    )]
    async fn get_log_file_path(
        &self,
        args: Parameters<LogFilePathArgs>,
    ) -> ToolResult<LogFilePathResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let response = send_request(
            &resolved.endpoint,
            Request::ListLogRuns {
                service: args.service.clone(),
            },
        )
        .await
        .map_err(error_data)?;
        let runs =
            service_result(&self.discovery, &args.service, convert::log_runs(response)).await?;
        let run = match args.run_generation {
            Some(run_generation) => runs
                .into_iter()
                .find(|run| run.run_generation == run_generation),
            None => runs.into_iter().find(|run| run.current),
        }
        .ok_or_else(|| {
            error_data(ToolError::Remote {
                code: ErrorCode::UnknownRun,
                message: format!(
                    "service `{}` has no retained run `{}`",
                    args.service,
                    args.run_generation.map_or_else(
                        || "current".to_string(),
                        |generation| generation.to_string()
                    )
                ),
            })
        })?;
        let path = run.path.clone().ok_or_else(|| {
            error_data(ToolError::InvalidState(format!(
                "service `{}` run `{}` is not disk-backed",
                args.service, run.run_generation
            )))
        })?;
        Ok(Json(LogFilePathResult {
            service: args.service,
            config_path: resolved.info.config_path,
            run_generation: run.run_generation,
            path,
        }))
    }

    #[tool(
        description = "Return the current visible-log cursor for every service. Call this before \
        an action, then pass the returned `cursors` as `after` to follow_all_logs to see what the \
        action caused across services. Services with no entries return cursor 0."
    )]
    async fn log_cursors(&self, args: Parameters<SessionArgs>) -> ToolResult<LogCursorsResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let mut conn = SessionConn::connect(&resolved.endpoint)
            .await
            .map_err(error_data)?;
        let cursors = current_cursors(&mut conn).await.map_err(error_data)?;
        Ok(Json(LogCursorsResult {
            config_path: resolved.info.config_path,
            cursors,
        }))
    }

    #[tool(
        description = "Restart a service. Returns the run generation *before* the restart; pass \
        it to wait_for_healthy as after_generation. When available, log_cursor is the pre-restart \
        log position; pass it to follow_logs as after_seq to read exactly the new run's output. \
        Cursor capture is best-effort and never prevents the restart. Reloads the latest micromux \
        config before spawning the replacement, so edited command flags, healthchecks, and log \
        retention take effect. Restarting a disabled service is rejected."
    )]
    async fn restart_service(&self, args: Parameters<ServiceArgs>) -> ToolResult<MutationResult> {
        let Parameters(args) = args;
        self.mutate(
            args.session,
            Request::Restart {
                service: args.service.clone(),
            },
            &args.service,
        )
        .await
    }

    #[tool(
        description = "Convenience wrapper that captures log cursors, restarts one service, waits \
        for the replacement run, and returns its snapshot plus compact new logs, lifecycle events, \
        and failure diagnosis. The primitive tools remain the right choice for finer control. Do not use this \
        for hot-reload services, which never restart; use log_cursors followed by follow_all_logs \
        for those."
    )]
    async fn restart_service_and_wait(
        &self,
        args: Parameters<RestartAndWaitArgs>,
    ) -> ToolResult<RestartAndWaitResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let timeout = Duration::from_secs(
            args.timeout_secs
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS)
                .min(MAX_WAIT_TIMEOUT_SECS),
        );
        let log_limit = args
            .log_limit
            .unwrap_or(DEFAULT_RESTART_LOG_LIMIT)
            .clamp(1, MAX_RESTART_LOG_LIMIT);
        let mut conn = SessionConn::connect_identified(&resolved.endpoint, &self.cwd)
            .await
            .map_err(error_data)?;

        let before = service_result(
            &self.discovery,
            &args.service,
            service_snapshot(&mut conn, &args.service).await,
        )
        .await?;
        // Reject before capturing cursors, mirroring restart_service's remote rejection of
        // disabled services (which still backstops the race where the service is disabled between
        // this check and the restart request).
        if before.desired == Desired::Disabled {
            return Err(error_data(ToolError::InvalidState(format!(
                "service `{}` is disabled and cannot be restarted; use enable_service to start it",
                args.service
            ))));
        }
        let cursors = current_cursors(&mut conn).await.map_err(error_data)?;
        let response = conn
            .request(Request::Restart {
                service: args.service.clone(),
            })
            .await
            .map_err(error_data)?;
        let acks =
            service_result(&self.discovery, &args.service, convert::accepted(response)).await?;
        let previous_generation = acks
            .iter()
            .find(|ack| ack.service == args.service)
            .map(|ack| ack.observed_generation)
            .ok_or_else(|| {
                error_data(ToolError::Unexpected(format!(
                    "restart acknowledgement omitted service `{}`",
                    args.service
                )))
            })?;

        let conclusion = service_result(
            &self.discovery,
            &args.service,
            wait_for_health(
                &resolved.endpoint,
                &mut conn,
                &args.service,
                Some(previous_generation),
                timeout,
            )
            .await,
        )
        .await?;
        let snapshot = conclusion.snapshot().clone();
        let cursor = cursors.get(&args.service).copied().unwrap_or(0);
        let (logs, logs_truncated) = service_result(
            &self.discovery,
            &args.service,
            compact_logs_since(&mut conn, &args.service, cursor, log_limit).await,
        )
        .await?;
        let diagnosis = if conclusion.needs_diagnosis() {
            Some(
                service_result(
                    &self.discovery,
                    &args.service,
                    diagnose_service(
                        &mut conn,
                        &self.discovery,
                        snapshot.clone(),
                        DEFAULT_DIAGNOSE_TAIL,
                    )
                    .await,
                )
                .await?,
            )
        } else {
            None
        };
        let events = service_events_tail(&self.discovery, &mut conn, &args.service)
            .await?
            .into_iter()
            .filter(|event| event.run_generation >= previous_generation)
            .collect();
        let outcome = WaitResult::from_conclusion(args.service.clone(), timeout, &conclusion);

        Ok(Json(RestartAndWaitResult {
            session_ref: SessionRef::from(&resolved.info),
            service: args.service,
            previous_generation,
            run_generation: snapshot.run_generation,
            outcome,
            snapshot,
            logs,
            logs_truncated,
            events,
            diagnosis,
        }))
    }

    #[tool(
        description = "Restart all enabled services in a session, including live dynamic services \
        (disabled and retired services are skipped). Reloads the latest micromux config before \
        requesting restarts. This receipt has no per-service log cursor; use log_cursors before \
        restart_all when you need logs since the action."
    )]
    async fn restart_all(
        &self,
        args: Parameters<SessionArgs>,
    ) -> ToolResult<SessionMutationResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let response = send_mutation(&resolved.endpoint, &self.cwd, Request::RestartAll)
            .await
            .map_err(error_data)?;
        let acks = convert::accepted(response).map_err(error_data)?;
        Ok(Json(SessionMutationResult {
            session_ref: SessionRef::from(&resolved.info),
            accepted: acks,
        }))
    }

    #[tool(
        description = "Enable (and start) a service. Returns the run generation before enabling \
        plus the pre-enable log position in log_cursor when cursor capture succeeds (pass it to \
        follow_logs as after_seq). Cursor capture is best-effort and never prevents the enable. \
        Reloads the latest micromux config before spawning, so edited command flags, healthchecks, \
        and log retention take effect."
    )]
    async fn enable_service(&self, args: Parameters<ServiceArgs>) -> ToolResult<MutationResult> {
        let Parameters(args) = args;
        self.mutate(
            args.session,
            Request::Enable {
                service: args.service.clone(),
            },
            &args.service,
        )
        .await
    }

    #[tool(description = "Disable a service (stop it and keep it stopped).")]
    async fn disable_service(&self, args: Parameters<ServiceArgs>) -> ToolResult<MutationResult> {
        let Parameters(args) = args;
        self.mutate(
            args.session,
            Request::Disable {
                service: args.service.clone(),
            },
            &args.service,
        )
        .await
    }

    #[tool(
        description = "Create and start a runtime service in the target session. Requires \
        control.dynamic_services.enabled in that session's micromux.yaml. Dynamic services stop \
        with the session; leases are bounded unless policy explicitly permits expires_after=\"none\". \
        from_service clones any existing service (configured or dynamic) server-side, including \
        environment values that are never displayed. When replacing, pass from_service equal to \
        service to start from its current spec and override only provided fields. Put stable flags \
        in command: extra_args re-append on every self-referential replace (and for CMD-SHELL they \
        are shell positional parameters, not appended script text). Pass idempotency_key when \
        retrying. Then call wait_for_healthy with after_generation=observed_generation."
    )]
    async fn start_dynamic_service(
        &self,
        args: Parameters<DynamicServiceArgs>,
    ) -> ToolResult<DynamicMutationResult> {
        let Parameters(args) = args;
        let service = args.params.service.clone();
        let mutation = self
            .dynamic_mutation(
                args.session,
                &service,
                Request::StartDynamicService {
                    params: args.params,
                },
            )
            .await?;
        Ok(Json(mutation.into_result()))
    }

    #[tool(
        description = "Create a runtime service, wait for its existing or newly created run, and \
        return the mutation receipt, compact logs, lifecycle events, and failure diagnosis. This \
        preserves start_dynamic_service policy and idempotency semantics; an idempotent replay \
        waits on the original run. Use the primitive tools when finer control is needed."
    )]
    async fn start_dynamic_service_and_wait(
        &self,
        args: Parameters<StartDynamicAndWaitArgs>,
    ) -> ToolResult<StartDynamicAndWaitResult> {
        let Parameters(args) = args;
        let service = args.params.service.clone();
        let timeout = Duration::from_secs(
            args.timeout_secs
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS)
                .min(MAX_WAIT_TIMEOUT_SECS),
        );
        let log_limit = args
            .log_limit
            .unwrap_or(DEFAULT_RESTART_LOG_LIMIT)
            .clamp(1, MAX_RESTART_LOG_LIMIT);
        let mutation = self
            .dynamic_mutation(
                args.session,
                &service,
                Request::StartDynamicService {
                    params: args.params,
                },
            )
            .await?;
        let mut conn = SessionConn::connect(&mutation.resolved.endpoint)
            .await
            .map_err(error_data)?;
        let conclusion = service_result(
            &self.discovery,
            &service,
            wait_for_health(
                &mutation.resolved.endpoint,
                &mut conn,
                &service,
                Some(mutation.receipt.observed_generation),
                timeout,
            )
            .await,
        )
        .await?;
        let snapshot = conclusion.snapshot().clone();
        let (logs, logs_truncated) = service_result(
            &self.discovery,
            &service,
            compact_logs_since(&mut conn, &service, 0, log_limit).await,
        )
        .await?;
        let diagnosis = if conclusion.needs_diagnosis() {
            Some(
                service_result(
                    &self.discovery,
                    &service,
                    diagnose_service(
                        &mut conn,
                        &self.discovery,
                        snapshot.clone(),
                        DEFAULT_DIAGNOSE_TAIL,
                    )
                    .await,
                )
                .await?,
            )
        } else {
            None
        };
        // Events only accompany a failed wait, mirroring the diagnosis block: on a healthy path
        // — including an idempotent replay of a long-lived service — the full retained history
        // would be noise, not evidence.
        let events = if conclusion.needs_diagnosis() {
            service_events_tail(&self.discovery, &mut conn, &service).await?
        } else {
            Vec::new()
        };
        let outcome = WaitResult::from_conclusion(service, timeout, &conclusion);

        Ok(Json(StartDynamicAndWaitResult {
            session_ref: SessionRef::from(&mutation.resolved.info),
            receipt: mutation.receipt,
            outcome,
            snapshot,
            logs,
            logs_truncated,
            events,
            diagnosis,
        }))
    }

    #[tool(
        description = "Replace or revive a runtime service using optimistic concurrency. Requires \
        control.dynamic_services.enabled in the target session's micromux.yaml. Dynamic services \
        stop with the session and receive a fresh bounded or explicitly unbounded lease after \
        replacement. from_service clones any existing service server-side, including environment \
        values that are never displayed. Pass from_service equal to service to start from its \
        current spec and override only provided fields. Put stable flags in command: extra_args \
        re-append on every self-referential replace. Pass idempotency_key when retrying, then \
        compose with wait_for_healthy(after_generation=observed_generation)."
    )]
    async fn replace_dynamic_service(
        &self,
        args: Parameters<ReplaceDynamicServiceArgs>,
    ) -> ToolResult<DynamicMutationResult> {
        let Parameters(args) = args;
        let service = args.params.service.clone();
        let request = Request::ReplaceDynamicService {
            service: service.clone(),
            expected_revision: args.expected_revision,
            params: args.params,
        };
        let mutation = self
            .dynamic_mutation(args.session, &service, request)
            .await?;
        Ok(Json(mutation.into_result()))
    }

    #[tool(
        description = "Renew a live runtime service's lease without restarting it or changing its \
        revision. Requires control.dynamic_services.enabled in the target session's \
        micromux.yaml. Omit expires_after to apply the policy default; request 'none' for a \
        session-lifetime lease where policy permits it. A receipt replayed from an earlier \
        idempotent create may show a stale expiry after renewal; the service snapshot is the \
        expiry authority."
    )]
    async fn renew_dynamic_service(
        &self,
        args: Parameters<RenewDynamicServiceArgs>,
    ) -> ToolResult<DynamicMutationResult> {
        let Parameters(args) = args;
        let request = Request::RenewDynamicService {
            service: args.service.clone(),
            expected_revision: args.expected_revision,
            expires_after: args.expires_after,
        };
        let mutation = self
            .dynamic_mutation(args.session, &args.service, request)
            .await?;
        Ok(Json(mutation.into_result()))
    }

    #[tool(
        description = "Retire a runtime service while preserving its bounded logs and snapshot for \
        post-mortem inspection. Requires control.dynamic_services.enabled in the target session's \
        micromux.yaml. Stop is idempotent; the service also stops with the session, and its lease \
        (unless the policy permitted expires_after=\"none\") would retire it on expiry anyway."
    )]
    async fn stop_dynamic_service(
        &self,
        args: Parameters<ServiceArgs>,
    ) -> ToolResult<DynamicMutationResult> {
        let Parameters(args) = args;
        let request = Request::StopDynamicService {
            service: args.service.clone(),
        };
        let mutation = self
            .dynamic_mutation(args.session, &args.service, request)
            .await?;
        Ok(Json(mutation.into_result()))
    }

    #[tool(
        description = "Stop a whole micromux session: every service is stopped and the session \
        process exits (graceful, like Ctrl-C), freeing its ports. Select with `session` (see \
        list_sessions); omit for the current project. Use this before start_session for another \
        worktree that binds the same ports. Returns `stopped: true` once the process has exited."
    )]
    async fn stop_session(&self, args: Parameters<SessionArgs>) -> ToolResult<StopSessionResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let process_exit = ProcessExitWatch::new(resolved.info.pid);
        let response = send_mutation(&resolved.endpoint, &self.cwd, Request::Shutdown)
            .await
            .map_err(error_data)?;
        convert::shutting_down(response).map_err(error_data)?;
        // Confirm the session process has exited (its supervised services were stopped) before
        // returning, so the caller can usually start another session on the same ports. A service
        // that detaches from the session's process group can still outlive it — this is not a hard
        // guarantee every port is freed.
        let stopped = process_exit.wait(STOP_CONFIRM_TIMEOUT).await;
        let note = if stopped {
            None
        } else {
            Some(
                "shutdown was acknowledged but the process was still terminating after the confirm \
                 window; its ports may take another moment to free",
            )
        };
        Ok(Json(StopSessionResult {
            stopped,
            session_ref: SessionRef::from(&resolved.info),
            note,
        }))
    }

    #[tool(
        description = "Reserve a shared resource for the current project's session: granted at \
        once while it is free, queued first in, first out otherwise. Only the session holding a \
        resource runs the services that name it in `resource`. A fresh reservation also starts \
        the session's configured services that name the resource and start with the session, as \
        soon as the session gets it, with no further call; enabling one such service queues for \
        it the same way. The session keeps a queued request alive by itself. A grant runs for an \
        hour, and after that until another session queues, when the session stops its services \
        that need it and passes it on. estimate_secs and reason are shown to every other \
        session. The result's `state` says whether the session holds the resource or waits at a \
        position, and `view` lists the holder and queue. Calling it again updates the estimate \
        and reason and renews the request, without enabling anything."
    )]
    async fn reserve_resource(
        &self,
        args: Parameters<ReserveArgs>,
    ) -> ToolResult<ReservationResult> {
        let Parameters(args) = args;
        self.reservation(Request::Reserve {
            resource: args.resource,
            estimate_secs: args.estimate_secs,
            reason: args.reason,
        })
        .await
    }

    #[tool(
        description = "Renew the current project's session's reservation of a resource, granted \
        or queued, moving its renew_by deadline an hour out. A grant past its deadline passes on \
        as soon as another session queues, so renew while you need the resource; once another \
        session waits for a grant past its deadline, renewing is refused. The result lists the \
        queue, so check who waits and release early when you can."
    )]
    async fn renew_reservation(
        &self,
        args: Parameters<ResourceArgs>,
    ) -> ToolResult<ReservationResult> {
        let Parameters(args) = args;
        self.reservation(Request::RenewReservation {
            resource: args.resource,
            claim: None,
        })
        .await
    }

    #[tool(
        description = "Release the current project's session's reservation of a resource. A \
        queued request goes at once, with the starts that waited for it. A grant becomes due: \
        while nobody waits, the services keep running and `state` stays `granted`; once another \
        session queues, the session stops and disables its services that need the resource \
        (state `releasing`) and passes it on. To stop a broken copy, disable its services: \
        disabling the last one gives the resource up too."
    )]
    async fn release_resource(
        &self,
        args: Parameters<ResourceArgs>,
    ) -> ToolResult<ReservationResult> {
        let Parameters(args) = args;
        self.reservation(Request::ReleaseReservation {
            resource: args.resource,
        })
        .await
    }

    #[tool(
        description = "Wait until the current project's session holds a resource it queued for \
        with reserve_resource or enable_service, looking every 2 seconds without renewing or \
        extending anything. Returns status granted (the session holds the resource; its \
        services that waited for it start on their own, and wait_for_healthy tells when one is \
        ready), ended (the request was released or replaced, the session hands the resource \
        over, or the session stopped or was replaced; detail says why), or timeout with the \
        request's last position and the holder, after which the request stays queued and you \
        can call again."
    )]
    async fn wait_for_reservation(
        &self,
        args: Parameters<ReservationWaitArgs>,
    ) -> ToolResult<ReservationWaitResult> {
        let Parameters(args) = args;
        let resolved = self.reservation_session().await?;
        let timeout = Duration::from_secs(
            args.timeout_secs
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS)
                .min(MAX_WAIT_TIMEOUT_SECS),
        );
        let waited = wait::wait_for_reservation(
            &resolved.endpoint,
            &self.cwd,
            &args.resource,
            tokio::time::Instant::now() + timeout,
        )
        .await
        .map_err(|err| error_data(ToolError::from(err)))?;
        let (status, reply, detail) = match waited {
            wait::ReservationWait::Granted(reply) => {
                (ReservationWaitStatus::Granted, Some(reply), None)
            }
            wait::ReservationWait::Ended(why) => (ReservationWaitStatus::Ended, None, Some(why)),
            wait::ReservationWait::TimedOut(last) => (ReservationWaitStatus::Timeout, last, None),
        };
        let reply = reply.map(|reply| ReservationResult::new(&resolved.info, *reply));
        Ok(Json(ReservationWaitResult {
            session_ref: SessionRef::from(&resolved.info),
            status,
            reply,
            detail,
        }))
    }

    #[tool(
        description = "Start a new headless micromux session for a project (brings its services \
        up). Spawns `micromux serve` detached for the project's config and returns once the session \
        is reachable, which takes longer while the session first waits for a previous session's \
        cleanups; a no-op if one is already running for \
        that config, and a session that is still starting is reported with reachable=false \
        instead of being started twice. `path` is a project directory or a config file — omit \
        for the MCP server's directory. If another worktree's session binds the same ports, stop \
        it first with stop_session."
    )]
    async fn start_session(&self, args: Parameters<StartArgs>) -> ToolResult<StartSessionResult> {
        let Parameters(args) = args;
        let target = args
            .path
            .as_deref()
            .map_or_else(|| self.cwd.clone(), PathBuf::from);
        self.start_for_target(target).await.map(Json)
    }

    #[tool(
        description = "Read log entries after a cursor for incremental following. Returns the new \
        entries and a next_seq; pass next_seq as after_seq on the next call. If retention already \
        evicted unread entries, the response includes a gap object. Pass run_generation for a full \
        disk-backed retained run page; omit it for the bounded visible stream. For the visible \
        stream, omitting after_seq returns the latest tail; pass 0 to start at the first retained \
        visible entry. Supports the same raw/grep/exclude/grep_context/min_level/since/trace_id/format filters as get_logs; next_seq still \
        advances past filtered-out entries."
    )]
    async fn follow_logs(&self, args: Parameters<FollowArgs>) -> ToolResult<FollowLogsResult> {
        let Parameters(args) = args;
        let filters = LogFilters::from_args(&args.filters)?;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let response = send_request(
            &resolved.endpoint,
            Request::FollowLogs {
                service: args.service.clone(),
                run_generation: args.run_generation,
                after: args.after_seq,
            },
        )
        .await
        .map_err(error_data)?;
        let logs = service_result(&self.discovery, &args.service, convert::logs(response)).await?;
        // Cursor + gap are computed from the raw records (seq is per record), so `next_seq` advances
        // past filtered-out entries and following never re-fetches them.
        let next_seq = next_follow_cursor(&logs.lines, args.after_seq);
        let gap = follow_gap(
            &logs.lines,
            logs.first_retained_seq,
            args.after_seq,
            args.run_generation,
        );
        let entries = logproc::shape(&logs.lines, &filters.shape(args.filters.raw, None));
        Ok(Json(FollowLogsResult {
            service: args.service,
            run_generation: args.run_generation,
            entries,
            next_seq,
            gap,
            truncated: logs.truncated,
        }))
    }

    #[tool(
        description = "Follow current visible logs across all services with a per-service cursor \
        map. Pass `after` from log_cursors or from the previous follow_all_logs `next` value. \
        Returns entries merged by parsed service timestamp when present, otherwise micromux \
        ingestion timestamp, while preserving each service's cursor order. This is additive to \
        follow_logs; retained run paging stays single-service because run_generation and seq are \
        service-scoped. Supports the same raw/grep/exclude/grep_context/min_level/since/trace_id/format filters as \
        get_logs."
    )]
    async fn follow_all_logs(
        &self,
        args: Parameters<FollowAllArgs>,
    ) -> ToolResult<FollowAllLogsResult> {
        let Parameters(args) = args;
        let filters = LogFilters::from_args(&args.filters)?;
        let raw = args.filters.raw;
        let limit = args
            .limit
            .unwrap_or(DEFAULT_LOG_TAIL)
            .clamp(1, MAX_LOG_TAIL);
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let mut conn = SessionConn::connect(&resolved.endpoint)
            .await
            .map_err(error_data)?;
        let merged = follow_all_current_logs(&mut conn, &args.after, raw, &filters, limit)
            .await
            .map_err(error_data)?;
        Ok(Json(FollowAllLogsResult {
            config_path: resolved.info.config_path,
            entries: merged.entries,
            next: merged.next,
            gaps: merged.gaps,
            truncated: merged.truncated,
        }))
    }

    #[tool(
        description = "Wait until a matching log entry appears, then return the matching entries \
        and updated cursors. By default this starts at the current end of the log stream, making it \
        useful for 'perform an action, then wait for the backend log evidence'. Pass service=\"*\" \
        with `after` from log_cursors/follow_all_logs to wait across all services. Supports the \
        same raw/grep/exclude/grep_context/min_level/since/trace_id/format filters as get_logs."
    )]
    async fn wait_for_log(&self, args: Parameters<WaitLogArgs>) -> ToolResult<WaitForLogResult> {
        let Parameters(args) = args;
        let filters = LogFilters::from_args(&args.filters)?;
        let raw = args.filters.raw;
        let limit = args.limit.unwrap_or(20).clamp(1, MAX_LOG_TAIL);
        let timeout = Duration::from_secs(
            args.timeout_secs
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS)
                .min(MAX_WAIT_TIMEOUT_SECS),
        );
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let mut conn = SessionConn::connect(&resolved.endpoint)
            .await
            .map_err(error_data)?;
        let deadline = tokio::time::Instant::now() + timeout;

        if args.service == "*" {
            let mut cursors = if args.after.is_empty() {
                current_cursors(&mut conn).await.map_err(error_data)?
            } else {
                args.after
            };
            loop {
                let merged = follow_all_current_logs(&mut conn, &cursors, raw, &filters, limit)
                    .await
                    .map_err(error_data)?;
                if !merged.entries.is_empty() {
                    return Ok(Json(WaitForLogResult {
                        status: WaitForLogStatus::Matched,
                        service: "*".to_string(),
                        config_path: resolved.info.config_path,
                        entries: merged.entries,
                        next_seq: None,
                        next: merged.next,
                        truncated: merged.truncated,
                        waited_secs: None,
                        hint: None,
                    }));
                }
                cursors = merged.next;
                if tokio::time::Instant::now() >= deadline {
                    return Ok(Json(WaitForLogResult {
                        status: WaitForLogStatus::Timeout,
                        service: "*".to_string(),
                        config_path: resolved.info.config_path,
                        entries: Vec::new(),
                        next_seq: None,
                        next: cursors,
                        truncated: merged.truncated,
                        waited_secs: Some(timeout.as_secs()),
                        hint: Some("no matching log entry arrived before timeout_secs"),
                    }));
                }
                tokio::time::sleep(WAIT_LOG_POLL).await;
            }
        }

        let mut cursor = match args.after_seq {
            Some(cursor) => cursor,
            None => current_service_cursor(&mut conn, &args.service)
                .await
                .map_err(error_data)?,
        };
        loop {
            let response = conn
                .request(Request::FollowLogs {
                    service: args.service.clone(),
                    run_generation: None,
                    after: Some(cursor),
                })
                .await
                .map_err(error_data)?;
            let logs =
                service_result(&self.discovery, &args.service, convert::logs(response)).await?;
            let raw_next_seq = next_follow_cursor(&logs.lines, Some(cursor)).unwrap_or(cursor);
            let mut entries = logproc::shape(&logs.lines, &filters.shape(raw, None));
            if !entries.is_empty() {
                let (next_seq, truncated) =
                    truncate_wait_matches(&mut entries, raw_next_seq, logs.truncated, limit);
                return Ok(Json(WaitForLogResult {
                    status: WaitForLogStatus::Matched,
                    service: args.service,
                    config_path: resolved.info.config_path,
                    entries,
                    next_seq: Some(next_seq),
                    next: BTreeMap::new(),
                    truncated,
                    waited_secs: None,
                    hint: None,
                }));
            }
            cursor = raw_next_seq;
            if tokio::time::Instant::now() >= deadline {
                return Ok(Json(WaitForLogResult {
                    status: WaitForLogStatus::Timeout,
                    service: args.service,
                    config_path: resolved.info.config_path,
                    entries: Vec::new(),
                    next_seq: Some(cursor),
                    next: BTreeMap::new(),
                    truncated: logs.truncated,
                    waited_secs: Some(timeout.as_secs()),
                    hint: Some("no matching log entry arrived before timeout_secs"),
                }));
            }
            tokio::time::sleep(WAIT_LOG_POLL).await;
        }
    }

    #[tool(
        description = "Show a service's runtime snapshot and latest healthcheck attempt for its \
        current live run (command, result, and bounded output), plus the session config path."
    )]
    async fn get_health(&self, args: Parameters<ServiceArgs>) -> ToolResult<HealthResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let mut conn = SessionConn::connect(&resolved.endpoint)
            .await
            .map_err(error_data)?;
        let snapshot = service_result(
            &self.discovery,
            &args.service,
            service_snapshot(&mut conn, &args.service).await,
        )
        .await?;
        let latest_healthcheck = latest_health_for_snapshot(&mut conn, &snapshot)
            .await
            .map(bounded_attempt);
        Ok(Json(HealthResult {
            config_path: resolved.info.config_path,
            service: args.service,
            snapshot,
            latest_healthcheck,
        }))
    }

    #[tool(
        description = "Show a service's retained healthcheck attempt history for its current or \
        latest run, oldest first, with per-attempt bounded output. Use when the latest attempt \
        from get_health is not enough — e.g. to see whether a flapping probe fails the same way \
        every time."
    )]
    async fn get_health_history(
        &self,
        args: Parameters<ServiceArgs>,
    ) -> ToolResult<HealthHistoryResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let mut conn = SessionConn::connect(&resolved.endpoint)
            .await
            .map_err(error_data)?;
        // The snapshot fetch first: it enriches an unknown-service error with sibling-session
        // pointers and gives the caller run context for the attempts.
        let snapshot = service_result(
            &self.discovery,
            &args.service,
            service_snapshot(&mut conn, &args.service).await,
        )
        .await?;
        let attempts = service_result(
            &self.discovery,
            &args.service,
            health_history(&mut conn, &args.service).await,
        )
        .await?
        .into_iter()
        .map(bounded_attempt)
        .collect();
        Ok(Json(HealthHistoryResult {
            config_path: resolved.info.config_path,
            service: args.service,
            snapshot,
            attempts,
        }))
    }

    #[tool(
        description = "Return retained scheduler lifecycle events. Use after_seq for one service, \
        or pass service=\"*\" with the previous per-service `next` map as `after` to merge every \
        service's timeline. Events include dependency gating, spawn/exit, health transitions, \
        restart backoff, config reloads, and dynamic-service lifecycle changes."
    )]
    async fn get_service_events(
        &self,
        args: Parameters<ServiceEventsArgs>,
    ) -> ToolResult<ServiceEventsResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        if args.service == "*" {
            if args.after_seq.is_some() {
                return Err(ErrorData::invalid_params(
                    r#"after_seq is service-scoped; use the per-service after map with service="*""#,
                    None,
                ));
            }
            let limit = args
                .tail
                .unwrap_or(DEFAULT_EVENT_TAIL)
                .clamp(1, MAX_EVENT_TAIL);
            let tail_mode = args.after.is_none();
            let mut conn = SessionConn::connect(&resolved.endpoint)
                .await
                .map_err(error_data)?;
            let response = conn
                .request(Request::ListServices)
                .await
                .map_err(error_data)?;
            let services = convert::services(response).map_err(error_data)?;
            let mut pages = Vec::with_capacity(services.len());
            for service in services {
                let after_seq = args
                    .after
                    .as_ref()
                    .map(|cursors| cursors.get(&service.id).copied().unwrap_or(0));
                let response = conn
                    .request(Request::GetEvents {
                        service: service.id.clone(),
                        after: after_seq,
                        tail: Some(limit),
                    })
                    .await
                    .map_err(error_data)?;
                // A service evicted between ListServices and its GetEvents must not fail the
                // whole session-wide merge; skip it and let the survivors report.
                let (events, truncated) = match convert::events(response) {
                    Ok(page) => page,
                    Err(ToolError::Remote {
                        code: ErrorCode::UnknownService,
                        ..
                    }) => continue,
                    Err(err) => return Err(error_data(err)),
                };
                pages.push(ServiceEventPage {
                    service: service.id,
                    after_seq,
                    events,
                    truncated,
                });
            }
            let merged = merge_service_events(pages, limit, tail_mode);
            return Ok(Json(ServiceEventsResult::Session(
                SessionServiceEventsResult {
                    session_ref: SessionRef::from(&resolved.info),
                    service: args.service,
                    events: merged.events,
                    next: merged.next,
                    truncated: merged.truncated,
                },
            )));
        }
        if args.after.is_some() {
            return Err(ErrorData::invalid_params(
                r#"after is only valid with service="*"; use after_seq for one service"#,
                None,
            ));
        }
        let response = send_request(
            &resolved.endpoint,
            Request::GetEvents {
                service: args.service.clone(),
                after: args.after_seq,
                tail: args.tail,
            },
        )
        .await
        .map_err(error_data)?;
        let (events, truncated) =
            service_result(&self.discovery, &args.service, convert::events(response)).await?;
        let next_seq = events.last().map(|event| event.seq).or(args.after_seq);
        Ok(Json(ServiceEventsResult::Single(
            SingleServiceEventsResult {
                session_ref: SessionRef::from(&resolved.info),
                service: args.service,
                events,
                next_seq,
                truncated,
            },
        )))
    }

    #[tool(
        description = "Summarize services that need attention in one call. Returns exited, \
        starting/pending/stopping, or unhealthy services with their full state snapshot, current \
        live-run healthcheck output when applicable, recent lifecycle events, factual \
        supervisor-state signals, and a compact tail of likely-cause log lines."
    )]
    async fn diagnose(&self, args: Parameters<DiagnoseArgs>) -> ToolResult<DiagnoseResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let tail = args
            .tail_per_service
            .unwrap_or(DEFAULT_DIAGNOSE_TAIL)
            .clamp(1, MAX_DIAGNOSE_TAIL);
        let mut conn = SessionConn::connect(&resolved.endpoint)
            .await
            .map_err(error_data)?;
        let response = conn
            .request(Request::ListServices)
            .await
            .map_err(error_data)?;
        let services = convert::services(response).map_err(error_data)?;
        let mut diagnoses = Vec::new();
        for snapshot in services.into_iter().filter(service_needs_diagnosis) {
            diagnoses.push(
                diagnose_service(&mut conn, &self.discovery, snapshot, tail)
                    .await
                    .map_err(error_data)?,
            );
        }
        let session_selector = session_selector(&resolved.info);
        let disk_log_reads = resolved
            .info
            .capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.disk_log_reads);
        Ok(Json(DiagnoseResult {
            config_path: resolved.info.config_path,
            session: resolved.info.name,
            session_selector,
            disk_log_reads,
            services: diagnoses,
        }))
    }

    #[tool(
        description = "Wait until a service becomes healthy (or its run exits, or a timeout). \
        Pass after_generation (from restart_service/enable_service) to wait for the new run. A \
        disabled service fails immediately, and so does one blocked behind a dependency that \
        exited for good or is disabled or retired; the error names that dependency, its state, \
        and its exit code."
    )]
    async fn wait_for_healthy(&self, args: Parameters<WaitArgs>) -> ToolResult<WaitResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let timeout = Duration::from_secs(
            args.timeout_secs
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS)
                .min(MAX_WAIT_TIMEOUT_SECS),
        );
        let mut conn = SessionConn::connect(&resolved.endpoint)
            .await
            .map_err(error_data)?;
        let conclusion = match wait_for_health(
            &resolved.endpoint,
            &mut conn,
            &args.service,
            args.after_generation,
            timeout,
        )
        .await
        {
            Ok(conclusion) => conclusion,
            Err(err) => {
                return Err(error_data(
                    enrich_unknown_service(&self.discovery, &args.service, err).await,
                ));
            }
        };
        if let WaitConclusion::DependencyFailed { failure, .. } = conclusion {
            return Err(error_data(dependency_failed_error(&args.service, failure)));
        }
        Ok(Json(WaitResult::from_conclusion(
            args.service,
            timeout,
            &conclusion,
        )))
    }

    #[tool(
        description = "Wait for a service run to exit and return its exit code plus compact logs \
        produced after this call began. Intended for one-shot jobs; use wait_for_healthy for \
        servers. Pass after_generation to require a newer run. A disabled or retired service with \
        no qualifying run in flight, or one blocked behind a dependency that can no longer meet its \
        condition, fails immediately."
    )]
    async fn wait_for_exit(
        &self,
        args: Parameters<WaitForExitArgs>,
    ) -> ToolResult<WaitForExitResult> {
        let Parameters(args) = args;
        let resolved = self
            .discovery
            .resolve(&self.cwd, args.session)
            .await
            .map_err(error_data)?;
        let timeout = Duration::from_secs(
            args.timeout_secs
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS)
                .min(MAX_WAIT_TIMEOUT_SECS),
        );
        let log_limit = args
            .log_limit
            .unwrap_or(DEFAULT_RESTART_LOG_LIMIT)
            .clamp(1, MAX_RESTART_LOG_LIMIT);
        let mut conn = SessionConn::connect(&resolved.endpoint)
            .await
            .map_err(error_data)?;
        let cursor = service_result(
            &self.discovery,
            &args.service,
            current_service_cursor(&mut conn, &args.service).await,
        )
        .await?;
        let started = tokio::time::Instant::now();
        let waited = service_result(
            &self.discovery,
            &args.service,
            wait_for_snapshot(
                &resolved.endpoint,
                &mut conn,
                &args.service,
                timeout,
                |snapshot| wait::evaluate(snapshot, WaitFor::Exit, args.after_generation),
            )
            .await,
        )
        .await?;
        let (status, exit_code, snapshot) = match waited {
            SnapshotWait::Matched {
                snapshot,
                verdict: WaitVerdict::Exited(exit_code),
            } => (WaitForExitStatus::Exited, exit_code, snapshot),
            SnapshotWait::Matched {
                snapshot,
                verdict: WaitVerdict::Unavailable,
            } => {
                return Err(error_data(unavailable_error(
                    &args.service,
                    &snapshot,
                    || {
                        format!(
                            "service `{}` is disabled with no qualifying run in flight",
                            args.service
                        )
                    },
                )));
            }
            SnapshotWait::Matched {
                verdict: WaitVerdict::DependencyFailed(failure),
                ..
            } => {
                return Err(error_data(dependency_failed_error(&args.service, failure)));
            }
            SnapshotWait::Matched {
                snapshot,
                verdict: WaitVerdict::Idle,
            } => {
                return Err(error_data(idle_error(&args.service, &snapshot)));
            }
            SnapshotWait::Matched {
                verdict: WaitVerdict::Healthy | WaitVerdict::Completed,
                ..
            } => {
                return Err(error_data(ToolError::Unexpected(
                    "an exit wait resolved without an exit".to_string(),
                )));
            }
            SnapshotWait::Timeout(snapshot) => (WaitForExitStatus::Timeout, None, snapshot),
        };
        let (logs, logs_truncated) = service_result(
            &self.discovery,
            &args.service,
            compact_logs_since(&mut conn, &args.service, cursor, log_limit).await,
        )
        .await?;

        Ok(Json(WaitForExitResult {
            session_ref: SessionRef::from(&resolved.info),
            service: args.service,
            status,
            exit_code,
            run_generation: snapshot.run_generation,
            snapshot,
            logs_truncated,
            logs,
            waited_secs: started.elapsed().as_secs(),
        }))
    }

    #[tool(
        description = "Ensure a service is ready by composing session startup, explicit enabling, \
        and the generation-aware health wait. Every action taken is reported. An already-healthy \
        service returns immediately with no actions; an exit or timeout includes bounded failure \
        diagnosis. Starting a missing session requires the operator to enable session spawning. \
        Retired dynamic services must be revived with replace_dynamic_service. A job is ready once \
        it completed; a manual job that has not run is run."
    )]
    async fn ensure_service_ready(
        &self,
        args: Parameters<EnsureReadyArgs>,
    ) -> ToolResult<EnsureServiceReadyResult> {
        let Parameters(args) = args;
        let timeout = Duration::from_secs(
            args.timeout_secs
                .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS)
                .min(MAX_WAIT_TIMEOUT_SECS),
        );
        let log_limit = args
            .log_limit
            .unwrap_or(DEFAULT_DIAGNOSE_TAIL)
            .clamp(1, MAX_DIAGNOSE_TAIL);
        let mut actions = Vec::new();
        // Auto-start only without an explicit selector: with one, a NoSession must propagate, or
        // the tool could silently start and then drive a session for a different project than the
        // one the caller named.
        let explicit_selector = args.session.is_some();
        let resolution = match (args.session, &args.path) {
            (None, Some(path)) => self.discovery.resolve_project(Path::new(path)).await,
            (session, _) => self.discovery.resolve(&self.cwd, session).await,
        };
        let resolved = match resolution {
            Ok(resolved) => resolved,
            Err(ToolError::NoSession(diagnostics)) if explicit_selector => {
                return Err(error_data(ToolError::NoSession(diagnostics)));
            }
            Err(ToolError::NoSession(_)) => {
                let target = args
                    .path
                    .as_deref()
                    .map_or_else(|| self.cwd.clone(), PathBuf::from);
                let report = self.start_for_target(target).await?;
                // A start already in progress for this config has no session to wait on yet.
                if report.reachable == Some(false)
                    && let Some(reason) = &report.reason
                {
                    return Err(ErrorData::internal_error(reason.clone(), None));
                }
                let id = report.id.clone().ok_or_else(|| {
                    ErrorData::internal_error(
                        "start_session did not identify the reachable session",
                        None,
                    )
                })?;
                actions.push(EnsureAction {
                    kind: EnsureActionKind::StartedSession,
                    detail: if report.started {
                        "started the micromux session".to_string()
                    } else {
                        "found the session started concurrently".to_string()
                    },
                });
                self.discovery
                    .resolve(&self.cwd, Some(format!("hash:{id}")))
                    .await
                    .map_err(error_data)?
            }
            Err(err) => return Err(error_data(err)),
        };
        let mut conn = SessionConn::connect_identified(&resolved.endpoint, &self.cwd)
            .await
            .map_err(error_data)?;
        let mut snapshot = match service_snapshot(&mut conn, &args.service).await {
            Ok(snapshot) => snapshot,
            Err(err) => {
                return Err(error_data(
                    enrich_unknown_service(&self.discovery, &args.service, err).await,
                ));
            }
        };
        let ready = match wait::evaluate(&snapshot, WaitFor::Healthy, None) {
            Some(WaitVerdict::Healthy) => Some(WaitConclusion::Healthy(snapshot.clone())),
            Some(WaitVerdict::Completed) => Some(WaitConclusion::Completed(snapshot.clone())),
            _ => None,
        };
        if let Some(ready) = ready {
            return Ok(Json(EnsureServiceReadyResult {
                session_ref: SessionRef::from(&resolved.info),
                service: args.service.clone(),
                actions,
                outcome: WaitResult::from_conclusion(args.service, Duration::ZERO, &ready),
                snapshot,
                diagnosis: None,
            }));
        }
        if let Some(reason) = snapshot.retired {
            return Err(error_data(ToolError::InvalidState(
                retired_service_message(&args.service, reason),
            )));
        }
        let job = snapshot.kind == micromux::ServiceKind::Job;
        let after_generation = if snapshot.desired == Desired::Disabled {
            let response = conn
                .request(Request::Enable {
                    service: args.service.clone(),
                })
                .await
                .map_err(error_data)?;
            let acks = convert::accepted(response).map_err(error_data)?;
            let generation = acks
                .iter()
                .find(|ack| ack.service == args.service)
                .map(|ack| ack.observed_generation)
                .ok_or_else(|| {
                    ErrorData::internal_error(
                        format!("enable acknowledgement omitted service `{}`", args.service),
                        None,
                    )
                })?;
            actions.push(EnsureAction {
                kind: EnsureActionKind::EnabledService,
                detail: format!("enabled service from generation {generation}"),
            });
            if job {
                // Enabling a job does not start a run: it returns to its outcome, or is pending
                // again, which a manual job leaves to the request below.
                snapshot = service_snapshot(&mut conn, &args.service)
                    .await
                    .map_err(error_data)?;
                None
            } else {
                Some(generation)
            }
        } else {
            None
        };
        let after_generation = if snapshot.manual && snapshot.execution == Execution::Pending {
            // Naming a manual job that has not run asks for it to run.
            let response = conn
                .request(Request::Restart {
                    service: args.service.clone(),
                })
                .await
                .map_err(error_data)?;
            let generation = convert::accepted(response)
                .map_err(error_data)?
                .iter()
                .find(|ack| ack.service == args.service)
                .map(|ack| ack.observed_generation)
                .ok_or_else(|| {
                    ErrorData::internal_error(
                        format!("restart acknowledgement omitted service `{}`", args.service),
                        None,
                    )
                })?;
            actions.push(EnsureAction {
                kind: EnsureActionKind::RanJob,
                detail: format!("ran the manual job from generation {generation}"),
            });
            Some(generation)
        } else {
            after_generation
        };
        let conclusion = match wait_for_health(
            &resolved.endpoint,
            &mut conn,
            &args.service,
            after_generation,
            timeout,
        )
        .await
        {
            Ok(conclusion) => conclusion,
            Err(err) => {
                return Err(error_data(
                    enrich_unknown_service(&self.discovery, &args.service, err).await,
                ));
            }
        };
        snapshot = conclusion.snapshot().clone();
        let diagnosis = if conclusion.needs_diagnosis() {
            Some(
                service_result(
                    &self.discovery,
                    &args.service,
                    diagnose_service(&mut conn, &self.discovery, snapshot.clone(), log_limit).await,
                )
                .await?,
            )
        } else {
            None
        };
        actions.push(EnsureAction {
            kind: EnsureActionKind::Waited,
            detail: format!("waited for service readiness up to {}s", timeout.as_secs()),
        });
        Ok(Json(EnsureServiceReadyResult {
            session_ref: SessionRef::from(&resolved.info),
            service: args.service.clone(),
            actions,
            outcome: WaitResult::from_conclusion(args.service, timeout, &conclusion),
            snapshot,
            diagnosis,
        }))
    }
}

impl Default for McpServer {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for McpServer {
    // Defined here so `#[tool_handler]` does not generate it as an `async fn` that never awaits.
    // Listing tools is synchronous, so the returned future is ready immediately.
    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + MaybeSendFuture + '_ {
        let result = ListToolsResult::with_all_items(self.tool_router.list_all());
        // Emit the same cache hints as `#[tool_handler]`; only protocol 2026-07-28 and later
        // define them.
        let supports_cache_hints = context
            .protocol_version()
            .is_some_and(|version| version >= ProtocolVersion::V_2026_07_28);
        let result = if supports_cache_hints {
            result.with_ttl_ms(0).with_cache_scope(CacheScope::Public)
        } else {
            result
        };
        std::future::ready(Ok(result))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if let Some(message) = self
            .tool_router
            .get(&request.name)
            .and_then(|tool| unknown_arguments(tool, request.arguments.as_ref()))
        {
            return Ok(CallToolResult::error(vec![ContentBlock::text(message)]).into());
        }
        self.tool_router
            .call(ToolCallContext::new(self, request, context))
            .await
    }

    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.server_info = Implementation::from_build_env();
        info.server_info.name = "micromux".to_string();
        info.server_info.version = env!("CARGO_PKG_VERSION").to_string();
        let mut instructions = INSTRUCTIONS.to_string();
        if !self.allow_session_start {
            instructions.push_str(
                " This server does not permit process spawning: start_session is disabled unless \
                 the operator launches `micromux mcp --allow-session-start`.",
            );
        }
        info.instructions = Some(instructions);
        info
    }
}

/// Marks every tool's input schema as closed to other arguments, which [`unknown_arguments`]
/// enforces, so a client that validates against the schema rejects them before sending.
fn closed_schemas(mut router: ToolRouter<McpServer>) -> ToolRouter<McpServer> {
    for route in router.map.values_mut() {
        Arc::make_mut(&mut route.attr.input_schema).insert(
            "additionalProperties".to_string(),
            serde_json::Value::Bool(false),
        );
    }
    router
}

/// Deserializing a tool's arguments drops unknown fields, so without this check a misspelled
/// filter, such as `regex` for `grep`, would silently run the tool without it.
fn unknown_arguments(tool: &Tool, arguments: Option<&JsonObject>) -> Option<String> {
    let declared = tool
        .input_schema
        .get("properties")
        .and_then(serde_json::Value::as_object);
    let unknown = arguments?
        .keys()
        .filter(|name| !declared.is_some_and(|declared| declared.contains_key(*name)))
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>();
    if unknown.is_empty() {
        return None;
    }
    let accepted = declared
        .map(|declared| {
            declared
                .keys()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|accepted| !accepted.is_empty())
        .unwrap_or_else(|| "none".to_string());
    Some(format!(
        "`{}` does not accept the argument(s) {}; it accepts: {accepted}",
        tool.name,
        unknown.join(", ")
    ))
}

/// Compile an optional `grep` pattern, mapping a bad regex to an invalid-params error.
fn compile_grep(argument: &str, pattern: Option<&str>) -> Result<Option<Regex>, ErrorData> {
    pattern
        .map(|pattern| {
            if pattern.len() > GREP_PATTERN_MAX_BYTES {
                return Err(ErrorData::invalid_params(
                    format!(
                        "`{argument}` regex exceeds the {GREP_PATTERN_MAX_BYTES}-byte input limit"
                    ),
                    None,
                ));
            }
            // Look-around in `grep` is how agents try to drop lines, which `exclude` does.
            let hint = if argument == "grep" {
                "; to drop matching entries, pass a pattern as `exclude`"
            } else {
                ""
            };
            RegexBuilder::new(pattern)
                .size_limit(GREP_REGEX_SIZE_LIMIT)
                .dfa_size_limit(GREP_REGEX_SIZE_LIMIT)
                .build()
                .map_err(|err| {
                    ErrorData::invalid_params(
                        format!(
                            "invalid `{argument}` regex, which takes Rust `regex` syntax without \
                             look-around or backreferences{hint}: {err}"
                        ),
                        None,
                    )
                })
        })
        .transpose()
}

/// Parse an optional `min_level`, mapping an unknown level to an invalid-params error.
fn parse_min_level(level: Option<&str>) -> Result<Option<logproc::Level>, ErrorData> {
    level
        .map(|level| {
            logproc::Level::parse(level).ok_or_else(|| {
                ErrorData::invalid_params(
                    format!("unknown level `{level}` (use trace|debug|info|warn|error|fatal)"),
                    None,
                )
            })
        })
        .transpose()
}

fn parse_since(since: Option<&str>, since_unix_ms: Option<u64>) -> Result<Option<u64>, ErrorData> {
    match (since, since_unix_ms) {
        (None, None) => Ok(None),
        (None, Some(timestamp)) => Ok(Some(timestamp)),
        (Some(_), Some(_)) => Err(ErrorData::invalid_params(
            "pass either since or since_unix_ms, not both",
            None,
        )),
        (Some(raw), None) => parse_since_text(raw).map(Some),
    }
}

fn parse_since_text(raw: &str) -> Result<u64, ErrorData> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(ErrorData::invalid_params("since must not be empty", None));
    }
    if let Some(duration) = parse_relative_duration(raw) {
        return Ok(unix_now_ms().saturating_sub(duration_to_millis(duration)));
    }
    if let Ok(timestamp) = chrono::DateTime::parse_from_rfc3339(raw)
        && let Ok(ms) = u64::try_from(timestamp.timestamp_millis())
    {
        return Ok(ms);
    }
    if let Ok(number) = raw.parse::<u64>() {
        return Ok(user_timestamp_to_unix_ms(number));
    }
    Err(ErrorData::invalid_params(
        "since must be RFC3339, Unix seconds/ms/us/ns, or a relative duration like 30s, 2m, 1h, 500ms",
        None,
    ))
}

fn user_timestamp_to_unix_ms(value: u64) -> u64 {
    micromux::numeric_timestamp_to_unix_ms(value).unwrap_or_else(|| value.saturating_mul(1000))
}

fn parse_relative_duration(raw: &str) -> Option<Duration> {
    const UNITS: &[(&str, u64)] = &[("ms", 1), ("s", 1_000), ("m", 60_000), ("h", 3_600_000)];

    let raw = raw.trim();
    for (suffix, multiplier) in UNITS {
        let Some(number) = raw.strip_suffix(suffix) else {
            continue;
        };
        let value = number.trim().parse::<u64>().ok()?;
        return Some(Duration::from_millis(value.checked_mul(*multiplier)?));
    }
    None
}

fn duration_to_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn unix_now_ms() -> u64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    duration_to_millis(duration)
}

fn error_data(err: ToolError) -> ErrorData {
    match err {
        ToolError::NoSession(details) => {
            let message = format!("no session: {}", details.summary);
            let data = serde_json::to_value(details).ok();
            ErrorData::invalid_params(message, data)
        }
        ToolError::Ambiguous(message) => {
            ErrorData::invalid_params(format!("ambiguous selector: {message}"), None)
        }
        ToolError::Busy(message) => {
            ErrorData::internal_error(format!("session busy: {message}"), None)
        }
        ToolError::InvalidState(message) => {
            ErrorData::invalid_params(format!("invalid state: {message}"), None)
        }
        ToolError::DependencyFailed { message, failure } => ErrorData::invalid_params(
            format!("dependency failed: {message}"),
            serde_json::to_value(failure).ok(),
        ),
        ToolError::ConfigReload(message) => {
            ErrorData::invalid_params(format!("config reload failed: {message}"), None)
        }
        ToolError::Unsupported => ErrorData::internal_error(
            "UnsupportedPlatform: the micromux control plane is not supported on this platform",
            None,
        ),
        ToolError::Remote { code, message } => {
            ErrorData::invalid_params(format!("{code:?}: {message}"), None)
        }
        ToolError::Control(err) => ErrorData::internal_error(err.to_string(), None),
        ToolError::Unexpected(message) => ErrorData::internal_error(message, None),
    }
}

/// Serve the MCP server over stdio (JSON-RPC), blocking until the client disconnects.
///
/// # Errors
///
/// Returns an error if the stdio transport fails to initialize or the service loop errors.
pub async fn serve_stdio(
    allow_session_start: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let server = McpServer::with_session_start(allow_session_start);
    let service = server.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}

/// Waits for the session `spawned` to become reachable, and reports it, or why it did not.
///
/// The child gets [`START_READY_TIMEOUT`], and more while it reports waiting for a previous
/// session's cleanups, for as long as that wait is bounded.
/// A child that exits gets only a short grace for a concurrent start to come up, unless it exited
/// because another session for the config is already starting: that session gets an ordinary
/// start, and is reported as still starting rather than stopped when it takes longer.
/// A child that is still running when the time is up is stopped, so it cannot hold the session's
/// ports unseen.
async fn await_spawned_session(
    spawned: tools::sessions::SpawnedServe,
    endpoints: &[ControlEndpoint],
    config_path: &Path,
) -> Result<StartSessionResult, ErrorData> {
    let mut child = spawned.child;
    let stderr_path = spawned.stderr_path;
    let spawned_at = tokio::time::Instant::now();
    let mut deadline = spawned_at + START_READY_TIMEOUT;
    let mut child_exit: Option<std::process::ExitStatus> = None;
    let mut previous_cleanup_waits = 0;
    let mut already_starting: Option<String> = None;
    loop {
        // Observe early exit before deciding whether an answering session is ours; after the
        // child is reaped, its pid is no longer a trustworthy ownership signal.
        if child_exit.is_none()
            && let Ok(Some(status)) = child.try_wait()
        {
            child_exit = Some(status);
            already_starting = ReportedStart::read(&stderr_path).already_starting;
            deadline = if already_starting.is_some() {
                tokio::time::Instant::now() + START_READY_TIMEOUT
            } else {
                deadline.min(tokio::time::Instant::now() + CHILD_EXIT_GRACE)
            };
        }
        let child_pid = child_exit.is_none().then(|| child.id()).flatten();
        match reachable_session_for_start(endpoints, config_path, child_pid).await {
            Ok(Some((started, info))) => {
                // Reachable. Report `started` only when the answering process is the child this
                // call spawned; otherwise a concurrent start won the endpoint lock. If our child
                // is still around in that case, stop it so a duplicate session cannot linger.
                if !started && child_exit.is_none() {
                    let _ = child.kill().await;
                }
                remove_captured_stderr(&stderr_path);
                return Ok(start_session_report(&info, started));
            }
            Ok(None) => {}
            Err(err) => {
                // A discovery error (e.g. an ambiguous selector) is caller-actionable and has
                // nothing to do with the child's stderr; keep the typed error.
                if child_exit.is_none() {
                    let _ = child.kill().await;
                }
                remove_captured_stderr(&stderr_path);
                return Err(error_data(err));
            }
        }
        // A session that waits for a previous session's cleanups is still starting, for as long
        // as that wait is bounded.
        // Checking right before the deadline also catches a wait announced during the probe.
        if child_exit.is_none() {
            let reported = ReportedStart::read(&stderr_path);
            let now = tokio::time::Instant::now();
            // A cleanup that starts later can move the end of that wait out, which the session
            // reports again.
            if reported.previous_cleanup_waits.len() > previous_cleanup_waits
                && let Some(bound) = reported.previous_cleanup_waits.last()
            {
                previous_cleanup_waits = reported.previous_cleanup_waits.len();
                deadline = deadline.max(now + *bound + START_READY_TIMEOUT);
            }
        }
        if tokio::time::Instant::now() >= deadline {
            if child_exit.is_none() {
                // Still running but never bound — don't leak a session that may hold the ports.
                let _ = child.kill().await;
            }
            if let Some(error) = already_starting {
                remove_captured_stderr(&stderr_path);
                return still_starting(&error, config_path);
            }
            let base = match child_exit {
                Some(status) => format!(
                    "`micromux serve` for {} exited ({status}) before becoming reachable",
                    config_path.display(),
                ),
                None => format!(
                    "`micromux serve` for {} did not become reachable within {}s and was stopped",
                    config_path.display(),
                    spawned_at.elapsed().as_secs(),
                ),
            };
            return Err(ErrorData::internal_error(
                start_failure_message(&base, &stderr_path),
                None,
            ));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// Reports the session that kept a spawned one from starting, as the spawned one's `error` names
/// it, once it did not become reachable within an ordinary start.
///
/// Another start for this config is in progress; it is not ours to stop.
fn still_starting(error: &str, config_path: &Path) -> Result<StartSessionResult, ErrorData> {
    let pid = already_starting_pid(error);
    if !holder_may_run(pid) {
        return Err(ErrorData::internal_error(
            format!("{error}; that session exited before it became reachable"),
            None,
        ));
    }
    Ok(StartSessionResult {
        started: false,
        already_running: Some(true),
        reachable: Some(false),
        config_path: config_path.display().to_string(),
        session: None,
        id: None,
        pid,
        endpoint: None,
        reason: Some(format!(
            "{error}; it has not become reachable within {}s: it is still starting, so call \
             start_session again to check on it, or it runs without a control plane, such as a \
             TUI started with `--no-control`",
            START_READY_TIMEOUT.as_secs()
        )),
        urls: None,
    })
}

#[cfg(test)]
mod tests;
