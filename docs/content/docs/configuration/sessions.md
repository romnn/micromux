---
title: "Sessions, ports, and hostnames"
weight: 6
description: "Session names, ports allocated per checkout, browser hostnames on the shared proxy, and the variables micromux gives every service."
---

# Sessions, ports, and hostnames

Several checkouts of one project, such as git worktrees, can each run their own micromux session at the same time. Three things keep them apart: every session has a **name**, a session can ask micromux to **allocate ports** instead of hard-coding them, and a shared **proxy** serves each session's HTTP services under its own hostnames, such as `http://app.luup2.localhost`.

```yaml
session:
  name: luup2          # optional; defaults to the config directory's name, slugified
  domain: localhost    # optional; defaults to "localhost", or to "<machine>.localhost" (see "Several machines")
  port_range: { start: 30000, end: 32767 }   # optional; defaults to 20000-32767

allocate_ports:
  - API_PORT
  - POSTGRES_PORT
  - { name: WEB_PORT, prefer: 3000 }         # 3000 whenever it is free
```

## Session name

`session.name` is a lowercase hostname label (`a-z`, `0-9`, and inner hyphens, at most 63 characters). Without it, micromux takes the name of the directory the config lives in and slugifies it: `/work/My Project/micromux.yaml` becomes `my-project`. `session.domain` is the parent domain the session's hostnames live under.

Two live sessions cannot share a name. When a second session would, it fails to start and asks you to set `session.name`.

One config runs one session at a time. A session claims its config before it waits for anything, such as a previous session's cleanups, so a second start for the same config fails at once with `a session for this config is already starting or running (pid N)`. Through MCP, `start_session` then waits for the session that is already starting and reports it, still starting if it is not reachable yet, instead of starting another. A session that stops gives up its claim as soon as it starts stopping. A session started while another still stops can claim the config, but it still fails to start, with `another micromux is already running`, until the stopping session has exited.

## Allocated ports

Every name under `allocate_ports` becomes an environment variable holding a free TCP port:

