//! Marking the fds a process holds close-on-exec, in a forked child or in the process itself.
//!
//! In the hook of [`command`], it runs between `fork` and `exec` of a multithreaded supervisor,
//! where the child may only make async-signal-safe calls.
//! It must not allocate or take a lock, which another thread may have held at the fork and which
//! nothing in the child would ever release.
//! The marking makes only plain system calls into buffers on the stack.
//!
//! It works from the process's own fd table, which in the child holds exactly the fds the program
//! would get, whatever the fd limit or another thread opened since the supervisor last looked.
//! Marking rather than closing keeps the pipe through which std reports a failed `exec`, which is
//! close-on-exec already.

use std::ffi::OsStr;
use std::io;
use std::os::unix::process::CommandExt as _;
use std::process::Command;

use nix::libc;

cfg_select! {
    target_os = "linux" => {
        mod linux;
        pub(crate) use linux::mark_inherited_fds_cloexec;
    }
    target_os = "macos" => {
        mod macos;
        pub(crate) use macos::mark_inherited_fds_cloexec;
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

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd as _;

    use color_eyre::eyre;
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

        eyre::ensure!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8(output.stdout)?, "clean\n");
        Ok(())
    }

    /// Marking covers an fd open above an fd limit that was lowered after it was opened, as the
    /// forked child sees it.
    #[test]
    fn marking_covers_fds_above_a_lowered_fd_limit() -> eyre::Result<()> {
        assert_eq!(
            leaked_past_marking(super::mark_inherited_fds_cloexec)?,
            "clean"
        );
        Ok(())
    }

    /// An fd at 200 without close-on-exec, as a supervisor might inherit one from its own parent.
    fn leaked_fd() -> eyre::Result<std::os::fd::OwnedFd> {
        let leaked = rustix::io::fcntl_dupfd_cloexec(std::fs::File::open("/dev/null")?, 200)?;
        rustix::io::fcntl_setfd(&leaked, rustix::io::FdFlags::empty())?;
        Ok(leaked)
    }

    /// Whether an fd above a lowered fd limit leaks into a program after `mark` ran between fork
    /// and exec: `leaked` or `clean`.
    ///
    /// The limit and the marking change only the forked child, so tests running alongside in this
    /// process are unaffected.
    pub(super) fn leaked_past_marking(mark: fn() -> std::io::Result<()>) -> eyre::Result<String> {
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
            reason = "the hook lowers the fd limit and marks fds with plain system calls"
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
                mark()
            });
        }
        let output = command.output()?;
        eyre::ensure!(output.status.success(), "{output:?}");
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }
}
