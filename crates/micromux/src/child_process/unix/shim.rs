//! A containment shim's process, which the supervisor waits for on its runtime from its spawn
//! until it is reaped: the shim of a service or a probe, or a cleanup-only shim.
//!
//! A shim stops what it runs itself, so the supervisor only waits for it, and never signals it but
//! for the last resort against a cleanup-only shim that overstays its timeout.
//! A launch registers everything the wait needs before the shim exists: the subscription to
//! `SIGCHLD`, which wakes the wait, and the reaper, which takes the shim over once its waiter is
//! dropped before the reap, as with a run's task that a shutdown aborts.
//! A registration that failed after the spawn would leave the shim without an owner.

use std::fs::File;
use std::io;
use std::process::{Child, ExitStatus};

use tokio::signal::unix::{Signal, SignalKind};

use super::reaper::{Orphan, Reaper};

/// What a launch registers before it spawns a shim that the supervisor waits for on its runtime.
pub(crate) struct ChildExits {
    /// The subscription to `SIGCHLD`, taken before the spawn, so no exit can precede it.
    signal: Signal,
    reaper: Reaper,
}

impl ChildExits {
    /// Subscribes to `SIGCHLD` on the current runtime, and starts the reaper unless it runs.
    ///
    /// # Errors
    ///
    /// Returns an error when the subscription or the reaper's thread cannot be set up.
    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self {
            signal: tokio::signal::unix::signal(SignalKind::child())?,
            reaper: Reaper::get()?,
        })
    }

    /// Waits for the next `SIGCHLD`, which says that some child of the supervisor exited.
    ///
    /// A signal that arrived since the last wait counts, so none is missed.
    /// Once the runtime shuts down it never returns, and the wait goes with its task.
    async fn next(&mut self) {
        if self.signal.recv().await.is_none() {
            std::future::pending::<()>().await;
        }
    }

    /// Takes over the shim `child`, which a launch spawned once it registered these, with the
    /// `fence` that keeps the resource its run needs locked until it is gone.
    pub(crate) fn own(self, child: Child, fence: Option<File>) -> ShimChild {
        ShimChild {
            child: Some(child),
            exits: self,
            fence,
        }
    }
}

/// A shim's process, which the supervisor waits for until it is reaped.
///
/// Dropping it before the reap hands the shim to the reaper, which reaps it once it exited and
/// never signals it.
pub(crate) struct ShimChild {
    /// The shim, until it is reaped, or retired once another waiter took its status.
    child: Option<Child>,
    exits: ChildExits,
    fence: Option<File>,
}

impl ShimChild {
    /// Waits until the shim exited, and reaps it.
    ///
    /// It is cancel safe.
    /// Once the shim was reaped or retired, it never returns.
    ///
    /// # Errors
    ///
    /// Returns an error when the shim's status cannot be read.
    /// When another waiter in this process took it, which breaks the ownership this relies on,
    /// the shim is retired, since its pid may name another process by now.
    /// Any other failure says nothing about the shim, which stays for a later wait, or for the
    /// reaper once this is dropped.
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        loop {
            let Some(child) = &mut self.child else {
                return std::future::pending().await;
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.child = None;
                    return Ok(status);
                }
                // A signal that arrives between the check and this wait is kept, so the next
                // check finds the shim gone.
                Ok(None) => self.exits.next().await,
                Err(err) => {
                    if err.raw_os_error() == Some(nix::libc::ECHILD) {
                        self.child = None;
                    }
                    return Err(err);
                }
            }
        }
    }

    /// Kills the process group the shim leads, while it is unreaped, so its pid still names the
    /// group.
    pub(crate) fn kill_group(&self) {
        if let Some(child) = &self.child
            && let Ok(group) = i32::try_from(child.id())
            && let Err(err) = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(group),
                nix::sys::signal::Signal::SIGKILL,
            )
        {
            tracing::debug!(?err, group, "cannot kill the shim's process group");
        }
    }

    /// Takes the fence of the shim's run, once the shim is gone; a shim that is still there
    /// keeps it, and hands it to the reaper with itself.
    pub(crate) fn take_fence(&mut self) -> Option<File> {
        if self.child.is_some() {
            return None;
        }
        self.fence.take()
    }
}

impl Drop for ShimChild {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            self.exits.reaper.adopt(Orphan {
                child,
                fence: self.fence.take(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use color_eyre::eyre;

    use super::ChildExits;

    /// A shim keeps its run's fence until it is reaped, so a wait that failed leaves the fence
    /// with the shim, which the reaper takes over with it.
    #[tokio::test]
    async fn a_shim_keeps_its_fence_until_its_reap() -> eyre::Result<()> {
        let exits = ChildExits::new()?;
        let child = std::process::Command::new("sleep").arg("0.1").spawn()?;
        let mut shim = exits.own(child, Some(tempfile::tempfile()?));

        let before = shim.take_fence();
        tokio::time::timeout(Duration::from_secs(5), shim.wait()).await??;
        let after = shim.take_fence();

        // The fence goes only once the shim is gone.
        assert!(before.is_none(), "the fence went while the shim ran");
        assert!(after.is_some(), "the reaped shim kept its fence");
        Ok(())
    }
}
