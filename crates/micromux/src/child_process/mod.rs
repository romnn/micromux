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
//! - The containment shim marks every fd it inherited close-on-exec before it does anything else,
//!   so nothing it starts inherits a leaked fd, see [`crate::containment`].
//!   The supervisor launches a probe's or a cleanup's shim through `containment::Wrapped::command`,
//!   without a fork hook unless the `mark-fds-on-every-spawn` feature asks for one.
//! - Every other launch starts from [`command`], whose child marks its fds itself between `fork`
//!   and `exec`.
//!   That covers a PTY service's shim, which forks anyway, and probes and cleanups while
//!   containment is off.
//!
//! `micromux exec` replaces its own process image instead, and keeps a plain
//! [`std::process::Command`]: a hook between fork and exec would mark the live process's fds there,
//! should the exec fail.

use std::ffi::OsStr;
use std::process::Command;

cfg_select! {
    unix => {
        mod unix;
        use unix as platform;
        pub(crate) use unix::mark_inherited_fds_cloexec;
    }
    windows => {
        mod windows;
        use windows as platform;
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
