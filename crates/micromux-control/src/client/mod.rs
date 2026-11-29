//! The control client used by `micromux ctl` and the MCP proxy.
//!
//! Endpoint probing skips sockets that refuse a connection (dead), and removes those no session
//! owns.
//! It surfaces busy or incompatible endpoints and never prunes them.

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

use futures::future;

use crate::endpoint::ControlEndpoint;
use crate::protocol::{
    PROTOCOL_VERSION, ProtocolVersion, Request, Response, SessionInfo,
    supports_versioned_subscriptions,
};
use crate::{ControlError, PROBE_TIMEOUT, REQUEST_TIMEOUT};

/// A connected control client.
pub struct Client {
    conn: platform::Connection,
}

/// A streaming subscription to liveness-only session changes.
pub struct Subscription {
    conn: platform::Connection,
    read_timeout: Option<std::time::Duration>,
}

/// Probe result for one concrete endpoint.
#[derive(Debug, Clone)]
pub struct EndpointProbe {
    /// The endpoint that was probed.
    pub endpoint: ControlEndpoint,
    /// What happened when it was probed.
    pub result: EndpointProbeResult,
}

/// The outcome of probing one endpoint.
#[derive(Debug, Clone)]
pub enum EndpointProbeResult {
    /// The endpoint answered `Describe`.
    Session(Box<SessionInfo>),
    /// Nothing live answered on this endpoint.
    Absent(String),
    /// The endpoint answered `Describe`, but its protocol version is incompatible.
    ProtocolMismatch {
        /// The peer's protocol version.
        peer: ProtocolVersion,
        /// Our protocol version.
        ours: ProtocolVersion,
    },
    /// Something was listening, but it was busy or unusable.
    Unreachable(String),
}

/// Return every probe that answered `Describe`, preserving probe order.
#[must_use]
pub fn answering_session_probes(probes: &[EndpointProbe]) -> Vec<(ControlEndpoint, SessionInfo)> {
    probes
        .iter()
        .filter_map(|probe| match &probe.result {
            EndpointProbeResult::Session(info) => Some((probe.endpoint.clone(), (**info).clone())),
            EndpointProbeResult::Absent(_)
            | EndpointProbeResult::ProtocolMismatch { .. }
            | EndpointProbeResult::Unreachable(_) => None,
        })
        .collect()
}

/// Return answering sessions deduped by the session start token, preserving first-seen order.
#[must_use]
pub fn unique_answering_session_probes(
    probes: &[EndpointProbe],
) -> Vec<(ControlEndpoint, SessionInfo)> {
    let mut sessions = Vec::<(ControlEndpoint, SessionInfo)>::new();
    for (endpoint, info) in answering_session_probes(probes) {
        if !sessions
            .iter()
            .any(|(_, existing)| existing.is_same_instance(&info))
        {
            sessions.push((endpoint, info));
        }
    }
    sessions
}

/// A connection for mutations, with the session that answered on it.
pub struct IdentifiedConnection {
    /// The connection, which names the project the client works in when the session
    /// understands it.
    pub client: Client,
    /// The session's description, read on this connection.
    pub session: SessionInfo,
}

/// Connects to `endpoint` for mutations, see [`Client::describe_identified`].
///
/// # Errors
///
/// Returns the errors of [`Client::connect`] and [`Client::describe_identified`].
pub async fn connect_identified(
    endpoint: &ControlEndpoint,
    cwd: &Path,
) -> Result<IdentifiedConnection, ControlError> {
    let mut client = Client::connect(endpoint).await?;
    let session = client.describe_identified(cwd).await?;
    Ok(IdentifiedConnection { client, session })
}

