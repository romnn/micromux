//! The reaper of the children whose run lost its owner, such as to an aborted run task or to a
//! runtime that shut down.
//!
//! It is one thread that needs no runtime, started before a run spawns its first child, so handing
//! a child over can never fail for want of a thread.
//! It kills a direct child's process tree itself, since that sweep reads the process table and
//! would otherwise block whoever lost the owner.
//! It checks each pending child on its own, so a child that never exits, such as a shim stuck in
//! an uninterruptible `exec`, holds up no other reap.

use std::fs::File;
use std::io;
use std::process::Child;
use std::sync::mpsc;
use std::time::Duration;

use parking_lot::Mutex;

use super::termination::ProcessTarget;

/// How often the reaper checks on its pending children.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// The reaper, once a launch started it.
static REAPER: Mutex<Option<Reaper>> = Mutex::new(None);

/// A child whose owner was lost.
pub(super) struct Orphan {
    pub(super) child: Child,
    /// The process tree of a direct child, which the reaper force-kills before it reaps the
    /// child; `None` for a contained child, whose shim stops its service itself.
    pub(super) kill: Option<ProcessTarget>,
    /// The locked fence of the resource the run needed, which keeps the next holder out until the
    /// child is gone.
    #[expect(
        dead_code,
        reason = "held for RAII: the open fence keeps the resource's lock until the child is reaped"
    )]
    pub(super) fence: Option<File>,
}

/// A handle to the reaper thread.
#[derive(Clone)]
pub(super) struct Reaper(mpsc::Sender<Orphan>);

impl Reaper {
    /// The reaper, which the first call starts.
    ///
    /// # Errors
    ///
    /// Returns an error when the reaper's thread cannot be started.
    pub(super) fn get() -> io::Result<Self> {
        let mut reaper = REAPER.lock();
        if let Some(reaper) = &*reaper {
            return Ok(reaper.clone());
        }
        let (sender, orphans) = mpsc::channel();
        std::thread::Builder::new()
            .name("micromux-reaper".to_string())
            .spawn(move || reap(&orphans))?;
        let started = Self(sender);
        *reaper = Some(started.clone());
        Ok(started)
    }

    /// Takes over `orphan` and reaps it once it exited.
    pub(super) fn adopt(&self, orphan: Orphan) {
        if let Err(mpsc::SendError(orphan)) = self.0.send(orphan) {
            tracing::error!(
                pid = orphan.child.id(),
                "the reaper is gone; the child stays unreaped"
            );
        }
    }
}

/// The reaper's loop, which never ends, since [`REAPER`] keeps a sender.
fn reap(orphans: &mpsc::Receiver<Orphan>) {
    let mut pending: Vec<Orphan> = Vec::new();
    loop {
        let received = if pending.is_empty() {
            orphans
                .recv()
                .map_err(|mpsc::RecvError| mpsc::RecvTimeoutError::Disconnected)
        } else {
            orphans.recv_timeout(POLL_INTERVAL)
        };
        match received {
            Ok(mut orphan) => {
                // The child is still unreaped, so its pid names it for the kill.
                if let Some(process) = &mut orphan.kill {
                    process.force_kill();
                }
                pending.push(orphan);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        pending.retain_mut(|orphan| match orphan.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => false,
            // Only another waiter in this process could have taken the status, which leaves
            // nothing to reap.
            Err(err) => {
                tracing::error!(
                    ?err,
                    pid = orphan.child.id(),
                    "cannot reap a child whose run lost its owner"
                );
                false
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use color_eyre::eyre;

    use super::{Orphan, Reaper};

    /// Whether `pid` is gone and reaped, which a zombie is not.
    fn reaped(pid: u32) -> eyre::Result<bool> {
        let pid = nix::unistd::Pid::from_raw(i32::try_from(pid)?);
        Ok(nix::sys::signal::kill(pid, None) == Err(nix::errno::Errno::ESRCH))
    }

    /// Waits up to five seconds for `pid` to be reaped.
    fn wait_reaped(pid: u32) -> eyre::Result<bool> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reaped(pid)? && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        reaped(pid)
    }

    /// An orphan that exits is reaped while another one that does not exit stays pending, until
    /// it exits too.
    #[test]
    fn an_orphan_that_does_not_exit_holds_up_no_other_reap() -> eyre::Result<()> {
        let reaper = Reaper::get()?;
        let wedged = std::process::Command::new("sleep").arg("60").spawn()?;
        let wedged_pid = wedged.id();
        let quick = std::process::Command::new("true").spawn()?;
        let quick_pid = quick.id();

        // The wedged orphan comes first, so it is pending whenever the quick one is checked.
        reaper.adopt(Orphan {
            child: wedged,
            kill: None,
            fence: None,
        });
        reaper.adopt(Orphan {
            child: quick,
            kill: None,
            fence: None,
        });
        let quick_reaped = wait_reaped(quick_pid)?;
        let wedged_pending = !reaped(wedged_pid)?;
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(i32::try_from(wedged_pid)?),
            nix::sys::signal::Signal::SIGKILL,
        )?;
        let wedged_reaped = wait_reaped(wedged_pid)?;

        assert!(quick_reaped, "the exited orphan was not reaped");
        assert!(wedged_pending, "the running orphan was gone early");
        assert!(wedged_reaped, "the orphan was not reaped once it exited");
        Ok(())
    }
}
