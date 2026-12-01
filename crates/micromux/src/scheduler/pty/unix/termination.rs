//! Stopping a PTY service's process tree on Unix: signals to the leader's process group, plus a
//! pid-reuse-safe sweep of the descendants that escaped the group.
//!
//! Everything here blocks, on the process table and on the grace periods, so it runs on the
//! thread that owns the leader, see [`super::owner`].

use std::collections::HashSet;
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::sys::signal::Signal;
use nix::unistd::Pid;

use crate::process_tree::{Descendant, ProcessStamp};
use crate::scheduler::{RunId, ServiceID};

/// Delay between post-SIGKILL verification rounds, long enough for the kernel to
/// reparent and reap killed orphans.
pub(super) const KILL_VERIFICATION_INTERVAL: Duration = Duration::from_millis(200);

/// Poll interval while waiting out the remaining grace period for retained descendants.
const REAP_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// What the stop needs to know about the spawned child besides its pid, observed right after the
/// spawn.
#[derive(Clone, Copy)]
pub(super) struct LeaderIdentity {
    pub(super) process_group_leader_id: Option<i32>,
    /// Identity of the direct child at spawn time, anchoring pid-reuse-safe descendant
    /// sweeps.
    pub(super) stamp: Option<ProcessStamp>,
}

impl LeaderIdentity {
    pub(super) fn observe(pid: Option<u32>, service_id: &ServiceID) -> Self {
        // The pty slave spawn calls `setsid()` in the child before exec, making it a session
        // and process-group leader, so its pgid equals its pid. Deriving the group from the
        // pid avoids `tcgetpgrp` on the master, which reports a sentinel naming no existing
        // group once the child exits before the query.
        let process_group_leader_id = pid.and_then(|pid| i32::try_from(pid).ok());

        // Record the child's identity while its pid is guaranteed fresh, so later descendant
        // sweeps can detect pid reuse instead of walking a stranger's process tree.
        let stamp = pid.and_then(crate::process_tree::stamp);
        // A missing stamp disables the descendant sweep for this run's whole lifetime; the
        // process-group kill and PTY teardown remain, but escapees would leak silently, so
        // the degradation must be visible.
        if stamp.is_none() {
            tracing::warn!(
                ?pid,
                service_id,
                "cannot identify the spawned child; descendant sweep disabled for this run"
            );
        }
        Self {
            process_group_leader_id,
            stamp,
        }
    }
}

/// The spawned process tree the supervisor stops: the leader, its process group, and the
/// descendants that escaped the group.
///
/// It signals the leader by its pid, so its owner calls it only while the leader is unreaped.
pub(super) struct ProcessTarget {
    pub(super) pid: Option<u32>,
    pub(super) process_group_leader_id: Option<i32>,
    /// Identity of the direct child at spawn time, anchoring pid-reuse-safe descendant
    /// sweeps.
    pub(super) leader_stamp: Option<ProcessStamp>,
    /// Descendants observed while the leader was alive.
    ///
    /// The kernel reparents a process's children when it exits, so a walk rooted at a
    /// dead leader finds nothing. Retaining what earlier passes saw is the only way to
    /// still reach an escapee once the leader is gone.
    pub(super) retained: Vec<Descendant>,
    /// Stamps whose deaths still need best-effort confirmation after `Exited`.
    unverified: Vec<ProcessStamp>,
}

impl ProcessTarget {
    pub(super) fn new(pid: Option<u32>, leader: LeaderIdentity) -> Self {
        Self {
            pid,
            process_group_leader_id: leader.process_group_leader_id,
            leader_stamp: leader.stamp,
            retained: Vec::new(),
            unverified: Vec::new(),
        }
    }

    /// Sends the stop signal to the leader's group and every retained descendant.
    pub(super) fn stop(&mut self, stop_signal: crate::spec::StopSignal) {
        // Snapshot before signaling: this is the last moment the leader is
        // reliably alive, and once it exits its descendants reparent away and
        // become undiscoverable.
        self.refresh_retained();
        let signal = stop_signal.to_nix();
        let delivery = self.signal_leader(signal);
        signal_descendants(
            &self.retained,
            self.leader_group(),
            delivery == LeaderSignal::Group,
            signal,
        );
    }

