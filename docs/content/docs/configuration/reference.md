---
title: Configuration reference
weight: 7
description: "Every key of micromux.yaml with its type and default, and the JSON schema for editor completion."
---

# Configuration reference

Every key in `micromux.yaml`. The machine-readable source of truth is [`micromux.schema.json`](https://github.com/romnn/micromux/blob/main/micromux.schema.json); reference it from your config for editor completion and validation:

```yaml
# yaml-language-server: $schema=https://github.com/romnn/micromux/raw/main/micromux.schema.json
```

## Top level

| Key | Type | Default | Description |
|---|---|---|---|
| `version` | string / number | — | Config format version. Use `"1"`. |
| `name` | string | directory name | Session name surfaced to agents via the control plane. |
| `strict` | bool | `false` | Treat config warnings as errors. |
| `git` | object | — | `metadata` (bool, default `true`) controls Git branch and GitHub PR fetching for [session listings]({{< ref "sessions.md" >}}#the-proxy). Overrides the user config; changes require a session restart. |
| `services` | map | — | Service definitions, keyed by id. |
| `restart` | string | — | Default [restart policy]({{< ref "restart-policies.md" >}}). |
| `healthcheck` | object | — | Default [healthcheck timing]({{< ref "healthchecks.md" >}}) (no `test`). |
| `logs` | object | — | Default [log retention]({{< ref "logs.md" >}}). |
| `ui` | object | — | Terminal-UI options. |
| `control` | object | — | [Control plane]({{< ref "../agent-control/_index.md" >}}) and dynamic-service policy. |
| `session` | object | — | [Session]({{< ref "sessions.md" >}}) `name` (default: the config directory's name, slugified) and `domain` (default `localhost`). |
| `allocate_ports` | array | — | Environment variable names that each receive a [session-allocated port]({{< ref "sessions.md" >}}#allocated-ports), or `{ name, prefer }` to take a [preferred port]({{< ref "sessions.md" >}}#preferred-ports) whenever it is free. |
| `routes` | array | — | [Hostnames]({{< ref "sessions.md" >}}#hostnames) `{ host, path, strip_prefix, port }` served by the shared proxy, optionally split by [path prefix]({{< ref "sessions.md" >}}#path-routes). Not supported on Windows. |
| `proxy` | object | — | The [proxy]({{< ref "sessions.md" >}}#the-proxy) `port` the session's routes are served on (default `80`), and an optional `fallback_port` for when that port cannot be bound. Sessions with different ports share one proxy. |
| `env_file` | string / object / array | — | [Session-wide]({{< ref "services.md" >}}#session-wide-env-files) `.env` file(s), loaded beneath every service's own `env_file` and `environment` and read from disk for every `micromux env` and `micromux exec` without `--service`. Same entries as [`env_file[]`](#env_file). |

## `services.<id>`

| Key | Type | Description |
|---|---|---|
| `command` | string / array | **Required.** Shell-like string or argv array. Each argument is [interpolated]({{< ref "services.md" >}}#variable-interpolation) after splitting. |
| `name` | string | Display name for the TUI. |
| `kind` | string | `service` (default) or `job`, which [runs to completion]({{< ref "services.md" >}}#jobs). |
| `run` | string | For a job: `on-start` (default) or `manual`, which runs it only when restarted. |
| `disabled` | bool | Leave the service disabled when the session starts. |
| `working_dir` | string | Working directory, relative to the config; defaults to the config's directory. Aliases: `cwd`, `directory`. May reference `${VAR}` from micromux's own environment only. |
| `environment` | map | Inline environment variables. Values may reference `${VAR}`. |
| `env_file` | string / object / array | `.env` file(s) to load, earlier first. Long form is `{ path: …, optional: … }`; see [`env_file[]`](#env_file). |
| `depends_on` | array | [Dependencies]({{< ref "dependencies.md" >}}); each a service id or `{ name, condition }`. |
| `healthcheck` | object | A [probe]({{< ref "healthchecks.md" >}}) with `test` plus timing. |
| `ports` | array | Ports the service uses (metadata; not bound by micromux). Entries may reference `${VAR}`. |
| `restart` | string | [Restart policy]({{< ref "restart-policies.md" >}}) for this service. |
| `stop_grace_period` | duration | Time between graceful termination and force-kill. Defaults to `10s`; must be greater than zero and no longer than `5m`. |
| `stop_signal` | string | Signal delivered for the graceful stop request. One of `SIGTERM` (default), `SIGINT`, `SIGHUP`, `SIGQUIT`, `SIGUSR1`, `SIGUSR2`; the `SIG` prefix is optional and matching is case-insensitive. Delivered to the service's process group and — best-effort, via a process-table sweep that cannot guarantee hard containment — to descendants that escaped it, so a non-default choice reaches child processes too. Ignored on Windows. |
| `cleanup` | object | A [cleanup command]({{< ref "services.md" >}}#cleanup) run after each of the service's processes exits; see [`cleanup`](#cleanup). |
| `logs` | object | [Log retention]({{< ref "logs.md" >}}) for this service. |
| `color` | bool | Force color handling for this service. |
| `resource` | string | A [shared resource]({{< ref "services.md" >}}#shared-resources) the service needs; only the session holding it runs the service. A lowercase hostname label, such as `desktop-app`. Needs a config loaded from a file and process containment, so it is refused on Windows. |

## `cleanup`

| Key | Type | Description |
|---|---|---|
| `command` | string / array | **Required.** Shell-like string or argv array, [interpolated]({{< ref "services.md" >}}#variable-interpolation) like `command`. Runs in the service's environment and working directory. |
| `timeout` | duration | How long the cleanup may run before it gets the service's `stop_signal`, and `SIGKILL` 5 seconds later. Defaults to `60s`; must be greater than zero and no longer than `1h`. |

## `env_file[]`

A bare path or an object:

| Key | Type | Description |
|---|---|---|
| `path` | string | **Required.** Path of the dotenv file, relative to the config. May reference `${VAR}` from micromux's own environment. |
| `optional` | bool | Skip the entry when its path names an unset variable or no file exists there. Defaults to `false`. A present file is always loaded in full. |

## `depends_on[]`

A bare string (the `started` condition) or an object:

| Key | Type | Description |
|---|---|---|
| `name` | string | **Required.** The dependency's service id. |
| `condition` | string | `started`, `healthy`, or `completed`. |

## `healthcheck`

| Key | Type | Description |
|---|---|---|
| `test` | string / array | The probe command. Required on a service; absent in the top-level defaults block. |
| `start_delay` | duration | Grace period before the first probe. Aliases: `startup_delay`, `initial_delay`. |
| `interval` | duration | Time between probes. |
| `timeout` | duration | Per-probe time limit. |
| `retries` | integer | Consecutive failures tolerated before **unhealthy**. |

## `restart`

One of `always`, `unless-stopped`, `on-failure` (or `on-failure:N`), `no` (synonym `never`). Case-insensitive; `-` and `_` are interchangeable.

## `logs`

| Key | Type | Default | Description |
|---|---|---|---|
| `retained_runs` | integer | `5` | Full disk-backed runs kept, including the current run. Aliases: `runs`, `history`. |
| `memory.max_lines` | integer / `unbounded` | — | In-memory tail line bound. |
| `memory.max_bytes` | integer / `unbounded` | — | In-memory tail byte bound. |
| `max_lines`, `max_bytes` | — | — | Shorthand for the `memory.*` fields. |
| `level` | string | `all` | Initial TUI level threshold for structured JSON logs: `all`, `trace` (same as `all`), `debug`, `info`, `warn`, `error`, or `fatal`. Lines without a structured level always show. |
| `timestamps` | bool | `true` | Lead structured JSON log lines with their local time in the TUI; toggle per service with `T`. |
| `filter_fields` | bool | `true` | Leave out the fields that `fields` hides in the TUI; toggle per service with `F`. |
| `fields` | map of field name to `hide` / `show` | `{}` | How the TUI displays structured JSON fields. A service's map merges into the inherited one key by key. |

## `ui`

| Key | Type | Default | Description |
|---|---|---|---|
| `width` | integer | fits the service names, in at most half of the terminal | Initial sidebar width, in columns. |
| `pretty_json_logs` | bool | `true` | Render structured JSON logs as compact colored lines in the TUI. |
| `mouse` | bool or mapping | from the user config, else `true` | What the TUI's mouse may do: `true` or `false` for everything, or a mapping of `select`, `navigate` and `scroll`, each left out taken from the user config, else on. See [Mouse parts]({{< ref "../tui.md#mouse-parts" >}}). Overrides the [user config]({{< ref "../tui.md#user-config" >}}); `--mouse` / `MICROMUX_MOUSE` override both. See [Mouse]({{< ref "../tui.md#mouse" >}}). |
| `copy_on_select` | bool | from the user config, else `false` | Copy a mouse selection to the clipboard as soon as the drag ends, instead of on `y` or `Enter`. Overrides the [user config]({{< ref "../tui.md#user-config" >}}); `--copy-on-select` / `MICROMUX_COPY_ON_SELECT` override both. |

## `control`

| Key | Type | Default | Description |
|---|---|---|---|
| `enabled` | bool | `true` | Enable the local control endpoint. Changes require a session restart. |
| `dynamic_services.enabled` | bool | `false` | Permit [runtime-created services]({{< ref "../agent-control/dynamic-services.md" >}}). |
| `dynamic_services.allowed_working_roots` | array | `["."]` | Allowed working-dir roots, resolved relative to the config. |
| `dynamic_services.max_services` | integer | `4` | Maximum live dynamic services. |
| `dynamic_services.max_lifetime` | duration / `none` | `12h` | Default and maximum dynamic-service lifetime. |
