//! The client on platforms without a control transport, where every connection fails.

use std::future::Ready;
use std::path::PathBuf;

use crate::ControlError;
use crate::endpoint::ControlEndpoint;
use crate::protocol::{Request, Response};

/// A connection, of which none can exist without a control transport.
pub(super) enum Connection {}

impl Connection {
    pub(super) fn open(_endpoint: &ControlEndpoint) -> Ready<Result<Self, ControlError>> {
        std::future::ready(Err(ControlError::Unsupported))
    }

    pub(super) fn send(&mut self, _request: &Request) -> Ready<Result<(), ControlError>> {
        match *self {}
    }

    pub(super) fn recv(&mut self) -> Ready<Result<Option<Response>, ControlError>> {
        match *self {}
    }
}

pub(super) fn runtime_dir_endpoints(
    _runtime_dirs: &[PathBuf],
) -> Result<Vec<ControlEndpoint>, ControlError> {
    Err(ControlError::Unsupported)
}

/// Says no endpoint is a socket, since connecting never gets far enough to ask.
pub(super) fn endpoint_path_is_socket(_endpoint: &ControlEndpoint) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::Client;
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
}
