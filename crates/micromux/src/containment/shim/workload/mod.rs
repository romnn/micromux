//! A command that the shim starts, which the shim owns from its spawn until it reaps it, and the
//! shim's other children.
//!
//! Until the command is reaped, its pid names no other process, and the number of the process
//! group it leads names no other group.
//! So only [`Workload::finish`] reaps the command, and it consumes the [`Workload`], the only way
//! the shim signals the command or its group, or scans the group for members.
//! The shim's waits for its other children, the orphans it adopts as their subreaper on Linux,
//! leave the command waitable.

use std::io;
use std::os::unix::process::ExitStatusExt as _;
use std::process::Command;
use std::time::{Duration, Instant};

use nix::sys::signal::Signal;

use super::Ended;
use crate::child_process::OwnedChild;
use crate::process_tree::{self, ProcessStamp};

cfg_select! {
    target_os = "linux" => {
        mod linux;
        use linux as platform;
    }
    target_os = "macos" => {
        mod macos;
        use macos as platform;
    }
}

pub(super) use platform::become_subreaper;

/// How long [`Workload::finish`] waits for a command that has not exited yet.
const FINISH_WAIT: Duration = Duration::from_secs(1);

/// Where a command the shim starts runs.
#[derive(Debug, Clone, Copy)]
pub(super) enum Placement {
    /// In the shim's process group, which a supervisor from before the shim owned the cleanup
    /// signals, or kills as a whole.
    SharedGroup,
    /// In a process group of its own, so no stop of the command signals the shim, which owns the
    /// cleanup that follows.
    /// On the shim's terminal it is the foreground group, which the terminal's signals reach.
    OwnGroup,
    /// In a session of its own, and so in a group of its own, without a controlling terminal, as
    /// the cleanup that the shim owns runs: the service's terminal cannot stop it.
    OwnSession,
}

/// A command that the shim started, until the shim reaps it.
pub(super) struct Workload {
    child: OwnedChild,
    /// Whether the command leads a process group of its own, which its pid numbers; otherwise it
    /// shares the shim's group.
    leads_group: bool,
}

impl Workload {
    /// Spawns `command` where `placement` says.
    pub(super) fn spawn(command: &mut Command, placement: Placement) -> io::Result<Self> {
        match placement {
            Placement::SharedGroup => {}
            Placement::OwnGroup => lead_own_group(command),
            Placement::OwnSession => lead_own_session(command),
        }
        Ok(Self {
            child: OwnedChild::spawn_placed(command)?,
            leads_group: !matches!(placement, Placement::SharedGroup),
        })
    }

    /// Whether the command exited, which leaves it unreaped.
    ///
    /// A command whose status another waiter took reads as exited, see
    /// [`OwnedChild::has_exited`].
    pub(super) fn has_exited(&mut self) -> bool {
        self.child.has_exited().unwrap_or(true)
    }

    /// Sends `signal` to the command.
    pub(super) fn signal(&self, signal: Signal) {
        if let Some(pid) = self.child.pid() {
            signal_process(pid, signal);
        }
    }

