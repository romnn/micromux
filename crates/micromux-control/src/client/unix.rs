//! Connecting to sessions over Unix domain sockets, and finding and probing their sockets.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::UnixStream;

use super::{EndpointProbe, EndpointProbeResult};
use crate::endpoint::ControlEndpoint;
use crate::framing::{Framing, framed, read_message, write_message};
use crate::protocol::{Request, Response};
use crate::{ControlError, PROBE_TIMEOUT, REQUEST_TIMEOUT};

/// A connected control client.
pub struct Client {
    conn: Framing<UnixStream>,
}

/// A streaming subscription to liveness-only session changes.
pub struct Subscription {
    conn: Framing<UnixStream>,
    read_timeout: Option<Duration>,
}

impl Client {
    pub(super) async fn open(endpoint: &ControlEndpoint) -> Result<Self, ControlError> {
        Ok(Self {
            conn: connect(endpoint).await?,
        })
    }

    pub(super) async fn exchange(&mut self, request: Request) -> Result<Response, ControlError> {
        write_message(&mut self.conn, &request).await?;
        let read =
            tokio::time::timeout(REQUEST_TIMEOUT, read_message::<_, Response>(&mut self.conn))
                .await
                .map_err(|_| ControlError::Timeout)?;
        match read? {
            Some(response) => Ok(response),
            None => Err(ControlError::Closed),
        }
    }

    pub(super) async fn subscribe_request(
        endpoint: &ControlEndpoint,
        request: Request,
        read_timeout: Option<Duration>,
    ) -> Result<Subscription, ControlError> {
        let mut conn = connect(endpoint).await?;
        write_message(&mut conn, &request).await?;
        Ok(Subscription { conn, read_timeout })
    }
}

impl Subscription {
    /// The next frame, bounded by the liveness deadline of a version-aware subscription.
    pub(super) async fn next_response(&mut self) -> Result<Option<Response>, ControlError> {
        if let Some(timeout) = self.read_timeout {
            tokio::time::timeout(timeout, read_message::<_, Response>(&mut self.conn))
                .await
                .map_err(|_| ControlError::Timeout)?
        } else {
            read_message::<_, Response>(&mut self.conn).await
        }
    }
}

/// Connects to the socket of `endpoint`, bounded by [`REQUEST_TIMEOUT`].
async fn connect(endpoint: &ControlEndpoint) -> Result<Framing<UnixStream>, ControlError> {
    let ControlEndpoint::Unix(path) = endpoint else {
        return Err(ControlError::Unsupported);
    };
    let stream = tokio::time::timeout(REQUEST_TIMEOUT, UnixStream::connect(path))
        .await
        .map_err(|_| ControlError::Timeout)??;
    Ok(framed(stream))
}

pub(super) async fn probe_runtime_dirs(
    runtime_dirs: &[PathBuf],
) -> Result<Vec<EndpointProbe>, ControlError> {
    let endpoints = runtime_dirs
        .iter()
        .flat_map(|runtime_dir| session_endpoints(runtime_dir))
        .collect::<Vec<_>>();
    Ok(super::probe_endpoints(&endpoints).await)
}

/// The session sockets in `runtime_dir`, sorted.
fn session_endpoints(runtime_dir: &Path) -> Vec<ControlEndpoint> {
    let Ok(entries) = std::fs::read_dir(runtime_dir) else {
        return Vec::new();
    };
    let mut endpoints = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if crate::endpoint::session_socket_hash(&path).is_some() {
            endpoints.push(ControlEndpoint::Unix(path));
        }
    }
    endpoints.sort();
    endpoints
}

pub(super) async fn probe_endpoint(endpoint: &ControlEndpoint) -> EndpointProbe {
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
            if is_hard_connection_error(&err) || !endpoint_path_is_socket(endpoint) =>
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

/// Whether the endpoint path is actually a socket file.
///
/// A path that exists but is not a socket — a leaked regular file, a directory — can never have a
/// listener, so a failed connect there means the endpoint is absent, not that a live session is
/// wedged. Platforms disagree on the errno for connecting to a non-socket (Linux reports
/// `ECONNREFUSED`, which [`is_hard_connection_error`] already covers; macOS does not), so
/// decide on the file type instead of the error. Misreading these as unreachable makes callers
/// report "session busy" where they should report "no session".
fn endpoint_path_is_socket(endpoint: &ControlEndpoint) -> bool {
    use std::os::unix::fs::FileTypeExt as _;

    match endpoint {
        ControlEndpoint::Unix(path) => {
            std::fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
        }
        ControlEndpoint::WindowsNamedPipe(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre;
    use similar_asserts::assert_eq;

    use super::super::{EndpointProbeResult, probe_endpoint};
    use super::session_endpoints;
    use crate::endpoint::ControlEndpoint;

    #[test]
    fn runtime_dir_endpoints_are_sorted() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let first = format!("{:016x}.sock", 0xa);
        let last = format!("{:016x}.sock", 0xf);
        std::fs::write(dir.path().join(&last), b"")?;
        std::fs::write(dir.path().join(&first), b"")?;
        // Files not named after an endpoint hash, such as the proxy's socket, are never sessions.
        std::fs::write(dir.path().join("proxy.sock"), b"")?;
        std::fs::write(dir.path().join("ignore.txt"), b"")?;

        let endpoints = session_endpoints(dir.path());

        assert_eq!(
            endpoints,
            vec![
                ControlEndpoint::Unix(dir.path().join(first)),
                ControlEndpoint::Unix(dir.path().join(last)),
            ],
        );
        Ok(())
    }

    /// A leaked regular file in the runtime dir must probe as `Absent`, never `Unreachable`:
    /// selectors treat unreachable endpoints as "possibly the target, but busy" and report
    /// `session busy` instead of `no session`. Linux reaches this via `ECONNREFUSED`, macOS via a
    /// different errno, so the classification is pinned here for every unix platform.
    #[tokio::test]
    async fn probe_reports_a_leaked_non_socket_file_as_absent() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let leaked = dir.path().join("dead.sock");
        std::fs::write(&leaked, b"")?;

        let probe = probe_endpoint(&ControlEndpoint::Unix(leaked)).await;

        assert!(
            matches!(probe.result, EndpointProbeResult::Absent(_)),
            "a non-socket file must be absent, got {:?}",
            probe.result
        );
        Ok(())
    }
}