impl Client {
    /// Readies this connection for mutations: describes the session on it, then names the
    /// project the client works in on it, and returns the description.
    ///
    /// The project is the config found at or above `cwd`, as `micromux ctl` resolves it without
    /// `-c`, whichever session the connection reaches.
    /// The session lets only a client of its own project control its services that need a
    /// resource.
    /// Nothing is named when no config is found; the session then treats the client as unknown.
    ///
    /// # Errors
    ///
    /// Returns a transport error, [`ControlError::ProtocolMismatch`] for an incompatible session,
    /// or [`ControlError::Unexpected`] when the session refuses the project.
    pub async fn describe_identified(&mut self, cwd: &Path) -> Result<SessionInfo, ControlError> {
        let session = self.describe().await?;
        if let Some(config_path) = crate::select::config_for_target(cwd).await {
            let project = crate::endpoint::endpoint_hash(&config_path);
            match self.request(Request::Identify { project }).await? {
                Response::Identified => {}
                other => return Err(ControlError::Unexpected(format!("{other:?}"))),
            }
        }
        Ok(session)
    }

    /// Connect to a control endpoint.
    ///
    /// # Errors
    ///
    /// Returns [`ControlError::Io`] if the endpoint refuses the connection (dead session) or
    /// [`ControlError::Unsupported`] on a platform without a transport.
    pub async fn connect(endpoint: &ControlEndpoint) -> Result<Self, ControlError> {
        Ok(Self {
            conn: platform::Connection::open(endpoint).await?,
        })
    }

    /// Send one request and await one response, bounded by [`REQUEST_TIMEOUT`].
    ///
    /// # Errors
    ///
    /// Returns [`ControlError::Timeout`] if the peer does not reply in time, [`ControlError::Closed`]
    /// if the connection ends first, or an I/O/serialization error.
    pub async fn request(&mut self, request: Request) -> Result<Response, ControlError> {
        self.conn.send(&request).await?;
        let read = tokio::time::timeout(REQUEST_TIMEOUT, self.conn.recv())
            .await
            .map_err(|_| ControlError::Timeout)?;
        match read? {
            Some(response) => Ok(response),
            None => Err(ControlError::Closed),
        }
    }

    /// Subscribe to liveness-only [`micromux::SessionChange`] notifications from an endpoint.
    ///
    /// # Errors
    ///
    /// Returns a transport/protocol error if the endpoint cannot be reached or rejects the
    /// subscription.
    pub async fn subscribe(endpoint: &ControlEndpoint) -> Result<Subscription, ControlError> {
        Self::subscribe_request(endpoint, Request::Subscribe, None).await
    }

    /// Subscribe using capabilities supported by a previously described peer.
    ///
    /// Clients send the legacy request to a peer of another major line, which may not know the
    /// versioned one.
    ///
    /// # Errors
    ///
    /// Returns a transport/protocol error if the endpoint cannot be reached or rejects the
    /// subscription.
    pub async fn subscribe_for_version(
        endpoint: &ControlEndpoint,
        peer: ProtocolVersion,
    ) -> Result<Subscription, ControlError> {
        let version_aware = supports_versioned_subscriptions(peer);
        let request = if version_aware {
            Request::SubscribeWithVersion {
                protocol_version: PROTOCOL_VERSION,
            }
        } else {
            Request::Subscribe
        };
        let read_timeout = version_aware.then_some(crate::SUBSCRIPTION_READ_TIMEOUT);
        Self::subscribe_request(endpoint, request, read_timeout).await
    }

    async fn subscribe_request(
        endpoint: &ControlEndpoint,
        request: Request,
        read_timeout: Option<std::time::Duration>,
    ) -> Result<Subscription, ControlError> {
        let mut conn = platform::Connection::open(endpoint).await?;
        conn.send(&request).await?;
        Ok(Subscription { conn, read_timeout })
    }

    /// Fetch and compatibility-check the session identity.
    ///
    /// # Errors
    ///
    /// Returns [`ControlError::ProtocolMismatch`] on an incompatible major version, or
    /// [`ControlError::Unexpected`] if the peer replies with something other than a description.
    pub async fn describe(&mut self) -> Result<SessionInfo, ControlError> {
        match self.request(Request::Describe).await? {
            Response::Description(info) => {
                if PROTOCOL_VERSION.is_compatible_with(info.protocol_version) {
                    Ok(info)
                } else {
                    Err(ControlError::ProtocolMismatch {
                        peer: info.protocol_version,
                        ours: PROTOCOL_VERSION,
                    })
                }
            }
            other => Err(ControlError::Unexpected(format!("{other:?}"))),
        }
    }

