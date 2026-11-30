//! The proxy itself and the client sessions use to find, start, and register with it.

mod client;
mod forward;
mod listen;
mod pages;
mod paths;
mod server;

pub use client::{ClientError, ProxyLauncher, Registrar, RegistrationStatus, ensure_proxy};
pub use listen::{BindError, PortPreference};
pub use paths::ProxyPaths;
pub use server::{ServeError, ServeOptions, serve};
