//! Best-effort enumeration and pid-reuse-safe signaling of process descendants on Unix.
//!
//! Terminating a service signals its process group, but descendants that move into
//! their own groups via `setsid`/`setpgid` — as task runners like turborepo do — are
//! unreachable through `killpg`. Walking the parent-pid table lets termination also
//! reach those escapees.
//!
//! Every observation is a [`ProcessStamp`]: the pid plus the platform's process start
//! time. Signal delivery re-verifies the stamp, so a pid recycled between enumeration
//! and delivery is skipped instead of signaled. On Linux delivery goes through a pidfd,
//! which closes the remaining verify-to-deliver window; on macOS a small window is
//! unavoidable because no pidfd equivalent exists.
//!
//! # Limitations
//!
//! Enumeration only works while the root is alive. The kernel reparents a process's
//! children when it exits, so a walk rooted at a dead process finds nothing — callers
//! must snapshot descendants *before* the root dies and retain the result, rather than
//! re-walking afterwards. [`expand_survivors`] partially recovers after the fact: a
//! retained process-group id stays valid while any member lives, so a membership scan
//! can still reach workers whose forker is already gone.
//!
//! A process that was already orphaned before the walk is unreachable, because no
//! parent chain leads back to the root. Daemons that double-fork at startup are the
//! common case: they reparent to init long before termination, so this module never
//! sees them. What it does reach is descendants whose parent chain to the root is
//! intact, whatever process groups or sessions they moved into.
//!
//! The walk is also a snapshot, not a containment guarantee: processes forked during
//! enumeration can be missed, and ancestry is joined by numeric parent pid, so a pid
//! recycled mid-walk can in principle graft an unrelated subtree. Treat the result as
//! an additive sweep on top of the process-group kill.
//!
//! On Linux the walk trusts the mounted `/proc` to describe the caller's own PID
//! namespace. When it does not — a container that inherited the host's procfs — the
//! numbers name different processes locally, so the sweep disables itself rather than
//! signal them.

use std::collections::{HashMap, HashSet, VecDeque};

use nix::sys::signal::Signal;

cfg_select! {
    target_os = "linux" => {
        mod linux;
        use linux as platform;
    }
    target_os = "macos" => {
        mod macos;
        use macos as platform;
        pub(crate) use macos::bsdinfo;
    }
    _ => {
        mod unsupported;
        use unsupported as platform;
    }
}

/// Identity of a process at observation time.
///
/// Two equal stamps refer to the same process incarnation, within the resolution of the
/// platform's start-time clock: microseconds on macOS, clock ticks (~10ms) on Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcessStamp {
    /// Observed process id.
    pub(crate) pid: u32,
    /// Platform start-time cookie: clock ticks since boot on Linux, the start timeval
    /// on macOS. `None` on platforms without a supported process-table source.
    start_time: Option<(u64, u64)>,
}

/// A live descendant observed during a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Descendant {
    /// Identity used to verify the process before signaling it.
    pub(crate) stamp: ProcessStamp,
    /// Process group at observation time, used to skip members a `killpg` already
    /// covered. `None` when the platform could not report it.
    pub(crate) process_group: Option<u32>,
}

/// Observes the current identity of `pid`, or `None` when it is gone or unreadable.
///
/// A zombie counts as gone: it has already terminated and only awaits reaping.
pub(crate) fn stamp(pid: u32) -> Option<ProcessStamp> {
    platform::stamp(pid)
}

/// Whether the process observed as `target` is still that same live process incarnation.
pub(crate) fn is_alive(target: ProcessStamp) -> bool {
    stamp(target.pid) == Some(target)
}

/// Returns every live descendant of `root`, excluding `root` itself.
///
/// The result crosses process-group and session boundaries because it follows parent
/// pids, in breadth-first order from `root`.
///
/// Returns empty when `root` is not alive — including when it died partway through the
/// walk — rather than risking a walk of an unrelated process's tree. Because the kernel
/// reparents children on exit, this also means a walk is only useful while `root` lives;
/// see the module docs.
///
/// Enumeration failures degrade to an empty result rather than an error: the caller's
/// process-group kill still applies, and termination must never abort because the
/// process table could not be read.
pub(crate) fn descendants(root: ProcessStamp) -> Vec<Descendant> {
    if !is_alive(root) {
        return Vec::new();
    }

    let mut children_by_parent: HashMap<u32, Vec<Descendant>> = HashMap::new();
    for record in platform::live_processes() {
        children_by_parent
            .entry(record.parent)
            .or_default()
            .push(Descendant {
                stamp: ProcessStamp {
                    pid: record.pid,
                    start_time: record.start_time,
                },
                process_group: record.process_group,
            });
    }

    // The table is not read atomically. If the root died during the read, its children
    // have already reparented and any rows still claiming it as a parent belong to a
    // recycled pid, so the whole walk is untrustworthy.
    if !is_alive(root) {
        return Vec::new();
    }

    let mut result = Vec::new();
    let mut visited = HashSet::from([root.pid]);
    let mut frontier = VecDeque::from([root.pid]);
    while let Some(pid) = frontier.pop_front() {
        for &child in children_by_parent.get(&pid).into_iter().flatten() {
            // Pid reuse can make a stale snapshot self-referential; visit each pid once.
            if visited.insert(child.stamp.pid) {
                result.push(child);
                frontier.push_back(child.stamp.pid);
            }
        }
    }
    result
}

