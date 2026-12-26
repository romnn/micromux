//! Starting the child processes micromux runs.
//!
//! Every child micromux starts reaches `exec` with only its stdio and the fds deliberately passed
//! to it.
//! On Unix, an fd without close-on-exec leaks into every child forked while it is open.
//! Such fds are ones micromux inherited from its own parent, and ones another thread is still
//! creating, such as both ends of a PTY, which `openpty` opens without the flag.
//! A leaked PTY slave keeps a service's terminal open after the service exits, so its reader never
//! sees an end of file.
//!
//! Two places enforce it:
//!
//! - The containment shim closes every fd from 3 up it inherited before it does anything else, but
//!   its end of the lifecycle channel, and runs nothing if it cannot, so neither it nor what it
//!   starts holds a leaked fd.
//!   The supervisor therefore launches a probe's or a cleanup's shim through
//!   `containment::Wrapped::command` without a fork hook.
//!   The `mark-fds-on-every-spawn` feature adds the hook there too, which closes the window
//!   between the shim's `exec` and its first instruction, including code a dynamic loader runs
//!   first, at the cost of a fork per contained probe and cleanup.
//! - Every other launch starts from [`command`], whose child marks its fds itself between `fork`
//!   and `exec`.
//!   That covers a PTY service's shim, which forks anyway, and probes and cleanups while
//!   containment is off.
//!
//! `micromux exec` replaces its own process image instead, and keeps a plain
//! [`std::process::Command`]: a hook between fork and exec would mark the live process's fds there,
//! should the exec fail.
//!
//! Every child that micromux starts for a service, a probe or a cleanup has an owner from its
//! spawn until it is reaped.
//! A direct child's owner is a thread of its own, which stops what the child started and reaps
//! it, see `OwnedChild`.
//! A containment shim stops what it runs itself, which it owns as an `OwnedChild` too, and the
//! supervisor waits for the shim on its runtime, with a reaper that takes the shim over once that
//! wait is dropped, see `ShimChild` on Unix.
//! A launch registers what the wait needs before the spawn, since a registration that failed
//! after it would leave the child without an owner.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;

cfg_select! {
    unix => {
        mod unix;
        use unix as platform;
        pub(crate) use unix::{
            ChildExits, OwnedChild, ShimChild, close_inherited_fds, exit_code, has_exited, pass_fd,
        };
    }
    windows => {
        mod windows;
        use windows as platform;
        pub(crate) use windows::OwnedChild;
    }
}

/// Returns a [`Command`] for `program` whose child inherits none of the fds micromux holds.
///
/// On Unix, the child marks every fd from 3 up close-on-exec right before `exec`, so it keeps only
/// its stdio.
/// Hooks a caller adds with `pre_exec` run after that marking.
/// The hook makes std fork the child instead of spawning it with `posix_spawn`, which costs more
/// the more memory micromux holds.
///
/// On Windows, it is a plain [`Command::new`].
///
/// An async caller wraps it as `tokio::process::Command::from(command(program))`.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    platform::command(program.as_ref())
}

/// The program with which micromux starts itself, such as the containment shim, the shared proxy
/// or a headless session.
///
/// On Linux it is `/proc/self/exe`, which each child resolves before it execs, so it names the
/// running image even after an upgrade moved, replaced or deleted the installed binary.
/// A process that ran since before the upgrade therefore starts the version it was built as.
///
/// # Errors
///
/// Returns an error when the path of the running executable cannot be told.
pub fn own_executable() -> std::io::Result<PathBuf> {
    if cfg!(target_os = "linux") {
        Ok(PathBuf::from("/proc/self/exe"))
    } else {
        std::env::current_exe()
    }
}
