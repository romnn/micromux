# Changelog

## Unreleased

- **On macOS, a service keeps its stop signal and grace period when micromux is killed.** Before, it
  could die at once from its terminal's hangup.
- **The sidebar is as wide as its service names need**, up to half of the terminal, instead of 40
  columns. `ui.width` still sets a width of your own.
- **On a narrow terminal, the healthcheck and events panes open below the logs**, not beside them, so
  the logs and the service terminals keep their width. Narrow is where side by side would leave
  each fewer than 60 columns.

## v0.5.5

- **Open the sessions of your other machines in the browser.** With `machine: desktop` in the user
  config, a session's hostnames read `app.<session>.desktop.localhost`, and the proxy passes the names
  of another machine on to it over Tailscale.
- **In input mode, arrow keys and pastes reach the service in the form it asked its terminal for.**
  The arrow keys work in `less` and curses programs, and a shell inserts several pasted lines as one
  block.
- **A prompt or another line without its newline shows within a quarter of a second**, in the TUI,
  `ctl logs` and the MCP log tools, and so does the last frame of a full-screen program. The
  finished line then takes its place.
- **A terminal title with a character such as `✅` no longer leaks into the log.**
- **`PageUp` and `PageDown` scroll the logs and the side panes.**
- **An attached TUI shows as many lines as the session keeps**, no longer only the last 200 of each
  service. It holds them in memory too, so its size follows the session's `logs.memory`. A session
  of v0.5.0 to v0.5.2 that keeps more than 2000 lines may refuse the attach until you restart it.
- **Tabs in log lines show in the TUI**, so tab-separated output and indented stack traces line up.
- **`ui.width` sets the sidebar's initial width**, which it had no effect on, **and `micromux
  attach` follows `ui.pretty_json_logs`.**
- **On Linux, an MCP server that was already running before an upgrade can still start sessions, and a
  running session can still start the proxy.** Both start the version they run themselves. Processes
  started this way are named `exe`, not `micromux`, in `pgrep`, `killall` and `top`.
- **`--log-file` and `MICROMUX_LOG_FILE` append to the file.** A session's log is no longer deleted
  by the proxy or another micromux process that logs to the same file.
- **`micromux ctl … | head` ends quietly instead of with a crash report.**
- **`env_file` reads escaped dollars, multi-line values and comments after an empty value.**
  `"pa\$word"` is `pa$word`, a quoted value may span lines, and a file that `micromux env --file`
  wrote reads back unchanged. Some values now read differently: `KEY= # note` and `KEY= #fff` are
  empty, `"\$5"` is `$5`, and `\"` never closes a value, so write `"C:\data\\"` or `'C:\data\'`.
- **The proxy lists the live sessions only on `localhost` and the names under it, on a loopback
  address, and on a live session's domain and the names under it.** Any other hostname gets a plain
  404.
- **A service killed by a signal now reports 128 plus the signal's number as its exit code, as
  shells do.** A segfault reads as 139 and an out-of-memory kill as 137, both of which read as 1
  before. On Windows, a code such as -1 or an access violation is no longer reported as 2147483647.
- **An automatic restart is no longer lost when the session is busy as its backoff ends.**
- **A cleanup that prints megabytes at once no longer holds up the service's restart.**
- **The MCP tools and `micromux attach` no longer fall back to the session of another config in or
  below the current directory**, such as that of a git worktree inside the main checkout. Name such
  a session with `session` or a selector. `ensure_service_ready` with a `path` uses that project's
  session.
- **On macOS, a session is reachable from shells and agents with another `$TMPDIR`.** Its control
  socket moved to `/tmp/micromux-<uid>/`, where this version does not find a session that an older
  one started. Stop such sessions before you upgrade, or end them afterwards by the pid that a new
  start names, and restart running MCP servers.
- **A route reaches a server that listens only on `[::1]`**, as a dev server told to listen on
  `localhost` may do on macOS.

