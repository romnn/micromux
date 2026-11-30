//! The shared proxy from the CLI's side: the `micromux proxy` subcommand, and how a session finds
//! the proxy, latches its port, and keeps its routes registered.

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

pub(crate) use platform::{RouteRegistration, latch_port, register, run};