/// Expands a retained survivor set to descendants forked after the snapshot was taken.
///
/// One process-table read yields two kinds of roots: every still-live seed, and live
/// members of the recorded process `groups` (workers whose forker already died and
/// whose parent chain is therefore broken, but whose group id stays valid while any
/// member lives). A single breadth-first traversal from that union then adds their
/// live descendants — a group-recovered worker's own children count even when they
/// moved to yet another group. Dead seeds are dropped; the result includes the roots
/// and is deduplicated by pid. Each process the read found carries the group it saw the
/// process in; a seed carries none.
///
/// Group membership shares `killpg`'s staleness risk: if an entire recorded group died
/// and its id was recycled for an unrelated group, the members matched here are
/// strangers. That requires a full pid-space wrap within a stop's grace window — the
/// same accepted residual as signaling any snapshotted group id.
pub(crate) fn expand_survivors(seeds: &[ProcessStamp], groups: &HashSet<u32>) -> Vec<Descendant> {
    if seeds.is_empty() && groups.is_empty() {
        return Vec::new();
    }
    let own_pid = std::process::id();
    let mut children_by_parent: HashMap<u32, Vec<Descendant>> = HashMap::new();
    let mut group_members: Vec<Descendant> = Vec::new();
    for record in platform::live_processes() {
        // Never signal the supervisor itself, however stale the group data is.
        if record.pid == own_pid {
            continue;
        }
        let found = Descendant {
            stamp: ProcessStamp {
                pid: record.pid,
                start_time: record.start_time,
            },
            process_group: record.process_group,
        };
        children_by_parent
            .entry(record.parent)
            .or_default()
            .push(found);
        if record
            .process_group
            .is_some_and(|group| groups.contains(&group))
        {
            group_members.push(found);
        }
    }

    let mut result = Vec::new();
    let mut visited = HashSet::new();
    let mut frontier = VecDeque::new();
    for &seed in seeds {
        // Re-verified after the table read, mirroring `descendants`: rows claiming a
        // dead seed as their parent belong to a recycled pid.
        if !is_alive(seed) {
            continue;
        }
        if visited.insert(seed.pid) {
            result.push(Descendant {
                stamp: seed,
                process_group: None,
            });
            frontier.push_back(seed.pid);
        }
    }
    // Group members join the frontier, not just the result: their children may sit in
    // yet another group and are only reachable by walking down from them.
    for member in group_members {
        if visited.insert(member.stamp.pid) {
            result.push(member);
            frontier.push_back(member.stamp.pid);
        }
    }
    while let Some(pid) = frontier.pop_front() {
        for &child in children_by_parent.get(&pid).into_iter().flatten() {
            if visited.insert(child.stamp.pid) {
                result.push(child);
                frontier.push_back(child.stamp.pid);
            }
        }
    }
    result
}

/// Returns the live members of the process group `group`, except the calling process, from one
/// read of the process table.
///
/// A process that a member forks while the table is read can be missing.
/// Enumeration failures degrade to an empty result, as in [`descendants`].
pub(crate) fn group_members(group: u32) -> Vec<ProcessStamp> {
    let own_pid = std::process::id();
    platform::live_processes()
        .into_iter()
        .filter(|record| record.pid != own_pid && record.process_group == Some(group))
        .map(|record| ProcessStamp {
            pid: record.pid,
            start_time: record.start_time,
        })
        .collect()
}

/// Delivers `signal` to `target` only if it is still the stamped process incarnation.
///
/// Returns whether the signal was delivered.
/// A recycled, exited, or unreachable pid is skipped and reported as not delivered.
/// On Linux delivery goes through a pidfd; elsewhere a small verify-to-deliver window remains,
/// since no pidfd equivalent exists.
pub(crate) fn send_signal(target: ProcessStamp, signal: Signal) -> bool {
    platform::send_signal(target, signal)
}