## v0.5.4

- **`micromux`, `serve`, `ctl`, `env` and `exec` now find the project's config from its
  subdirectories too.** They walk up to the home directory, as the MCP server and `attach` do.
- **On Unix, a config found above the current directory is refused when it belongs to another
  user**, such as one someone else left in `/tmp`. Pass it with `--config` to use it.

## v0.5.3

- **A contained service without a `cleanup` whose `command` moved into a session of its own,
  such as with `setsid`, is now stopped where micromux cannot read the process table.**
- **On Windows, a process that a health probe or a `cleanup` starts in its first moments is now
  ended with it.** The probe or cleanup runs only once its job holds it.
- **Stopping a contained service no longer risks killing an unrelated process group that took
  over the number of one of the service's groups.** Where micromux cannot read the process table,
  a service with a `cleanup` now takes its whole `stop_grace_period` to stop.
- **A service without a `cleanup`, or a health probe, that exits on its own no longer leaves
  processes running in its process group.** A daemon it moved into a session of its own, such as
  with `setsid`, keeps running.
- **A health probe that is cancelled or times out no longer leaves processes running.** Its
  containment shim stops what it started before the service's `cleanup` runs.
- **Shutdown no longer blocks on a service's teardown, and the teardown no longer ends with
  micromux.** Past the shutdown's deadline micromux exits, while the containment shim finishes
  stopping the service and running its `cleanup`.
- **A service's cleanup is no longer lost when micromux dies as the service ends.** The
  service's containment shim now runs the `cleanup` itself, and a restarted session waits for it.
- **A `setsid` wrapper around the `command` or `cleanup` of a service with a cleanup now exits at
  once, and what it started is stopped.** Use `setsid --wait`.
- **An attached TUI no longer mixes a restarted session's old log lines with the new session's
  lines.**
- **A TUI log pane scrolled up no longer jumps to an unrelated line when the attached session is
  replaced.** It moves to the top of the new session's lines and stays paused.
- **A service that is slow to start no longer freezes the rest of the session.** A start that
  takes over 10 seconds fails and backs off like a failed spawn.
- **A PTY service's child no longer allocates between fork and exec, where mimalloc could hang
  it.** A program that fails to exec now fails the start instead of reading as started.
- **A service the containment shim cannot exec now fails to start, as it does without
  containment.** A script whose interpreter is missing no longer reads as started and then exits
  with 127.
- **A contained service no longer gets its stop signal twice when micromux dies during a stop.**
  The containment shim now sends the stop signal itself, once to each of the service's processes.
- **Child processes no longer inherit file descriptors micromux holds without close-on-exec.**
  The `mark-fds-on-every-spawn` cargo feature also covers the moment before the containment shim
  closes them, such as code an `LD_PRELOAD` runs, at the cost of a fork per health check and
  cleanup.
- **`follow_logs` and `follow_all_logs` page through a long backlog instead of failing with
  `LimitExceeded`.**
- **MCP tools reject arguments they do not declare instead of silently ignoring them.** The
  error names the unknown arguments and lists the accepted ones.
- **MCP log tools take an `exclude` regex that drops matching entries.** The `grep` description
  now names its Rust `regex` dialect, which has no look-around.
- **The TUI keeps only the logs on screen and updates them line by line.** Switching services no
  longer leaves each visited service's rendered logs in memory, and new lines no longer re-render
  the whole pane.
- **Linux release binaries use mimalloc, so long-running sessions keep far less memory.**
- **Every micromux process runs four async worker threads instead of one per CPU.**

## v0.5.2

- **The shared proxy follows micromux upgrades.** A session of a newer micromux replaces a proxy
  that an older one started when it starts or reconnects, even while other sessions use it, and
  those sessions move to the new proxy by themselves.
- **The proxy's session list marks sessions on another micromux version than the proxy.** It also
  lists routes sorted with their service and port, links pull requests and waits for them on the
  first load, and adds a filter (press `/`) and a theme switch.

