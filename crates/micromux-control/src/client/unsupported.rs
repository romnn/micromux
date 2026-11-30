//! The client on platforms without a control transport, where nothing connects and every probe
//! reports the endpoint unreachable.

use std::future::Ready;
use std::path::PathBuf;
use std::time::Duration;

use super::{EndpointProbe, EndpointProbeResult};
use crate::ControlError;
use crate::endpoint::ControlEndpoint;
use crate::protocol::{Request, Response};

/// A connected control client.
pub struct Client {}

/// A streaming subscription to liveness-only session changes.
pub struct Subscription {}

impl Client {
    pub(super) fn open(_endpoint: &ControlEndpoint) -> Ready<Result<Self, ControlError>> {
        std::future::ready(Err(ControlError::Unsupported))
    }

    #[expect(
        clippy::unused_self,
        reason = "a Unix client exchanges on its connection; one call shape keeps the caller \
                  portable"
    )]
    pub(super) fn exchange(&mut self, _request: Request) -> Ready<Result<Response, ControlError>> {
        std::future::ready(Err(ControlError::Unsupported))
    }

    pub(super) fn subscribe_request(
        _endpoint: &ControlEndpoint,
        _request: Request,
        _read_timeout: Option<Duration>,
    ) -> Ready<Result<Subscription, ControlError>> {
        std::future::ready(Err(ControlError::Unsupported))
    }
}

impl Subscription {
    #[expect(
        clippy::unused_self,
        reason = "a Unix subscription reads its connection; one call shape keeps the caller \
                  portable"
    )]
    pub(super) fn next_response(&mut self) -> Ready<Result<Option<Response>, ControlError>> {
        std::future::ready(Err(ControlError::Unsupported))
    }
}

pub(super) fn probe_runtime_dirs(
    _runtime_dirs: &[PathBuf],
) -> Ready<Result<Vec<EndpointProbe>, ControlError>> {
    std::future::ready(Err(ControlError::Unsupported))
}

pub(super) fn probe_endpoint(endpoint: &ControlEndpoint) -> Ready<EndpointProbe> {
    std::future::ready(EndpointProbe {
        endpoint: endpoint.clone(),
        result: EndpointProbeResult::Unreachable(
            "the control plane is not supported on this platform".to_string(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::{Client, EndpointProbeResult, probe_endpoints};
    use crate::ControlError;
    use crate::endpoint::ControlEndpoint;

    /// On platforms without a control transport, `connect` must fail with the typed
    /// `Unsupported` error for every endpoint kind — clients map it to a clear message.
    #[tokio::test]
    async fn connect_reports_unsupported_transport_off_unix() {
        let pipe = ControlEndpoint::WindowsNamedPipe(r"\\.\pipe\micromux-test".to_string());
        assert!(matches!(
            Client::connect(&pipe).await,
            Err(ControlError::Unsupported)
        ));

        let socket = ControlEndpoint::Unix(PathBuf::from("/never/bound.sock"));
        assert!(matches!(
            Client::connect(&socket).await,
            Err(ControlError::Unsupported)
        ));
    }

    /// A probe answers at once, without a Tokio runtime or timer, so any executor can run it.
    #[test]
    fn probes_report_unreachable_without_a_runtime() {
        let endpoints = [ControlEndpoint::WindowsNamedPipe(
            r"\\.\pipe\micromux-test".to_string(),
        )];

        let probes = futures::executor::block_on(probe_endpoints(&endpoints));

        assert!(
            matches!(
                probes.as_slice(),
                [probe] if matches!(probe.result, EndpointProbeResult::Unreachable(_))
            ),
            "{probes:?}"
        );
    }
}