    /// Force-kills the leader, its group, and every descendant the sweep reaches: those an
    /// earlier stop retained, those a last walk still finds through the leader, and those an
    /// expansion of both finds since.
    ///
    /// It escalates a stop past its grace period, and it kills the process tree of a run whose
    /// task is gone, which may have forked or escaped the group since its spawn, so neither leaves
    /// an escapee that keeps the PTY open or outlives the run.
    /// The leader's owner runs it while it holds the unreaped leader, so the leader's pid still
    /// names the leader.
    ///
    /// Converges with [`reap_retained`] on the same final operation: expand the retained stamps
    /// and recorded groups, then SIGKILL the expanded set.
    /// The expansion is what recovers workers forked since the snapshot whose forker has already
    /// died: the fresh walk from the still-live leader cannot see them, because they reparented
    /// away; only their recorded group still names them.
    ///
    /// Consumes the retained set, and records the stamps it signalled, so [`verify_reaped`] can
    /// retry failed deliveries and report leaks.
    pub(super) fn kill_tree(&mut self) {
        // A last walk while the leader may still be alive picks up anything forked since the
        // graceful pass that is still reachable through it.
        if let Some(leader) = self.leader_stamp {
            self.merge_walk(crate::process_tree::descendants(leader));
        }
        // Kill the escapees before the leader's group: under containment the leader is the shim,
        // which cleans everything up itself should the supervisor die during this kill.
        let leader_group = self.leader_group();
        for descendant in &self.retained {
            if leader_group.is_none() || descendant.process_group != leader_group {
                let _ = crate::process_tree::send_signal(descendant.stamp, Signal::SIGKILL);
            }
        }
        self.signal_leader(Signal::SIGKILL);
        let retained = std::mem::take(&mut self.retained);
        let mut groups: HashSet<u32> = retained
            .iter()
            .filter_map(|descendant| descendant.process_group)
            .collect();
        // The leader's group joins unconditionally, closing the narrow window where a
        // member forked between the walk above and the killpg's delivery.
        groups.extend(leader_group);
        let stamps: Vec<ProcessStamp> =
            retained.iter().map(|descendant| descendant.stamp).collect();
        // Members of the leader's own group need no individual delivery — the killpg
        // above already reached them and SIGKILL cannot be blocked — but re-signaling
        // them by stamp is harmless, so the expanded set is killed uniformly.
        for survivor in crate::process_tree::expand_survivors(&stamps, &groups) {
            let _ = crate::process_tree::send_signal(survivor.stamp, Signal::SIGKILL);
            self.unverified.push(survivor.stamp);
        }
    }

    /// Kills what outlived the leader once it exited: the descendants a stop retained, and what is
    /// left of the leader's group, which a leader that exited on its own leaves as well.
    ///
    /// The leader's owner calls it before it reaps the leader: the leader's group can be swept
    /// by its number only while the unreaped leader keeps that number from naming another group.
    /// The kill must land before `Exited`, see [`reap_retained`].
    /// While a stop's grace period runs until `kill_deadline`, or the stop retained descendants,
    /// the process table finds what to kill once the grace period is over, and the stamps it kills
    /// are appended to those recorded during escalation, which the verification tail confirms
    /// together.
    /// Otherwise the group's number alone reaches what is left, with or without a process table.
    pub(super) fn reap_escapees(
        &mut self,
        service_id: &ServiceID,
        run_id: RunId,
        kill_deadline: Option<Instant>,
    ) {
        let grace_left = kill_deadline.is_some_and(|deadline| Instant::now() < deadline);
        if self.retained.is_empty() && !grace_left {
            self.signal_leader(Signal::SIGKILL);
            return;
        }
        let remaining = std::mem::take(&mut self.retained);
        let reaped = reap_retained(
            service_id,
            run_id,
            remaining,
            self.leader_group(),
            kill_deadline,
        );
        self.unverified.extend(reaped);
    }

    /// Confirms the deaths of the force-killed descendants, see [`verify_reaped`].
    pub(super) fn verify_kills(&mut self, service_id: &ServiceID, run_id: RunId) {
        let unverified = std::mem::take(&mut self.unverified);
        if !unverified.is_empty() {
            verify_reaped(service_id, run_id, unverified);
        }
    }

    /// The leader's process-group id, when it fits the descendant records' encoding.
    fn leader_group(&self) -> Option<u32> {
        self.process_group_leader_id
            .and_then(|pgid| u32::try_from(pgid).ok())
    }

    /// Walks the descendant tree and merges the result into the retained set.
    fn refresh_retained(&mut self) {
        if let Some(leader) = self.leader_stamp {
            self.merge_walk(crate::process_tree::descendants(leader));
        }
    }

