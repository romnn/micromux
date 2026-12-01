# 9. The owner of a run's processes finishes its teardown, and shutdown only stops waiting for it

**Status:** accepted · **Date:** 2026-12-01 · supersedes the watchdog of [ADR 8](0008-the-service-shim-owns-its-cleanup.md): its decision that the watchdog reports, C3, and C5 for services without a cleanup

## Context

A run's teardown ran inside the run's task (issue #147): it escalated the stop and swept the process table, killed the escapees it had retained, and opened, prepared, ran and mirrored the cleanup and its log.
Each of those steps can block.
Shutdown aborts the run tasks once its drain deadline passed, then joins them, so:

- Blocking teardown I/O held up shutdown, on a current-thread runtime the drain deadline itself, and held up an ordinary restart whose stop escalated.
- A direct run aborted mid-teardown lost the kills of the escapees its stop had retained, and lost its cleanup or the kill of the cleanup's process group.
- A sweep after the leader's reap expanded the leader's old process group number, which the kernel may have reused by then (issue #146).

The class of bug is one owner too few: a cancellable task was both the observer of a run and the owner of teardown work that can block.
A shutdown that returns at a deadline cannot also guarantee that blocking work it owns has finished; #144 tried both a bounded join and a second runtime with process-wide kill queues, and each lost the guarantee elsewhere.

## Decision

- **The scheduler decides when to stop waiting; the owner of a run's processes decides how to stop them, reaps them and cleans up after them.**
  The owner outlives the drain's deadline.
- **The owners.** A contained run's processes belong to its shim, as [ADR 8](0008-the-service-shim-owns-its-cleanup.md) decided.
  A direct run's process belongs to the launch's thread, which keeps the child from its spawn until it is reaped, carries the descendants its stop retained past the leader's exit, and runs the cleanup through the cleanup's final group kill and wait.
  On Windows the launch's thread likewise waits for the child, closes the service's job before the cleanup starts, and runs the cleanup in a job of its own, which it closes before it writes the log's footer.
  A stop, or the loss of the task, closes the service's job at once, before the wait for the child goes on, so a child whose exit hangs holds up none of the rest of its tree.
- **The run's task observes.** It asks the owner for the stop and reads the owner's reports: the service's end, the cleanup log's header and the cleanup's outcome, which a direct child's owner reports as a shim that owns the cleanup does.
  It ends the probe before it ends its requests, which is the owner's cue to run the cleanup, mirrors the cleanup's log, and reports `Exited` once the owner ended.
  A lost task ends the requests too: a shim reads its closed channel as before, and a direct child's owner kills what is left of the process tree at once, reaps it and runs the cleanup.
  However the leader ended, on a stop, on the loss of the task or on its own, a direct child's owner kills what it left in its group before the reap, see D5.
- **The owner decides when the terminal hangs up.** A direct child's owner reports its force-kill, and the task hangs the terminal up a little after that, should the child still be there; the task keeps no deadline of its own, which a slow walk of the process table could outrun.
- **The task keeps the supervisor's end of a contained run's channel from its allocation**, so a launch stuck on its thread cannot delay the end of file that a lost task gives the shim.
- **The supervisor never signals a contained service's shim.** A shim that stalls keeps its run stopping, a restart waits for it, and shutdown stops waiting at its deadline while the shim goes on, past the CLI's exit too.
- **The leader stays unreaped until the last sweep that uses its group's number.**
- **The cleanup log's mirror reads on a thread of its own**, off the session's runtime and off the owner.
- **What stays.** The drain's budget, and its abort and join of the run tasks, whose drop closes the task's ends and releases its handles.
  The reaper stays passive, and adopts only the shims of lost tasks.

## Guarantees

- **Contained runs, the Unix CLI's default:** the teardown and the cleanup finish whatever happens to the supervisor, unless the shim, a filesystem or the kernel wedges.
- **Direct runs, an embedding without containment:** the teardown and the cleanup finish while the host process lives, after the drain returned and after the runtime was dropped.
  A host that exits at once leaves them best effort: a child can outlive it, one whose spawn returned just before the exit included.
  `Micromux::start` documents this.
- **The drain's deadline bounds the wait for runs whose teardown blocks.**
  The health probe's synchronous spawn and the session registry's waits stay outside that bound.

## Decisions

### D1. The owner of the process tree, instead of a bounded join or a second runtime

- *Why:* the deadline ends the observation and cancels no teardown, and no kill or cleanup passes between owners.
- *Rejected:* a join timeout, with the kill moved to the reaper (55967fa in #144). The cleanup could be dropped, the kill was lost at the host's exit, and the timeout cannot fire on a current-thread runtime.
- *Rejected:* a teardown thread with a runtime of its own, plus kill and flush queues on the reaper that shutdown waits for (94acf74 in #144). Shutdown was unbounded again on a queue every session shares, a queued kill could hit a shim that owns the cleanup, and the Windows job was held during blocking I/O.
- *Cost:* one longer-lived thread per running direct run, the launch's own, which polls its child at 100 ms between the run's requests.
- *Revisit* if an embedding needs the teardown to outlive the host's exit; that needs an owner outside the host, which containment is.

### D2. No deadline of the supervisor's for a contained service's shim

- *Why:* the shim enforces the stop's grace period and the cleanup's timeout itself, and a supervisor that kills it would be a second teardown authority. The watchdog that only logged an overrun bought nothing that the run's stopping state does not show.
- *Supersedes* ADR 8's decision that the watchdog reports, and kills only what owns no cleanup, its C3, and its C5 for services without a cleanup, whose shims the watchdog killed: no contained service's shim, with a cleanup or without, has a deadline of the supervisor's.
- *Consequence:* a shim that never exits, such as a suspended one, keeps its run stopping until it does.

### D3. The leader stays waitable until the last sweep of its group

- *Why:* an unreaped leader keeps its pid, so its group's number names no other group while the owner sweeps it.
- *Rejected:* retiring the group's number at the reap and sweeping only the retained identities, which loses the members a stop's signal handler forks after the last walk.
- *Consequence:* a descendant that polls the leader with `kill -0` sees it alive until the sweep ended.

### D4. The mirror reads off the runtime and off the owner

- *Why:* a read that a stalled filesystem holds up must hold up neither the drain nor a kill or a reap.
- *Consequence:* a stalled mirror holds up its own run's `Exited`, and loses what it did not read once the session ended.

### D5. A direct leader's exit, on its own or not, ends what it left in its group

- *Why:* the leader's exit and the loss of the task reach the owner in either order, so a sweep that only a stop or the loss started depended on which the owner saw first.
- *How:* with no grace period left and nothing retained by a stop, the owner kills the group by its number, which the unreaped leader keeps, so the kill needs no process table and reaches nothing outside the group. Only a stop's grace period, or what the stop retained, sends the sweep through the process table.
- *Rejected:* checking the task's requests once more at the exit, which only moves the race to the moment after that check.
- *Consequence:* a process that a direct service's leader leaves in its group, and that outlives the terminal's hangup, is killed as soon as the leader exited, unless a stop's grace period still runs. A shim that owns the cleanup stops such a process too, with a grace period of its own.
  Any other shim kills it at once, see [ADR 10](0010-probes-and-cleanups-are-owned-from-their-spawn.md).

## Consequences

- Shutdown returns by its deadline on a runtime of any flavor.
- A direct run that loses its task still runs its cleanup, as a contained one does.
- A contained run whose shim predates the offer still prepares the cleanup-only shim and its log from the task ([ADR 8](0008-the-service-shim-owns-its-cleanup.md), C6), so that skew's preparation can still block the task.

## References

- `crates/micromux/src/scheduler/pty/run/mod.rs`: the run's task, `Launch`, `OwnedCleanup`
- `crates/micromux/src/scheduler/pty/owner.rs`: `Finish`
- `crates/micromux/src/scheduler/pty/unix/owner.rs`: `Owner`; `crates/micromux/src/scheduler/pty/unix/child.rs`: `RunChild`; `crates/micromux/src/scheduler/pty/unix/termination.rs`: `ProcessTarget::reap_escapees`
- `crates/micromux/src/scheduler/pty/windows.rs`: `Owner`, `RunChild`
- `crates/micromux/src/cleanup/mod.rs`: `Cleanup::run`, `LogMirror`
- `crates/micromux/src/scheduler/mod.rs`: `drain_on_shutdown`, `abandon_runs`
- `crates/micromux/src/lib.rs`: `Micromux::start`
- `crates/micromux/src/scheduler/pty/run/tests.rs`
- Issues #144, #146 and #147
