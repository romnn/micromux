//! Stopping a PTY service's process tree on Unix: signals to the leader's process group, plus a
//! pid-reuse-safe sweep of the descendants that escaped the group.

use std::collections::HashSet;
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::signal::Signal;
use nix::unistd::Pid;

use crate::process_tree::{Descendant, ProcessStamp};
use crate::scheduler::{RunId, ServiceID};

use super::super::PtyShutdown;

/// Delay between post-SIGKILL verification rounds, long enough for the kernel to
/// reparent and reap killed orphans.
pub(super) const KILL_VERIFICATION_INTERVAL: Duration = Duration::from_millis(200);

/// Poll interval while waiting out the remaining grace period for retained descendants.
const REAP_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// What the stop needs to know about the spawned child besides its pid, observed right after the
/// spawn.
#[derive(Clone, Copy)]
pub(in crate::scheduler::pty) struct LeaderIdentity {
    pub(super) process_group_leader_id: Option<i32>,
    /// Identity of the direct child at spawn time, anchoring pid-reuse-safe descendant
    /// sweeps.
    pub(super) stamp: Option<ProcessStamp>,
}

impl LeaderIdentity {
    pub(in crate::scheduler::pty) fn observe(pid: Option<u32>, service_id: &ServiceID) -> Self {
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
pub(in crate::scheduler::pty) struct ProcessTarget {
    pub(super) killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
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
    pub(in crate::scheduler::pty) fn new(
        killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
        pid: Option<u32>,
        leader: LeaderIdentity,
    ) -> Self {
        Self {
            killer,
            pid,
            process_group_leader_id: leader.process_group_leader_id,
            leader_stamp: leader.stamp,
            retained: Vec::new(),
            unverified: Vec::new(),
        }
    }

    pub(in crate::scheduler::pty) fn log_stop(
        &self,
        service_id: &ServiceID,
        stop_signal: crate::spec::StopSignal,
    ) {
        tracing::info!(pid = self.pid, service_id, %stop_signal, "killing process");
    }

    /// Sends the stop signal to the leader's group and every retained descendant, and returns
    /// the deadline for the force kill.
    pub(in crate::scheduler::pty) async fn stop(
        &mut self,
        force_kill_after: Duration,
        stop_signal: crate::spec::StopSignal,
    ) -> Option<tokio::time::Instant> {
        // Snapshot before signaling: this is the last moment the leader is
        // reliably alive, and once it exits its descendants reparent away and
        // become undiscoverable.
        self.refresh_retained().await;
        let signal = stop_signal.to_nix();
        let delivery = self.signal_leader(signal);
        if delivery == LeaderSignal::Missed {
            self.kill_with_backend();
        }
        signal_descendants(
            self.retained.clone(),
            self.leader_group(),
            delivery == LeaderSignal::Group,
            signal,
        )
        .await;
        let now = tokio::time::Instant::now();
        Some(now.checked_add(force_kill_after).unwrap_or(now))
    }

    /// Force-kills the leader, its group, and every descendant a synchronous sweep can reach.
    ///
    /// Used by [`SpawnedChildGuard`](super::super::SpawnedChildGuard), whose `Drop` may run
    /// outside a runtime and therefore cannot await: the walk and expansion run inline on the
    /// caller's thread.
    /// A child that fails setup has been executing since spawn and may already have forked or
    /// escaped the group, so a non-sweeping shortcut here would leak those descendants past the
    /// startup error.
    /// Startup failure is rare enough that blocking the caller for the scans is acceptable; no
    /// verification tail exists on this path.
    pub(in crate::scheduler::pty) fn force_kill(&mut self) {
        // Walk before the kill: the walk needs the leader alive to be trustworthy.
        let retained = self
            .leader_stamp
            .map(crate::process_tree::descendants)
            .unwrap_or_default();
        if self.signal_leader(Signal::SIGKILL) == LeaderSignal::Missed {
            self.kill_with_backend();
        }
        let mut groups: HashSet<u32> = retained
            .iter()
            .filter_map(|descendant| descendant.process_group)
            .collect();
        groups.extend(self.leader_group());
        let stamps: Vec<ProcessStamp> =
            retained.iter().map(|descendant| descendant.stamp).collect();
        for survivor in crate::process_tree::expand_survivors(&stamps, &groups) {
            let _ = crate::process_tree::send_signal(survivor.stamp, Signal::SIGKILL);
        }
    }

    /// Escalates a stop past its grace period: targets the process group plus any descendants
    /// that escaped it, so they cannot survive the leader and keep its PTY open.
    pub(in crate::scheduler::pty) async fn escalate(&mut self) {
        self.unverified = self.force_kill_swept().await;
    }

    /// Force-kills the leader, its group, and every descendant the expansion reaches.
    ///
    /// Converges with [`reap_retained`] on the same final operation: expand the
    /// retained stamps and recorded groups, then SIGKILL the expanded set. The
    /// expansion is what recovers workers forked since the snapshot whose forker has
    /// already died — the fresh walk from the still-live leader cannot see them,
    /// because they reparented away; only their recorded group still names them.
    ///
    /// Consumes the retained set, returning the stamps that were signaled so
    /// [`verify_reaped`] can retry failed deliveries and report leaks.
    pub(super) async fn force_kill_swept(&mut self) -> Vec<ProcessStamp> {
        // A last walk while the leader may still be alive picks up anything forked
        // since the graceful pass that is still reachable through it.
        self.refresh_retained().await;
        // Kill the escapees before the leader's group: under containment the leader is the shim,
        // which cleans everything up itself should the supervisor die during this escalation.
        let leader_group = self.leader_group();
        let escapees = self
            .retained
            .iter()
            .filter(|descendant| leader_group.is_none() || descendant.process_group != leader_group)
            .map(|descendant| descendant.stamp)
            .collect::<Vec<_>>();
        signal_stamps(escapees, Signal::SIGKILL).await;
        let delivery = self.signal_leader(Signal::SIGKILL);
        if delivery == LeaderSignal::Missed {
            self.kill_with_backend();
        }
        let retained = std::mem::take(&mut self.retained);
        let mut groups: HashSet<u32> = retained
            .iter()
            .filter_map(|descendant| descendant.process_group)
            .collect();
        // The leader's group joins unconditionally, closing the narrow window where a
        // member forked between the walk above and the killpg's delivery.
        groups.extend(self.leader_group());
        let stamps = retained.iter().map(|descendant| descendant.stamp).collect();
        // Members of the leader's own group need no individual delivery — the killpg
        // above already reached them and SIGKILL cannot be blocked — but re-signaling
        // them by stamp is harmless, so the expanded set is killed uniformly.
        let survivors = expand_survivors(stamps, groups).await;
        signal_stamps(survivors.clone(), Signal::SIGKILL).await;
        survivors
    }

    /// Kills the retained descendants that outlived the leader, once the leader exited.
    ///
    /// The kill must land before `Exited`, see [`reap_retained`].
    /// The writer is released first so the grace wait cannot pin PTY input meanwhile.
    /// Extending — not replacing — the unverified stamps preserves the escalation's for the
    /// verification tail; after escalation the retained set is empty and this reap contributes
    /// nothing further.
    pub(in crate::scheduler::pty) async fn reap_escapees(
        &mut self,
        service_id: &ServiceID,
        run_id: RunId,
        kill_deadline: Option<tokio::time::Instant>,
        pty_shutdown: &mut Option<PtyShutdown>,
    ) {
        drop(pty_shutdown.take());
        let remaining = std::mem::take(&mut self.retained);
        let reaped = reap_retained(
            service_id,
            run_id,
            remaining,
            self.leader_group(),
            kill_deadline,
        )
        .await;
        self.unverified.extend(reaped);
    }

    /// Confirms the deaths of the force-killed descendants, see [`verify_reaped`].
    pub(in crate::scheduler::pty) async fn verify_kills(
        &mut self,
        service_id: &ServiceID,
        run_id: RunId,
    ) {
        let unverified = std::mem::take(&mut self.unverified);
        if !unverified.is_empty() {
            verify_reaped(service_id, run_id, unverified).await;
        }
    }

    /// The leader's process-group id, when it fits the descendant records' encoding.
    fn leader_group(&self) -> Option<u32> {
        self.process_group_leader_id
            .and_then(|pgid| u32::try_from(pgid).ok())
    }

    /// Falls back to portable-pty's killer when direct signalling failed.
    ///
    /// The backend delivers `SIGHUP` — portable-pty's `ProcessSignaller` — not
    /// `SIGKILL`, so despite its force-kill callsites this is the weakest rung: a
    /// process that ignores hangups survives it, and only the PTY-teardown ladder
    /// remains.
    fn kill_with_backend(&mut self) {
        if let Err(err) = self.killer.kill() {
            if err.raw_os_error() == Some(Errno::ESRCH as i32) {
                tracing::debug!(pid = self.pid, "process exited before backend kill");
                return;
            }
            tracing::warn!(?err, pid = self.pid, "failed to kill process");
        }
    }

    /// Walks the descendant tree and merges the result into the retained set.
    ///
    /// The walk reads the whole process table, so it runs on the blocking pool: on a
    /// busy host it costs milliseconds of syscalls, which would otherwise stall a
    /// runtime worker and delay the force-kill and PTY-hangup deadlines.
    async fn refresh_retained(&mut self) {
        let Some(leader) = self.leader_stamp else {
            return;
        };
        let observed =
            tokio::task::spawn_blocking(move || crate::process_tree::descendants(leader))
                .await
                .unwrap_or_default();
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
    /// The residual is a narrow window: the child's `wait` reaps concurrently on the
    /// blocking pool, so between a descendant walk and this call the pid could in
    /// principle be freed and recycled. Both platforms allocate pids cyclically, so
    /// reuse within milliseconds requires a full pid-space wrap; the risk is accepted,
    /// as it is by every process-tree killer without kernel containment.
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
/// Runs on the blocking pool: each delivery is an identity re-check plus a syscall,
/// and a large tree would otherwise occupy an async worker. A pid recycled since the
/// snapshot is skipped rather than signaled.
async fn signal_descendants(
    descendants: Vec<Descendant>,
    leader_group: Option<u32>,
    group_signaled: bool,
    signal: Signal,
) {
    if descendants.is_empty() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || {
        for descendant in &descendants {
            if group_signaled && leader_group.is_some() && descendant.process_group == leader_group
            {
                continue;
            }
            let _ = crate::process_tree::send_signal(descendant.stamp, signal);
        }
    })
    .await;
}

/// Retains only the stamps that still name live processes, on the blocking pool.
///
/// Each check is a process-table read; a large tree would otherwise occupy an async
/// worker with synchronous syscalls.
async fn retain_alive(survivors: Vec<ProcessStamp>) -> Vec<ProcessStamp> {
    tokio::task::spawn_blocking(move || {
        let mut survivors = survivors;
        survivors.retain(|&stamp| crate::process_tree::is_alive(stamp));
        survivors
    })
    .await
    .unwrap_or_default()
}

/// Expands surviving stamps to descendants forked since the snapshot, on the blocking
/// pool. See [`crate::process_tree::expand_survivors`].
async fn expand_survivors(survivors: Vec<ProcessStamp>, groups: HashSet<u32>) -> Vec<ProcessStamp> {
    tokio::task::spawn_blocking(move || {
        crate::process_tree::expand_survivors(&survivors, &groups)
            .into_iter()
            .map(|survivor| survivor.stamp)
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// Delivers `signal` to each stamp, on the blocking pool.
async fn signal_stamps(survivors: Vec<ProcessStamp>, signal: Signal) {
    let _ = tokio::task::spawn_blocking(move || {
        for &stamp in &survivors {
            let _ = crate::process_tree::send_signal(stamp, signal);
        }
    })
    .await;
}

/// Grants retained descendants the rest of the grace window, then force-kills survivors.
///
/// This runs **before** the service's `Exited` event is published: `Exited` is what
/// lets the scheduler start a replacement or finish a shutdown drain, so the lethal
/// signal must already be delivered by then — a restart must not overlap live escapees,
/// and a runtime teardown must not outrun the kill.
///
/// `kill_at` is the graceful-stop deadline from the original request. Descendants that
/// already exited are noticed immediately, so the common case — the whole group died
/// with the graceful signal — adds no delay beyond one expansion scan.
///
/// `leader_group` joins the recorded groups even when the retained set is empty: a
/// single-process leader whose stop-signal handler forks an in-group helper and exits
/// leaves nothing in the snapshot, and only group membership can still find the
/// helper. The scan this costs on every requested termination is milliseconds on the
/// blocking pool.
///
/// Expansion discoveries share the original deadline rather than being killed on
/// sight: some received the graceful signal (forked between the snapshot and the
/// `killpg`), and the rest may be performing the leader's shutdown work, so they are
/// polled like the retained stamps until the grace runs out. Only an expansion that
/// finds nothing ends the reap early, which keeps clean stops free of added latency.
///
/// Returns the stamps that were force-killed, for [`verify_reaped`].
pub(super) async fn reap_retained(
    service_id: &ServiceID,
    run_id: RunId,
    retained: Vec<Descendant>,
    leader_group: Option<u32>,
    kill_at: Option<tokio::time::Instant>,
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
            survivors = retain_alive(survivors).await;
            if survivors.is_empty() {
                survivors = expand_survivors(survivors, groups.clone()).await;
                if survivors.is_empty() {
                    return Vec::new();
                }
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            tokio::time::sleep(REAP_POLL_INTERVAL.min(deadline - now)).await;
        }
    } else {
        survivors = retain_alive(survivors).await;
    }
    // The snapshot aged while the grace elapsed: an escapee may have forked workers
    // the stamps do not name. One final expansion recovers them — live descendants of
    // the surviving roots, plus members of the recorded process groups even when the
    // forker itself is already gone. Forks racing this scan remain the documented
    // best-effort residual.
    survivors = expand_survivors(survivors, groups).await;
    if survivors.is_empty() {
        return Vec::new();
    }
    tracing::debug!(
        count = survivors.len(),
        %service_id,
        run_id = run_id.get(),
        "descendants outlived the service; forcing termination"
    );
    signal_stamps(survivors.clone(), Signal::SIGKILL).await;
    survivors
}

/// Re-attempts failed SIGKILL deliveries, then reports descendants that remain.
///
/// Runs after `Exited` on a best-effort basis: the kill itself already happened in
/// [`reap_retained`] or the escalation arm, so only the retry rounds and the leak
/// warning are lost if the runtime tears down first. Verification is confined to the
/// stamps that were signaled: [`reap_retained`]'s expansion already recovered forks
/// since the snapshot, and a `SIGKILL`ed process cannot fork again, so anything still
/// missing here raced the final scan and stays within the documented residual.
pub(super) async fn verify_reaped(
    service_id: &ServiceID,
    run_id: RunId,
    mut survivors: Vec<ProcessStamp>,
) {
    for _ in 0..2 {
        tokio::time::sleep(KILL_VERIFICATION_INTERVAL).await;
        survivors = retain_alive(survivors).await;
        if survivors.is_empty() {
            return;
        }
        signal_stamps(survivors.clone(), Signal::SIGKILL).await;
    }
    tokio::time::sleep(KILL_VERIFICATION_INTERVAL).await;
    survivors = retain_alive(survivors).await;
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
