//! Forwarding one HTTP connection to the routes it names.
//!
//! Every request is looked up again by its `Host` header and path and sent over a fresh upstream
//! connection, so a keep-alive browser connection never sticks to a route that has gone away.
//! Bodies stream in both directions without buffering, and an upgrade (WebSocket) becomes a
//! byte tunnel once the upstream answers `101 Switching Protocols`.

use std::convert::Infallible;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full, combinators::BoxBody};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Request, Response, StatusCode, body::Incoming};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use super::machines::{self, Machine};
use super::pages;
use super::proxy_protocol;
use super::server::{Shared, Target};

/// How long the proxy waits for a local upstream to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

type Body = BoxBody<Bytes, hyper::Error>;

/// Serves one downstream connection, accepted on proxy port `port`, until the client closes it.
pub(crate) async fn serve_connection(mut stream: TcpStream, port: u16, shared: Arc<Shared>) {
    let _ = stream.set_nodelay(true);
    let from_another_machine = match proxy_protocol::is_from_another_machine(&mut stream).await {
        Ok(from_another_machine) => from_another_machine,
        Err(err) => {
            tracing::debug!(%err, "dropping a connection with an unreadable start");
            return;
        }
    };
    let service = hyper::service::service_fn(move |request| {
        let shared = shared.clone();
        async move { Ok::<_, Infallible>(handle(request, port, from_another_machine, &shared).await) }
    });
    if let Err(err) = hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await
    {
        tracing::debug!(%err, "downstream connection ended with an error");
    }
}

/// Where a request is forwarded to.
enum Upstream {
    /// A route of a session on this machine.
    Route(Target),
    /// The proxy of another machine, on the port the request arrived on.
    Machine {
        machine: Machine,
        port: u16,
        /// Cancelled when this proxy stops.
        stop: CancellationToken,
    },
}

impl Upstream {
    async fn connect(&self) -> io::Result<TcpStream> {
        match self {
            Self::Route(target) => connect_to_localhost(target.port).await,
            Self::Machine { machine, port, .. } => machine.connect(*port).await,
        }
    }

    /// The path prefix to remove from the request path.
    fn stripped_prefix(&self) -> Option<&str> {
        match self {
            Self::Route(target) => target.path.as_deref().filter(|_| target.strip_prefix),
            Self::Machine { .. } => None,
        }
    }

    /// Cancelled when the connections to this upstream have to end.
    fn cancel(&self) -> &CancellationToken {
        match self {
            Self::Route(target) => &target.cancel,
            Self::Machine { stop, .. } => stop,
        }
    }

    /// The answer when the upstream serves no response because of `error`.
    fn bad_gateway(&self, host: &str, error: &str) -> Response<Body> {
        match self {
            Self::Route(target) => {
                let route = format!("{host}{}", target.path.as_deref().unwrap_or_default());
                html(
                    StatusCode::BAD_GATEWAY,
                    pages::bad_gateway(
                        &target.session,
                        target.service.as_deref(),
                        &route,
                        target.port,
                        error,
                    ),
                )
            }
            Self::Machine { machine, port, .. } => text(
                StatusCode::BAD_GATEWAY,
                &format!(
                    "the micromux proxy of {} does not answer on port {port}: {error}. Check that a \
                     session runs there and that `tailscale serve` shares the port",
                    machine.name,
                ),
            ),
        }
    }
}

