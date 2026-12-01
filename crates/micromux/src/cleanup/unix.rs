//! The Unix side of running a cleanup: the cleanup-only shim of a shim from before the offer, and
//! the lock a cleanup's shim holds while it cleans up.

use std::fs::File;
use std::io::{self, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use super::CLEANUP_LOCK_SLACK;
use crate::child_process::{ChildExits, ShimChild};

/// Takes the cleanup lock at `path` if nobody holds it, for about `hold` plus
/// [`CLEANUP_LOCK_SLACK`], see [`record_deadline`].
///
/// Returns `None` when another holder has it.
///
/// # Errors
///
/// Returns an error when the lock file cannot be opened or locked.
pub(crate) fn try_lock(path: &Path, hold: Duration) -> std::io::Result<Option<File>> {
    let file = super::open_lock(path)?;
    match file.try_lock() {
        Ok(()) => {
            record_deadline(&file, hold);
            Ok(Some(file))
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err),
    }
}

/// Takes the cleanup lock at `path`, waiting for its holder to release it, for at most `hold`
/// plus [`CLEANUP_LOCK_SLACK`].
///
/// # Errors
///
/// Returns an error when the lock file cannot be opened or locked.
pub(crate) fn lock(path: &Path, hold: Duration) -> std::io::Result<File> {
    let file = super::open_lock(path)?;
    file.lock()?;
    record_deadline(&file, hold);
    Ok(file)
}

/// Records in the held lock `file` that its holder expects to hold it for `hold` plus
/// [`CLEANUP_LOCK_SLACK`] from now, as Unix milliseconds, which a starting session waits for it at
/// most.
///
/// The deadline is the session's wait budget, an estimate rather than a bound: a shim that owns a
/// cleanup holds the lock while it waits for its supervisor's go, which has no deadline.
/// A deadline that cannot be recorded leaves the session to its own estimate.
pub(crate) fn record_deadline(file: &File, hold: Duration) {
    use std::io::Seek as _;

    let deadline = std::time::SystemTime::now() + hold + CLEANUP_LOCK_SLACK;
    let millis = deadline
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut file = file;
    if let Err(err) = file
        .set_len(0)
        .and_then(|()| file.rewind())
        .and_then(|()| write!(file, "{millis}"))
    {
        // The shim's terminal hangs up with a supervisor that died, where `eprintln!` would panic
        // and end the shim before its cleanup.
        let _ = writeln!(
            std::io::stderr(),
            "micromux shim: cannot record the cleanup lock's deadline: {err}"
        );
    }
}

/// A cleanup-only shim, which runs its cleanup once its stdin closes.
pub(super) struct ShimProcess {
    /// The shim, which the reaper takes over should the run lose its task before the reap; it is
    /// never killed for that, so it outlives a supervisor that exits.
    child: ShimChild,
    /// The supervisor's end of the shim's stdin, which it closes to say go, as a supervisor or a
    /// run's task that is gone does.
    go: Option<io::PipeWriter>,
}

impl ShimProcess {
    /// Starts the cleanup-only shim that `wrapped` describes, which runs `cleanup` with `fence`,
    /// the locked fence of the resource the service needs, as its stdout.
    ///
    /// The pipe of its stdin and the wait for its exit are set up before the spawn.
    pub(super) fn spawn(
        wrapped: &crate::containment::Wrapped,
        cleanup: &super::Cleanup,
        fence: Option<File>,
    ) -> io::Result<Self> {
        let exits = ChildExits::new()?;
        let (go_reader, go) = io::pipe()?;
        let mut command = wrapped.command();
        // The shim's stdout is the locked fence, which it never writes to and its cleanup command
        // never inherits, so the lock lasts until the shim exits.
        command
            .envs(&cleanup.environment)
            .envs(wrapped.env.iter().map(|(name, value)| (name, value)))
            .current_dir(cleanup.working_dir.as_path())
            .stdin(go_reader)
            .stdout(fence.map_or_else(Stdio::null, Stdio::from))
            .stderr(Stdio::null());
        // Out of the terminal's foreground group, so a Ctrl-C meant for the supervisor does not
        // interrupt the cleanup.
        command.process_group(0);
        let child = command.spawn()?;
        Ok(Self {
            child: exits.own(child, None),
            go: Some(go),
        })
    }

    /// Tells the shim to run the cleanup, by closing its stdin.
    pub(super) fn go(&mut self) {
        drop(self.go.take());
    }

    /// Waits until the shim exited, and reaps it.
    pub(super) async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait().await
    }

    /// Kills the process group the shim leads, which holds its cleanup.
    pub(super) fn kill(&self) {
        self.child.kill_group();
    }
}

/// The name of the signal that killed a cleanup, if one did.
pub(super) fn signal_name(status: std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt as _;

    let signal = status.signal()?;
    Some(nix::sys::signal::Signal::try_from(signal).map_or_else(
        |_| format!("signal {signal}"),
        |signal| signal.as_str().to_string(),
    ))
}
