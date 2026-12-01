//! The owner of a run's child process on Unix.
//!
//! It waits for the child's exit without a thread of its own: `SIGCHLD` wakes it, and it checks
//! its own child with a `waitpid` on that pid.
//! A run that loses its owner, such as to an aborted task or a runtime that shut down, hands the
//! child to the [reaper](super::reaper), so no child is left unreaped.

use std::fs::File;
use std::process::Child;
use std::time::Duration;

use tokio::signal::unix::{Signal, SignalKind};

use super::reaper::{Orphan, Reaper};
use super::termination::{LeaderIdentity, ProcessTarget};
use crate::containment::{Lifecycle, PendingStart, Report};
use crate::scheduler::pty::{ChildEvent, Error};
use crate::scheduler::{RunId, ServiceID};

/// How long a shim may take past the grace period to kill what is left and exit, which takes it
/// milliseconds, before its stop is overdue.
///
/// An overdue shim is force-killed itself, unless it may own the run's cleanup, see the
/// [run's task](super::super::run).
const SHIM_STOP_MARGIN: Duration = Duration::from_secs(5);

/// What a launch registers with the runtime before its child exists, since a registration that
/// failed after the spawn would leave the child without an owner.
pub(in crate::scheduler::pty) struct Registrations {
    /// The subscription to `SIGCHLD`, taken before the spawn, so no exit can precede it.
    exit: Signal,
    reaper: Reaper,
}

impl Registrations {
    pub(in crate::scheduler::pty) fn new() -> Result<Self, Error> {
        Ok(Self {
            exit: tokio::signal::unix::signal(SignalKind::child())
                .map_err(|err| Error::operation("failed to watch for child exits", err))?,
            reaper: Reaper::get()
                .map_err(|err| Error::operation("failed to start the child reaper", err))?,
        })
    }
}

/// Waits for `child` to exit, woken by `exit`.
async fn exited(child: &mut Child, exit: &mut Signal) -> std::io::Result<std::process::ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        // The stream keeps a signal that arrives between the check and this wait, so it is never
        // missed, and the check after it finds the child gone.
        if exit.recv().await.is_none() {
            // The runtime shuts down, which drops this wait with the child's owner.
            std::future::pending::<()>().await;
        }
    }
}

/// Who stops the run's processes.
enum Owner {
    /// The service's own process, which the supervisor stops itself.
    Direct,
    /// A containment shim, which stops the service's processes itself.
    ///
    /// The shim reads the channel's end of file as the supervisor's death too, after which it
    /// also runs the service's cleanup, as a shim that owns the cleanup always does.
    Contained(Lifecycle),
}

/// A run's child process, from its spawn until it is reaped.
pub(in crate::scheduler::pty) struct RunChild {
    /// The child, until it is reaped.
    child: Option<Child>,
    exit: Signal,
    reaper: Reaper,
    process: ProcessTarget,
    owner: Owner,
    /// The locked fence of the resource the run needs, which keeps the next holder out until the
    /// child is gone.
    fence: Option<File>,
}

impl RunChild {
    /// Takes over `child`, which a launch just spawned with `registrations`, under the shim of
    /// `start` when it is contained.
    pub(super) fn new(
        child: Child,
        registrations: Registrations,
        start: Option<PendingStart>,
        fence: Option<File>,
        service_id: &ServiceID,
    ) -> Self {
        let Registrations { exit, reaper } = registrations;
        let pid = child.id();
        Self {
            child: Some(child),
            exit,
            reaper,
            process: ProcessTarget::new(Some(pid), LeaderIdentity::observe(Some(pid), service_id)),
            owner: match start {
                Some(start) => Owner::Contained(start.into_lifecycle()),
                None => Owner::Direct,
            },
            fence,
        }
    }

    pub(in crate::scheduler::pty) fn pid(&self) -> Option<u32> {
        self.process.pid
    }

    /// The channel to the shim of a contained run.
    pub(in crate::scheduler::pty) fn lifecycle(&mut self) -> Option<&mut Lifecycle> {
        match &mut self.owner {
            Owner::Direct => None,
            Owner::Contained(lifecycle) => Some(lifecycle),
        }
    }