## v0.5.1

- **The proxy's session list folds each session to one line and follows the browser's light or
  dark theme.** Open `http://localhost/` and click a session to see its URLs.

## v0.5.0

- **The TUI shows who holds each shared resource.** A note under every service that names a
  resource says until when this session's turn is protected or which session holds it and the
  queued place, and a pane above the logs details the selected service's reservation.
- **A shared resource passes on without an agent step: enabling or reserving queues for it and
  starts the service once the session gets it, and a release keeps it running until another
  session queues.** `micromux ctl enable`, `reserve` and `release` changed meaning, so the control
  protocol is 4.0: restart running sessions, attached TUIs and `micromux mcp` after upgrading.

## v0.4.8

- **Reserve a shared resource that one session at a time runs.** A service's `resource` names
  it; `micromux ctl reserve`, `wait --reservation`, `renew` and `release` and the matching MCP
  tools queue for it, and only the holder's own project may control those services.
- **The TUI shows why the session refused a restart, enable or disable.** The refusal appears
  in red in the header, such as a start whose resource another session holds.

## v0.4.7

- **The TUI's borders, header and search prompt place wide characters and halfwidth katakana
  sound marks in the cells the terminal draws them in.** A search with them no longer cuts off
  the Logs title or its URLs, and a long service name shows whole in its popup's title.

- **The TUI says when a URL's opener reports an error, such as `xdg-open` finding no
  browser.**

- **The TUI's `i` and `u` popups fit rows with halfwidth katakana sound marks.** They are
  sized and wrapped in the cells the terminal draws, so such a row is no longer cut short.

- **The TUI confirms every copy, even when the footer has no room for its notice.** The copy or
  mouse hint reads `y Copied`, `Copied` or `URL copied` for a few seconds instead.

- **The TUI's mouse selections take wide characters whole and line up with text after
  halfwidth katakana, and a URL micromux cannot start a browser for, as over ssh, says so in the
  footer.**

- **Copy service names and the Logs title's URLs from the TUI.** Select them with the mouse as
  in the logs, or right-click a URL to copy it, which also works over ssh, where micromux cannot
  open a browser.

## v0.4.6

- **Choose what the TUI's mouse does.** `ui.mouse` also takes a mapping of `select`,
  `navigate` and `scroll`, such as `{ select: true, navigate: false }` to select and copy text
  while clicks leave panes and services to the keys.

- **Copying from the TUI on GNOME no longer flashes a window in the dock.** micromux tries
  `xclip` and `xsel` before `wl-copy` there.

## v0.4.5

- **Share env files across services, and hand the session's resolved environment to tools that
  only read dotenv files.** Use the top-level `env_file`, `micromux env --file`, and
  `--if-running` on `env` and `exec`.

## v0.4.4

- **Session listings show the current Git branch and an optional GitHub PR number.** The proxy
  overview and MCP session details discover this context on demand and cache GitHub lookups;
  disable fetching with `git.metadata: false` in the user or project config.

## v0.4.3

- **Config reconciliation applies service ordering without restarting processes.** Dry runs
  report reordered services, and the TUI and control API follow the config's order.

- **The TUI shows configured service display names.** The sidebar, combined-log tags, and popups
  use `name`; the service details retain the ID used by commands and the control API.

- **Override a session's proxy port without editing the project config.** Use `--proxy-port` on
  `micromux` or `micromux serve`, or set `MICROMUX_PROXY_PORT`.

## v0.4.2

- **Sessions that want different proxy ports share one proxy.** A session no longer fails when
  another project's proxy runs on another port; the proxy listens on each session's `proxy.port`
  and serves its routes only there. `examples/proxy-ports` runs two such projects side by side.

## v0.4.1