async fn handle(
    mut request: Request<Incoming>,
    port: u16,
    from_another_machine: bool,
    shared: &Shared,
) -> Response<Body> {
    let Some(host) = request_host(&request) else {
        return text(StatusCode::BAD_REQUEST, "the request names no host");
    };
    let path = request.uri().path();
    if let Some(target) = shared.lookup(port, &host, path) {
        return forward(request, &host, Upstream::Route(target)).await;
    }
    if let Some(own) = shared.machine().await {
        // A short name leaves out this machine, but its services only know the long one
        if let Some(long) = machines::with_machine(&host, &own)
            && let Some(target) = shared.lookup(port, &long, path)
        {
            let Ok(authority) = HeaderValue::from_str(&authority(&long, port)) else {
                return text(StatusCode::BAD_REQUEST, "the request names an invalid host");
            };
            // A page calls its services by their long names, and they refuse calls from a page on
            // any other origin, so a browser has to load it from there.
            if wants_page(request.headers()) {
                return redirect(&long, port, request.uri());
            }
            request.headers_mut().insert(header::HOST, authority);
            return forward(request, &long, Upstream::Route(target)).await;
        }
        // A name of another machine, unless the request already came from one: a machine that may
        // reach this one must not reach others through it.
        if !from_another_machine && let Some(machine) = machines::find(&host, &own).await {
            let stop = shared.stop();
            let upstream = Upstream::Machine {
                machine,
                port,
                stop,
            };
            return forward(request, &host, upstream).await;
        }
    }
    no_route(&host, request.uri().path(), port, shared).await
}

async fn forward(mut request: Request<Incoming>, host: &str, upstream: Upstream) -> Response<Body> {
    let bad_gateway = |error: &str| upstream.bad_gateway(host, error);
    let origin_form = upstream_target(request.uri(), upstream.stripped_prefix());
    let Ok(origin_form) = origin_form.parse() else {
        return text(StatusCode::BAD_REQUEST, "the request target is invalid");
    };

    // Connect upstream
    let stream = match tokio::time::timeout(CONNECT_TIMEOUT, upstream.connect()).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => return bad_gateway(&err.to_string()),
        Err(_) => return bad_gateway("the connection timed out"),
    };
    let _ = stream.set_nodelay(true);
    let (mut sender, connection) = match hyper::client::conn::http1::Builder::new()
        .handshake::<_, Incoming>(TokioIo::new(stream))
        .await
    {
        Ok(handshake) => handshake,
        Err(err) => return bad_gateway(&err.to_string()),
    };
    // The upstream connection carries the response body after this function returns; it ends
    // with the session's registration, or with this proxy for another machine.
    let cancel = upstream.cancel().clone();
    tokio::spawn(async move {
        tokio::select! {
            () = cancel.cancelled() => {}
            result = connection.with_upgrades() => {
                if let Err(err) = result {
                    tracing::debug!(%err, "upstream connection ended with an error");
                }
            }
        }
    });

    // Rewrite the request for the upstream hop
    let upgrade = requested_upgrade(request.headers());
    let downstream_upgrade = upgrade.is_some().then(|| hyper::upgrade::on(&mut request));
    if !request.headers().contains_key(header::HOST)
        && let Ok(value) = HeaderValue::from_str(host)
    {
        request.headers_mut().insert(header::HOST, value);
    }
    strip_hop_by_hop(request.headers_mut());
    if let Some(protocol) = &upgrade {
        mark_upgrade(request.headers_mut(), protocol.clone());
    }
    *request.uri_mut() = origin_form;

    let mut response = match sender.send_request(request).await {
        Ok(response) => response,
        Err(err) => return bad_gateway(&err.to_string()),
    };

    // Upgrade: tunnel bytes once both sides switched protocols
    if response.status() == StatusCode::SWITCHING_PROTOCOLS
        && let Some(downstream) = downstream_upgrade
    {
        let protocol = response.headers().get(header::UPGRADE).cloned();
        let upgraded = hyper::upgrade::on(&mut response);
        tokio::spawn(tunnel(downstream, upgraded, upstream.cancel().clone()));
        strip_hop_by_hop(response.headers_mut());
        if let Some(protocol) = protocol {
            mark_upgrade(response.headers_mut(), protocol);
        }
        return response.map(|_| empty());
    }

    strip_hop_by_hop(response.headers_mut());
    response.map(BodyExt::boxed)
}

/// Whether a browser is opening a page, rather than a script or a tool fetching something.
///
/// Every browser asks for HTML when it navigates, and nothing else does by default.
fn wants_page(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|accept| accept.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"))
}

