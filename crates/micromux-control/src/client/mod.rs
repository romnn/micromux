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

use crate::ControlError;
use crate::endpoint::ControlEndpoint;
use crate::protocol::{
    PROTOCOL_VERSION, ProtocolVersion, Request, Response, SessionInfo,
    supports_versioned_subscriptions,
};

pub use platform::{Client, Subscription};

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
    /// Nothing is named when no config is found or the search fails; the session then treats the
    /// client as unknown.
    ///
    /// # Errors
    ///
    /// Returns a transport error, [`ControlError::ProtocolMismatch`] for an incompatible session,
    /// or [`ControlError::Unexpected`] when the session refuses the project.
    pub async fn describe_identified(&mut self, cwd: &Path) -> Result<SessionInfo, ControlError> {
        let session = self.describe().await?;
        let config_path = crate::select::config_for_target(cwd)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "cannot find this client's project");
                None
            });
        if let Some(config_path) = config_path {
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
        Self::open(endpoint).await
    }

    /// Send one request and await one response, bounded by [`REQUEST_TIMEOUT`].
    ///
    /// [`REQUEST_TIMEOUT`]: crate::REQUEST_TIMEOUT
    ///
    /// # Errors
    ///
    /// Returns [`ControlError::Timeout`] if the peer does not reply in time, [`ControlError::Closed`]
    /// if the connection ends first, or an I/O/serialization error.
    pub async fn request(&mut self, request: Request) -> Result<Response, ControlError> {
        self.exchange(request).await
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
        match self.next_response().await? {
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
    platform::probe_runtime_dirs(runtime_dirs).await
}

/// Probe known endpoints in order.
pub async fn probe_endpoints(endpoints: &[ControlEndpoint]) -> Vec<EndpointProbe> {
    future::join_all(endpoints.iter().map(probe_endpoint)).await
}

/// Probe one known endpoint.
///
/// On a platform without a control transport, the endpoint is reported unreachable at once.
pub async fn probe_endpoint(endpoint: &ControlEndpoint) -> EndpointProbe {
    platform::probe_endpoint(endpoint).await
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