- **`E` in the TUI shows the selected service's lifecycle events, the timeline agents read with
  `get_service_events`.** It takes the healthcheck pane's place and works in attached TUIs too.
- **`A` in the TUI shows every service's logs in one pane, interleaved in time order.** Each line is
  tagged with its service, and search, scrolling and copying work as in a service's own pane.
- **`micromux attach` types into services and resizes their PTYs.** Press `a` in an attached TUI;
  it resizes the PTYs only while in PTY input mode, so watching never changes them.
- **`/` searches the selected service's logs in the TUI, and `n` / `N` move between the
  highlighted matches.** Matching is literal and smartcase, and works in attached TUIs too.
- **The TUI draws with your terminal theme's colors instead of fixed ones,** so it stays
  readable in light and dark themes alike. A `▶` in the service's status color marks the selected
  service.
- **Session discovery removes the sockets of crashed sessions, and diagnostics stay small.**
  `list_sessions` and other `socket_probes` reports count dead endpoints in `absent_probe_count`
  and list only a few.
- **An allocated port can prefer a well-known port and takes it whenever it is free.** Write
  `{ name: WEB_PORT, prefer: 3000 }` under `allocate_ports`.

## v0.4.0

- **Sessions get a name and stable, collision-free allocated ports.** Configure them with
  `session: {name, domain, port_range}` and `allocate_ports: [VAR, ...]`.
- **A shared per-user `micromux proxy` serves each session's services at their own hostnames.**
  Map hosts such as `app.<session>.localhost`, optionally by `path` prefix, under `routes`.
- **Session URLs and allocated ports show in MCP, `micromux ctl describe` and the TUI.** New MCP
  tool `get_session_urls`; in the TUI, `i` shows the selected service's details and `u` the
  session's.
- **Services with `kind: job` run to completion.** `depends_on` waits for a job to complete and
  `run: manual` runs one only on request; restart attached TUIs and `micromux mcp` after upgrading.
- **`wait_for_healthy` and `wait_for_exit` fail fast behind a dependency that cannot recover.**
- **`micromux ctl wait <service> [--healthy | --exit]` waits from scripts,** with a distinct exit
  code per outcome.
- **`micromux exec` and `micromux env` run commands with, and print, a live session's
  environment.** The MCP tool `get_session_env` returns the same variables.
- **A service's `cleanup` command runs after each of its processes exits,** such as
  `cleanup: {command: docker compose down}`.
- **Service process trees no longer outlive a micromux that dies, even by SIGKILL,** on Unix.
- **`MICROMUX_STATE_DIR` keeps ports, sockets, the proxy and logs apart from your other
  sessions,** for tests and sandboxes.
- **A second start of the same config fails at once, naming the session that holds it.**
  `start_session` now waits out a previous session's cleanups instead of timing out.
- **The TUI supports the mouse, and selected text is copied only on request.** Toggle capture with
  `m`, `--mouse` or `ui.mouse`; copy with `y`, Enter or a right-click.
- **A user config at `$XDG_CONFIG_HOME/micromux/config.yaml` sets `ui.mouse` and
  `ui.copy_on_select`.**
- **Ctrl-C no longer quits the TUI; press `q`.** Ctrl-Z suspends micromux until `fg`.
- **`Ctrl+]` leaves PTY input mode in every terminal, and the mode passes the terminal's own keys
  through.** This fixes Ctrl chords on non-Latin layouts, modified arrows and function keys.
- **Session discovery no longer mistakes the shared proxy's socket for a session.**
- **Displayed commands are shell-quoted,** so a copied command runs the same when pasted.
- **Changing only a service's environment now marks it stale.**
- **A short-lived service no longer gets a blank last line it never wrote.**

## v0.3.0

- **The TUI filters structured logs per service by level, timestamps and fields.** Configure the
  `logs` keys `level`, `timestamps`, `filter_fields` and `fields`, or toggle with `L`, `T` and `F`.
