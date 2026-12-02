---
title: micromux
description: "A local process supervisor with a terminal UI: Docker Compose for the processes of your dev stack, without the containers."
intro:
  lead: >-
    A **local process supervisor with a terminal UI**: Docker Compose for the processes of your
    dev stack, without the containers.
  install:
    - via: Homebrew
      command: brew install --cask romnn/tap/micromux
    - via: Cargo
      command: cargo install --locked micromux-cli
  platforms: Runs on Linux and macOS; on Windows, only the TUI works.
  screenshot:
    name: hero
    alt: >-
      The micromux TUI: a sidebar of ten services, each with its state, such as HEALTHY, RUNNING,
      COMPLETED, UNHEALTHY, BLOCKED and IDLE, beside the live logs of the selected API server.
    # The states the screenshot's sidebar shows, in the colors of the screenshot's terminal theme.
    states:
      - label: HEALTHY
        color: 2
        text: its healthcheck passes
      - label: UNHEALTHY
        color: 1
        text: its healthcheck fails
      - label: RUNNING
        color: 2
        text: up, with no healthcheck
      - label: BLOCKED
        color: 4
        text: waits for a dependency
      - label: COMPLETED
        color: 8
        text: a job that exited with 0
      - label: IDLE
        color: 4
        text: a manual job not run yet
---

## How it works

1. **List the commands you already run** in a `micromux.yaml`: a database, a migration, an API,
   a frontend.
2. **`micromux` starts each one when its dependencies are ready:** once they started, reported
   healthy, or completed, as a migration job does.
3. **Watch and steer the whole stack in one TUI:** read each service's logs, restart it, or turn it
   off.
4. **Scripts and coding agents steer the same session** with `micromux ctl` and the MCP server. A
   restart from there waits for dependencies too.

## Try it

Put a `micromux.yaml` in your project:

```yaml {title="micromux.yaml"}
version: "1"
services:
  postgres:
    command: postgres -D ./pgdata
    healthcheck:
      test: pg_isready -q

  api:
    command: ./run-api
    depends_on:
      - name: postgres
        condition: healthy
```

Run `micromux` in that directory. It starts `postgres`, starts `api` once `postgres` reports
healthy, and opens the TUI. Press `q` to stop both.

```sh
micromux
```

Then read on:

- **[Getting started]({{< ref "docs/getting-started.md" >}})** walks through a first stack, step by
  step.
- **[Features](https://github.com/romnn/micromux#features)** in the README shows jobs, ports and
  hostnames, structured logs and agent control in short.
- **[The guides]({{< ref "docs/_index.md" >}})** cover every key, pane and command.
