# 12. A session's hostnames can carry its machine, and proxies pass each other's names on

**Status:** accepted · **Date:** 2026-12-27

## Context

A developer with several machines on one tailnet wants to open a session of one machine in the browser of another, while both run the same project.
Browsers resolve every `*.localhost` name to the machine they run on, so `app.shop.localhost` cannot say which machine it means.

A proxy that only rewrites the `Host` header of a longer name does not solve this.
The page it loads still calls `api.shop.localhost`, which the browser sends to its own machine, and the API refuses the page's origin.

Most developers have one machine and share their `micromux.yaml` with the others.

## Decision

- **The services are told the long name.** `machine` in the user config makes `<machine>.localhost` the default for `session.domain`, so the URLs, allowed origins and callbacks that services build from the injected variables all agree.
  The project's config has no such key, because a project is shared between machines.
- **The browsing machine's proxy passes the request on,** with its `Host` unchanged, to the proxy of the machine that the last label before `localhost` names.
  That machine lets Tailscale hand the connections to its loopback listener, so the proxy still never listens on a network.
- **The system's resolver finds the machine,** and the proxy binds the connection to this machine's Tailscale interface, so the operating system keeps it off every other network.
  The interface is the one with an address in `fd7a:115c:a1e0::/48`, a prefix only Tailscale uses, whereas internet providers use `100.64.0.0/10` too.
  There is no list of machines to maintain.
- **A request takes one hop.** `tailscale serve --proxy-protocol=2` marks connections from the tailnet, and the proxy never passes a marked request on.
- **The short name stands for the long one** on the machine that runs the session.
  The proxy hands a request for `app.shop.localhost` to the service with the long name as its `Host`, so scripts and agents keep the names they know.
  A request that accepts `text/html` is a browser opening a page, and gets a `307` to the long name.
- **The proxy reads `machine` when a request needs it,** since it outlives the sessions that start it.

Rejected:

- **Rewriting response bodies and headers,** which has no end: scripts, cookies, redirects and signed URLs all carry names.
- **Serving pages under the short name too:** the page loads, and its calls fail on the long name's allowed origins.
- **Asking the `tailscale` command for the machines,** which starts a process per lookup and depends on where each platform installs it.
- **Listening on the tailnet address,** which would make micromux decide which networks it trusts.

## Consequences

- A project that hard-codes `*.localhost` URLs works on its own machine only.
- MagicDNS must be on, and `machine` must match the machine's name on the tailnet.
- Tailscale must have its IPv4 and IPv6 addresses, and a network interface of its own to find.
- Everyone whom the tailnet's policy lets reach the shared port can open every route of that machine.
- Only a network built to imitate Tailscale, while Tailscale is off, could still take such a request.
- Where `tailscaled` runs with `--tun=userspace-networking`, it hands other ports to loopback without a mark, so the tailnet's policy has to limit them.
- A session named like another machine wins over that machine on its own machine.
- Phones cannot use these names, because they run no micromux proxy.

## References

- `SessionIdentity::resolve` in `crates/micromux/src/session/mod.rs`, `crates/micromux/src/config/user.rs`
- `machines.rs`, `proxy_protocol.rs` and `forward.rs` in `crates/micromux-proxy/src/unix/`
- `docs/content/docs/configuration/sessions.md`, "Several machines"
