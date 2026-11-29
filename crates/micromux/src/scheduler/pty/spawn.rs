//! Starting a service's process on its PTY on Unix.
//!
//! The supervisor is multithreaded, so between `fork` and `exec` the child may only make
//! async-signal-safe calls.
//! It must not allocate or take a lock, which another thread may have held at the fork and which
//! nothing in the child would ever release.
//! `portable-pty`'s own spawn allocates there, so this one uses [`std::process::Command`], which
//! allocates nothing after the fork, with a `pre_exec` of plain system calls.

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};

use nix::libc;

/// Starts `program` with `args` in `cwd`, with the supervisor's environment and `env` on top, as
/// the session leader of the PTY whose slave is the device at `slave`.
pub(super) fn spawn(
    slave: &Path,
    program: &OsStr,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    cwd: &Path,
    env: impl IntoIterator<Item = (impl AsRef<OsStr>, impl AsRef<OsStr>)>,
) -> io::Result<Child> {
    // Opening the slave must not make it the supervisor's own controlling terminal.
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(slave)?;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .envs(env)
        .stdin(Stdio::from(tty.try_clone()?))
        .stdout(Stdio::from(tty.try_clone()?))
        .stderr(Stdio::from(tty));
    // Found before the fork, where reading a directory may allocate.
    let fd_end = fd_sweep_end();
    #[expect(
        unsafe_code,
        reason = "`lead_session` makes only async-signal-safe calls and allocates nothing, as \
                  code between fork and exec must"
    )]
    unsafe {
        command.pre_exec(move || lead_session(fd_end));
    }
    command.spawn()
}

/// The child's side of [`spawn`], between `fork` and `exec`.
fn lead_session(fd_end: libc::c_int) -> io::Result<()> {
    // The signals the supervisor handles itself are back to their defaults in the service, and
    // none is blocked.
    for signal in [
        libc::SIGCHLD,
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGTERM,
        libc::SIGALRM,
    ] {
        #[expect(
            unsafe_code,
            reason = "resetting a disposition to the default installs no handler that could run \
                      unsafely"
        )]
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
        }
    }
    nix::sys::signal::sigprocmask(
        nix::sys::signal::SigmaskHow::SIG_SETMASK,
        Some(&nix::sys::signal::SigSet::empty()),
        None,
    )?;

    // The service leads its own session with the PTY, its stdin, as the controlling terminal, so
    // job control and window size changes reach it, and the session can be signalled as a group.
    rustix::process::setsid()?;
    // Fd 0 as such, since `io::stdin()` sets up a buffer on first use.
    rustix::process::ioctl_tiocsctty(rustix::stdio::stdin())?;

    mark_inherited_fds_cloexec(fd_end);
    Ok(())
}

/// Marks every fd from 3 up to `fd_end` close-on-exec, so descriptors the supervisor inherited
/// without the flag do not leak into the service.
///
/// Marking rather than closing keeps the pipe through which std reports a failed `exec`, which is
/// close-on-exec already.
fn mark_inherited_fds_cloexec(fd_end: libc::c_int) {
    #[cfg(target_os = "linux")]
    {
        #[expect(
            unsafe_code,
            reason = "`close_range` takes plain integers, and with `CLOSE_RANGE_CLOEXEC` it only \
                      sets fd flags"
        )]
        let marked = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3,
                libc::c_uint::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        if marked == 0 {
            return;
        }
    }
    // Kernels without `close_range`, and other Unixes, take one call per possible fd.
    for fd in 3..fd_end {
        #[expect(
            unsafe_code,
            reason = "`fcntl` on an fd that is not open fails with `EBADF` and changes nothing"
        )]
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
}

/// One past the highest fd there may be to mark: the fd limit, or one past the highest fd the
/// supervisor has open when that is higher.
///
/// Fds opened before the limit was lowered stay open above it.
/// Below it, the sweep also covers fds another thread opens after this count and before it sets
/// their close-on-exec flag, as `openpty` leaves a new PTY.
fn fd_sweep_end() -> libc::c_int {
    let limit = nix::unistd::sysconf(nix::unistd::SysconfVar::OPEN_MAX)
        .ok()
        .flatten()
        .and_then(|limit| libc::c_int::try_from(limit).ok())
        .unwrap_or(libc::c_int::MAX);
    let highest_open = std::fs::read_dir("/dev/fd").ok().and_then(|entries| {
        entries
            .filter_map(|entry| {
                entry
                    .ok()?
                    .file_name()
                    .to_str()?
                    .parse::<libc::c_int>()
                    .ok()
            })
            .max()
    });
    highest_open.map_or(limit, |fd| limit.max(fd.saturating_add(1)))
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;

    use color_eyre::eyre::{self, OptionExt as _};
    use similar_asserts::assert_eq;

    use super::spawn;

    /// The child leads its own session with the PTY as its controlling terminal, and an fd the
    /// supervisor leaked without close-on-exec does not reach it.
    #[test]
    fn the_child_leads_its_session_on_the_pty_without_leaked_fds() -> eyre::Result<()> {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .map_err(|err| eyre::eyre!(err))?;
        let slave = pair
            .master
            .tty_name()
            .ok_or_eyre("the pty has no slave path")?;
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|err| eyre::eyre!(err))?;

        // An fd without close-on-exec, as a supervisor might inherit one from its own parent,
        // above an fd limit lowered after it was opened.
        let leaked = rustix::io::fcntl_dupfd_cloexec(std::fs::File::open("/dev/null")?, 200)?;
        rustix::io::fcntl_setfd(&leaked, rustix::io::FdFlags::empty())?;
        let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
        rustix::process::setrlimit(
            rustix::process::Resource::Nofile,
            rustix::process::Rlimit {
                current: Some(64),
                ..limit
            },
        )?;
        // `/dev/tty` opens only in a process with a controlling terminal.
        let script = format!(
            "(exec 9</dev/tty) && echo controlling; \
             test -e /dev/fd/{} && echo leaked || echo clean",
            leaked.as_raw_fd()
        );
        let child = spawn(
            &slave,
            "sh".as_ref(),
            ["-c", &script],
            std::path::Path::new("/"),
            std::iter::empty::<(&str, &str)>(),
        );
        // Other tests in this process need the fds the lowered limit denies them.
        rustix::process::setrlimit(rustix::process::Resource::Nofile, limit)?;
        let status = child?.wait()?;
        drop(pair.slave);
        drop(pair.master);
        let mut output = String::new();
        reader.read_to_string(&mut output)?;

        assert!(status.success(), "{output}");
        let lines = output.lines().map(str::trim).collect::<Vec<_>>();
        assert_eq!(lines, ["controlling", "clean"]);
        Ok(())
    }

    /// A program that cannot be executed fails the spawn instead of reading as started.
    #[test]
    fn a_failed_exec_fails_the_spawn() -> eyre::Result<()> {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .map_err(|err| eyre::eyre!(err))?;
        let slave = pair
            .master
            .tty_name()
            .ok_or_eyre("the pty has no slave path")?;

        let spawned = spawn(
            &slave,
            "/nonexistent/program".as_ref(),
            std::iter::empty::<&str>(),
            std::path::Path::new("/"),
            std::iter::empty::<(&str, &str)>(),
        );

        let error = spawned.err().ok_or_eyre("the spawn succeeded")?;
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        Ok(())
    }
}
