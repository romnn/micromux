//! Starting a service's process on its PTY on Unix.
//!
//! The supervisor is multithreaded, so between `fork` and `exec` the child may only make
//! async-signal-safe calls.
//! It must not allocate or take a lock, which another thread may have held at the fork and which
//! nothing in the child would ever release.
//! `portable-pty`'s own spawn allocates there, so this one uses [`std::process::Command`], which
//! prepares everything before the fork, with a `pre_exec` of plain system calls.
//! The `execvp` after it searches `PATH` on the stack in current glibc and musl; where it takes a
//! lock or allocates, as macOS and old glibc do, their own fork handlers reset it.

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
    #[expect(
        unsafe_code,
        reason = "`lead_session` makes only async-signal-safe calls and allocates nothing, as \
                  code between fork and exec must"
    )]
    unsafe {
        command.pre_exec(lead_session);
    }
    command.spawn()
}

/// The child's side of [`spawn`], between `fork` and `exec`.
fn lead_session() -> io::Result<()> {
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

    mark_inherited_fds_cloexec()
}

/// Marks every fd from 3 up close-on-exec, so descriptors the supervisor inherited without the
/// flag do not leak into the service.
///
/// It works from the child's own fd table, which holds exactly the fds the service would get,
/// whatever the fd limit or another thread opened since.
/// Marking rather than closing keeps the pipe through which std reports a failed `exec`, which is
/// close-on-exec already.
#[cfg(target_os = "linux")]
fn mark_inherited_fds_cloexec() -> io::Result<()> {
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
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // Kernels before 5.11 lack `close_range` or its `CLOSE_RANGE_CLOEXEC` flag, and a seccomp
        // filter may deny it.
        Some(libc::ENOSYS | libc::EINVAL | libc::EPERM) => mark_listed_fds_cloexec(),
        _ => Err(error),
    }
}

/// Marks the fds from 3 up that `/proc/self/fd` lists close-on-exec, reading the directory into
/// a buffer on the stack.
#[cfg(target_os = "linux")]
fn mark_listed_fds_cloexec() -> io::Result<()> {
    let dir = rustix::fs::open(
        c"/proc/self/fd",
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?;
    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 1024];
    let mut entries = rustix::fs::RawDir::new(&dir, &mut buf);
    while let Some(entry) = entries.next() {
        // `.` and `..` are no fds and parse to none.
        let entry = entry?;
        let Some(fd) = entry
            .file_name()
            .to_str()
            .ok()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        if fd >= 3 {
            match set_cloexec(fd) {
                // An fd closed since it was listed has nothing to mark, as when other threads of
                // a process with more than the forked child's one thread close fds meanwhile.
                Err(err) if err.raw_os_error() == Some(libc::EBADF) => {}
                result => result?,
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn mark_inherited_fds_cloexec() -> io::Result<()> {
    // The kernel reports how many entries the process's fd table holds, open or not.
    let info = crate::process_tree::bsdinfo(rustix::process::getpid().as_raw_nonzero().get())
        // An error with an errno, as constructing one with a message allocates.
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EPERM))?;
    let entries = libc::c_int::try_from(info.pbi_nfiles).unwrap_or(libc::c_int::MAX);
    for fd in 3..entries {
        match set_cloexec(fd) {
            Err(err) if err.raw_os_error() == Some(libc::EBADF) => {}
            result => result?,
        }
    }
    Ok(())
}

/// Sets the close-on-exec flag of `fd`.
fn set_cloexec(fd: libc::c_int) -> io::Result<()> {
    #[expect(
        unsafe_code,
        reason = "`fcntl` takes a plain fd number, and on one that is not open it fails with \
                  `EBADF`"
    )]
    let result = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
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

        let mut writer = pair.master.take_writer().map_err(|err| eyre::eyre!(err))?;

        // An fd without close-on-exec, as a supervisor might inherit one from its own parent.
        let leaked = rustix::io::fcntl_dupfd_cloexec(std::fs::File::open("/dev/null")?, 200)?;
        rustix::io::fcntl_setfd(&leaked, rustix::io::FdFlags::empty())?;
        // `/dev/tty` opens only in a process with a controlling terminal; the child waits for a
        // line before it exits, so its session can be checked while it runs.
        let script = format!(
            "(exec 9</dev/tty) && echo controlling; \
             test -e /dev/fd/{} && echo leaked || echo clean; \
             read _",
            leaked.as_raw_fd()
        );
        let mut child = spawn(
            &slave,
            "sh".as_ref(),
            ["-c", &script],
            std::path::Path::new("/"),
            std::iter::empty::<(&str, &str)>(),
        )?;
        // Read in a thread of its own, as a read of the master waits for output and a terminal
        // without a slave left gives no end of file on every system.
        let (output_tx, output_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0; 256];
            while let Ok(read @ 1..) = reader.read(&mut buf) {
                if output_tx.send(buf[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        // The child prints both lines, then waits for one.
        let mut output = String::new();
        while !output.contains("clean") && !output.contains("leaked") {
            let chunk = output_rx.recv_timeout(std::time::Duration::from_secs(30))?;
            output.push_str(&String::from_utf8_lossy(&chunk));
        }

        let pid = rustix::process::Pid::from_raw(i32::try_from(child.id())?)
            .ok_or_eyre("the child has no pid")?;
        assert_eq!(rustix::process::getsid(Some(pid))?, pid);
        writer.write_all(b"\n")?;
        let status = child.wait()?;

        assert!(status.success(), "{output}");
        let lines = output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(lines, ["controlling", "clean"]);
        Ok(())
    }

    /// Every way of marking fds covers an fd open above an fd limit that was lowered after it was
    /// opened, as the forked child sees it.
    #[test]
    fn marking_covers_fds_above_a_lowered_fd_limit() -> eyre::Result<()> {
        assert_eq!(
            leaked_past_marking(super::mark_inherited_fds_cloexec)?,
            "clean"
        );
        // The fallback for kernels without `close_range`.
        #[cfg(target_os = "linux")]
        assert_eq!(
            leaked_past_marking(super::mark_listed_fds_cloexec)?,
            "clean"
        );
        Ok(())
    }

    /// Whether an fd above a lowered fd limit leaks into a program after `mark` ran between fork
    /// and exec: `leaked` or `clean`.
    ///
    /// The limit and the marking change only the forked child, so tests running alongside in this
    /// process are unaffected.
    fn leaked_past_marking(mark: fn() -> std::io::Result<()>) -> eyre::Result<String> {
        use std::os::unix::process::CommandExt as _;

        let leaked = rustix::io::fcntl_dupfd_cloexec(std::fs::File::open("/dev/null")?, 200)?;
        rustix::io::fcntl_setfd(&leaked, rustix::io::FdFlags::empty())?;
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