/// `host` as a URL and the `Host` header name it on `port`.
fn authority(host: &str, port: u16) -> String {
    if port == 80 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

/// Sends the browser to the same `uri` on `host`.
///
/// `307` keeps the method and the body, and is not cached, unlike `308`.
fn redirect(host: &str, port: u16, uri: &hyper::Uri) -> Response<Body> {
    let location = format!(
        "http://{}{}",
        authority(host, port),
        upstream_target(uri, None)
    );
    let Ok(location) = HeaderValue::from_str(&location) else {
        return text(StatusCode::BAD_REQUEST, "the request target is invalid");
    };
    let mut response = text(
        StatusCode::TEMPORARY_REDIRECT,
        &format!("this session is served at {host}"),
    );
    response.headers_mut().insert(header::LOCATION, location);
    response
}

/// The answer for a hostname and path no route serves.
async fn no_route(host: &str, path: &str, port: u16, shared: &Shared) -> Response<Body> {
    if !pages::lists_sessions(host, &shared.listed_sessions()) {
        return text(
            StatusCode::NOT_FOUND,
            &format!(
                "no route serves this hostname; http://localhost:{port}/ lists the live sessions"
            ),
        );
    }
    let sessions = shared.listed_sessions_with_git().await;
    html(
        StatusCode::NOT_FOUND,
        pages::not_found(host, path, &sessions, &shared.facts()),
    )
}

/// Connects to whichever loopback address the server on `port` took for `localhost`.
///
/// # Errors
///
/// Returns why the IPv4 address refused when neither accepts, since a host may have no IPv6.
async fn connect_to_localhost(port: u16) -> io::Result<TcpStream> {
    match TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
        Err(err) => TcpStream::connect((Ipv6Addr::LOCALHOST, port))
            .await
            .map_err(|_| err),
        connected => connected,
    }
}

/// The origin-form target the upstream receives for `uri`: its path and query, with `strip`
/// removed from the front of the path when given.
///
/// The path never ends up empty or relative: what remains after stripping gets a leading `/`.
fn upstream_target(uri: &hyper::Uri, strip: Option<&str>) -> String {
    let path = uri.path();
    let path = match strip.and_then(|prefix| path.strip_prefix(prefix)) {
        Some(rest) if rest.starts_with('/') => rest.to_string(),
        Some(rest) => format!("/{rest}"),
        None if path.is_empty() => "/".to_string(),
        None => path.to_string(),
    };
    match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    }
}

/// Splices an upgraded connection to its upstream until either side closes or `cancel` fires.
async fn tunnel(
    downstream: hyper::upgrade::OnUpgrade,
    upstream: hyper::upgrade::OnUpgrade,
    cancel: CancellationToken,
) {
    let (downstream, upstream) = match tokio::try_join!(downstream, upstream) {
        Ok(upgraded) => upgraded,
        Err(err) => {
            tracing::debug!(%err, "upgrade failed");
            return;
        }
    };
    let mut downstream = TokioIo::new(downstream);
    let mut upstream = TokioIo::new(upstream);
    tokio::select! {
        () = cancel.cancelled() => {}
        result = tokio::io::copy_bidirectional(&mut downstream, &mut upstream) => {
            if let Err(err) = result {
                tracing::debug!(%err, "upgraded connection ended with an error");
            }
        }
    }
}

/// The host a request is for, lowercased, without port or trailing dot.
fn request_host<B>(request: &Request<B>) -> Option<String> {
    let raw = match request.headers().get(header::HOST) {
        Some(value) => value.to_str().ok()?.to_string(),
        None => request.uri().host()?.to_string(),
    };
    Some(normalize_host(&raw))
}

