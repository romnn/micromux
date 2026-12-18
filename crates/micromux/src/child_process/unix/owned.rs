//! A child that one thread owns from its spawn until it reaped it: a direct probe or a direct
//! cleanup, which leads a process group of its own, or a command that a containment shim starts.

use std::io;
use std::process::{Child, Command, ExitStatus};

use nix::sys::signal::Signal;

use crate::spec::StopSignal;

/// A child that one thread owns from its spawn until it reaped it.
///
/// The child's pid numbers the group it leads, if it leads one, which only the child can have
/// made: the child keeps that number from naming another group until it is reaped, even once it
/// left the group or exited.
/// Its owner gives a stop its grace period, and then [`Self::finish`] kills the group and the
/// child and reaps the child.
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
        Self::spawn_placed(command)
    }

    /// Spawns `command` where the hooks its caller added place it: as the leader of a process
    /// group or a session of its own, or in this process's group.
    ///
    /// # Errors
    ///
    /// Returns an error when the child cannot be spawned.
    pub(crate) fn spawn_placed(command: &mut Command) -> io::Result<Self> {
        Ok(Self {
            child: command.spawn()?,
            retired: false,
            check_failed: false,
        })
    }

    /// The child's pid, until another waiter took its status, after which the pid may name
    /// another process.
    ///
    /// Until the child is reaped, the pid names it, and the group it leads, if any.
    pub(crate) fn pid(&self) -> Option<u32> {
        (!self.retired).then(|| self.child.id())
    }

    /// Whether the child exited, which leaves it unreaped.
    ///
    /// A check that fails otherwise, such as one a syscall filter refuses or interrupts, says
    /// nothing about the child, so it reads as not exited yet, and the owner checks again unless
    /// its stop or deadline came.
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

    /// Sends `signal` to the child's original process group.
    pub(crate) fn stop(&mut self, signal: StopSignal) {
        if let Some(pid) = self.pid() {
            signal_group(pid.cast_signed(), signal.to_nix());
        }
    }

    /// Kills the child's original process group and the child, reaps the child, and returns how
    /// it ended.
    ///
    /// The child is killed by its pid as well, since it may have moved to another group in its
    /// session.
    /// The group is killed once more after the child exited, for what the child forked while the
    /// first kill went out, which on macOS signals only the members it listed.
    /// That exit is seen without the reap, so the child's pid still keeps the group's number;
    /// should it not be seen, such as under a filter that refuses the check, the last kill follows
    /// at once, and the reap waits for the child.
    ///
    /// # Errors
    ///
    /// Returns an error when the child is retired, or cannot be waited for.
    pub(crate) fn finish(self) -> io::Result<ExitStatus> {
        self.finish_with(&mut System)
    }

    /// Waits for the child and reaps it, without a kill, and returns how it ended.
    ///
    /// It serves an owner that stops what the child left itself, as a containment shim does for a
    /// command that shares its process group.
    ///
    /// # Errors
    ///
    /// Returns an error when the child is retired, or cannot be waited for.
    pub(crate) fn reap(mut self) -> io::Result<ExitStatus> {
        if self.retired {
            return Err(io::Error::other("another waiter took the child's status"));
        }
        self.child.wait()
    }

    fn finish_with(mut self, calls: &mut impl FinishCalls) -> io::Result<ExitStatus> {
        let Some(pid) = self.pid() else {
            return Err(io::Error::other("another waiter took the child's status"));
        };
        // A pid is a positive `pid_t`, which a `u32` holds unchanged.
        let pid = pid.cast_signed();
        calls.kill_group(pid);
        calls.kill(pid);
        let exited = calls.wait_exited(pid).or_else(|err| {
            if err.kind() == io::ErrorKind::Interrupted {
                calls.wait_exited(pid)
            } else {
                Err(err)
            }
        });
        match exited {
            Ok(()) => {}
            // Another waiter took the child's status, so its pid may name another process by now.
            Err(err) if err.raw_os_error() == Some(nix::libc::ECHILD) => return Err(err),
            Err(err) => {
                tracing::debug!(
                    ?err,
                    pid,
                    "cannot see the child's exit before the last kill"
                );
            }
        }
        calls.kill_group(pid);
        calls.reap(&mut self.child)
    }
}

