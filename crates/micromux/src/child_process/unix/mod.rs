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

use std::ffi::OsStr;
use std::io;
use std::os::unix::process::CommandExt as _;
use std::process::Command;

use nix::libc;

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

/// Closes the fds from 3 up that `/dev/fd` lists.
///
/// It allocates, so it runs only in an ordinary process, never between fork and exec of a
/// multithreaded one.
fn close_listed_fds() -> io::Result<()> {
    // The whole listing comes first, since the directory's own fd is among the listed ones and
    // closes with the listing.
    let names = std::fs::read_dir("/dev/fd")?
        .map(|entry| Ok(entry?.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    let fds = names
        .iter()
        .filter_map(|name| name.to_str()?.parse::<libc::c_int>().ok())
        .filter(|&fd| fd >= 3);
    for fd in fds {
        close(fd)?;
    }
    Ok(())
}

/// Closes `fd`, succeeding for an fd that is not open, such as the listing's own.
fn close(fd: libc::c_int) -> io::Result<()> {
    #[expect(
        unsafe_code,
        reason = "only a process that owns none of its fds from 3 up closes them, so no owner \
                  is left holding a closed fd"
    )]
    let result = unsafe { libc::close(fd) };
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
            leaked_past(super::mark_inherited_fds_cloexec)?,
            "clean"
        );
        Ok(())
    }

    /// Closing the listed fds leaves a program none of the fds from 3 up, whatever their flags.
    ///
    /// The listing allocates, which a forked child of this test process may do, since glibc's
    /// fork handlers leave its allocator usable there.
    #[cfg(target_env = "gnu")]
    #[test]
    fn closing_the_listed_fds_leaves_only_stdio() -> eyre::Result<()> {
        assert_eq!(leaked_past(super::close_listed_fds)?, "clean");
        Ok(())
    }

    /// An fd at 200 without close-on-exec, as a supervisor might inherit one from its own parent.
    fn leaked_fd() -> eyre::Result<std::os::fd::OwnedFd> {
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
        eyre::ensure!(output.status.success(), "{output:?}");
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }
}
