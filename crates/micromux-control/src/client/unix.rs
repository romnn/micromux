//! Connecting to sessions over Unix domain sockets, and finding their sockets.

use std::path::{Path, PathBuf};

use crate::endpoint::ControlEndpoint;
use crate::framing::{Framing, framed, read_message, write_message};
use crate::protocol::{Request, Response};
use crate::{ControlError, REQUEST_TIMEOUT};

/// A framed connection to a session's socket.
pub(super) struct Connection(Framing<tokio::net::UnixStream>);

impl Connection {
    /// Connects to `endpoint`, bounded by [`REQUEST_TIMEOUT`].
    pub(super) async fn open(endpoint: &ControlEndpoint) -> Result<Self, ControlError> {
        let ControlEndpoint::Unix(path) = endpoint else {
            return Err(ControlError::Unsupported);
        };
        let stream = tokio::time::timeout(REQUEST_TIMEOUT, tokio::net::UnixStream::connect(path))
            .await
            .map_err(|_| ControlError::Timeout)??;
        Ok(Self(framed(stream)))
    }

    pub(super) async fn send(&mut self, request: &Request) -> Result<(), ControlError> {
        write_message(&mut self.0, request).await
    }

    pub(super) async fn recv(&mut self) -> Result<Option<Response>, ControlError> {
        read_message::<_, Response>(&mut self.0).await
    }
}

/// The session sockets in `runtime_dirs`, sorted within each directory.
#[expect(
    clippy::unnecessary_wraps,
    reason = "discovery fails where there is no control transport; one signature keeps the \
              caller portable"
)]
pub(super) fn runtime_dir_endpoints(
    runtime_dirs: &[PathBuf],
) -> Result<Vec<ControlEndpoint>, ControlError> {
    Ok(runtime_dirs
        .iter()
        .flat_map(|runtime_dir| session_endpoints(runtime_dir))
        .collect())
}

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

/// Whether the endpoint path is actually a socket file.
///
/// A path that exists but is not a socket — a leaked regular file, a directory — can never have a
/// listener, so a failed connect there means the endpoint is absent, not that a live session is
/// wedged. Platforms disagree on the errno for connecting to a non-socket (Linux reports
/// `ECONNREFUSED`, which [`super::is_hard_connection_error`] already covers; macOS does not), so
/// decide on the file type instead of the error. Misreading these as unreachable makes callers
/// report "session busy" where they should report "no session".
pub(super) fn endpoint_path_is_socket(endpoint: &ControlEndpoint) -> bool {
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
    use super::runtime_dir_endpoints;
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

        let endpoints = runtime_dir_endpoints(&[dir.path().to_path_buf()])?;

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