/// The system calls of a finish, in a seam of their own, so tests see their order and make them
/// fail.
trait FinishCalls {
    /// Sends `SIGKILL` to the process group `group`.
    fn kill_group(&mut self, group: i32);
    /// Sends `SIGKILL` to the process `pid`.
    fn kill(&mut self, pid: i32);
    /// Waits until the child `pid` exited, and leaves it unreaped.
    fn wait_exited(&mut self, pid: i32) -> io::Result<()>;
    /// Reaps `child`, and returns how it ended.
    fn reap(&mut self, child: &mut Child) -> io::Result<ExitStatus>;
}

/// The system calls a finish makes.
struct System;

impl FinishCalls for System {
    fn kill_group(&mut self, group: i32) {
        signal_group(group, Signal::SIGKILL);
    }

    fn kill(&mut self, pid: i32) {
        if let Err(err) = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), Signal::SIGKILL) {
            tracing::debug!(?err, pid, "cannot kill the child");
        }
    }

    fn wait_exited(&mut self, pid: i32) -> io::Result<()> {
        let pid = rustix::process::Pid::from_raw(pid)
            .ok_or_else(|| io::Error::other("a child's pid must be positive"))?;
        rustix::process::waitid(
            rustix::process::WaitId::Pid(pid),
            rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOWAIT,
        )?;
        Ok(())
    }

    fn reap(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
        child.wait()
    }
}

