//! The CLI's side of the proxy where it does not run: routes are rejected, so none is registered.

use std::future::Ready;

use micromux::{CancellationToken, Micromux, Session};

use crate::Error;

/// A registration of routes, of which none exists without a proxy.
pub(crate) enum RouteRegistration {}

impl RouteRegistration {
    pub(crate) fn report_to(
        &self,
        _session: micromux::SessionStatus,
        _shutdown: CancellationToken,
    ) {
        match *self {}
    }
}

/// Routes are rejected on platforms without a proxy, so there is nothing to latch.
pub(crate) fn latch_port(_session: &mut Session) -> Ready<Result<(), Error>> {
    std::future::ready(Ok(()))
}

/// Routes are rejected on platforms without a proxy, so there is nothing to register.
pub(crate) fn register(
    _mux: &Micromux,
    _config_path: &std::path::Path,
    _working_dir: Option<&std::path::Path>,
    _shutdown: &CancellationToken,
) -> Ready<Result<Option<RouteRegistration>, Error>> {
    std::future::ready(Ok(None))
}

/// The proxy is Unix only.
pub(crate) fn run(
    _port: u16,
    _fallback_port: Option<u16>,
    _idle_timeout: std::time::Duration,
) -> Ready<Result<(), Error>> {
    std::future::ready(Err(Error::Message(
        "the micromux proxy is not supported on this platform".to_string(),
    )))
}