    /// Fetch retained healthcheck attempts in oldest-first order.
    ///
    /// # Errors
    ///
    /// Returns a transport error if the request fails, or [`ControlError::Unexpected`] if the peer
    /// returns a typed rejection or a response for another request.
    pub async fn health_history(
        &mut self,
        service: &str,
    ) -> Result<Vec<micromux::HealthAttempt>, ControlError> {
        match self
            .request(Request::GetHealthHistory {
                service: service.to_string(),
            })
            .await?
        {
            Response::HealthHistory { attempts } => Ok(attempts),
            other => Err(ControlError::Unexpected(format!("{other:?}"))),
        }
    }
}

impl Subscription {
    /// Receive the next change notification, or `Ok(None)` if the session closed the stream.
    ///
    /// # Errors
    ///
    /// Returns [`ControlError::Timeout`] when a version-aware subscription receives no frame before
    /// its liveness deadline, or a transport/protocol error if the stream is malformed.
    pub async fn recv(&mut self) -> Result<Option<micromux::SessionChange>, ControlError> {
        let response = if let Some(timeout) = self.read_timeout {
            tokio::time::timeout(timeout, self.conn.recv())
                .await
                .map_err(|_| ControlError::Timeout)??
        } else {
            self.conn.recv().await?
        };
        match response {
            Some(Response::Change(change)) => Ok(Some(change)),
            Some(Response::Error { code, message }) => Err(ControlError::Unexpected(format!(
                "subscription error {code:?}: {message}"
            ))),
            Some(other) => Err(ControlError::Unexpected(format!("{other:?}"))),
            None => Ok(None),
        }
    }
}

/// Probe every socket endpoint in one runtime directory.
///
/// Hard-dead endpoints are included as [`EndpointProbeResult::Absent`] instead of being dropped, so
/// callers can surface detailed discovery diagnostics.
///
/// # Errors
///
/// Returns [`ControlError::Unsupported`] on platforms without a concrete control transport.
pub async fn probe_runtime_dir(runtime_dir: &Path) -> Result<Vec<EndpointProbe>, ControlError> {
    probe_runtime_dirs(&[runtime_dir.to_path_buf()]).await
}

/// Probe every socket endpoint across runtime directories in one concurrent batch.
///
/// # Errors
///
/// Returns [`ControlError::Unsupported`] on platforms without a concrete control transport.
pub async fn probe_runtime_dirs(
    runtime_dirs: &[PathBuf],
) -> Result<Vec<EndpointProbe>, ControlError> {
    let endpoints = platform::runtime_dir_endpoints(runtime_dirs)?;
    Ok(probe_endpoints(&endpoints).await)
}

/// Probe known endpoints in order.
pub async fn probe_endpoints(endpoints: &[ControlEndpoint]) -> Vec<EndpointProbe> {
    future::join_all(endpoints.iter().map(probe_endpoint)).await
}

