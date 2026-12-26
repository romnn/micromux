//! Keeping the fds from 3 up out of a program: marking them close-on-exec in a forked child, or
//! closing them in the shim itself.
//!
//! The marking runs in the hook of [`command`], between `fork` and `exec` of a multithreaded
//! supervisor, where the child may only make async-signal-safe calls.
//! It must not allocate or take a lock, which another thread may have held at the fork and which
//! nothing in the child would ever release.
//! It makes only plain system calls into buffers on the stack.
//!
//! It works from the child's own fd table, which holds exactly the fds the program would get,
//! whatever the fd limit or another thread opened since the supervisor last looked.
//! Marking rather than closing keeps the pipe through which std reports a failed `exec`, which is
//! close-on-exec already.
//!
//! It also tells whether a child exited without reaping it, so its owner can still signal its
//! process group by the child's pid.
//! It holds the children micromux waits for: one that a thread of its own owns, see
//! [`OwnedChild`], and a shim that the supervisor waits for on its runtime, see [`ShimChild`].

use std::ffi::OsStr;
use std::io;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Command, ExitStatus};

use nix::libc;

mod owned;
mod reaper;
mod shim;

pub(crate) use owned::OwnedChild;
pub(crate) use shim::{ChildExits, ShimChild};

cfg_select! {
    target_os = "linux" => {
        mod linux;
        pub(crate) use linux::close_inherited_fds;
        use linux::mark_inherited_fds_cloexec;
    }
    target_os = "macos" => {
        mod macos;
        pub(crate) use macos::close_inherited_fds;
        use macos::mark_inherited_fds_cloexec;
    }
}

pub(super) fn command(program: &OsStr) -> Command {
    let mut command = Command::new(program);
    #[expect(
        unsafe_code,
        reason = "`mark_inherited_fds_cloexec` makes only async-signal-safe calls and allocates \
                  nothing, as code between fork and exec must"
    )]
    unsafe {
        command.pre_exec(mark_inherited_fds_cloexec);
    }
    command
}

/// Makes the program `command` starts inherit `fd`, which stays close-on-exec in the supervisor.
///
/// A hook clears the flag between `fork` and `exec`, after the hook of [`command`] marked every
/// fd.
/// Another thread's child inherits `fd` across its `fork` as well, but its `exec` closes it, since
/// the flag stays set in the supervisor.
/// The caller keeps `fd` open until the spawn returned.
pub(crate) fn pass_fd(command: &mut Command, fd: libc::c_int) {
    #[expect(
        unsafe_code,
        reason = "the hook makes one `fcntl` call on a plain fd number, which is async-signal-safe \
                  and allocates nothing, as code between fork and exec must"
    )]
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Whether the child `pid` exited, which leaves it unreaped.
///
/// An unreaped child keeps its pid, so the number of the group it leads names no other group
/// meanwhile.
/// It checks once, even when interrupted, and leaves it to the caller whether to check again.
///
/// # Errors
///
/// Returns `ECHILD` when `pid` names no child of this process, such as one another waiter reaped,
/// and any other error of `waitid`, such as an interruption or one a syscall filter makes up,
/// which says nothing about the child.
pub(crate) fn has_exited(pid: u32) -> io::Result<bool> {
    let pid = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .ok_or_else(|| io::Error::other("a child's pid must be positive"))?;
    let status = rustix::process::waitid(
        rustix::process::WaitId::Pid(pid),
        rustix::process::WaitIdOptions::EXITED
            | rustix::process::WaitIdOptions::NOWAIT
            | rustix::process::WaitIdOptions::NOHANG,
    )?;
    Ok(status.is_some())
}

/// The exit code of a child that ended with `status`, where a signal's death reads as 128 plus the
/// signal's number, as shells report it.
pub(crate) fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

/// Sets the close-on-exec flag of `fd`, succeeding for an fd that is not open.
///
/// An fd closed since it was found has nothing to mark, as when other threads of a process with
/// more than the forked child's one thread close fds meanwhile.
fn set_cloexec(fd: libc::c_int) -> io::Result<()> {
    #[expect(
        unsafe_code,
        reason = "`fcntl` takes a plain fd number, and on one that is not open it fails with \
                  `EBADF`"
    )]
    let result = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    if result == -1 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EBADF) {
            return Err(error);
        }
    }
    Ok(())
}

