---
title: Documentation
description: "The guides to micromux, a local process supervisor with a terminal UI, in the order a new user needs them."
---

# Documentation

The [README](https://github.com/romnn/micromux#readme) covers installing `micromux`, a first
config and the main keys. These pages go further:

- **[Getting started]({{< ref "getting-started.md" >}})** - install it, run a first stack, read the
  TUI, steer it from the shell and stop it.
- **[Configuration]({{< ref "configuration/_index.md" >}})** - services, dependencies,
  healthchecks, restart policies, logs, and ports and hostnames, with every key in the reference.
- **[The terminal UI]({{< ref "tui.md" >}})** - every pane and key, searching logs, the mouse and
  copying, and attaching to a session that runs without a TUI.
- **[Agent control]({{< ref "agent-control/_index.md" >}})** - the MCP server for coding agents,
  the `micromux ctl` commands, and services an agent starts at runtime.
- **[How it compares]({{< ref "comparisons.md" >}})** - `micromux` next to Docker Compose and tmux.

> [!NOTE]
> Releases are versioned by what users see: the CLI, the config file and the control protocol. The
> Rust crates exist for the project's own binaries and tests, and their API may change in any
> release.
