//! Starting a service's process on its PTY on Unix.
//!
//! The supervisor is multithreaded, so between `fork` and `exec` the child may only make
//! async-signal-safe calls.
//! It must not allocate or take a lock, which another thread may have held at the fork and which
//! nothing in the child would ever release.
//! `portable-pty`'s own spawn allocates there, so this one uses [`std::process::Command`], which
//! prepares everything before the fork, with `pre_exec` hooks of plain system calls.
//! The first, from [`crate::child_process::command`], keeps the supervisor's fds out of the
//! service.
//! The `execvp` after it searches `PATH` on the stack in current glibc and musl; where it takes a
//! lock or allocates, as macOS and old glibc do, their own fork handlers reset it.

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io;
use std::os::fd::RawFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Stdio};

use nix::libc;

/// Starts `program` with `args` in `cwd`, with the supervisor's environment and `env` on top, as
/// the session leader of the PTY whose slave is the device at `slave`.
///
/// Besides its stdio, the program inherits only `pass`, a containment shim's end of its lifecycle
/// channel.
pub(super) fn spawn(
    slave: &Path,
    program: &OsStr,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    cwd: &Path,
    env: impl IntoIterator<Item = (impl AsRef<OsStr>, impl AsRef<OsStr>)>,
    pass: Option<RawFd>,
) -> io::Result<Child> {
    // Opening the slave must not make it the supervisor's own controlling terminal.
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(slave)?;
    let mut command = crate::child_process::command(program);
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
    if let Some(fd) = pass {
        crate::child_process::pass_fd(&mut command, fd);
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
            None,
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

    /// A script whose interpreter is missing fails the spawn too, which is the failure the
    /// containment shim reports back for a contained service.
    #[test]
    fn a_missing_interpreter_fails_the_spawn() -> eyre::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;

        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .map_err(|err| eyre::eyre!(err))?;
        let slave = pair
            .master
            .tty_name()
            .ok_or_eyre("the pty has no slave path")?;
        let directory = tempfile::tempdir()?;
        let script = directory.path().join("script.sh");
        std::fs::write(&script, "#!/nonexistent/interpreter\n")?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;

        let spawned = spawn(
            &slave,
            script.as_os_str(),
            std::iter::empty::<&str>(),
            std::path::Path::new("/"),
            std::iter::empty::<(&str, &str)>(),
            None,
        );

        let error = spawned.err().ok_or_eyre("the spawn succeeded")?;
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        Ok(())
    }

    /// The fd the spawn passes reaches the program, although every other fd is kept out of it.
    #[test]
    fn the_passed_fd_reaches_the_program() -> eyre::Result<()> {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .map_err(|err| eyre::eyre!(err))?;
        let slave = pair
            .master
            .tty_name()
            .ok_or_eyre("the pty has no slave path")?;
        // Close-on-exec, as the supervisor's end of a lifecycle channel is.
        let passed = rustix::io::fcntl_dupfd_cloexec(std::fs::File::open("/dev/null")?, 200)?;

        let mut child = spawn(
            &slave,
            "sh".as_ref(),
            [
                "-c",
                &format!("test -e /dev/fd/{} || exit 1", passed.as_raw_fd()),
            ],
            std::path::Path::new("/"),
            std::iter::empty::<(&str, &str)>(),
            Some(passed.as_raw_fd()),
        )?;

        assert!(child.wait()?.success());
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
            None,
        );

        let error = spawned.err().ok_or_eyre("the spawn succeeded")?;
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        Ok(())
    }
}