    /// Waits for the child's next event: while `report` asks for it, the next report of a
    /// contained run's shim, and else the child's exit, after which it is reaped.
    ///
    /// It is cancel safe, and once the child exited it never returns again.
    pub(in crate::scheduler::pty) async fn next(&mut self, report: bool) -> ChildEvent {
        let Self {
            child: slot,
            exit,
            owner,
            process,
            ..
        } = self;
        let Some(child) = slot else {
            return std::future::pending().await;
        };
        let lifecycle = match owner {
            Owner::Contained(lifecycle) if report => Some(lifecycle),
            Owner::Contained(_) | Owner::Direct => None,
        };
        tokio::select! {
            biased;
            Some(report) = async {
                match lifecycle {
                    Some(lifecycle) => Some(lifecycle.report().await),
                    None => None,
                }
            } => ChildEvent::Reported(report),
            status = exited(child, exit) => {
                *slot = None;
                ChildEvent::Exited(match status {
                    // A signal's death reads as 1.
                    Ok(status) => status.code().unwrap_or(1),
                    Err(err) => {
                        // Only another waiter in this process takes the status, which breaks the
                        // ownership this relies on; the pid may already name another process, so
                        // it is never signalled again.
                        tracing::error!(
                            ?err,
                            pid = process.pid,
                            "cannot wait for the child; its pid is retired"
                        );
                        -1
                    }
                })
            }
        }
    }

    /// Reads the next report a contained run's shim queued, once the shim was reaped, see
    /// [`Lifecycle::report_after_exit`]; `None` for a direct child.
    pub(in crate::scheduler::pty) fn report_after_exit(
        &mut self,
    ) -> Option<std::io::Result<Report>> {
        self.lifecycle().map(Lifecycle::report_after_exit)
    }

    /// Asks the child to stop, and returns the deadline past which its stop is overdue.
    ///
    /// The shim of a contained run stops the service itself, so the supervisor signals nothing.
    /// `shim_owns_cleanup` says that the shim's start report said it owns the cleanup, see
    /// [`Lifecycle::request_stop`].
    pub(in crate::scheduler::pty) async fn stop(
        &mut self,
        service_id: &ServiceID,
        force_kill_after: Duration,
        stop_signal: crate::spec::StopSignal,
        shim_owns_cleanup: bool,
    ) -> Option<tokio::time::Instant> {
        // A reaped child's pid may name another process by now.
        self.child.as_ref()?;
        self.process.log_stop(service_id, stop_signal);
        match &self.owner {
            Owner::Contained(lifecycle) => {
                lifecycle.request_stop(shim_owns_cleanup);
                let now = tokio::time::Instant::now();
                Some(
                    now.checked_add(force_kill_after + SHIM_STOP_MARGIN)
                        .unwrap_or(now),
                )
            }
            Owner::Direct => self.process.stop(force_kill_after, stop_signal).await,
        }
    }

    /// Kills the child's process tree once its stop overstayed the grace period.
    ///
    /// The sweep runs on this thread, though it reads the process table: it signals the leader by
    /// its pid, which names the leader only while this owner holds the unreaped child.
    /// A sweep on another thread could outlive the owner, whose child the reaper then reaps.
    pub(in crate::scheduler::pty) fn escalate(&mut self) {
        if self.child.is_some() {
            self.process.kill_tree();
        }
    }

    /// Kills the descendants of a stopped direct child that outlived it, once it was reaped.
    ///
    /// A contained run's shim stopped its descendants itself, so this sweeps nothing after it.
    pub(in crate::scheduler::pty) async fn reap_escapees(
        &mut self,
        service_id: &ServiceID,
        run_id: RunId,
        kill_deadline: Option<tokio::time::Instant>,
    ) {
        if let Owner::Direct = self.owner {
            self.process
                .reap_escapees(service_id, run_id, kill_deadline)
                .await;
        }
    }

    /// Confirms the deaths of the descendants the stop force-killed.
    pub(in crate::scheduler::pty) async fn verify_kills(
        &mut self,
        service_id: &ServiceID,
        run_id: RunId,
    ) {
        self.process.verify_kills(service_id, run_id).await;
    }

    /// Takes the fence, once the child is gone.
    pub(in crate::scheduler::pty) fn take_fence(&mut self) -> Option<File> {
        self.fence.take()
    }
}