- The port **stays the same across restarts** of the session. Assignments are stored per config file in micromux's state directory (`~/.local/state/micromux/ports` on Linux, `~/Library/Application Support/com.romnn.micromux/ports` on macOS, or [`MICROMUX_STATE_DIR`](#isolated-state)).
- **No two live sessions of the same user share a port.** A session holds its assignment while it runs; a stopped session's ports are only handed to another session when no other port is left.
- Unless an entry [prefers a port](#preferred-ports), ports come from `session.port_range`, by default `20000`–`32767`, below the ephemeral port ranges of Linux (`32768`+) and macOS (`49152`+), so outgoing connections never take one. See [choosing a port range](#choosing-a-port-range).
- A port a session is assigned for the first time is checked to be free. If a port the session had before is now held by some other process, the session **fails to start** and names the variable and the port, rather than pointing your services at a stranger. Stop that process (often a leftover of an earlier run) and start again.

Only one micromux can run a given config file at a time; a second one fails to start.

### Preferred ports

An entry can name a well-known port to take instead of one from the range, so the main checkout keeps the port it used before micromux, and docs and screenshots show the same port on every machine:

```yaml
allocate_ports:
  - API_PORT
  - { name: WEB_PORT, prefer: 3000 }
```

A session takes the preferred port when no other session, running or stopped, has it assigned and no other process listens on it. Otherwise it keeps the port it had, or gets a new one from `session.port_range`, so a second checkout falls back to the range instead of failing. Once a session has its preferred port, it keeps it like any assigned port, also while it is stopped: a checkout started in the meantime falls back, and if another process holds the port at the next start, the session fails to start. A session that had to fall back moves to its preferred port once no other session claims it, because that session's project was deleted or its config dropped the preference.

The preferred port may lie outside `session.port_range`, but it must be at least `1024`, and two entries cannot prefer the same port, nor a [proxy](#the-proxy) port. Removing `prefer` from an entry keeps its port only if it lies inside the range.

### Choosing a port range

A port is checked to be free when micromux assigns it, but nothing reserves it at the operating-system level until your service binds it. Other tools that hand out ports the same way can take it in between. Test harnesses are the usual culprit: testcontainers setups that give containers fixed host ports often pick them below the ephemeral range too, for the same reason micromux does, and a busy test run can then grab a port moments before your `docker compose up` binds it ("address already in use").

If such a tool runs on the machine, give micromux a range of its own that does not overlap:

```yaml
session:
  port_range: { start: 30000, end: 32767 }
```

`start` and `end` are inclusive, at least `1024`, and the range must have room for every `allocate_ports` name (the proxy's ports inside it do not count). Staying below `32768` keeps it clear of Linux's ephemeral ports. `30000`–`32767` is also the default Kubernetes NodePort range: if a Kubernetes distribution runs directly on the host (k3s, microk8s, rke2), it can intercept connections to those ports even though nothing listens on them, so pick another range there. When the range changes, a session's next start keeps the ports already inside the new range and assigns new ones for the rest.

Names must be environment variable names. `MICROMUX_*` names and the variables micromux sets on every service itself (`TERM`, `CLICOLOR`, `CLICOLOR_FORCE`, `FORCE_COLOR`) are reserved.

## Injected variables

These variables are available to every [interpolation]({{< ref "services.md" >}}#variable-interpolation) — `env_file` contents, `environment`, `ports`, `command`, `healthcheck.test`, and the `working_dir` and `env_file` paths — and are set in every service process, dynamic services included:

| Variable | Value |
|---|---|
| `MICROMUX_SESSION` | The session name, such as `luup2`. |
| `MICROMUX_SESSION_DOMAIN` | `<name>.<domain>`, such as `luup2.localhost`. |
| `MICROMUX_PROXY_PORT` | The port the shared proxy serves the session's routes on: its `proxy.port`, or `proxy.fallback_port` when that port could not be bound, such as `80`. |
| `MICROMUX_HOST_SUFFIX` | What follows `<route>.` in a browser URL: `luup2.localhost` when the proxy listens on port 80, `luup2.localhost:8080` otherwise. For example `VITE_APP_URL=http://app.${MICROMUX_HOST_SUFFIX}`. |
| every `allocate_ports` name | Its allocated port. |

**They win over every other definition.** An `env_file` line or `environment` entry of the same name is ignored, so an existing `.env` that says `API_PORT=9540` keeps working outside micromux, while inside micromux the allocated port replaces it, and a later line such as `API_URL=http://127.0.0.1:${API_PORT}` sees the allocated value.

To use them from your own shell, for a migration or a seed script against the session's services, run the command with `micromux exec`, print them with `micromux env`, or write them to a dotenv file with `micromux env --file`, together with the [session-wide `env_file`]({{< ref "services.md" >}}#session-wide-env-files); see [Run commands in the session environment]({{< ref "../agent-control/control-plane.md" >}}#run-commands-in-the-session-environment).

## Hostnames

`routes` gives services hostnames under the session's domain, served by one proxy shared by all of your sessions:

```yaml
routes:
  - host: app                 # http://app.<session>.<domain>
    port: ${APP_PORT}
  - host: email.internal      # several labels are fine
    port: ${MAILPIT_PORT}
  - host: "*"                 # catch-all: every other name under the session domain
    port: ${GATEWAY_PORT}
```

Browsers resolve every `*.localhost` name to the local machine on their own, so nothing has to be added to `/etc/hosts`. Other programs may not (macOS's resolver does not), so services keep talking to each other over `127.0.0.1:<port>`; the hostnames are for browsers and browser tests.

- `port` is the upstream port on `127.0.0.1`, or on `[::1]` when nothing listens there, as for a server told to listen on `localhost` where that name means `::1`. It may reference micromux's own environment and the [injected variables](#injected-variables), typically an `allocate_ports` name, but not a service's `env_file`. A route cannot point at the proxy's own port.
- The proxy routes by the `Host` header, which reaches the service unchanged, and passes WebSocket upgrades and streaming responses (SSE, chunked) through without buffering.
- A hostname or path no route serves, such as `http://localhost/`, gets a 404 page listing the live sessions with their branch, pull request, micromux version and age; each one folds out to its routes, sorted by host, with the service and port behind each. A session whose version differs from the proxy's is marked. A host inside one session's domain lists that session first and unfolded. A filter box (press `/`) narrows the list to matching sessions and routes, and Enter opens the first match. Only `localhost` and the names under it, a loopback address, and a live session's domain and the names under it get this list; any other hostname gets a plain 404 that points to it. The page follows the browser's light or dark theme unless its theme switch picks one, and its footer names the proxy's version, pid and uptime. A route whose service does not accept connections gets a 502 page naming the session and the service. The service is the one whose `ports` list the route's port, so list the port there. A config reload that adds, removes, or changes services updates which service that is.
- `routes` are not supported on Windows.

### Path routes

A route with a `path` serves only the requests under that path prefix, so one hostname can split between services, and `strip_prefix` hides a prefix the upstream does not serve:

```yaml
routes:
  - host: api
    path: /rest/              # http://api.<session>.<domain>/rest/...
    port: ${API_HTTP_PORT}
  - host: api                 # every other path of api
    port: ${API_GRPC_WEB_PORT}
  - host: auth
    path: /auth/v1/
    strip_prefix: true        # the upstream sees /token, not /auth/v1/token
    port: ${AUTH_PORT}
```

- `path` starts with `/` and is a plain prefix of the request path, without the query: `/rest/` matches `/rest/users` and `/rest/`, but not `/rest` or `/restore`. Matching is case-sensitive and sees the path as the browser sent it, without decoding percent-escapes or resolving `..`. To match both `/rest` and `/rest/...`, write `path: /rest`, which also matches `/restore`.
- The host decides first, then the path. A hostname that any route names is served by its own routes alone; the catch-all `*` routes serve only the hostnames no route names. Among those routes, the longest matching `path` wins, and a route without `path` serves every path no other route matches. A path none of them matches gets a 404, even when a catch-all exists, so a mistyped API path never lands on a frontend.
- `strip_prefix: true` removes the matched `path` before forwarding and keeps the query: `/auth/v1/token?x=1` reaches the upstream as `/token?x=1`. What remains always starts with `/`, so `/auth/v1/` arrives as `/`. The `Host` header still reaches the service unchanged. It needs a `path`.
- A host may appear once without a path and once per distinct path. Each route has its own URL, such as `http://api.<session>.<domain>/rest/`, and its own service on error pages, in `ctl describe`, `get_session_urls`, and the TUI.
- Path routes carry every kind of traffic the proxy forwards: plain requests, WebSocket upgrades, server-sent events, and streamed bodies. The proxy does not rewrite headers, redirects, or response bodies; a service behind a stripped prefix that builds absolute links has to know its public prefix itself.

### Several machines

If you work on several machines of one [Tailscale](https://tailscale.com) network, you can open a session of one machine in the browser of another. Name each machine in its [user config]({{< ref "../tui.md" >}}#user-config), after its name on the tailnet:

```yaml
# ~/.config/micromux/config.yaml on desktop
machine: desktop
```

and let the machine's proxy take connections from the tailnet, once:

```sh
tailscale serve --bg --proxy-protocol=2 --tcp=80 tcp://localhost:80
```

Sessions on desktop then live under `<session>.desktop.localhost`, and `http://app.shop.desktop.localhost` opens there in the browser of every machine set up this way, next to that machine's own `http://app.shop.laptop.localhost`.

- The services on desktop are told the long name in `MICROMUX_SESSION_DOMAIN` and `MICROMUX_HOST_SUFFIX`, so a project needs no change when it builds its URLs, allowed origins and callbacks from those. A project with fixed `*.localhost` URLs keeps calling the machine the browser runs on.
- On desktop itself, the short `http://app.shop.localhost` keeps working. Tools, scripts and agents get their answer there directly, WebSockets included, and the service receives the request under its long name. A browser that opens a page is sent to the long name, because a page's calls to its API would be refused from any other origin.
- The machine you browse from needs its own `machine` and a running proxy, which any session with routes starts. Without a session, `micromux proxy --idle-timeout-secs 86400` keeps one running for a day.
- The proxy asks the system's resolver for the machine and connects only over Tailscale's own network interface, on the port the request arrived on. On Linux this needs kernel 5.7 or newer. MagicDNS must be on, both proxies must use the same port, and Tailscale needs its default IPv4 and IPv6 addresses, so neither may be turned off on the machine or the tailnet.
- Whoever your tailnet's policy lets reach the port can open every route of the machine, such as a database dashboard. `--proxy-protocol=2` marks these connections, so that nobody reaches a third machine through this one. Where `tailscaled` runs with `--tun=userspace-networking`, the policy must also deny the proxy's other ports, which reach it without the mark. It needs micromux 0.5.5 or newer.
- Do not name a session after one of your machines: on its own machine, that session's short names win over the other machine's names.
- A project's own `session.domain` wins over `machine`. Without `machine`, nothing changes, so teammates who share a `micromux.yaml` do not notice.
- A running session keeps its name until you restart it.

### The proxy

Visit `http://localhost` (including your proxy port when it is not 80) to see the registered sessions and their endpoints. Each session also shows its current Git branch and, when available, a link to its open GitHub PR. Session names stay the same.

To disable both Git and GitHub metadata fetching, set this in your [user config]({{< ref "../tui.md" >}}#user-config) for all projects, or in a project's `micromux.yaml`:

```yaml
git:
  metadata: false
```

The project's `git.metadata` takes precedence over the user's setting; it defaults to `true` when neither file sets it. A project can use `metadata: true` to override a user-level default of `false`. Disabling it also hides previously cached metadata. The setting is read at session startup, so restart running sessions after changing it.

Git context comes from the directory the session's config was found in, or from the directory where the session was launched with `--config`. The branch is checked on each overview request or MCP session description, so switching branches does not need a restart. PR lookups use `gh` in the background. The overview page waits up to about two seconds for lookups still running; MCP answers at once, so its first response may show only the branch, with the PR appearing on a later request. At most four lookups run at a time; the rest queue. Each process caches found PRs for an hour and retries missing PRs or failures after five minutes, keyed by directory and branch. Concurrent requests share a lookup. Missing Git or `gh`, detached HEAD, non-repositories, authentication failures, and network timeouts simply leave the corresponding metadata absent. MCP exposes the same context under `session.git` in `list_sessions` and in the session returned by `get_session_urls`.

The first session with routes starts the proxy (`micromux proxy`) in the background. Sessions keep their routes registered over a local socket for as long as they run; a session that crashes loses its routes within seconds, and the proxy exits on its own a minute after the last session is gone.

The proxy listens on `127.0.0.1` and `[::1]` (Linux resolves `*.localhost` to `::1` first). It uses **port 80** unless configured otherwise, and it never quietly moves to another port:

```yaml
proxy:
  port: 80             # default
  fallback_port: 8080  # used only when port 80 cannot be bound
```

On Linux, port 80 needs privileges unless you allow unprivileged low ports once with `sudo sysctl -w net.ipv4.ip_unprivileged_port_start=80` (persist it in `/etc/sysctl.d/`) or grant the binary `cap_net_bind_service` with `setcap`. Without either, set `fallback_port`, or the session fails to start and says so. macOS lets unprivileged processes bind port 80 only on the wildcard address, so there the proxy listens on all interfaces and drops every connection that does not come from the local machine.

For a local override, use `micromux --proxy-port 8181` or `micromux serve --proxy-port 8181`, or set `MICROMUX_PROXY_PORT=8181`. The flag takes precedence over the environment variable, which takes precedence over `proxy.port`. Ports must be between 1 and 65535. The configured `proxy.fallback_port` still applies when the preferred port cannot be bound. Services receive the actual listening port in `MICROMUX_PROXY_PORT` and `MICROMUX_HOST_SUFFIX`, so URLs built from those variables follow the override automatically. The override lasts for the session and does not edit the YAML file.

One proxy serves every session, whatever port each one asks for. A session whose `port` or `fallback_port` the running proxy does not listen on yet has it listen there too, so projects with different ports share it, and each session's routes answer only on its own port. The proxy stops listening on a port a minute after the last session using it is gone, except the port it started on, which it keeps until it exits.

For example, a blog and a shop that each pick their own port:

```yaml
# blog/micromux.yaml
session:
  name: blog
proxy:
  port: 8481
routes:
  - host: www
    port: ${WEB_PORT}
```

```yaml
# shop/micromux.yaml
session:
  name: shop
proxy:
  port: 8482
routes:
  - host: www
    port: ${WEB_PORT}
```

With both running, one `micromux proxy` process listens on `8481` and `8482`. `http://www.blog.localhost:8481` and `http://www.shop.localhost:8482` reach their sites, while `http://www.blog.localhost:8482` gets the 404 page listing both sessions. Services build their own URLs from [`MICROMUX_HOST_SUFFIX`](#injected-variables), which carries the port: `blog.localhost:8481`. The runnable version lives in [`examples/proxy-ports`](https://github.com/romnn/micromux/tree/main/examples/proxy-ports). A proxy started by an older micromux is replaced, as the next paragraph describes.

After an upgrade, a session of the new micromux that starts or reconnects replaces a proxy an older micromux started, even while other sessions use it: it starts its own proxy on the old proxy's port and has the old one exit. The sessions registered with the old proxy register again with the new one by themselves, usually within seconds, so fixes to the proxy reach you without restarting anything. The switch drops the connections the old proxy carried, such as open WebSockets, once. A `micromux proxy` you run yourself in a terminal is replaced the same way. A session of an older micromux never replaces a newer proxy; it registers with it. If the new micromux may not listen on the old proxy's port, such as port 80 when only the old binary has the `cap_net_bind_service` capability, the session keeps the old proxy: grant the new binary the capability, and the next session that starts replaces it. Until then, a session whose path routes the old proxy would ignore refuses it and names its process id.

The port a session started with stays its port: if the proxy goes away, the session starts it again on the same port, because its services already hold URLs with that port.

## Restarting to apply changes

`session` (including `port_range`), `allocate_ports`, `routes`, and `proxy` are read once, when the session starts. A config reload — [`reconcile_config`]({{< ref "../agent-control/control-plane.md" >}}), or a restart that re-reads the config — that changes any of them is rejected; restart the session to apply the change.

`validate_config` never reserves anything. It uses the assignment a session already has, or provisional values for names that were never assigned or may move to their preferred port, and says so in a note.

## Isolated state

Everything that lets your sessions find each other is per user: the port registry and cleanup state in micromux's state directory, the control sockets in the runtime directory, and the session locks and the shared proxy's socket in `/tmp/micromux-<uid>`. The state directory derives from your account's home directory, not `$HOME` or `$XDG_STATE_HOME`, so sessions started from differently configured shells, agents, and services still share it.

`MICROMUX_STATE_DIR` gives micromux a separate setup in a directory of its own. It is meant for tests and isolated setups, such as a sandbox that runs its own projects:

```sh
MICROMUX_STATE_DIR=/tmp/micromux-test micromux serve
```

- The directory holds everything micromux otherwise keeps per user: the port registry in `ports/`, cleanup files in `cleanup/`, control sockets in `run/`, session locks and the proxy's socket in `coordination/`, and micromux's logs and run-log spools in `cache/`.
- Sessions inside and outside it do not see each other. `micromux ctl`, `attach`, `env`, `exec`, and the MCP server find a session only when they run with the same `MICROMUX_STATE_DIR`.
- They do not exclude each other either: a session with the variable and one without it can run the **same config file at the same time**, and both start its services without a warning. Do not point an isolated setup at a project you also run normally.
- Ports are shared by the whole host. A session in a separate setup skips ports that are in use, but it does not know the ports reserved in your own registry, so it can take one that a stopped session of yours expects back. That session then fails to start with a busy port. Give an isolated setup its own `session.port_range` when it runs services that bind their ports, and its own proxy `port` when it has routes.
- The path must be absolute. micromux creates `run/` and `coordination/` private to you, and the control and proxy sockets live in them, so keep the path short: macOS limits socket paths to 104 bytes.

Registering a session briefly holds a lock on the port registry. A session waits as long as other sessions keep taking turns, but when a single process holds the lock for 5 seconds, the session fails to start and names the lock file and that process, rather than waiting on a stuck process.
