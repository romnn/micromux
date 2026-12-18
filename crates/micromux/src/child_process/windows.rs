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
    /// Spawns `command` in a kill-on-close job, which holds the child before it runs, so whatever
    /// the child starts is in the job too.
    ///
    /// A child that cannot be put in its job, or cannot be let run, is killed and waited for.
    ///
    /// # Errors
    ///
    /// Returns an error when the job cannot be created, or the child cannot be spawned, put in its
    /// job or let run.
    pub(crate) fn spawn(command: &mut Command) -> io::Result<Self> {
        let job = crate::windows_job::kill_on_close().map_err(io::Error::other)?;
        let child = spawn_suspended(command)?;
        Self::start(child, job)
    }

    /// Puts `child`, which was spawned suspended, in `job`, and lets it run.
    fn start(mut child: Child, job: win32job::Job) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle as _;

        let started = job
            .assign_process(child.as_raw_handle() as isize)
            .map_err(|err| io::Error::other(crate::windows_job::Error::Assign(err)))
            .and_then(|()| resume(&child));
        match started {
            Ok(()) => Ok(Self {
                child,
                job: Some(job),
            }),
            Err(err) => {
                if let Err(kill) = child.kill().and_then(|()| child.wait()) {
                    tracing::warn!(?kill, "cannot stop a child that cannot be contained");
                }
                Err(err)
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
    fn kill(&mut self) {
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

/// Spawns `command` with its main thread suspended, so the child runs nothing, and starts nothing,
/// until [`resume`] lets it.
fn spawn_suspended(command: &mut Command) -> io::Result<Child> {
    use std::os::windows::process::CommandExt as _;

    use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;

    command.creation_flags(CREATE_SUSPENDED).spawn()
}

/// Lets the main thread of `child`, which was spawned suspended, run.
fn resume(child: &Child) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use std::os::windows::process::ChildExt as _;

    use windows_sys::Win32::System::Threading::ResumeThread;

    let thread = child.main_thread_handle();
    #[expect(
        unsafe_code,
        reason = "`ResumeThread` only lowers the suspend count of the thread, whose handle `child` \
                  keeps open for the call"
    )]
    let suspended = unsafe { ResumeThread(thread.as_raw_handle()) };
    if suspended == u32::MAX {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    use color_eyre::eyre;
    use googletest::prelude::*;

    use crate::windows_job::tests::{
        HELD_FILE_ENV, HELPER_TIMEOUT, LEAVE_ENV, PARENT_HELPER, READY_FILE_ENV, helper_command,
    };

    /// How long the test holds the parent suspended, which is ample for a parent that runs to
    /// start its descendant.
    const SUSPENDED_FOR: Duration = Duration::from_secs(2);

    /// A child runs only once its job holds it, so a descendant that it starts at once is in the
    /// job, and closing the job ends the descendant after the child exited.
    ///
    /// The parent starts its descendant as soon as it runs, and exits once the descendant holds
    /// a file without sharing it.
    /// The test holds the parent suspended before it puts it in the job, a gap in which a parent
    /// that ran would start its descendant outside the job.
    #[test]
    fn a_descendant_started_at_once_is_in_the_job() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let held = directory.path().join("held");
        let ready = directory.path().join("ready");
        let mut command = helper_command(PARENT_HELPER)?;
        command
            .env(HELD_FILE_ENV, &held)
            .env(READY_FILE_ENV, &ready)
            .env(LEAVE_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let job = crate::windows_job::kill_on_close()?;
        let parent = super::spawn_suspended(&mut command)?;

        // The suspended parent starts no descendant.
        let deadline = Instant::now() + SUSPENDED_FOR;
        let mut started_while_suspended = false;
        while !started_while_suspended && Instant::now() < deadline {
            started_while_suspended = ready.exists();
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut parent = super::OwnedChild::start(parent, job)?;
        let deadline = Instant::now() + HELPER_TIMEOUT;
        while !ready.exists() {
            assert_that!(Instant::now(), lt(deadline), "the descendant did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        let deadline = Instant::now() + HELPER_TIMEOUT;
        while !parent.has_exited()? {
            assert_that!(Instant::now(), lt(deadline), "the parent did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        let held_by_descendant = std::fs::remove_file(&held).is_err();

        // The parent is gone, so only the job reaches the descendant.
        parent.finish()?;
        let deadline = Instant::now() + HELPER_TIMEOUT;
        let mut released = false;
        while !released && Instant::now() < deadline {
            released = std::fs::remove_file(&held).is_ok();
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(
            !started_while_suspended,
            "the parent ran before its job held it"
        );
        assert!(
            held_by_descendant,
            "the descendant did not hold its file without sharing it"
        );
        assert!(released, "closing the job did not end the descendant");
        Ok(())
    }
}
