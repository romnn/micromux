//! The micromux control plane: a per-session local control endpoint and its wire protocol.
//!
//! The session binds a Unix domain socket (Unix/macOS) keyed by a hash of its canonical config
//! path; clients — the `micromux ctl` CLI and the MCP proxy — connect, speak newline-delimited JSON
//! ([`Request`]/[`Response`]), and probe local endpoint paths, removing only the stale sockets no
//! session owns.
//! The core knows nothing about any of this; the server is driven by a
//! [`micromux::SessionModelReader`] (reads), a [`micromux::ServiceControl`] (mutations and the
//! environment read), and optionally a [`micromux::TerminalControl`] (PTY input and resizes from
//! attached TUIs), so it can observe and command but never mutate the model directly.

mod client;
mod endpoint;
mod protocol;
mod select;
mod server;
pub mod wait;

cfg_select! {
    unix => {
        mod framing;

        pub use endpoint::coordination_dir;
        pub use server::{claim_project_at, hold_unclaimed_project_at};
    }
    _ => {}
}

use std::time::Duration;

use tokio_util::codec::LinesCodecError;

pub use client::{
    Client, EndpointProbe, EndpointProbeResult, IdentifiedConnection, Subscription,
    answering_session_probes, connect_identified, probe_endpoint, probe_endpoints,
    probe_runtime_dir, probe_runtime_dirs, unique_answering_session_probes,
};
pub use endpoint::{
    CanonicalConfigPath, ControlEndpoint, RuntimeDirStatus, coordination_dir_in, endpoint_for,
    endpoint_from_hash, endpoint_hash, runtime_dir, runtime_dir_in, runtime_dir_statuses,
    transport_supported, usable_runtime_dirs,
};
pub use micromux::{
    DynamicServiceAck, ReconcileAction, ReconcileActionKind, ReconcileReceipt, ResolvedEnvironment,
};
pub use protocol::{
    DiskLogReadHealth, DynamicServicesCaps, ErrorCode, InputBytes, MAX_REMOTE_PASTE_BYTES,
    PROTOCOL_VERSION, ProtocolVersion, Request, Response, ServiceBrief, SessionCapabilities,
    SessionInfo,
};
pub use select::{
    AmbiguousSelection, LISTED_ABSENT_PROBES, ProbeReport, ResolvedSession, RuntimeDirDetail,
    SelectError, SessionSelector, SocketProbeDetail, SocketProbeDetails, SocketProbeStatus,
    config_for_target, probe_detail, resolve_selector, resolve_selector_in_runtime_dirs,
    resolve_selector_with_statuses, session_config_path_is_under, session_matches_config_path,
};
pub use server::{
    ClaimError, ControlServer, EndpointGuard, ProjectClaim, SESSION_ALREADY_STARTING,
    SessionIdentity, UnclaimedProject, bind, bind_project, claim_project, endpoint_owner_lock_held,
    hold_unclaimed_project,
};

/// Maximum size of a single protocol frame. Oversized frames are rejected, not buffered, so a
/// broken peer cannot pin memory.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// How long a client waits for a single response before giving up.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How long discovery probes wait before classifying an endpoint as busy/unreachable.
///
/// This is intentionally shorter than [`REQUEST_TIMEOUT`]: discovery scans multiple endpoints and
/// a slow probe should not stall selection. Timed-out endpoints are reported, never pruned.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a request/response connection may sit idle before it is closed.
///
/// Version-aware subscriptions use a shorter heartbeat interval instead.
pub const IDLE_TIMEOUT: Duration = Duration::from_mins(5);

/// How often compatible subscription peers exchange a liveness notification while idle.
pub const SUBSCRIPTION_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// How long a version-aware client waits without a subscription frame before reconnecting.
pub const SUBSCRIPTION_READ_TIMEOUT: Duration = Duration::from_secs(75);

/// Errors produced by the control plane.
#[derive(thiserror::Error, Debug)]
pub enum ControlError {
    /// An I/O error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A JSON (de)serialization error.
    #[error("control protocol serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    /// The control plane is not supported on this platform.
    #[error("the control plane is not supported on this platform")]
    Unsupported,
    /// The connection was closed before a response arrived.
    #[error("control connection closed")]
    Closed,
    /// A frame exceeded [`MAX_FRAME_BYTES`].
    #[error("control protocol frame exceeded the maximum size")]
    FrameTooLarge,
    /// A request timed out.
    #[error("control request timed out")]
    Timeout,
    /// The peer speaks an incompatible protocol version.
    #[error("control protocol version mismatch: peer={peer}, ours={ours}")]
    ProtocolMismatch {
        /// The peer's protocol version.
        peer: ProtocolVersion,
        /// Our protocol version.
        ours: ProtocolVersion,
    },
    /// The peer sent a response that did not match the request.
    #[error("unexpected control response: {0}")]
    Unexpected(String),
    /// The session refused the request; carries its message.
    #[error("{0}")]
    Refused(String),
}

impl From<LinesCodecError> for ControlError {
    fn from(err: LinesCodecError) -> Self {
        match err {
            LinesCodecError::MaxLineLengthExceeded => Self::FrameTooLarge,
            LinesCodecError::Io(err) => Self::Io(err),
        }
    }
}