- **The TUI header and footer wrap on narrow terminals, and `?` opens a help overlay.**
- **Services run in the config directory unless they set `working_dir`,** as documented.
- **A disabled or retired service's logs render in gray.**
- **`--version` shows the control protocol version,** as in `0.2.0 (protocol 3.10)`.
- **Reloading an unchanged config no longer reports every service as changed** when the config
  directory is reached through a symlink.

## v0.2.0

- **Variables interpolate consistently across every service field.** **Breaking:** an unset
  variable is now an error, and a shell script in `command` must escape its variables as `$$var`.

## v0.1.4

- **Stopping a service also stops descendants that left its process group,** such as daemonizing
  dev servers.
- **`stop_signal` sets the signal a service is asked to stop with.**
- **Breaking: `restart: on-failure` counts need a separator,** as in `on-failure:3`.

## v0.1.3

- Fix healthchecks that failed with "no such file or directory" after a config reconcile replaced
  their service.

## v0.1.2

- **`stop_grace_period` sets how long a service gets to stop before it is force-killed.**
- **Disk-backed run logs rotate in place,** so one noisy process cannot fill the disk.
- **Breaking: MCP `start_session` requires `micromux mcp --allow-session-start`.**
- **A wedged child or slow client no longer stalls the supervisor or grows its memory.** Output
  written just before exit is kept, and on Windows a service's process tree ends with micromux.

## v0.1.1

- **`env_file` entries can be `optional: true`.**
- **A service held back by unmet dependencies shows as blocked,** and a stalled log ends with a
  line giving the reason.

## v0.1.0

- **`micromux mcp` serves an MCP server through which coding agents control running sessions.**
  Its tools list services, read and follow logs, restart services and wait for health.
- **Each session serves a local control endpoint, driven by `micromux ctl`.** `micromux serve`
  runs a session headless; not yet available on Windows.
- **`micromux attach` opens the TUI on a running session,** such as one an agent started.
- **Agents can start leased runtime services next to the configured ones.** Enable them with
  `control.dynamic_services.enabled: true`.
- **Config edits apply without stopping the session.** `micromux ctl reconcile` or the MCP tool
  `reconcile_config` adds, retires and updates services.
- **Recent runs' logs are kept on disk,** so a crashed run's output survives a restart; see
  `logs.retained_runs`.
- **Top-level `restart`, `healthcheck` and `logs` settings are defaults every service inherits.**
- **The TUI pretty-prints structured JSON logs.** Turn it off with `--no-pretty-json-logs` or
  `ui.pretty_json_logs: false`.
- **Services can start disabled with `disabled: true`.**
- **Healthchecks behave as documented,** including default timings, retry counts and recovery
  after turning unhealthy.
- **Restart backoff, force-kill and shutdown work reliably,** and `R` no longer re-enables disabled
  services.
- **Config mistakes are reported.** Unknown keys warn, or fail with `--strict`.
- **Single-quoted `env_file` values stay literal,** so a `$` in a password survives.
- **TUI and logging fixes** for scrolling, screen snapshots, blank lines and terminal restore; `-v`
  and `-q` set the log level.
- **Release archives for arm64 and amd64 on Linux, macOS and Windows,** and documentation at
  romnn.github.io/micromux.

## v0.0.7

- The Homebrew cask declares macOS and Linux support.

## v0.0.6

- Clear a service's logs when it restarts.

## v0.0.5

- Add a `--version` flag.

## v0.0.4

- Emulate a full terminal for service output, so interactive programs such as `htop` render
  correctly.

## v0.0.3

- No user-facing changes.

## v0.0.2

- First release: a local process supervisor with a terminal UI that runs the services in
  `micromux.yaml` with Compose-style `depends_on` conditions, healthchecks and restart policies.
- Show each service's logs with ANSI color, restart a service with `r` or all with `R`, disable and
  enable one with `d`, and send input to a service in PTY-backed attach mode with `a`.