/// Re-verifies the stamp and delivers the signal with plain `kill`.
fn verified_kill(target: ProcessStamp, signal: Signal) -> bool {
    if !is_alive(target) {
        return false;
    }
    let Ok(pid) = i32::try_from(target.pid) else {
        return false;
    };
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal) {
        Ok(()) => true,
        Err(nix::errno::Errno::ESRCH) => false,
        Err(err) => {
            tracing::debug!(
                ?err,
                pid = target.pid,
                ?signal,
                "failed to signal descendant"
            );
            false
        }
    }
}

/// One row of the live process table.
struct ProcessRecord {
    pid: u32,
    parent: u32,
    process_group: Option<u32>,
    start_time: Option<(u64, u64)>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use color_eyre::eyre::{self, OptionExt as _};
    use similar_asserts::assert_eq;

    use super::{descendants, expand_survivors, is_alive, stamp};

    /// A stamp taken twice for a live process must observe the same identity, a stamp
    /// whose start time differs must be rejected even though the pid is live, and a
    /// stamp must stop matching once the process is gone.
    ///
    /// The middle case is what makes pid reuse safe: without it, `is_alive` would be a
    /// bare existence check and the start-time half of the stamp would carry no weight.
    #[test]
    fn stamps_identify_process_incarnations() -> eyre::Result<()> {
        let mut child = std::process::Command::new("sleep").arg("30").spawn()?;
        let root = stamp(child.id()).ok_or_eyre("expected a stamp")?;
        assert!(is_alive(root));

        // Forge the observation a recycled pid would produce: same pid, different
        // start time. Signaling it must be refused rather than hitting the live
        // process that currently owns the pid.
        let mut recycled = root;
        recycled.start_time = Some((
            root.start_time
                .map_or(1, |(seconds, _)| seconds.wrapping_add(1)),
            0,
        ));
        assert!(!is_alive(recycled));
        assert!(!super::send_signal(
            recycled,
            nix::sys::signal::Signal::SIGKILL
        ));
        assert!(
            child.try_wait()?.is_none(),
            "a mismatched stamp must not deliver a signal"
        );

        child.kill()?;
        child.wait()?;
        // The identity check must fail after exit even if the pid were recycled.
        assert!(!is_alive(root));
        Ok(())
    }

    /// Spawns `bash -c script` as the leader of a new process group, so its pgid is its pid.
    ///
    /// The shell must not source a startup file: a `BASH_ENV` script runs its own commands, and
    /// their short-lived children would pass for the fixture's jobs.
    fn spawn_group_leader_shell(script: &str) -> std::io::Result<std::process::Child> {
        use std::os::unix::process::CommandExt as _;

        std::process::Command::new("bash")
            .args(["-c", script])
            .env_remove("BASH_ENV")
            .env_remove("ENV")
            .process_group(0)
            // An orphaned sleep that is still exiting must not hold the test's output open.
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    }

    /// Polls the descendants of `root` until `count` of them report a group other than
    /// `root`'s own, or ten seconds pass.
    ///
    /// The shell forks its jobs asynchronously, and a forked job stays in the shell's group
    /// until it calls `setpgid`, so counting descendants alone does not mean they escaped.
    fn wait_for_escaped_descendants(
        root: super::ProcessStamp,
        count: usize,
    ) -> Vec<super::Descendant> {
        let escaped = |found: &[super::Descendant]| {
            found
                .iter()
                .filter(|descendant| descendant.process_group != Some(root.pid))
                .count()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut found = descendants(root);
        while escaped(&found) < count && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
            found = descendants(root);
        }
        found
    }

