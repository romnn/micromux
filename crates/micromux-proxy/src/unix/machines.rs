//! Hostnames that carry the name of a machine.
//!
//! With `machine: desktop` in the user config, a session on that machine lives under
//! `<session>.desktop.localhost`.
//! Browsers resolve every `*.localhost` name to the machine they run on, so the proxy there passes
//! requests for another machine's names on to that machine's proxy.

use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroU32;
use std::path::Path;

use micromux::session::DEFAULT_DOMAIN;
use nix::ifaddrs::InterfaceAddress;
use nix::sys::socket::SockaddrStorage;
use socket2::SockRef;
use tokio::net::{TcpSocket, TcpStream};

/// Another machine on the user's tailnet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Machine {
    pub(crate) name: String,
    pub(crate) address: Ipv4Addr,
    /// Index of this machine's interface on the tailnet.
    pub(crate) interface: NonZeroU32,
}

impl Machine {
    /// Connects to `port` over the tailnet, or not at all: the socket is bound to the interface, so
    /// a request never leaves for another network that uses the same addresses.
    pub(crate) async fn connect(&self, port: u16) -> io::Result<TcpStream> {
        let socket = TcpSocket::new_v4()?;
        SockRef::from(&socket).bind_device_by_index_v4(Some(self.interface))?;
        socket.connect((self.address, port).into()).await
    }
}

/// The name that serves `host`, which leaves out this `machine`: `app.one.desktop.localhost` for
/// `app.one.localhost`.
pub(crate) fn with_machine(host: &str, machine: &str) -> Option<String> {
    let labels = labels_below_default_domain(host)?;
    Some(format!("{labels}.{machine}.{DEFAULT_DOMAIN}"))
}

/// This machine's name in the user config at `path`, or `None` when it has none.
///
/// Read for every request that needs it, so a changed name applies without restarting the proxy,
/// which outlives the sessions that started it.
pub(crate) async fn own_name(path: &Path) -> Option<String> {
    let raw = match micromux::read_config_file_async(path).await {
        Ok(raw) => raw,
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%err, path = %path.display(), "cannot read the user config");
            }
            return None;
        }
    };
    match micromux::parse_user_config(&raw, (), &mut Vec::new()) {
        Ok(config) => config.machine,
        Err(err) => {
            tracing::warn!(%err, path = %path.display(), "cannot parse the user config");
            None
        }
    }
}

/// Finds the other machine that `host` names, for a proxy on the machine named `own`.
///
/// Returns `None` while Tailscale is down, and for a name of this machine itself.
pub(crate) async fn find(host: &str, own: &str) -> Option<Machine> {
    let name = machine_label(host).filter(|name| *name != own)?;
    let tunnel = Tunnel::find()?;
    let addresses = match tokio::net::lookup_host((name, 0)).await {
        Ok(addresses) => addresses,
        Err(err) => {
            tracing::debug!(%err, name, "no machine has this name");
            return None;
        }
    };
    let address = addresses
        .filter_map(|address| match address.ip() {
            IpAddr::V4(address) => Some(address),
            IpAddr::V6(_) => None,
        })
        .find(|address| is_tailnet(*address) && !tunnel.addresses.contains(address))?;
    Some(Machine {
        name: name.to_string(),
        address,
        interface: tunnel.index,
    })
}

fn labels_below_default_domain(host: &str) -> Option<&str> {
    host.strip_suffix(DEFAULT_DOMAIN)?.strip_suffix('.')
}

/// The label of `host` that names a machine, the last one before `localhost`.
fn machine_label(host: &str) -> Option<&str> {
    labels_below_default_domain(host)?
        .rsplit('.')
        .next()
        .filter(|label| micromux::session::is_hostname_label(label))
}

/// Whether `address` lies in the range [Tailscale gives its machines][range].
///
/// [range]: https://tailscale.com/docs/reference/reserved-ip-addresses
fn is_tailnet(address: Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    first == 100 && (64..128).contains(&second)
}

/// This machine's network interface on the tailnet.
struct Tunnel {
    index: NonZeroU32,
    /// This machine's own addresses on the tailnet.
    addresses: Vec<Ipv4Addr>,
}

impl Tunnel {
    /// Finds the interface by the IPv6 address Tailscale gives every machine.
    ///
    /// The prefix belongs to Tailscale, while internet providers use the IPv4 range too.
    fn find() -> Option<Self> {
        let interfaces = nix::ifaddrs::getifaddrs()
            .inspect_err(|err| tracing::warn!(%err, "cannot list this machine's addresses"))
            .ok()?
            .collect::<Vec<_>>();
        let InterfaceAddress { interface_name, .. } = interfaces.iter().find(|interface| {
            let address = interface.address.as_ref();
            address
                .and_then(SockaddrStorage::as_sockaddr_in6)
                .is_some_and(|address| {
                    matches!(address.ip().segments(), [0xfd7a, 0x115c, 0xa1e0, ..])
                })
        })?;
        let index = nix::net::if_::if_nametoindex(interface_name.as_str())
            .inspect_err(|err| tracing::warn!(%err, interface_name, "the interface is gone"))
            .ok()?;
        let addresses = interfaces
            .iter()
            .filter(|interface| interface.interface_name == *interface_name)
            .filter_map(|interface| Some(interface.address.as_ref()?.as_sockaddr_in()?.ip()))
            .collect();
        Some(Self {
            index: NonZeroU32::new(index)?,
            addresses,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use similar_asserts::assert_eq;

    #[test]
    fn names_carry_the_machine_before_localhost() {
        // Short names
        assert_eq!(
            with_machine("app.one.localhost", "desktop").as_deref(),
            Some("app.one.desktop.localhost")
        );
        assert_eq!(with_machine("localhost", "desktop"), None);
        assert_eq!(with_machine("app.example.com", "desktop"), None);

        // The machine a name belongs to
        assert_eq!(machine_label("app.one.desktop.localhost"), Some("desktop"));
        assert_eq!(machine_label("desktop.localhost"), Some("desktop"));
        assert_eq!(machine_label("localhost"), None);
        assert_eq!(machine_label("notlocalhost"), None);
        assert_eq!(machine_label("desktop.example.com"), None);
        assert_eq!(machine_label("app..localhost"), None);
    }

    /// Only Tailscale's own range counts, not the networks next to it.
    #[test]
    fn only_tailnet_addresses_are_machines() -> eyre::Result<()> {
        for (address, expected) in [
            ("100.64.0.1", true),
            ("100.127.255.254", true),
            ("100.63.255.255", false),
            ("100.128.0.1", false),
            ("192.168.1.2", false),
            ("127.0.0.1", false),
        ] {
            assert_eq!(is_tailnet(address.parse()?), expected, "{address}");
        }
        Ok(())
    }

    /// Only a readable config that names the machine turns the feature on.
    #[tokio::test]
    async fn the_name_comes_from_the_current_user_config() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("config.yaml");
        assert_eq!(own_name(&path).await, None);
        for (raw, expected) in [
            ("machine: desktop\n", Some("desktop")),
            ("ui: {}\n", None),
            ("machine: Not A Label\n", None),
            ("machine: laptop\n", Some("laptop")),
        ] {
            std::fs::write(&path, raw)?;
            assert_eq!(own_name(&path).await.as_deref(), expected, "{raw:?}");
        }
        Ok(())
    }
}