    /// Sends `signal` to the process group that a stop of the command reaches, or to the command
    /// alone when it shares a group that the shim does not lead.
    ///
    /// A command that shares the group the shim leads has the signal reach the shim too.
    pub(super) fn signal_group(&self, signal: Signal) {
        match self.group() {
            Some(group) => {
                if let Err(err) = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(group.cast_signed()),
                    signal,
                ) {
                    tracing::debug!(?err, ?signal, group, "cannot signal the command's group");
                }
            }
            None => self.signal(signal),
        }
    }

    /// The live members of the process group that a stop of the command reaches, but the shim,
    /// from one read of the process table, see [`process_tree::group_members`].
    pub(super) fn group_members(&self) -> Vec<ProcessStamp> {
        self.group()
            .map_or_else(Vec::new, process_tree::group_members)
    }

    /// Expands `seeds` with their live descendants and the live members of the process group
    /// that a stop of the command reaches, see [`process_tree::expand_survivors`].
    pub(super) fn expand(&self, seeds: &[ProcessStamp]) -> Vec<ProcessStamp> {
        process_tree::expand_survivors(seeds, self.group())
    }

    /// The process group that the command shares with the shim, when the shim leads it.
    ///
    /// The live shim keeps the group's number, so it names the group even once the command was
    /// reaped.
    pub(super) fn shared_group(&self) -> Option<u32> {
        if self.leads_group { None } else { shim_group() }
    }

    /// Reaps the shim's other children that exited, the orphans it adopted, and leaves the command
    /// waitable.
    pub(super) fn reap_others(&self) {
        if let Some(pid) = self.child.pid() {
            platform::reap_children_but(pid);
        }
    }

    /// Reaps the command once it exited, and returns how it ended.
    ///
    /// A command that leads a group of its own is reaped after a last kill of that group, see
    /// [`OwnedChild::finish`].
    /// One that shares the shim's group is only reaped, see [`OwnedChild::reap`]: the shim's own
    /// kills reach that group, and a group the command made for itself, such as with `setsid`,
    /// left it, which a natural exit leaves alone.
    ///
    /// It waits up to [`FINISH_WAIT`] for a command that has not exited yet, which its caller
    /// killed.
    /// One that does not exit by then, such as one stuck in uninterruptible I/O, is left unreaped,
    /// and the shim gives up on it, as on any process that survives its kills.
    ///
    /// Either way it then reaps the shim's other children that exited, which a command that
    /// exited hid from [`Self::reap_others`] on Linux: zombies the process table leaves out, which
    /// the shim must not leave to a reaper above it.
    pub(super) fn finish(self) -> Option<Ended> {
        let ended = self.reap_command();
        reap_children();
        ended
    }

    /// Reaps the command once it exited, see [`Self::finish`].
    fn reap_command(mut self) -> Option<Ended> {
        let deadline = Instant::now() + FINISH_WAIT;
        while !self.has_exited() {
            if Instant::now() >= deadline {
                return None;
            }
            self.reap_others();
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = if self.leads_group {
            self.child.finish()
        } else {
            self.child.reap()
        }
        .ok()?;
        status
            .code()
            .map(Ended::Exited)
            .or_else(|| status.signal().map(Ended::Signaled))
    }

    /// The process group that a stop of the command reaches: the one it leads, while it is
    /// unreaped, or the one it shares with the shim, when the shim leads it.
    fn group(&self) -> Option<u32> {
        if self.leads_group {
            self.child.pid()
        } else {
            shim_group()
        }
    }
}

/// Reaps every child of the shim that exited, and returns whether a child is left, which on Linux
/// covers the orphans the shim adopted.
///
/// The shim calls it only while it has no [`Workload`] left to reap.
pub(super) fn reap_children() -> bool {
    loop {
        match rustix::process::wait(rustix::process::WaitOptions::NOHANG) {
            Ok(Some(_)) => {}
            Err(rustix::io::Errno::CHILD) => return false,
            Ok(None) | Err(_) => return true,
        }
    }
}

/// The shim's own process group, when the shim leads it, as the session leader of a PTY or a
/// probe in a group of its own does.
fn shim_group() -> Option<u32> {
    let group = rustix::process::getpgrp();
    (group == rustix::process::getpid())
        .then(|| u32::try_from(group.as_raw_nonzero().get()).ok())
        .flatten()
}

fn signal_process(pid: u32, signal: Signal) {
    if let Err(err) = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid.cast_signed()), signal)
    {
        tracing::debug!(?err, ?signal, pid, "cannot signal the command");
    }
}

/// Has `command` lead a process group of its own, and on the shim's terminal makes that group
/// the foreground group, so the terminal's signals, such as an interrupt typed into it, reach the
/// command as they do in a group it shares with the shim.
fn lead_own_group(command: &mut Command) {
    use nix::sys::signal::{SigSet, SigmaskHow, sigprocmask};

    let hook = || -> io::Result<()> {
        rustix::process::setpgid(None, None)?;
        if rustix::termios::isatty(rustix::stdio::stdin()) {
            // A background group that takes the terminal gets `SIGTTOU`, which would stop the
            // command before its exec.
            let mut ttou = SigSet::empty();
            ttou.add(Signal::SIGTTOU);
            let mut previous = SigSet::empty();
            sigprocmask(SigmaskHow::SIG_BLOCK, Some(&ttou), Some(&mut previous))?;
            let foreground =
                rustix::termios::tcsetpgrp(rustix::stdio::stdin(), rustix::process::getpid());
            sigprocmask(SigmaskHow::SIG_SETMASK, Some(&previous), None)?;
            foreground?;
        }
        Ok(())
    };
    #[expect(
        unsafe_code,
        reason = "the hook makes only async-signal-safe calls and allocates nothing, as code \
                  between fork and exec must while the shim's signal thread runs"
    )]
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, hook);
    }
}

/// Has `command` lead a session of its own, which leaves it without a controlling terminal.
fn lead_own_session(command: &mut Command) {
    #[expect(
        unsafe_code,
        reason = "the hook makes one async-signal-safe call and allocates nothing, as code between \
                  fork and exec must while the shim's signal thread runs"
    )]
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, || {
            rustix::process::setsid()?;
            Ok(())
        });
    }
}