    /// Merges the descendants a walk `observed` into the retained set.
    fn merge_walk(&mut self, observed: Vec<Descendant>) {
        for descendant in observed {
            // Dedup by identity, not by the whole record: a process that changed its
            // group between walks must not appear twice, or the sweep would deliver the
            // stop signal to it twice. The newest group observation wins so the
            // killpg-coverage skip stays accurate.
            if let Some(existing) = self
                .retained
                .iter_mut()
                .find(|retained| retained.stamp == descendant.stamp)
            {
                existing.process_group = descendant.process_group;
            } else {
                self.retained.push(descendant);
            }
        }
    }

    /// Signals the leader's process group, falling back to the leader alone.
    ///
    /// The pid is deliberately not re-verified first. A stamp-based liveness check would
    /// be wrong here: a leader that exited but is not yet reaped is a zombie, which
    /// reads as "not alive" while still holding its pid, so the check would skip
    /// `killpg` and leave the rest of the group unsignalled during an ordinary stop —
    /// and neither platform can portably distinguish zombie from reaped.
    ///
    /// The pid cannot be recycled meanwhile: only the leader's owner reaps it, and it signals
    /// only before it did.
    fn signal_leader(&self, signal: Signal) -> LeaderSignal {
        if let Some(pgid) = self.process_group_leader_id {
            match nix::sys::signal::killpg(Pid::from_raw(pgid), signal) {
                Ok(()) => return LeaderSignal::Group,
                Err(Errno::ESRCH) => {
                    tracing::debug!(?signal, pgid, "process group exited before signal delivery");
                }
                Err(err) => {
                    tracing::warn!(?err, ?signal, pgid, "failed to signal process group");
                }
            }
        }
        if let Some(pid) = self.pid.and_then(|pid| i32::try_from(pid).ok()) {
            match nix::sys::signal::kill(Pid::from_raw(pid), signal) {
                Ok(()) => return LeaderSignal::LeaderOnly,
                Err(Errno::ESRCH) => {
                    tracing::debug!(?signal, pid, "process exited before signal delivery");
                }
                Err(err) => {
                    tracing::warn!(?err, ?signal, pid, "failed to signal process");
                }
            }
        }
        LeaderSignal::Missed
    }
}

/// How far a leader-directed signal reached.
///
/// The distinction matters downstream: only a [`LeaderSignal::Group`] delivery lets
/// the descendant sweep skip in-group members — after a leader-only fallback those
/// members have received nothing yet.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeaderSignal {
    /// `killpg` reached the leader's whole process group.
    Group,
    /// Only the leader itself was reachable; its group members were not signaled.
    LeaderOnly,
    /// Neither the group nor the leader could be signaled.
    Missed,
}

/// Signals every retained descendant that a `killpg` did not already cover.
///
/// `group_signaled` reports whether the leader's whole group received this signal.
/// When it did, members of that group are skipped: re-delivering is not harmless for
/// the configurable stop signals, since a second `SIGINT` is widely treated as "abort
/// now, skip cleanup" — the opposite of a graceful stop.
///
/// A pid recycled since the snapshot is skipped rather than signaled.
fn signal_descendants(
    descendants: &[Descendant],
    leader_group: Option<u32>,
    group_signaled: bool,
    signal: Signal,
) {
    for descendant in descendants {
        if group_signaled && leader_group.is_some() && descendant.process_group == leader_group {
            continue;
        }
        let _ = crate::process_tree::send_signal(descendant.stamp, signal);
    }
}

/// Retains only the stamps that still name live processes.
fn retain_alive(survivors: &mut Vec<ProcessStamp>) {
    survivors.retain(|&stamp| crate::process_tree::is_alive(stamp));
}

/// Expands surviving stamps to descendants forked since the snapshot, see
/// [`crate::process_tree::expand_survivors`].
fn expand_survivors(survivors: &[ProcessStamp], groups: &HashSet<u32>) -> Vec<ProcessStamp> {
    crate::process_tree::expand_survivors(survivors, groups)
        .into_iter()
        .map(|survivor| survivor.stamp)
        .collect()
}

/// Delivers `signal` to each stamp.
fn signal_stamps(survivors: &[ProcessStamp], signal: Signal) {
    for &stamp in survivors {
        let _ = crate::process_tree::send_signal(stamp, signal);
    }
}

