//! Starting child processes on Windows, and owning one from its spawn until it is reaped.

use std::ffi::OsStr;
use std::io;
use std::process::{Child, Command, ExitStatus};

use crate::spec::StopSignal;

pub(super) fn command(program: &OsStr) -> Command {
    Command::new(program)
}

/// A child that a thread of its own owns, whose process tree a kill-on-close job holds.
pub(crate) struct OwnedChild {
    child: Child,
    /// The job, until a kill closed it.
    job: Option<win32job::Job>,
}

impl OwnedChild {
    /// Spawns `command`, and puts the child in a kill-on-close job.
    ///
    /// A child that cannot be put in its job is killed and waited for.
    ///
    /// # Errors
    ///
    /// Returns an error when the child cannot be spawned or put in its job.
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle as _;

        let mut child = command.spawn()?;
        match crate::windows_job::attach_kill_on_close(child.as_raw_handle() as isize) {
            Ok(job) => Ok(Self {
                child,
                job: Some(job),
            }),
            Err(err) => {
                if let Err(kill) = child.kill().and_then(|()| child.wait()) {
                    tracing::warn!(?kill, "cannot stop a child that cannot be contained");
                }
                Err(io::Error::other(err))
            }
        }
    }

    /// Whether the child exited.
    ///
    /// # Errors
    ///
    /// Returns an error when the child's status cannot be read.
    pub(crate) fn has_exited(&mut self) -> io::Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }

    /// Kills the child's process tree, since Windows has no stop signal.
    pub(crate) fn stop(&mut self, _signal: StopSignal) {
        self.kill();
    }

    /// Closes the child's job, which terminates its process tree, and terminates the child.
    pub(crate) fn kill(&mut self) {
        drop(self.job.take());
        if let Err(err) = self.child.kill() {
            tracing::debug!(?err, "cannot kill the child");
        }
    }

    /// Kills what is left of the child's process tree, waits for the child, and returns how it
    /// ended.
    ///
    /// # Errors
    ///
    /// Returns an error when the child cannot be waited for.
    pub(crate) fn finish(mut self) -> io::Result<ExitStatus> {
        self.kill();
        self.child.wait()
    }
}
