//! A child that a thread of its own owns from its spawn until it reaped it, a direct probe or a
//! direct cleanup, which leads a process group of its own.

use std::io;
use std::process::{Child, Command, ExitStatus};

use nix::sys::signal::Signal;

use crate::spec::StopSignal;

/// A child that a thread of its own owns, which leads a process group of its own.
///
/// The owner stops the group while the child is unreaped, so the child's pid names the group, and
/// only [`Self::finish`] reaps it, after the last kill of the group.
pub(crate) struct OwnedChild {
    child: Child,
    /// Whether another waiter took the child's status, after which its pid may name another
    /// process, and is never signalled again.
    retired: bool,
    /// Whether the last check for the child's exit failed, which is warned about once.
    check_failed: bool,
}

impl OwnedChild {
    /// Spawns `command` as the leader of a process group of its own, outside the terminal's
    /// foreground group.
    ///
    /// # Errors
    ///
    /// Returns an error when the child cannot be spawned.
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        std::os::unix::process::CommandExt::process_group(command, 0);
        Ok(Self {
            child: command.spawn()?,
            retired: false,
            check_failed: false,
        })
    }

    /// Whether the child exited, which leaves it unreaped.
    ///
    /// A check that fails otherwise, such as one a syscall filter refuses, says nothing about the
    /// child, so it reads as not exited yet, and the next check tries again.
    ///
    /// # Errors
    ///
    /// Returns `ECHILD` when another waiter in this process took the child's status, which
    /// retires the child.
    pub(crate) fn has_exited(&mut self) -> io::Result<bool> {
        match super::has_exited(self.child.id()) {
            Ok(exited) => {
                self.check_failed = false;
                Ok(exited)
            }
            Err(err) if err.raw_os_error() == Some(nix::libc::ECHILD) => {
                self.retired = true;
                Err(err)
            }
            Err(err) => {
                if !std::mem::replace(&mut self.check_failed, true) {
                    let pid = self.child.id();
                    tracing::warn!(?err, pid, "cannot check whether the child exited");
                }
                Ok(false)
            }
        }
    }

    /// Sends `signal` to the child's process group.
    pub(crate) fn stop(&mut self, signal: StopSignal) {
        self.signal_group(signal.to_nix());
    }

    /// Kills the child's process group.
    pub(crate) fn kill(&mut self) {
        self.signal_group(Signal::SIGKILL);
    }

    /// Kills what is left of the child's process group, reaps the child, and returns how it
    /// ended.
    ///
    /// # Errors
    ///
    /// Returns an error when the child is retired, or cannot be waited for.
    pub(crate) fn finish(mut self) -> io::Result<ExitStatus> {
        if self.retired {
            return Err(io::Error::other("another waiter took the child's status"));
        }
        self.kill();
        self.child.wait()
    }

    fn signal_group(&self, signal: Signal) {
        if !self.retired
            && let Ok(group) = i32::try_from(self.child.id())
            && let Err(err) = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group), signal)
        {
            tracing::debug!(
                ?err,
                ?signal,
                group,
                "cannot signal the child's process group"
            );
        }
    }
}
