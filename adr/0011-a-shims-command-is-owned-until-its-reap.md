# 11. A shim's command is owned until its reap, and a sweep scans only the group its unreaped leader keeps

**Status:** accepted · **Date:** 2026-12-01

## Context

The containment shim reduced the command it started to a copyable pid and process group number (issue #153).
Its waits for the orphans it adopts as a subreaper on Linux waited for any child, so they reaped the command as soon as it exited: in its watch over the command, in a stop's graceful and forced passes, and in the wait for a cleanup.
Later code still swept the command's group by that number: the forced pass, the kill without a process table, and the teardown of a cleanup the shim owns.
Once every member of that group was gone, the kernel could give the number to a new group, which the shim would then kill.
[ADR 9](0009-the-owner-of-a-runs-processes-finishes-its-teardown.md), D3, closed the same gap for direct runs, whose owner keeps the leader unreaped until the last sweep of its group.

Both sweepers, the shim's and the direct owner's, also scanned every group a descendant had been seen in.
An unreaped leader keeps only its own group's number; a descendant's group that emptied since may name an unrelated group, and a fresh stamp of its member only identifies which unrelated process was found.

The class is the one [ADR 10](0010-probes-and-cleanups-are-owned-from-their-spawn.md) names: the means to act on processes outlived the evidence that they are the run's.

## Decision

- **The shim's command is an `OwnedChild`**, held by a `Workload`, the only way the shim signals the command or its group, or scans the group for members.
  Only `Workload::finish` reaps the command, after a last kill of the group the command leads, and it consumes the `Workload`, so no signal to the group and no scan of it can follow the reap.
  A command that shares the shim's group is reaped without a kill: the shim's own kills reach that group, whose number the shim keeps.
  This holds for every command a shim starts: a service's or a probe's, the cleanup a shim owns, and the cleanup of a shim without an offer or of a cleanup-only shim.
- **The shim's waits leave the command waitable.**
  On Linux they look for an exited child without reaping it, and reap only one that is not the command, by its pid.
  On macOS the shim adopts no orphan, so its waits reap nothing while it holds a command.
- **A sweep scans the command's group until it finds nothing there.**
  The forced pass scans the group while the unreaped command keeps its number; once a scan finds nothing, the command's finish reaps it, and the pass goes on through the shim's tree until the shim has no child left.
- **Without a process table, a command in a group of its own keeps that group to the end of the grace period**, however early it exits, and the group is killed then.
  A command that shares the group the shim leads, whose number the shim keeps, is reaped as soon as it exited, as before.
- **A sweep scans no group but its leader's**, whose number the unreaped leader keeps, or the shim, for the group it shares with its command.
  Retained processes are reached by their stamps, and what they forked by walking down from them.
- **What stays:** the shim's signal forwarding, its subreaping and its lifecycle protocol, and the direct run's owner of [ADR 9](0009-the-owner-of-a-runs-processes-finishes-its-teardown.md).

## Decisions

### E1. The shim reuses `OwnedChild`

- *Why:* its finish kills the group, kills the child, waits for the exit without the reap, kills the group again and reaps, which is the order the shim needs for a command in a group of its own.
- *Rejected:* a second type for an owned child in the shim, beside `OwnedChild`.
- *Rejected:* finishing a command that shares the shim's group the same way, whose kill would reach a group the command made for itself, such as with `setsid`, which a natural exit leaves alone ([ADR 10](0010-probes-and-cleanups-are-owned-from-their-spawn.md), D3).
- *How:* `OwnedChild::spawn_placed` spawns a command that the shim's hooks place, `OwnedChild::reap` reaps one without a kill, and `OwnedChild::pid` ends once another waiter took the child's status.
- *Cost:* `Workload::finish` waits up to a second for the command's exit before it reaps it, since the wait of `OwnedChild::finish` has no bound, so the shim still gives up on a command that survives its kills.

### E2. Look without reaping, then reap by pid

- *Why:* the shim goes on collecting the orphans it adopts while the command runs, which matters for a long-lived service.
- *Rejected:* only adding `WNOWAIT` to the wait for any child, which never reaps anything once the command exited.
- *Consequence:* the kernel finds exited children in the order they became the shim's, so once the command exited, the orphans that exit after it stay zombies until the command's finish, which reaps them after the command, also when the shim gave up on it.
  The process table counts no zombie, so no sweep waits for them.

### E3. The whole grace period without a process table

- *Why:* the shim can kill the command's group only while it keeps the command unreaped, and the unreaped command hides from the shim's waits whether any other child is left.
- *Rejected:* killing the group as soon as the command exited, which cuts short a member that stops more slowly than the command, such as the job of a shell that exits on the stop signal.
- *Rejected:* reaping the command as soon as it exited and no longer killing its group, which leaves running a member that ignores the stop signal.
- *Consequence:* where the process table cannot be read, the stop or natural exit of a service whose shim owns its cleanup, and a cleanup past its timeout, take the whole grace period.

### E4. No group a descendant was seen in

- *Why:* nothing keeps such a group's number, and a sweep cannot tell its members from those of an unrelated group.
- *Rejected:* keeping such a group's number by leaving one of its members unreaped, which a sweep can do only for its own children.
- *Consequence:* a process that only such a group still reached escapes: one orphaned outside the tree of a direct run's leader, or outside a shim's tree on macOS, after the last walk that could see it.
  On Linux the shim is the subreaper of its descendants, so its tree still reaches them.

## Limits

- On Linux, once the command exited, the orphans that exit after it stay zombies until the command's finish.
- A syscall filter that refuses `waitid` but allows `wait4` hides the command's exit from the shim, which then reads the command as running: a service keeps running until it is stopped, a cleanup that ended reads as timed out, and a finish waits out its second for an exit it cannot see.
  On Linux such a filter also keeps the shim from reaping its adopted orphans while it holds a command.
  [ADR 10](0010-probes-and-cleanups-are-owned-from-their-spawn.md) accepts a like limit of a filter that fails the wait for a probe's shim.

## References

- `crates/micromux/src/child_process/unix/owned.rs`: `OwnedChild::spawn_placed`, `OwnedChild::pid`, `OwnedChild::reap`, `OwnedChild::finish`
- `crates/micromux/src/containment/shim/workload/mod.rs`: `Workload`, `Placement`, `reap_children`; `crates/micromux/src/containment/shim/workload/linux.rs`: `reap_children_but`
- `crates/micromux/src/containment/shim/mod.rs`: `watch`, `clean_up`, `stop_group`, `kill_group_members`, `wait_for_cleanup`
- `crates/micromux/src/process_tree/mod.rs`: `expand_survivors`
- `crates/micromux/src/scheduler/pty/unix/termination.rs`: `ProcessTarget::kill_tree`, `reap_retained`
- `crates/micromux/src/containment/shim/tests.rs` and `crates/micromux/src/scheduler/pty/unix/tests.rs`
- Issues #146 and #153
