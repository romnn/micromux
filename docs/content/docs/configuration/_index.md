---
title: Configuration
weight: 2
collapsed: true
description: "Where micromux finds micromux.yaml, its top-level keys, which settings services inherit, and the TUI options."
---

# Configuration

micromux is configured by a single `micromux.yaml` (or `.micromux.yaml` / `.yml`) in your project directory. Its shape is deliberately close to Docker Compose, so `services`, `depends_on`, `healthcheck`, `restart`, `ports`, `environment`, and `env_file` mean what you'd expect.

```yaml
# yaml-language-server: $schema=https://github.com/romnn/micromux/raw/main/micromux.schema.json
version: "1"
name: my-project        # optional; surfaced to agents, defaults to the directory name
restart: unless-stopped # default policy, inherited by services
services:
  api:
    command: ["sh", "-c", "./run-api"]
    # …
```

Add the `$schema` comment at the top and an editor with the YAML language server gives you completion and validation against [`micromux.schema.json`]({{< ref "reference.md" >}}).

## Where the config is found

micromux and its MCP server look for your project's config in the current directory and then in each directory above it, and take the first one they find, so they work the same anywhere in your project. The search ends at your home directory, or at the root of the filesystem when it starts outside your home. `--config <path>` names a config directly.

A session runs the commands in its config. On Unix, micromux therefore uses a config from a directory above only if you own the file, or the symlink when it is one, and refuses one that someone else left in `/tmp`. Pass it with `--config` if you mean to use it.

## Top-level keys

| Key | Purpose |
|---|---|
| `version` | Config format version. Use `"1"`. |
| `name` | Session name shown to agents via the control plane. Defaults to the name of the directory the config was found in, or of the current directory with `--config`. |
| `strict` | Treat config warnings as errors. Also `--strict` / `MICROMUX_STRICT`. |
| `services` | The map of service definitions. See [Services]({{< ref "services.md" >}}). |
| `restart` | Default [restart policy]({{< ref "restart-policies.md" >}}) inherited by services. |
| `healthcheck` | Default [healthcheck timing]({{< ref "healthchecks.md" >}}) inherited by services (timing only — it never creates a probe). |
| `logs` | Default [log retention]({{< ref "logs.md" >}}) inherited by services. |
| `ui` | Terminal-UI options — see below. |
| `control` | The [agent control plane]({{< ref "../agent-control/_index.md" >}}) and runtime-service policy. |
| `session`, `allocate_ports`, `routes`, `proxy` | The session's name, its [allocated ports]({{< ref "sessions.md" >}}), and its hostnames on the shared proxy. |

## In this section

- **[Services]({{< ref "services.md" >}})** — `command`, working directory, environment, and ports.
- **[Dependencies & startup order]({{< ref "dependencies.md" >}})** — `depends_on` and its conditions.
- **[Healthchecks]({{< ref "healthchecks.md" >}})** — probes, timing, retries, and inherited defaults.
- **[Restart policies]({{< ref "restart-policies.md" >}})** — `always`, `unless-stopped`, `on-failure[:N]`, `no`.
- **[Logs]({{< ref "logs.md" >}})** — in-memory tail versus retained disk runs, and structured JSON.
- **[Sessions, ports, and hostnames]({{< ref "sessions.md" >}})** — session names, allocated ports, the shared proxy, and the variables micromux injects.
- **[Configuration reference]({{< ref "reference.md" >}})** — every key, and the JSON schema.

## Inheritance

`restart`, `healthcheck` timing, and `logs` can be set once at the top level and overridden per service. A service that omits a field inherits the global default; a service that sets it wins for the fields it sets. This keeps common policy in one place while letting individual services differ.

## UI options

```yaml
ui:
  width: 40              # initial sidebar width, in columns (default: fits the service names)
  pretty_json_logs: true # render structured JSON logs as compact colored lines (default)
  mouse: true            # what the TUI's mouse may do: true, false or { select, navigate, scroll }
  copy_on_select: false  # copy a mouse selection when the drag ends, not on y (default off)
```

`ui.mouse` and `ui.copy_on_select` can also be set for every project in your [user config]({{< ref "../tui.md#user-config" >}}), and per run with `--mouse on|off` and `--copy-on-select on|off`.

Services that emit JSON logs are, by default, rendered in the TUI as compact colored log lines. Opt out per run with `--no-pretty-json-logs`, or for everyone with `ui: { pretty_json_logs: false }`. The raw JSON is always preserved for the control plane and MCP tools.