impl Drop for RunChild {
    /// Hands an unreaped child to the reaper, since nothing else would reap it.
    ///
    /// A direct child is killed first, here, with every descendant its stop retained, so the kill
    /// is issued before the owner is gone.
    /// A contained one is never signalled: dropping its channel closes it, which the shim reads
    /// as the supervisor's death, so it stops the service and runs the cleanup itself.
    fn drop(&mut self) {
        let Some(child) = self.child.take() else {
            return;
        };
        if let Owner::Direct = self.owner {
            self.process.kill_tree();
        }
        self.reaper.adopt(Orphan {
            child,
            fence: self.fence.take(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use color_eyre::eyre;
    use similar_asserts::assert_eq;

    use super::{ChildEvent, Registrations, RunChild};

    /// Whether `pid` is gone and reaped, which a zombie is not.
    fn reaped(pid: u32) -> eyre::Result<bool> {
        let pid = nix::unistd::Pid::from_raw(i32::try_from(pid)?);
        Ok(nix::sys::signal::kill(pid, None) == Err(nix::errno::Errno::ESRCH))
    }

    /// Waits for `owner`'s child to exit, and returns its exit code.
    async fn exit_code(owner: &mut RunChild) -> i32 {
        loop {
            if let ChildEvent::Exited(exit_code) = owner.next(false).await {
                return exit_code;
            }
        }
    }

    /// Spawns `command` under a fresh owner.
    fn owned(command: &str) -> eyre::Result<RunChild> {
        let registrations = Registrations::new()?;
        let child = std::process::Command::new("sh")
            .args(["-c", command])
            .spawn()?;
        Ok(RunChild::new(
            child,
            registrations,
            None,
            None,
            &"svc".to_string(),
        ))
    }

    /// A child that exited before its owner first waited is seen and reaped at once.
    #[tokio::test]
    async fn an_exit_before_the_first_wait_is_seen() -> eyre::Result<()> {
        let mut owner = owned("exit 3")?;
        let pid = owner
            .pid()
            .ok_or_else(|| eyre::eyre!("the child has no pid"))?;
        // Wait for the exit without reaping, so the owner's first look finds a zombie.
        let child = rustix::process::Pid::from_raw(i32::try_from(pid)?)
            .ok_or_else(|| eyre::eyre!("the child has no pid"))?;
        rustix::process::waitid(
            rustix::process::WaitId::Pid(child),
            rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOWAIT,
        )?;

        let exit_code = tokio::time::timeout(Duration::from_secs(5), exit_code(&mut owner)).await?;

        assert_eq!(exit_code, 3);
        assert!(reaped(pid)?, "the child was not reaped");
        Ok(())
    }

    /// Many children that exit at once, whose `SIGCHLD`s coalesce, are each seen by their owner.
    #[tokio::test]
    async fn children_that_exit_at_once_are_each_seen() -> eyre::Result<()> {
        let mut owners = (0..32)
            .map(|_| owned("sleep 0.2"))
            .collect::<eyre::Result<Vec<_>>>()?;

        let exits = tokio::time::timeout(
            Duration::from_secs(10),
            futures::future::join_all(owners.iter_mut().map(exit_code)),
        )
        .await?;

        assert_eq!(exits, vec![0; 32]);
        Ok(())
    }

    /// A child whose status another waiter took is retired: its pid may name another process by
    /// now, so its owner neither signals nor hands it to the reaper.
    #[tokio::test]
    async fn a_child_another_waiter_reaped_is_retired() -> eyre::Result<()> {
        let mut owner = owned("exit 0")?;
        let pid = owner
            .pid()
            .ok_or_else(|| eyre::eyre!("the child has no pid"))?;
        rustix::process::waitpid(
            rustix::process::Pid::from_raw(i32::try_from(pid)?),
            rustix::process::WaitOptions::empty(),
        )?;

        let exit_code = tokio::time::timeout(Duration::from_secs(5), exit_code(&mut owner)).await?;
        let deadline = owner
            .stop(
                &"svc".to_string(),
                Duration::from_secs(1),
                crate::spec::StopSignal::Term,
                false,
            )
            .await;

        assert_eq!(exit_code, -1);
        assert_eq!(deadline, None, "a retired child was asked to stop");
        Ok(())
    }
}
