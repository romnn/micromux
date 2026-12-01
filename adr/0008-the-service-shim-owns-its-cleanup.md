# 8. The service's shim owns its cleanup from the command's start, and the supervisor only observes it

**Status:** accepted · **Date:** 2026-12-01 · supersedes A10 of [ADR 6](0006-shared-resource-reservations.md), as [ADR 7](0007-reservations-are-requests-to-run.md) carries it over, for launches whose shim owns the cleanup · the watchdog, in its decision below, C3, and C5 for services without a cleanup, is superseded by [ADR 9](0009-the-owner-of-a-runs-processes-finishes-its-teardown.md), and C5 for probes by [ADR 10](0010-probes-and-cleanups-are-owned-from-their-spawn.md)

## Context

A contained service's configured `cleanup` passed from the service's containment shim to the supervisor, and nothing confirmed that the supervisor took it (issue #138):

- When the supervisor looked alive, the shim exited without running the cleanup.
- The supervisor started a cleanup-only shim only after it had reaped the service's shim.

A supervisor that died in between, through a second Ctrl-C, `kill -9` or the OOM killer, left the cleanup with no owner, and a restarted session did not wait for it.
A stress run hit one variant: a shim took the terminal's hangup from a dying supervisor as a stop, and its last liveness check still saw the supervisor alive.
A run's task that shutdown aborts before it sees the shim's exit lost the cleanup the same way (#147).

The class of bug is a lost handoff: the obligation to clean up lived only as work the supervisor was expected to do after the shim exited.
A better liveness check, or an acknowledged handoff, still leaves a moment in which the obligation passes between processes.

## Decision

- **The shim owns the cleanup.** For a contained service with a cleanup, the supervisor offers the shim the cleanup over the run's lifecycle channel, queued before the spawn, with the run's generation for the log's header.
  A shim that accepts owns the cleanup from the command's start on.
  Before the exec it takes the cleanup lock and the resource fence, and it holds both through the service's teardown, the wait for the end of the supervisor's requests, the cleanup and the cleanup's reap.
  A confirmed exec failure releases both without a cleanup.
  A natural exit and a requested stop reach the same teardown and cleanup: the shim stops what is left of the service's processes before it reports their end.
- **The wire.** The shim reports a start that owns the cleanup, the service's end, that the log holds its header, and the cleanup's outcome, in which a timeout is a record of its own rather than exit code 124.
  The supervisor sends the offer and a stop request that keeps the channel open, and it ends its requests by shutting its end down for writing.
  Until a start that owns the cleanup has arrived, a stop ends the requests at once, as before: a shim from before the offer discards requests, and no probe can have started yet.
  No record carries the generation after the offer, and nothing is acknowledged.
- **The probe ends before the cleanup on the live path.** On the service's end the supervisor publishes `CleanupStarted`, which clears the pid, the uptime and the readiness, then ends and joins the run's probe, then ends its requests.
  The shim waits for that end of file without a deadline.
  A closed channel reads the same: a supervisor or a run's task that is gone asks for nothing more, and the probe's own shim stops the probe on its own end of file.
  A run's task that is lost ends its probe as it drops, and a probe checks its cancellation before it spawns.
- **The watchdog reports, and kills only what owns no cleanup.** From the moment an offered shim could own the cleanup, that is an offered launch with no confirmed start without it and no confirmed failure, the supervisor's stop watchdog only logs an overrun of the whole budget.
  It stays lethal for confirmed legacy starts and confirmed exec failures.
  The shim enforces the service's and the cleanup's timeouts itself.
- **Workloads run in process groups of their own.** The service leads a group of its own, which is the terminal's foreground group, so the terminal's signals reach it as before.
  Unlike the shim's group, that group is not orphaned, so a `Ctrl-Z` typed into the terminal suspends the service, and a restart of the service recovers it.
  The cleanup leads a session of its own, so it runs without a terminal, as a cleanup always has: in the shim's session it could open the service's terminal and stop on reading it.
  The shim's sweeps, graceful and forced, and its fallback without a process table target those groups, never the shim's.
- **The lock fails the launch.** A shim that cannot take the cleanup lock reports a failed start and runs nothing.
  A wait for a busy lock gives up on the supervisor's stop or death.
  The deadline the shim records in the lock is a restarted session's wait budget, refreshed as the teardown starts and again as the cleanup starts: an estimate, not a bound, since the wait for the end of the requests has none.
- **The supervisor observes.** The shim writes the cleanup log's header and footer.
  On its report that the header is written, the supervisor mirrors the log read-only from past the header, never truncates it, and never opens it before.
  It mirrors the rest before the run's final `Exited`, and carries the typed outcome in the run's end.
  A shim that exits without reporting the outcome leaves it unknown, which is reported as a failed cleanup and never run again.

## Decisions

### C1. One owner from the exec on, instead of an acknowledged handoff

- *Why:* nothing passes between processes at the moment a supervisor can die; dropping the channel, by death or by a lost task, leaves the cleanup to its owner.
- *Rejected:* the handoff that issue #138 first proposed, in which the shim waits for the supervisor to acknowledge an ended record. A supervisor that dies after it spawned the cleanup-only shim but before it acknowledged leaves two shims that each read an end of file as permission to run the cleanup.
- *Rejected:* a stricter liveness check before the shim exits. Any check leaves the window between the shim's exit and the supervisor's next step.
- *Revisit* if a cleanup has to run in the supervisor's process, which no contained launch needs.

### C2. The probe's ordering without a probe pipe

- *Why:* a live supervisor joins the probe before it ends its requests, which is today's guarantee; when the supervisor or the run's task is gone, nothing guaranteed the ordering before either.
- *Rejected:* a pipe per probed run, whose writers are the probe's admission and the probe's shim, and which the service's shim waits to reach its end of file. It adds a cross-process protocol for a guarantee a crashed supervisor never had.
- *Consequence:* when the owner is lost, the cleanup can overlap a probe that is still stopping.

### C3. A diagnostic watchdog for a shim that may own the cleanup

- *Why:* the wait for the end of the requests has no deadline, and a stalled filesystem or scheduler can stretch the teardown; a kill near the end of any budget cuts the cleanup short and releases the lock and the fence before it ended.
- *Rejected:* a lethal watchdog past the whole budget of the stop, the probe's stop, the cleanup's timeout and margins.
- *Consequence:* a shim that wedges once it may own the cleanup holds its run open; shutdown's drain deadline abandons the run.

### C4. Workloads in groups of their own

- *Why:* without a process table, the shim's fallback killed its own group, the shim included, so a service that ignores its stop signal lost its cleanup.
  On macOS a worker re-parented away from the shim stays reachable through its group.
- *Rejected:* keeping the command in the shim's group and killing only the command's pid in the fallback, which leaves the command's group members alive.

### C5. The offer goes only to contained services with a cleanup

- *Why:* probes and services without a cleanup keep their stop and their lethal watchdog unchanged.

### C6. Version skew in both directions

- A newer shim under an older supervisor finds no offer, or no channel at all, and keeps the earlier division of work, `--cleanup-only` included.
- A newer supervisor with a shim that accepts the channel but predates the offer gets a start without the cleanup, which selects the earlier path: the cleanup-only shim and its fence handoff of A10.
- A shim older than the channel rejects the channel's flag and starts nothing, so the launch fails. It is never retried: an end of file alone cannot tell that the command did not run.
- The control protocol does not change ([ADR 2](0002-control-protocol-stays-backward-compatible.md)).

### C7. The end of the requests releases the cleanup, not a record

- *Why:* the shim reads a closed channel as the release anyway, for a supervisor or a run's task that is gone. A write half-close queues no data, so it cannot fail for want of memory, where a lost record would leave a healthy shim waiting with the lock and the fence held.
- *Rejected:* a go record after the probe's join, which repeated the end of file's meaning.

## Consequences

- A cleanup is no longer lost when the supervisor dies as a service ends, or when a shutdown aborts the run's task.
- A supervisor that is alive but never ends its requests holds the cleanup back; that is part of #147.
- The cleanup's log names the run it followed even when the supervisor died.
- The cleanup-only shim and A10's fence handoff stay, only for shims from before the offer.
- #147 keeps the shutdown deadline's trade-off, blocking supervisor I/O, and the direct child's teardown.

## References

- `crates/micromux/src/containment/lifecycle.rs`: the records, `PendingStart::offer_cleanup`, `Lifecycle::request_stop`, `Lifecycle::end_requests`, `ShimEnd::next_request`
- `crates/micromux/src/containment/shim/mod.rs`: `run`, `start`, `lock_owned_cleanup`, `finish_owned`, `wait_for_the_end_of_requests`, `clean_up`, `stop_group`; `crates/micromux/src/containment/shim/workload/mod.rs`: `Placement`
- `crates/micromux/src/scheduler/pty/run/mod.rs`: the offer, `OwnedCleanup`, `Probe`
- `crates/micromux/src/health_check/mod.rs`: `run_loop`'s check before a probe
- `crates/micromux/src/cleanup/mod.rs`: `LogMirror`; `crates/micromux/src/cleanup/unix.rs`: `try_lock`, `record_deadline`
- `crates/micromux-cli/tests/containment.rs` and `crates/micromux/src/scheduler/pty/run/tests.rs`
- Issues #138 and #147