fn normalize_host(raw: &str) -> String {
    let raw = raw.trim();
    let host = if raw.starts_with('[') {
        // An IPv6 literal keeps its brackets; only a port after `]` is stripped.
        raw.split_once(']')
            .map_or(raw, |(address, _)| address)
            .to_string()
            + "]"
    } else {
        match raw.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => {
                host.to_string()
            }
            _ => raw.to_string(),
        }
    };
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// The protocol a request asks to upgrade to, when it does.
fn requested_upgrade(headers: &HeaderMap) -> Option<HeaderValue> {
    connection_tokens(headers)
        .iter()
        .any(|token| token == "upgrade")
        .then(|| headers.get(header::UPGRADE).cloned())
        .flatten()
}

fn connection_tokens(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|token| token.trim().to_ascii_lowercase())
        .filter(|token| !token.is_empty())
        .collect()
}

/// Removes the fields that describe one connection rather than the message, as an intermediary
/// must ([RFC 9110 section 7.6.1][rfc]).
///
/// `Transfer-Encoding` and `Trailer` stay: hyper re-frames every hop from them, and without
/// `Transfer-Encoding` it would send a chunked request body of unknown length as empty and drop
/// declared trailers.
///
/// [rfc]: https://www.rfc-editor.org/rfc/rfc9110.html#section-7.6.1
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    for token in connection_tokens(headers) {
        if let Ok(name) = HeaderName::from_bytes(token.as_bytes()) {
            headers.remove(name);
        }
    }
    for name in [
        header::CONNECTION,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::UPGRADE,
    ] {
        headers.remove(name);
    }
}

fn mark_upgrade(headers: &mut HeaderMap, protocol: HeaderValue) {
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::UPGRADE, protocol);
}

fn empty() -> Body {
    Empty::new().map_err(|never| match never {}).boxed()
}

fn html(status: StatusCode, page: String) -> Response<Body> {
    with_body(status, "text/html; charset=utf-8", page)
}

fn text(status: StatusCode, message: &str) -> Response<Body> {
    with_body(status, "text/plain; charset=utf-8", message.to_string())
}