/// Grants retained descendants the rest of the grace window, then force-kills survivors.
///
/// This runs **before** the service's `Exited` event is published: `Exited` is what
/// lets the scheduler start a replacement, so the lethal signal must already be delivered
/// by then — a restart must not overlap live escapees.
///
/// `leader_group` is swept by its number, so the caller keeps the leader unreaped until
/// this returned: an unreaped leader keeps its pid, and with it the group's number, from
/// naming another group.
///
/// `kill_at` is the graceful-stop deadline from the original request. Descendants that
/// already exited are noticed immediately, so the common case — the whole group died
/// with the graceful signal — adds no delay beyond one expansion scan.
///
/// `leader_group` joins the recorded groups even when the retained set is empty: a
/// single-process leader whose stop-signal handler forks an in-group helper and exits
/// leaves nothing in the snapshot, and only group membership can still find the
/// helper. The scan this costs on every requested termination is milliseconds.
///
/// Expansion discoveries share the original deadline rather than being killed on
/// sight: some received the graceful signal (forked between the snapshot and the
/// `killpg`), and the rest may be performing the leader's shutdown work, so they are
/// polled like the retained stamps until the grace runs out. Only an expansion that
/// finds nothing ends the reap early, which keeps clean stops free of added latency.
///
/// Returns the stamps that were force-killed, for [`verify_reaped`].
pub(super) fn reap_retained(
    service_id: &ServiceID,
    run_id: RunId,
    retained: Vec<Descendant>,
    leader_group: Option<u32>,
    kill_at: Option<Instant>,
) -> Vec<ProcessStamp> {
    let mut groups: HashSet<u32> = retained
        .iter()
        .filter_map(|descendant| descendant.process_group)
        .collect();
    groups.extend(leader_group);
    if retained.is_empty() && groups.is_empty() {
        return Vec::new();
    }
    let mut survivors: Vec<ProcessStamp> = retained
        .into_iter()
        .map(|descendant| descendant.stamp)
        .collect();
    // Wait out the remaining grace. The known stamps draining is not the end: an
    // expansion may still discover group members or fresh forks, and those inherit
    // the same deadline instead of being killed mid-grace. Only an empty expansion
    // leaves early.
    if let Some(deadline) = kill_at {
        loop {
            retain_alive(&mut survivors);
            if survivors.is_empty() {
                survivors = expand_survivors(&survivors, &groups);
                if survivors.is_empty() {
                    return Vec::new();
                }
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            std::thread::sleep(REAP_POLL_INTERVAL.min(deadline - now));
        }
    } else {
        retain_alive(&mut survivors);
    }
    // The snapshot aged while the grace elapsed: an escapee may have forked workers
    // the stamps do not name. One final expansion recovers them — live descendants of
    // the surviving roots, plus members of the recorded process groups even when the
    // forker itself is already gone. Forks racing this scan remain the documented
    // best-effort residual.
    survivors = expand_survivors(&survivors, &groups);
    if survivors.is_empty() {
        return Vec::new();
    }
    tracing::debug!(
        count = survivors.len(),
        %service_id,
        run_id = run_id.get(),
        "descendants outlived the service; forcing termination"
    );
    signal_stamps(&survivors, Signal::SIGKILL);
    survivors
}

/// Re-attempts failed SIGKILL deliveries, then reports descendants that remain.
///
/// Runs after `Exited` on a best-effort basis: the kill itself already happened in
/// [`reap_retained`] or the escalation, so only the retry rounds and the leak
/// warning are lost if the host exits first. Verification is confined to the
/// stamps that were signaled: [`reap_retained`]'s expansion already recovered forks
/// since the snapshot, and a `SIGKILL`ed process cannot fork again, so anything still
/// missing here raced the final scan and stays within the documented residual.
pub(super) fn verify_reaped(
    service_id: &ServiceID,
    run_id: RunId,
    mut survivors: Vec<ProcessStamp>,
) {
    for _ in 0..2 {
        std::thread::sleep(KILL_VERIFICATION_INTERVAL);
        retain_alive(&mut survivors);
        if survivors.is_empty() {
            return;
        }
        signal_stamps(&survivors, Signal::SIGKILL);
    }
    std::thread::sleep(KILL_VERIFICATION_INTERVAL);
    retain_alive(&mut survivors);
    if !survivors.is_empty() {
        let pids: Vec<u32> = survivors.iter().map(|stamp| stamp.pid).collect();
        tracing::warn!(
            ?pids,
            %service_id,
            run_id = run_id.get(),
            "descendants survived forced termination"
        );
    }
}