fn signal_group(group: i32, signal: Signal) {
    if let Err(err) = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group), signal) {
        tracing::debug!(
            ?err,
            ?signal,
            group,
            "cannot signal the child's process group"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    use color_eyre::eyre;
    use googletest::prelude::*;
    use similar_asserts::assert_eq;

    use super::{FinishCalls, OwnedChild};

    /// A system call of a finish, which [`Recorded`] records.
    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        KillGroup(i32),
        Kill(i32),
        WaitExited(i32),
        Reap(i32),
    }

    /// Records a finish's system calls, sends no signal, and has every wait for the exit fail with
    /// `fails_with`, or succeed without one.
    #[derive(Default)]
    struct Recorded {
        calls: Vec<Call>,
        fails_with: Option<i32>,
    }

    impl FinishCalls for Recorded {
        fn kill_group(&mut self, group: i32) {
            self.calls.push(Call::KillGroup(group));
        }

        fn kill(&mut self, pid: i32) {
            self.calls.push(Call::Kill(pid));
        }

        fn wait_exited(&mut self, pid: i32) -> io::Result<()> {
            self.calls.push(Call::WaitExited(pid));
            self.fails_with
                .map_or(Ok(()), |errno| Err(io::Error::from_raw_os_error(errno)))
        }

        fn reap(&mut self, child: &mut Child) -> io::Result<ExitStatus> {
            self.calls.push(Call::Reap(child.id().cast_signed()));
            child.wait()
        }
    }

    /// Spawns `true`, which exits on its own, so a finish whose signals are only recorded still
    /// reaps it.
    fn short_lived() -> eyre::Result<(OwnedChild, i32)> {
        let child = OwnedChild::spawn(&mut Command::new("true"))?;
        let pid = pid_of(&child)?;
        Ok((child, pid))
    }

    /// The pid of `child`, which is not retired.
    fn pid_of(child: &OwnedChild) -> eyre::Result<i32> {
        Ok(child
            .pid()
            .ok_or_else(|| eyre::eyre!("the child is retired"))?
            .cast_signed())
    }

    /// Whether `pid` names no child of this process any more, which a reap leaves behind.
    fn reaped(pid: i32) -> bool {
        u32::try_from(pid).is_ok_and(|pid| {
            crate::child_process::has_exited(pid)
                .is_err_and(|err| err.raw_os_error() == Some(nix::libc::ECHILD))
        })
    }

    /// The finish kills the group and the child, sees the child's exit without the reap, kills
    /// the group once more, and only then reaps the child.
    #[test]
    fn the_finish_kills_the_group_again_between_the_exit_and_the_reap() -> eyre::Result<()> {
        let (child, pid) = short_lived()?;
        let mut calls = Recorded::default();

        let status = child.finish_with(&mut calls)?;

        assert!(status.success(), "{status}");
        assert_eq!(
            calls.calls,
            [
                Call::KillGroup(pid),
                Call::Kill(pid),
                Call::WaitExited(pid),
                Call::KillGroup(pid),
                Call::Reap(pid),
            ]
        );
        Ok(())
    }

    /// A check for the exit that a filter keeps refusing, or keeps interrupting, holds up neither
    /// the last kill nor the reap; an interrupted check is tried once more.
    #[test]
    fn a_failing_exit_check_still_reaches_the_reap() -> eyre::Result<()> {
        for (errno, waits) in [(nix::libc::EPERM, 1), (nix::libc::EINTR, 2)] {
            let (child, pid) = short_lived()?;
            let mut calls = Recorded {
                fails_with: Some(errno),
                ..Recorded::default()
            };

            let status = child.finish_with(&mut calls)?;

            let mut expected = vec![Call::KillGroup(pid), Call::Kill(pid)];
            expected.extend(std::iter::repeat_with(|| Call::WaitExited(pid)).take(waits));
            expected.extend([Call::KillGroup(pid), Call::Reap(pid)]);
            assert!(status.success(), "{status}");
            assert_eq!(calls.calls, expected, "errno {errno}");
        }
        Ok(())
    }

    /// A finish that finds the child's status taken by another waiter signals the child's pid no
    /// more, which may name another process by now: neither the escalation of a child retired
    /// before it nor the last kill after a check that found it gone goes out.
    #[test]
    fn a_status_another_waiter_took_ends_the_signals() -> eyre::Result<()> {
        // Retired before the finish
        let (mut retired, pid) = short_lived()?;
        nix::sys::wait::waitpid(nix::unistd::Pid::from_raw(pid), None)?;
        let check = retired.has_exited();
        let mut before = Recorded::default();
        let finished_before = retired.finish_with(&mut before);

        // Gone at the check after the escalation
        let (child, pid) = short_lived()?;
        let mut at_check = Recorded {
            fails_with: Some(nix::libc::ECHILD),
            ..Recorded::default()
        };
        let finished_at_check = child.finish_with(&mut at_check);
        nix::sys::wait::waitpid(nix::unistd::Pid::from_raw(pid), None)?;

        assert!(check.is_err(), "{check:?}");
        assert!(finished_before.is_err(), "{finished_before:?}");
        assert_eq!(before.calls, []);
        assert!(finished_at_check.is_err(), "{finished_at_check:?}");
        assert_eq!(
            at_check.calls,
            [Call::KillGroup(pid), Call::Kill(pid), Call::WaitExited(pid)]
        );
        Ok(())
    }

    /// The finish kills a child that moved from its own process group to another one in its
    /// session, which the kill of the child's group misses, and reaps it.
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
        let pid = pid_of(&child)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !directory.path().join("moved").exists() {
            assert_that!(
                Instant::now(),
                lt(deadline),
                "the child never left its group"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // The finish runs on a thread of its own, so a wait for a child it missed fails the test
        // instead of hanging it.
        let (finished_tx, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || finished_tx.send(child.finish()));
        let status = finished.recv_timeout(Duration::from_secs(10))??;

        // The child died of the finish's kill, though no group the finish signals holds it, and
        // its status was taken.
        assert_eq!(status.signal(), Some(nix::libc::SIGKILL), "{status}");
        assert!(reaped(pid), "the finish left the child unreaped");
        Ok(())
    }

    /// The finish of a child that exited on its own kills the worker it left in its group, and
    /// reports the child's own exit.
    #[test]
    fn the_finish_of_an_exited_child_kills_its_worker_and_keeps_its_status() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 60 & echo $! > worker.pid; exit 3"])
            .current_dir(directory.path())
            .stdin(Stdio::null());
        let mut child = OwnedChild::spawn(&mut command)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !child.has_exited()? {
            assert_that!(Instant::now(), lt(deadline), "the child never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        let worker = std::fs::read_to_string(directory.path().join("worker.pid"))?
            .trim()
            .parse::<u32>()?;

        let status = child.finish()?;
        // A zombie counts as gone, and the worker's parent reaps it.
        let gone = (0..1000).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            crate::process_tree::stamp(worker).is_none()
        });

        assert_eq!(status.code(), Some(3), "{status}");
        assert!(gone, "the worker outlived the finish");
        Ok(())
    }
}