/// Probe one known endpoint.
pub async fn probe_endpoint(endpoint: &ControlEndpoint) -> EndpointProbe {
    enum ProbeError {
        Connect(ControlError),
        Describe(ControlError),
    }

    let outcome = tokio::time::timeout(PROBE_TIMEOUT, async {
        let mut client = Client::connect(endpoint)
            .await
            .map_err(ProbeError::Connect)?;
        client.describe().await.map_err(ProbeError::Describe)
    })
    .await;
    match outcome {
        Err(_) => EndpointProbe {
            endpoint: endpoint.clone(),
            result: EndpointProbeResult::Unreachable("probe timed out".to_string()),
        },
        Ok(Ok(info)) => EndpointProbe {
            endpoint: endpoint.clone(),
            result: EndpointProbeResult::Session(Box::new(info)),
        },
        Ok(Err(ProbeError::Describe(ControlError::ProtocolMismatch { peer, ours }))) => {
            EndpointProbe {
                endpoint: endpoint.clone(),
                result: EndpointProbeResult::ProtocolMismatch { peer, ours },
            }
        }
        Ok(Err(ProbeError::Connect(ControlError::Io(err))))
            if is_hard_connection_error(&err) || !platform::endpoint_path_is_socket(endpoint) =>
        {
            EndpointProbe {
                endpoint: endpoint.clone(),
                result: EndpointProbeResult::Absent(absent_after_connect(endpoint, &err)),
            }
        }
        Ok(Err(ProbeError::Describe(ControlError::Io(err)))) if is_hard_connection_error(&err) => {
            EndpointProbe {
                endpoint: endpoint.clone(),
                result: EndpointProbeResult::Absent(format!("describe: {err}")),
            }
        }
        Ok(Err(ProbeError::Describe(ControlError::Closed))) => EndpointProbe {
            endpoint: endpoint.clone(),
            result: EndpointProbeResult::Unreachable("closed before Describe".to_string()),
        },
        Ok(Err(ProbeError::Connect(err) | ProbeError::Describe(err))) => EndpointProbe {
            endpoint: endpoint.clone(),
            result: EndpointProbeResult::Unreachable(err.to_string()),
        },
    }
}

/// Describes an endpoint that nothing listens on, after pruning it when it is proven dead.
///
/// A socket or file left behind by a crashed session is removed once its ownership lock shows
/// that no session owns it; see [`crate::server::prune_dead_socket`].
fn absent_after_connect(endpoint: &ControlEndpoint, err: &std::io::Error) -> String {
    let reason = format!("connect: {err}");
    let ControlEndpoint::Unix(path) = endpoint else {
        return reason;
    };
    // A missing path leaves nothing to remove, and taking its lock would create a lock file.
    if err.kind() == std::io::ErrorKind::NotFound {
        return reason;
    }
    match crate::server::prune_dead_socket(path) {
        Ok(true) => format!("{reason}; removed the dead endpoint"),
        Ok(false) => reason,
        Err(prune) => {
            tracing::debug!(%prune, path = %path.display(), "cannot prune a dead endpoint");
            reason
        }
    }
}

fn is_hard_connection_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;
    use std::path::PathBuf;

    fn session(id: &str, pid: u32, start_time: u64, name: &str) -> SessionInfo {
        SessionInfo {
            session: None,
            protocol_version: PROTOCOL_VERSION,
            id: id.to_string(),
            pid,
            start_time,
            name: name.to_string(),
            working_dir: ".".to_string(),
            config_path: "/project/micromux.yaml".to_string(),
            services: Vec::new(),
            services_truncated: false,
            reservations_truncated: false,
            micromux_version: env!("CARGO_PKG_VERSION").to_string(),
            capabilities: None,
        }
    }

    #[test]
    fn unique_answering_session_probes_dedupes_aliases() {
        let first = session("aaa", 42, 100, "first");
        let alias = session("aaa", 42, 100, "alias");
        let second = session("bbb", 43, 101, "second");
        let probes = vec![
            EndpointProbe {
                endpoint: ControlEndpoint::Unix(PathBuf::from("/first.sock")),
                result: EndpointProbeResult::Session(Box::new(first)),
            },
            EndpointProbe {
                endpoint: ControlEndpoint::Unix(PathBuf::from("/alias.sock")),
                result: EndpointProbeResult::Session(Box::new(alias)),
            },
            EndpointProbe {
                endpoint: ControlEndpoint::Unix(PathBuf::from("/second.sock")),
                result: EndpointProbeResult::Session(Box::new(second)),
            },
        ];

        let sessions = unique_answering_session_probes(&probes);

        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].1.name, "first");
        assert_eq!(sessions[1].1.name, "second");
    }
}