    /// Background jobs under `set -m` run in their own process groups, mimicking task
    /// runners that escape the service's group; the parent-pid walk must still find
    /// them and report the group that lets callers skip a `killpg`-covered process.
    #[test]
    fn finds_descendants_that_left_the_process_group() -> eyre::Result<()> {
        let mut child = spawn_group_leader_shell("set -m; sleep 30 & sleep 30 & wait")?;
        let root = child.id();
        let root_stamp = stamp(root).ok_or_eyre("expected a root stamp")?;

        let found = wait_for_escaped_descendants(root_stamp, 2);

        let escaped_the_group = found
            .iter()
            .filter(|descendant| descendant.process_group != Some(root))
            .count();

        // Kill the escaped sleeps and the shell's group before asserting so a failing
        // run does not leak processes.
        for target in &found {
            let _ = super::send_signal(target.stamp, nix::sys::signal::Signal::SIGKILL);
        }
        if let Ok(root) = i32::try_from(root) {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(root),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let _ = child.kill();
        let _ = child.wait();

        eyre::ensure!(
            found.len() >= 2,
            "expected the two escaped sleeps under the shell, found {found:?}"
        );
        eyre::ensure!(
            escaped_the_group >= 2,
            "expected both sleeps to report a group other than the shell's, found {found:?}"
        );
        Ok(())
    }

    /// The expansion must recover processes a retained snapshot does not name: live
    /// descendants of a surviving seed, and members of a recorded process group even
    /// when no seed is passed at all — including *their* children in other groups,
    /// which requires the traversal to continue from group-recovered roots. A dead
    /// seed must be dropped, not walked.
    #[test]
    fn expansion_recovers_descendants_and_group_members() -> eyre::Result<()> {
        use std::collections::HashSet;

        // The shell's pgid is its own pid, so group membership can be probed by that
        // number. Under `set -m` the sleep moves to its *own* group: from a group-only
        // probe it is reachable solely by walking down from the recovered shell, which
        // is exactly the traversal under test.
        let mut child = spawn_group_leader_shell("set -m; sleep 30 & wait")?;
        let root = child.id();
        let root_stamp = stamp(root).ok_or_eyre("expected a root stamp")?;

        let escaped_found = wait_for_escaped_descendants(root_stamp, 1)
            .into_iter()
            .find(|descendant| descendant.process_group != Some(root));
        let escaped = escaped_found.map(|descendant| descendant.stamp);
        let stamps = |found: Vec<super::Descendant>| {
            found
                .into_iter()
                .map(|descendant| descendant.stamp)
                .collect::<Vec<_>>()
        };
        let seed_found = expand_survivors(&[root_stamp], &HashSet::new());
        let group_found = expand_survivors(&[], &HashSet::from([root]));
        // The groups the expansion read for the escaped sleep, found by walking down from the
        // seed, and for the shell, found as a member of its group.
        let escaped_group = seed_found
            .iter()
            .find(|found| escaped.is_some_and(|escaped| found.stamp == escaped))
            .map(|found| found.process_group);
        let member_group = group_found
            .iter()
            .find(|found| found.stamp == root_stamp)
            .map(|found| found.process_group);
        let from_seed = stamps(seed_found);
        let from_group = stamps(group_found);

        // Kill the fixture before asserting so a failing run does not leak processes;
        // the escaped sleep is outside the root's group, so it is killed by stamp.
        for &survivor in from_seed.iter().chain(&escaped) {
            let _ = super::send_signal(survivor, nix::sys::signal::Signal::SIGKILL);
        }
        if let Ok(root) = i32::try_from(root) {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(root),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        let _ = child.kill();
        let _ = child.wait();
        // Wait for the kills to land so no fixture process outlives the test.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while from_seed.iter().any(|&survivor| is_alive(survivor))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let after_death = expand_survivors(&[root_stamp], &HashSet::new());

        let escaped = escaped.ok_or_eyre("the sleep never left the shell's process group")?;
        eyre::ensure!(
            from_seed.contains(&root_stamp) && from_seed.contains(&escaped),
            "expected the live seed plus its escaped sleep {escaped:?}, found {from_seed:?}"
        );
        eyre::ensure!(
            from_group.contains(&root_stamp) && from_group.contains(&escaped),
            "expected the group-only probe to recover the shell and, through it, the \
             sleep {escaped:?} that escaped to another group, found {from_group:?}"
        );
        eyre::ensure!(
            after_death.is_empty(),
            "a dead seed with no groups must expand to nothing, found {after_death:?}"
        );
        // Each process the expansion found carries the group the same read saw it in, which the
        // forced pass scans once its forker is gone.
        let escaped_found = escaped_found.ok_or_eyre("the sleep never left the shell's group")?;
        assert_eq!(escaped_group, Some(escaped_found.process_group));
        assert_eq!(member_group, Some(Some(root)));
        Ok(())
    }

    /// A walk rooted at a dead process must return nothing rather than trusting parent
    /// pids that may since have been recycled.
    #[test]
    fn walk_from_a_dead_root_is_empty() -> eyre::Result<()> {
        let mut child = std::process::Command::new("sleep").arg("30").spawn()?;
        let root = stamp(child.id()).ok_or_eyre("expected a stamp")?;
        child.kill()?;
        child.wait()?;

        assert_eq!(descendants(root), Vec::new());
        Ok(())
    }
}
