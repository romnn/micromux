//! The server on platforms without a control transport, which binds nothing.

use std::path::Path;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::ControlServer;
use crate::ControlError;
use crate::endpoint::ControlEndpoint;

/// Placeholder endpoint guard for platforms where the control transport is not implemented.
pub struct EndpointGuard;

pub(super) fn bind(_endpoint: &ControlEndpoint) -> Result<Option<EndpointGuard>, ControlError> {
    Err(ControlError::Unsupported)
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "keeps one signature with the Unix implementation, whose claim can fail"
)]
pub(super) fn claim_project(
    _config_path: &crate::CanonicalConfigPath,
) -> Result<super::ProjectClaim, super::ClaimError> {
    Ok(super::ProjectClaim { lock: None })
}

pub(super) fn bind_project(
    _endpoint: &ControlEndpoint,
    _claim: &super::ProjectClaim,
) -> Result<Option<EndpointGuard>, ControlError> {
    Err(ControlError::Unsupported)
}

pub(super) fn endpoint_owner_lock_held(_endpoint: &ControlEndpoint) -> Result<bool, ControlError> {
    Err(ControlError::Unsupported)
}

pub(super) fn hold_unclaimed_project(
    _config_path: &crate::CanonicalConfigPath,
) -> Result<Option<super::UnclaimedProject>, ControlError> {
    Err(ControlError::Unsupported)
}

/// Prunes nothing, since named pipes vanish with their owner.
#[expect(
    clippy::unnecessary_wraps,
    reason = "keeps one signature with the Unix implementation, whose pruning can fail"
)]
pub(super) fn prune_dead_socket(_socket_path: &Path) -> std::io::Result<bool> {
    Ok(false)
}

#[expect(
    clippy::unused_async,
    reason = "the platform serve function is async on Unix and awaited by the shared server API"
)]
pub(super) async fn serve(
    _server: Arc<ControlServer>,
    _guard: EndpointGuard,
    _shutdown: CancellationToken,
) -> Result<(), ControlError> {
    Err(ControlError::Unsupported)
}

/// Platforms without a control transport must degrade to a typed `Unsupported` error — never
/// panic, never bind. This is the contract the CLI's `control::spawn` and every client rely on.
#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::{bind, endpoint_owner_lock_held};
    use crate::ControlError;
    use crate::endpoint::endpoint_from_hash;

    #[test]
    fn bind_and_owner_probe_report_unsupported_transport() {
        let endpoint = endpoint_from_hash(Path::new("ignored"), "0011223344556677");

        assert!(matches!(bind(&endpoint), Err(ControlError::Unsupported)));
        assert!(matches!(
            endpoint_owner_lock_held(&endpoint),
            Err(ControlError::Unsupported)
        ));
    }
}
