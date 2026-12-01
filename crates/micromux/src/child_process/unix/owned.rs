//! A child that a thread of its own owns from its spawn until it reaped it, a direct probe or a
//! direct cleanup, which leads a process group of its own.

use std::io;
use std::process::{Child, Command, ExitStatus};

use nix::sys::signal::Signal;

use crate::spec::StopSignal;

/// A child that a thread of its own owns, which leads a process group of its own.
///
/// The owner stops the group while the child is unreaped, so the child's pid names the group, and
/// only [`Self::finish`] reaps it, after the last kill of the group and of the child.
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

    /// Kills what is left of the child's process group and the child, waits for the child, and
    /// returns how it ended.
    ///
    /// The child is killed by its pid too, since it may have moved to another group in its
    /// session; until the reap its pid names only the child.
    /// The wait needs no exit check first, so a check that keeps failing cannot hold up a stopped
    /// child's reap.
    ///
    /// # Errors
    ///
    /// Returns an error when the child is retired, or cannot be waited for.
    pub(crate) fn finish(mut self) -> io::Result<ExitStatus> {
        if self.retired {
            return Err(io::Error::other("another waiter took the child's status"));
        }
        self.signal_group(Signal::SIGKILL);
        if let Err(err) = self.child.kill() {
            tracing::debug!(?err, "cannot kill the child");
        }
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

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use color_eyre::eyre;
    use similar_asserts::assert_eq;

    use super::OwnedChild;

    /// The finish kills a child that moved from its own process group to another one in its
    /// session, which the kill of the child's group misses, so the wait that follows ends.
    #[test]
    fn the_finish_kills_a_child_that_left_its_group() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        // The child joins this process's group, which is in its session, and says so once it did.
        let mut command = Command::new("perl");
        command
            .args([
                "-e",
                r#"setpgrp(0, getpgrp(getppid())) or die "$!"; open(my $f, ">", "moved"); close $f; exec "sleep", "60""#,
            ])
            .current_dir(directory.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = OwnedChild::spawn(&mut command)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !directory.path().join("moved").exists() {
            eyre::ensure!(Instant::now() < deadline, "the child never left its group");
            std::thread::sleep(Duration::from_millis(10));
        }

        // The finish runs on a thread of its own, so a wait for a child it missed fails the test
        // instead of hanging it.
        let (finished_tx, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || finished_tx.send(child.finish()));
        let status = finished.recv_timeout(Duration::from_secs(10))??;

        // The child died of the finish's kill, though no group the finish signals holds it.
        assert_eq!(status.signal(), Some(nix::libc::SIGKILL), "{status}");
        Ok(())
    }
}
