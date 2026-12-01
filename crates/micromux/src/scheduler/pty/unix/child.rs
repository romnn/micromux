//! The run's task's handle on its child process on Unix.
//!
//! A directly launched process is owned by the launch's thread, see [`super::owner`]: the handle
//! asks it to stop and reads its reports.
//! A containment shim owns the service's processes itself: the handle waits for the shim's exit
//! without a thread of its own, see [`ShimChild`], and reads the shim's reports over the
//! lifecycle channel.
//! A run that loses its task hands an unreaped shim to the reaper, so no shim is left unreaped.

use std::fs::File;
use std::process::Child;

use crate::child_process::{ChildExits, ShimChild};
use crate::containment::{Lifecycle, Report, StopPolicy};
use crate::scheduler::ServiceID;
use crate::scheduler::pty::ChildEvent;
use crate::scheduler::pty::owner::Direct;

/// A containment shim, from its spawn until it is reaped.
pub(in crate::scheduler::pty) struct Shim {
    pid: u32,
    /// The shim, with the locked fence of the resource the run needs, which keeps the next holder
    /// out until the shim is gone.
    ///
    /// A run that loses its task hands the shim to the reaper, and never signals it: dropping its
    /// channel closes it, which the shim reads as the supervisor's death, so it stops the service
    /// and runs the cleanup itself.
    child: ShimChild,
    /// The supervisor's end of the shim's channel, which the run's task kept while the launch
    /// spawned the shim, so a lost task closed it at once, and attached once the launch ended.
    ///
    /// The shim reads the channel's end of file as the supervisor's death too, after which it
    /// also runs the service's cleanup, as a shim that owns the cleanup always does.
    lifecycle: Option<Lifecycle>,
}

/// A run's child process, from its spawn until its owner ended.
pub(in crate::scheduler::pty) enum RunChild {
    /// A directly launched process, which the launch's thread owns.
    Direct(Direct),
    /// A containment shim, which stops the service's processes itself.
    Contained(Shim),
}

impl RunChild {
    /// Takes over the containment shim `child`, which a launch just spawned once it registered
    /// `exits`.
    pub(super) fn contained(child: Child, exits: ChildExits, fence: Option<File>) -> Self {
        Self::Contained(Shim {
            pid: child.id(),
            child: exits.own(child, fence),
            lifecycle: None,
        })
    }

    pub(in crate::scheduler::pty) fn pid(&self) -> Option<u32> {
        match self {
            Self::Direct(direct) => direct.pid(),
            Self::Contained(shim) => Some(shim.pid),
        }
    }

    /// Attaches the supervisor's end of a contained run's channel, which the run's task kept
    /// while the launch spawned the shim.
    pub(in crate::scheduler::pty) fn attach(&mut self, lifecycle: Lifecycle) {
        if let Self::Contained(shim) = self {
            shim.lifecycle = Some(lifecycle);
        }
    }

    /// Waits for the child's next event: a word of its owner, and else its exit, after which it
    /// is reaped.
    ///
    /// A contained run's shim reports only while `report` asks for it, and once it exited, this
    /// never returns again.
    /// A direct child's owner reports all along, see [`Direct::next`].
    ///
    /// It is cancel safe.
    pub(in crate::scheduler::pty) async fn next(&mut self, report: bool) -> ChildEvent {
        let shim = match self {
            Self::Direct(direct) => return direct.next().await,
            Self::Contained(shim) => shim,
        };
        let Shim {
            pid,
            child,
            lifecycle,
        } = shim;
        let lifecycle = lifecycle.as_mut().filter(|_| report);
        tokio::select! {
            biased;
            Some(report) = async {
                match lifecycle {
                    Some(lifecycle) => Some(lifecycle.report().await),
                    None => None,
                }
            } => ChildEvent::Reported(report),
            status = child.wait() => {
                ChildEvent::Exited(match status {
                    // A signal's death reads as 1.
                    Ok(status) => status.code().unwrap_or(1),
                    Err(err) => {
                        // Another waiter in this process took the status, which breaks the
                        // ownership this relies on, or the wait failed and left the shim to the
                        // reaper.
                        tracing::error!(?err, pid, "cannot wait for the containment shim");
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
        match self {
            Self::Contained(Shim {
                lifecycle: Some(lifecycle),
                ..
            }) => Some(lifecycle.report_after_exit()),
            Self::Contained(_) | Self::Direct(_) => None,
        }
    }

    /// Asks the child's owner to stop the run's processes as `stop` says.
    ///
    /// A direct child's owner sends the stop signal, kills what is left once the grace period
    /// passed, and tells when it did.
    /// A shim stops the service itself, and the supervisor never signals it: the shim may own the
    /// cleanup, which no deadline of the supervisor's may cut short.
    /// `shim_owns_cleanup` says that the shim's start report said it owns the cleanup, see
    /// [`Lifecycle::request_stop`].
    pub(in crate::scheduler::pty) fn stop(
        &mut self,
        service_id: &ServiceID,
        stop: StopPolicy,
        shim_owns_cleanup: bool,
    ) {
        match self {
            Self::Direct(direct) => direct.stop(stop),
            Self::Contained(Shim {
                pid,
                lifecycle: Some(lifecycle),
                ..
            }) => {
                tracing::info!(pid, service_id, "asking the containment shim to stop");
                lifecycle.request_stop(shim_owns_cleanup);
            }
            Self::Contained(_) => {}
        }
    }

    /// Ends the run's requests, which a shim that owns the cleanup, or a direct child's owner,
    /// takes as its cue to run the cleanup, once the run's probe ended.
    pub(in crate::scheduler::pty) fn end_requests(&mut self) {
        match self {
            Self::Direct(direct) => direct.end_requests(),
            Self::Contained(shim) => {
                if let Some(lifecycle) = &shim.lifecycle {
                    lifecycle.end_requests();
                }
            }
        }
    }

    /// Takes a contained run's fence for the cleanup-only shim that follows a shim from before
    /// the offer; a direct child's owner keeps its own.
    pub(in crate::scheduler::pty) fn take_fence(&mut self) -> Option<File> {
        match self {
            Self::Contained(shim) => shim.child.take_fence(),
            Self::Direct(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use color_eyre::eyre;
    use similar_asserts::assert_eq;

    use super::{ChildEvent, RunChild};
    use crate::child_process::ChildExits;
    use crate::containment::PendingStart;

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

    /// Spawns `command` as a containment shim, under a fresh handle with a channel of its own.
    fn owned(command: &str) -> eyre::Result<RunChild> {
        let exits = ChildExits::new()?;
        let (lifecycle, _start) = PendingStart::new(std::path::Path::new("/nonexistent/shim"))?;
        let child = std::process::Command::new("sh")
            .args(["-c", command])
            .spawn()?;
        let mut owner = RunChild::contained(child, exits, None);
        owner.attach(lifecycle);
        Ok(owner)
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

    /// A shim whose status another waiter took reads as exited with -1, and is not waited for
    /// again: its pid may name another process by now.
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
        let again = tokio::time::timeout(Duration::from_millis(100), owner.next(false)).await;

        assert_eq!(exit_code, -1);
        assert!(again.is_err(), "a retired shim was waited for again");
        Ok(())
    }
}