fn with_body(status: StatusCode, content_type: &'static str, body: String) -> Response<Body> {
    let mut response = Response::new(
        Full::new(Bytes::from(body))
            .map_err(|never| match never {})
            .boxed(),
    );
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use similar_asserts::assert_eq;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    #[test]
    fn hosts_are_normalized() {
        assert_eq!(
            normalize_host("App.Luup2.localhost:8080"),
            "app.luup2.localhost"
        );
        assert_eq!(
            normalize_host("app.luup2.localhost."),
            "app.luup2.localhost"
        );
        assert_eq!(normalize_host("[::1]:80"), "[::1]");
        assert_eq!(normalize_host("localhost"), "localhost");
    }

    /// Serves one request by forwarding it to `machine` on `port`, and returns the response.
    async fn forwarded_to(machine: Machine, port: u16) -> eyre::Result<String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let mut client = TcpStream::connect(listener.local_addr()?).await?;
        let (server, _) = listener.accept().await?;
        let service = hyper::service::service_fn(move |request| {
            let upstream = Upstream::Machine {
                machine: machine.clone(),
                port,
                stop: CancellationToken::new(),
            };
            async move {
                Ok::<_, Infallible>(forward(request, "app.one.desktop.localhost", upstream).await)
            }
        });
        tokio::spawn(
            hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(server), service),
        );
        client
            .write_all(
                b"GET /a?b HTTP/1.1\r\nHost: app.one.desktop.localhost\r\nConnection: close\r\n\r\n",
            )
            .await?;
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_string(&mut response))
            .await??;
        Ok(response)
    }

    /// The other machine's proxy receives the request as the browser sent it, since the name is
    /// what it routes by.
    #[tokio::test]
    async fn another_machine_receives_the_original_host() -> eyre::Result<()> {
        let peer = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = peer.local_addr()?.port();
        let received = tokio::spawn(async move {
            let (mut stream, _) = peer.accept().await?;
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await?);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
                .await?;
            Ok::<_, eyre::Report>(String::from_utf8(head)?)
        });

        let response = forwarded_to(desktop()?, port).await?;

        assert!(response.ends_with("hello"), "{response}");
        let head = received.await??.to_ascii_lowercase();
        assert!(head.starts_with("get /a?b http/1.1\r\n"), "{head}");
        assert!(
            head.contains("host: app.one.desktop.localhost\r\n"),
            "{head}"
        );
        Ok(())
    }

    /// Tailscale still accepts connections for a machine whose proxy is not running, and hangs up.
    /// The error names the machine and the port, so the user knows where to look.
    #[tokio::test]
    async fn a_machine_without_a_proxy_is_a_bad_gateway() -> eyre::Result<()> {
        let peer = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = peer.local_addr()?.port();
        tokio::spawn(async move { peer.accept().await.map(drop) });

        let response = forwarded_to(desktop()?, port).await?;

        assert!(response.starts_with("HTTP/1.1 502"), "{response}");
        assert!(response.contains("proxy of desktop"), "{response}");
        assert!(response.contains(&format!("port {port}")), "{response}");
        Ok(())
    }

    /// A machine whose tailnet is this machine's loopback interface.
    fn desktop() -> eyre::Result<Machine> {
        let loopback = if cfg!(target_os = "macos") {
            "lo0"
        } else {
            "lo"
        };
        let interface = nix::net::if_::if_nametoindex(loopback)?;
        Ok(Machine {
            name: "desktop".to_string(),
            address: Ipv4Addr::LOCALHOST,
            interface: interface.try_into()?,
        })
    }

    /// Fields a client names in `Connection` describe its hop only and never reach the upstream.
    #[test]
    fn hop_by_hop_fields_are_removed() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, X-Secret"),
        );
        headers.insert("x-secret", HeaderValue::from_static("1"));
        headers.insert(header::TE, HeaderValue::from_static("trailers"));
        headers.insert(header::HOST, HeaderValue::from_static("app.one.localhost"));

        strip_hop_by_hop(&mut headers);

        assert_eq!(headers.len(), 1);
        assert!(headers.contains_key(header::HOST));
    }

    /// Stripping removes exactly the matched prefix, keeps the query, and always leaves an
    /// absolute path; without stripping the target passes through unchanged.
    #[test]
    fn upstream_targets_strip_the_prefix_and_keep_the_query() {
        let target = |uri: &str, strip: Option<&str>| {
            uri.parse::<hyper::Uri>()
                .map(|uri| upstream_target(&uri, strip))
                .unwrap_or_default()
        };

        // Stripped
        assert_eq!(
            target("/auth/v1/token?x=1", Some("/auth/v1/")),
            "/token?x=1"
        );
        assert_eq!(target("/auth/v1/token", Some("/auth/v1")), "/token");
        assert_eq!(target("/auth/v1/", Some("/auth/v1/")), "/");
        assert_eq!(target("/auth/v1?x=1", Some("/auth/v1")), "/?x=1");
        assert_eq!(target("/auth/v1x", Some("/auth/v1")), "/x");
        assert_eq!(target("/auth/v1//x", Some("/auth/v1/")), "/x");
        assert_eq!(target("/auth//x", Some("/auth")), "//x");
        // A leading `//` stays a path rather than turning into an authority.
        let reparsed = "//x".parse::<hyper::Uri>().ok();
        assert_eq!(
            reparsed.map(|uri| (uri.authority().is_none(), uri.path().to_string())),
            Some((true, "//x".to_string()))
        );

        // Unchanged
        assert_eq!(target("/rest/x?y", None), "/rest/x?y");
        assert_eq!(target("http://app.one.localhost/a?b", None), "/a?b");
        assert_eq!(target("http://app.one.localhost", None), "/");
    }

    #[test]
    fn upgrade_needs_both_connection_token_and_upgrade_field() {
        let mut headers = HeaderMap::new();
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        assert_eq!(requested_upgrade(&headers), None);
        headers.insert(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, Upgrade"),
        );
        assert_eq!(
            requested_upgrade(&headers),
            Some(HeaderValue::from_static("websocket"))
        );
    }
}