/// Closes the fds from 3 up other than `keep` that the fd listing `directory` names:
/// `/proc/self/fd` on Linux, `/dev/fd` on macOS.
///
/// It allocates, so it runs only in an ordinary process, never between fork and exec of a
/// multithreaded one.
///
/// # Safety
///
/// Nothing in the process may own an fd from 3 up other than `keep`, since it would go on to use
/// or close a number that is closed or names another file by then.
#[expect(
    unsafe_code,
    reason = "closing fds that something owns breaks I/O safety, so the caller vouches that \
              nothing does"
)]
unsafe fn close_listed_fds(
    directory: &std::path::Path,
    keep: Option<libc::c_int>,
) -> io::Result<()> {
    // The whole listing comes first, since the directory's own fd is among the listed ones and
    // closes with the listing.
    let names = std::fs::read_dir(directory)?
        .map(|entry| Ok(entry?.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    let fds = names
        .iter()
        .filter_map(|name| name.to_str()?.parse::<libc::c_int>().ok())
        .filter(|&fd| fd >= 3 && Some(fd) != keep);
    for fd in fds {
        #[expect(
            unsafe_code,
            reason = "the caller guarantees that nothing but `keep` owns the fds from 3 up"
        )]
        let result = unsafe { libc::close(fd) };
        // The listing's own fd is closed already.
        if result == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EBADF) {
                return Err(error);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd as _;

    use color_eyre::eyre;
    use googletest::prelude::*;
    use similar_asserts::assert_eq;

    /// A child started from [`super::command`] gets its piped stdout, but not an fd the
    /// supervisor holds without close-on-exec.
    #[test]
    fn a_child_inherits_its_stdio_but_no_leaked_fd() -> eyre::Result<()> {
        let leaked = leaked_fd()?;
        let output = super::command("sh".as_ref())
            .args([
                "-c",
                &format!(
                    "test -e /dev/fd/{} && echo leaked || echo clean",
                    leaked.as_raw_fd()
                ),
            ])
            .output()?;

        assert_that!(output.status.success(), eq(true), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout)?, "clean\n");
        Ok(())
    }

    /// Marking covers an fd open above an fd limit that was lowered after it was opened, as the
    /// forked child sees it.
    #[test]
    fn marking_covers_fds_above_a_lowered_fd_limit() -> eyre::Result<()> {
        assert_eq!(leaked_past(super::mark_inherited_fds_cloexec)?, "clean");
        Ok(())
    }

    /// An fd at 200 without close-on-exec, as a supervisor might inherit one from its own parent.
    pub(super) fn leaked_fd() -> eyre::Result<std::os::fd::OwnedFd> {
        let leaked = rustix::io::fcntl_dupfd_cloexec(std::fs::File::open("/dev/null")?, 200)?;
        rustix::io::fcntl_setfd(&leaked, rustix::io::FdFlags::empty())?;
        Ok(leaked)
    }

    /// Whether an fd above a lowered fd limit leaks into a program after `seal` ran between fork
    /// and exec: `leaked` or `clean`.
    ///
    /// The limit and `seal` change only the forked child, so tests running alongside in this
    /// process are unaffected.
    pub(super) fn leaked_past(seal: fn() -> std::io::Result<()>) -> eyre::Result<String> {
        use std::os::unix::process::CommandExt as _;

        let leaked = leaked_fd()?;
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            &format!(
                "test -e /dev/fd/{} && echo leaked || echo clean",
                leaked.as_raw_fd()
            ),
        ]);
        #[expect(
            unsafe_code,
            reason = "the hook lowers the fd limit with a plain system call, and each caller's \
                      `seal` is safe to run in the forked child"
        )]
        unsafe {
            command.pre_exec(move || {
                let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
                rustix::process::setrlimit(
                    rustix::process::Resource::Nofile,
                    rustix::process::Rlimit {
                        current: Some(64),
                        ..limit
                    },
                )?;
                seal()
            });
        }
        let output = command.output()?;
        assert_that!(output.status.success(), eq(true), "{output:?}");
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }
}
