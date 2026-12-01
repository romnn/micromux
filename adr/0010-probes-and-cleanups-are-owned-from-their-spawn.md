# 10. Every child a probe or a cleanup starts has an owner from its spawn through its reap, and a probe's shim stops the probe on its channel's end

**Status:** accepted · **Date:** 2026-12-01 · supersedes C5 of [ADR 8](0008-the-service-shim-owns-its-cleanup.md) for probes

## Context

Health probes and the cleanup-only shim were spawned with `tokio::process::Command` (issue #145).
Tokio 1.54 forks and execs the child first, and registers its pipes and its exit watch afterwards.
A registration that fails there drops the `std::process::Child` before `kill_on_drop` exists, so the child runs on with nobody to stop or reap it, while the attempt reads as a failed spawn.

The supervisor stopped a contained probe by killing its shim's process group from outside (issue #150).
A descendant the probe started in another group or session escaped that kill, since only the shim, a subreaper on Linux, could still reach it, and it could overlap the service's cleanup.
A probe that exited on its own left such a descendant too.
The run's join of its probe gave up after two seconds, so the cleanup could start while the probe still stopped.

The class of bug is the one [ADR 9](0009-the-owner-of-a-runs-processes-finishes-its-teardown.md) names for a run: from a successful spawn through teardown and reap, one surviving owner must hold both the obligation to finish and the means to act on the right processes, even when the one observing it fails or goes.

## Decision

- **Everything a launch registers comes before its spawn:** a probe's output pipes with their readers on the runtime, its lifecycle channel, and the subscription to `SIGCHLD` with the reaper.
  No probe or cleanup is launched through `tokio::process`.
  `PendingStart::spawn` takes the shim's end and closes the launch's copy after the spawn, so nothing fallible follows a successful spawn.
- **Two kinds of owner, one type each in `child_process`.**
  An `OwnedChild` is a child that a thread of its own owns, a direct probe's or a direct cleanup's: it leads a process group of its own on Unix, and on Windows sits in a kill-on-close job, outside which it is killed and waited for.
  Its owner observes its exit without reaping it and gives a stop its grace period.
  Then its finish kills the original group and the child itself, which may have moved to another group, waits for the child's exit without reaping it, kills the group once more for what the child forked meanwhile, and reaps the child.
  The unreaped child keeps the group's number from naming another group until that reap; a status that another waiter took ends every signal to it.
  The finish waits for that exit in one blocking call, tried once more when interrupted, rather than polling, and goes on without it should it fail, so a check that keeps failing cannot hold up the reap.
  A `ShimChild` is a containment shim that the supervisor waits for on its runtime, a service's, a probe's or a cleanup-only one; dropped before its reap, it goes to the reaper with the run's fence, and nothing signals it but the last resort against a cleanup-only shim past its timeout.
- **A direct probe's owner is a thread of its own**, started before the spawn.
  The closing of its task's stop channel is the stop, by the task or by the task's loss, and it reports the probe's end only after the last kill and the reap.
- **A contained probe's stop is its channel's end of file.**
  On a cancellation, a timeout or a failed start report, the probe's task closes its end and waits until the shim exited and is reaped.
  A probe's shim gets no grace period, and the supervisor never signals it.
- **Every shim kills what its command left in its process group once the command exited on its own**, at once, a probe's and a service's without a cleanup alike, as the owner of a direct run kills what its leader left in its group ([ADR 9](0009-the-owner-of-a-runs-processes-finishes-its-teardown.md), D5).
  What left the group, such as a process in a session of its own, is left alone; only a stop reaches it.
  A shim that owns the cleanup keeps stopping what the service left with the service's grace period, before the cleanup.
  A supervisor from before the channel that signalled its stop kills what is left itself once its grace period is over, so its shim kills nothing when the command exits after that signal.
- **The run waits for its probe without a deadline** before it ends its requests, which releases the cleanup; the shutdown's drain still bounds a shutdown.
- **The cleanup-only shim's go is the end of its stdin**, which the supervisor closes, and which a supervisor or a run's task that is gone closes too.

## Decisions

### D1. An owned launch instead of Tokio's

- *Why:* an error after the fork cannot lose the child, since everything fallible came first, and the owner holds the child from the spawn on.
- *Rejected:* handling Tokio's spawn error, which no longer has the child.
- *Cost:* a thread per attempt of a direct probe, which polls its probe's exit every 10 ms.

### D2. The end of file stops a contained probe, instead of the supervisor's group kill

- *Why:* only the shim reaches the probe's descendants outside its group, and a second authority over the probe's stop would race the shim's.
- *Supersedes* C5 of ADR 8 for probes: a probe no longer keeps the supervisor's kill of its shim's group, nor a deadline of the supervisor's on its stop.
- *Consequence:* a probe's shim that wedges holds its run's cleanup back, as a service's shim holds its run.

### D3. One rule for a natural exit: the command's group, killed at once

- *Why:* a probe's shim and that of a service without a cleanup get the same arguments, so one rule serves both without telling them apart.
  What a command leaves in its group once it exited on its own is not meant to run on, and a direct run ends it the same way.
- *How:* the shim leads the group the command shares, so it kills each member but itself with `SIGKILL`, as one read of the process table finds them, rather than the group by its number; the live shim keeps that number from naming another group.
  A member that died since the last reap is a zombie that the table leaves out, so the shim reaps once more before it exits.
- *Rejected:* telling a probe's shim by its missing terminal, or by a flag for probes, which is a mode an older shim rejects; sweeping a probe's descendants outside its group on every natural exit, which reaches beyond what a direct run's owner kills.
- *Consequence:* a service without a cleanup that leaves a process in its group when it exits on its own, one that ignores the terminal's hangup included, has that process killed.

### D4. Not built

A launcher for every child, a thread per contained attempt, a new lifecycle message, and a barrier across processes for shutdown each add machinery that these guarantees do not need.

## Limits

- On macOS a descendant that was orphaned outside the shim's tree and group before the stop escapes.
- Where the process table cannot be read, the shim's stop reaches only the probe, by its pid, and the probe's process group, and a natural exit kills nothing, since the shim cannot spare itself in the group it leads.
- A probe's descendant outside the probe's group outlives a probe whose command exits on its own, even one that exits just as its cancellation arrives.
- When the run's task is lost or the supervisor dies, the probe's stop and the cleanup can overlap, as ADR 8's C2 accepts.
- `session/git.rs` still runs `git` and `gh` through Tokio, so a registration that fails after their fork leaves them without an owner.
- A shim from before this decision, which only a downgrade on macOS starts, leaves what a finished command left in its process group.
- A member that forks after a pass of the natural-exit kill listed the process table, and exits before its row is read, leaves a child that the pass misses, which ends the kill when it finds no member.
- A finish cannot make sure that no member of a direct child's original group is left: on macOS a group kill reaches only the members it listed, so a worker that the first kill missed can fork again after the last one, and when the wait for the child's exit fails, so can the child's last fork.
  A finish means that the child was reaped and its group was killed on a best-effort basis, the last time after the child's exit when that was seen.
  It has no bound in time while the child is stuck in uninterruptible I/O.
- A shim's sweeps give up after their last pass, so a process that survives every pass, such as one in uninterruptible I/O, outlives the shim, and the cleanup can run beside it.
- A command that exits at once on the stop signal of a supervisor from before the channel can be reaped before the shim saw that signal, and the shim then kills what the command left at once.
- A filter that keeps failing the wait for a probe's shim with an error other than `ECHILD` ends the probe's wait early, and the reaper, whose wait fails too, lets go of the shim unreaped.
- On macOS, a child that an embedding spawns itself, without micromux's fork hook, before a probe's lifecycle socket or a cleanup's go pipe is marked close-on-exec can inherit the supervisor's end.
  The probe then stops only once that copy closes or its command exits, and a cleanup-only shim may miss its go until the supervisor kills it past its timeout.

## References

- `crates/micromux/src/child_process/unix/owned.rs`, `crates/micromux/src/child_process/windows.rs`: `OwnedChild`
- `crates/micromux/src/child_process/unix/shim.rs`: `ChildExits`, `ShimChild`; `crates/micromux/src/child_process/unix/reaper.rs`
- `crates/micromux/src/health_check/mod.rs`: `launch`, `Process`; `crates/micromux/src/health_check/owner.rs`: `DirectProbe`; `crates/micromux/src/health_check/unix.rs`: `ContainedProbe`
- `crates/micromux/src/cleanup/mod.rs`: `Cleanup::run`, `wait_direct`; `crates/micromux/src/cleanup/unix.rs`: `ShimProcess`
- `crates/micromux/src/containment/lifecycle.rs`: `PendingStart::spawn`; `crates/micromux/src/containment/shim/mod.rs`: `run`
- `crates/micromux/src/scheduler/pty/run/mod.rs`: `stop_health_task`
- Issues #145 and #150
