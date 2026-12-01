use color_eyre::eyre;
use similar_asserts::assert_eq;

use super::super::*;
use super::*;

fn os(args: &[&str]) -> impl Iterator<Item = OsString> {
    args.iter()
        .map(OsString::from)
        .collect::<Vec<_>>()
        .into_iter()
}

fn env(command: &[&str]) -> impl Iterator<Item = (OsString, OsString)> {
    command
        .iter()
        .enumerate()
        .map(|(index, arg)| {
            (
                OsString::from(format!("{COMMAND_VARIABLE_PREFIX}{index}")),
                OsString::from(arg),
            )
        })
        .chain([(OsString::from("HOME"), OsString::from("/home"))])
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
}

/// Only the `mark-fds-on-every-spawn` feature keeps an fd the supervisor leaked out of the
/// launched shim; by default the shim gets it and closes it itself.
#[test]
fn the_shim_launch_marks_fds_only_with_the_feature() -> eyre::Result<()> {
    use std::os::fd::AsRawFd as _;

    // An fd without close-on-exec, as a supervisor might inherit one from its own parent.
    let leaked = rustix::io::fcntl_dupfd_cloexec(std::fs::File::open("/dev/null")?, 200)?;
    rustix::io::fcntl_setfd(&leaked, rustix::io::FdFlags::empty())?;
    // A stand-in shim that reports whether the fd reached it.
    let launch = Wrapped {
        program: PathBuf::from("sh"),
        args: os(&[
            "-c",
            &format!(
                "test -e /dev/fd/{} && echo leaked || echo clean",
                leaked.as_raw_fd()
            ),
        ])
        .collect(),
        env: Vec::new(),
    };

    let output = launch.command().output()?;

    eyre::ensure!(output.status.success(), "{output:?}");
    let expected = if cfg!(feature = "mark-fds-on-every-spawn") {
        "clean\n"
    } else {
        "leaked\n"
    };
    assert_eq!(String::from_utf8(output.stdout)?, expected);
    Ok(())
}

fn supervise(
    args: impl Iterator<Item = OsString>,
    env: impl Iterator<Item = (OsString, OsString)>,
) -> Result<ShimArgs, String> {
    match Invocation::parse(args, env)? {
        Invocation::Supervise(args) => Ok(args),
        Invocation::CleanupOnly(args) => Err(format!("parsed as cleanup-only: {args:?}")),
    }
}

fn cleanup_only(
    args: impl Iterator<Item = OsString>,
    env: impl Iterator<Item = (OsString, OsString)>,
) -> Result<CleanupOnlyArgs, String> {
    match Invocation::parse(args, env)? {
        Invocation::CleanupOnly(args) => Ok(args),
        Invocation::Supervise(args) => Err(format!("parsed as supervising: {args:?}")),
    }
}

fn wrapped_env(wrapped: Wrapped) -> impl Iterator<Item = (OsString, OsString)> {
    wrapped
        .env
        .into_iter()
        .map(|(name, value)| (OsString::from(name), value))
}

fn cleanup_spec(files: bool) -> crate::spec::CleanupSpec {
    crate::spec::CleanupSpec {
        command: vec![
            "docker".to_string(),
            "compose".to_string(),
            "down".to_string(),
        ],
        timeout: Duration::from_secs(120),
        files: files.then(|| crate::spec::CleanupFiles {
            log: PathBuf::from("/state/cleanup/key/infra.log"),
            lock: PathBuf::from("/state/cleanup/key/infra.lock"),
        }),
    }
}

#[test]
fn shim_arguments_round_trip() -> Result<(), String> {
    let command = [
        "sh", "-c", "echo hi", "a", "b", "c", "d", "e", "f", "g", "h", "i",
    ];
    let parsed = supervise(
        os(&[
            "--supervisor-pid",
            "42",
            "--stop-signal",
            "INT",
            "--grace-ms",
            "1500",
        ]),
        env(&command),
    )?;
    assert_eq!(parsed.supervisor, 42);
    assert_eq!(parsed.stop_signal, nix::sys::signal::Signal::SIGINT);
    assert_eq!(parsed.grace, Duration::from_millis(1500));
    assert_eq!(parsed.program, OsString::from("sh"));
    assert_eq!(
        parsed.args,
        command[1..].iter().map(OsString::from).collect::<Vec<_>>()
    );
    assert_eq!(parsed.carriers.len(), command.len());
    // A supervisor from before the lifecycle channel passes no fd for it.
    assert_eq!(parsed.lifecycle_fd, None);
    Ok(())
}

/// The shim learns the fd of its end of the lifecycle channel, which is never one of its stdio.
#[test]
fn the_lifecycle_fd_travels_to_the_shim() -> Result<(), String> {
    let with_fd = |fd: &str| {
        supervise(
            os(&["--supervisor-pid", "42", "--lifecycle-fd", fd]),
            env(&["sh"]),
        )
    };
    assert_eq!(with_fd("7")?.lifecycle_fd, Some(7));
    assert!(with_fd("2").is_err());
    assert!(with_fd("x").is_err());
    Ok(())
}

#[test]
fn wrapped_commands_stay_out_of_the_shim_argv() -> Result<(), String> {
    let wrapped = under(
        Path::new("/bin/micromux"),
        Path::new("sh"),
        &["-c".to_string(), "next dev".to_string()],
        StopPolicy::default(),
        None,
        None,
    );
    assert!(
        !wrapped
            .args
            .iter()
            .any(|arg| arg.to_string_lossy().contains("next")),
        "{wrapped:?}"
    );
    let args = wrapped.args.clone();
    let parsed = supervise(args.into_iter().skip(1), wrapped_env(wrapped))?;
    assert!(parsed.cleanup.is_none());
    assert_eq!(parsed.program, OsString::from("sh"));
    assert_eq!(
        parsed.args,
        vec![OsString::from("-c"), OsString::from("next dev")]
    );
    Ok(())
}

#[test]
fn closing_the_master_hangs_up_the_terminal() -> nix::Result<()> {
    use std::os::fd::AsFd as _;

    let pty = nix::pty::openpty(None, None)?;
    assert!(!hung_up(pty.slave.as_fd()));
    drop(pty.master);
    assert!(hung_up(pty.slave.as_fd()));
    Ok(())
}

#[test]
fn shim_arguments_need_a_supervisor_and_a_program() {
    assert!(supervise(os(&[]), env(&["sh"])).is_err());
    assert!(supervise(os(&["--supervisor-pid", "1"]), env(&[])).is_err());
    assert!(supervise(os(&["--supervisor-pid", "1", "--bogus"]), env(&["sh"])).is_err());
    // A gap in the numbering would silently drop arguments.
    let gapped = [
        (
            OsString::from(format!("{COMMAND_VARIABLE_PREFIX}0")),
            OsString::from("sh"),
        ),
        (
            OsString::from(format!("{COMMAND_VARIABLE_PREFIX}2")),
            OsString::from("x"),
        ),
    ];
    assert!(supervise(os(&["--supervisor-pid", "1"]), gapped.into_iter()).is_err());
    // A cleanup needs its timeout, and a cleanup-only shim needs no supervisor.
    assert!(cleanup_only(os(&["--cleanup-only"]), env(&["sh"])).is_err());
    assert!(
        cleanup_only(
            os(&["--cleanup-only", "--cleanup-timeout-ms", "10"]),
            env(&["sh"])
        )
        .is_ok()
    );
}

/// A service shim receives its service's cleanup next to the command, and neither command
/// inherits the variables that carried them.
#[test]
fn service_cleanups_travel_to_the_shim() -> Result<(), String> {
    let cleanup = cleanup_spec(true);
    let wrapped = under(
        Path::new("/bin/micromux"),
        Path::new("docker"),
        &["compose".to_string(), "up".to_string()],
        StopPolicy::default(),
        Some(&cleanup),
        None,
    );
    assert!(
        !wrapped
            .args
            .iter()
            .any(|arg| arg.to_string_lossy().contains("down")),
        "{wrapped:?}"
    );
    let args = wrapped.args.clone();
    let parsed = supervise(args.into_iter().skip(1), wrapped_env(wrapped))?;
    let parsed_cleanup = parsed
        .cleanup
        .ok_or_else(|| "the cleanup was lost".to_string())?;
    assert_eq!(
        parsed_cleanup.command,
        ["docker", "compose", "down"].map(OsString::from).to_vec()
    );
    assert_eq!(parsed_cleanup.timeout, cleanup.timeout);
    assert_eq!(
        parsed_cleanup.log.as_deref(),
        Some(Path::new("/state/cleanup/key/infra.log"))
    );
    assert_eq!(
        parsed_cleanup.lock.as_deref(),
        Some(Path::new("/state/cleanup/key/infra.lock"))
    );
    // Both commands' carriers, three each, are kept out of either command's environment.
    assert_eq!(parsed.carriers.len(), 6);
    Ok(())
}

/// A cleanup-only shim gets the cleanup as its command and the service's stop signal, and runs
/// without a log or a lock when the user has no state directory.
#[test]
fn cleanup_only_shims_carry_the_cleanup() -> Result<(), String> {
    let wrapped = cleanup_under(
        Path::new("/bin/micromux"),
        &cleanup_spec(false),
        crate::spec::StopSignal::Int,
    );
    let args = wrapped.args.clone();
    let parsed = cleanup_only(args.into_iter().skip(1), wrapped_env(wrapped))?;
    assert_eq!(parsed.stop_signal, nix::sys::signal::Signal::SIGINT);
    assert_eq!(
        parsed.cleanup.command,
        ["docker", "compose", "down"].map(OsString::from).to_vec()
    );
    assert_eq!(parsed.cleanup.timeout, Duration::from_secs(120));
    assert_eq!(parsed.cleanup.log, None);
    assert_eq!(parsed.cleanup.lock, None);
    assert_eq!(parsed.carriers.len(), 3);
    Ok(())
}

/// The shim of a service that needs a resource learns the resource's fence.
#[test]
fn fences_travel_to_the_service_shim() -> Result<(), String> {
    let fence = Path::new("/state/ports/resources/desktop.fence");
    let wrapped = under(
        Path::new("/bin/micromux"),
        Path::new("app"),
        &[],
        StopPolicy::default(),
        None,
        Some(fence),
    );
    let args = wrapped.args.clone();
    let parsed = supervise(args.into_iter().skip(1), wrapped_env(wrapped))?;
    assert_eq!(parsed.fence.as_deref(), Some(fence));
    Ok(())
}

/// The environment variable that has a test run its scenario, which its own test sets only for a
/// process of its own, see [`in_own_process`].
const IN_OWN_PROCESS: &str = "MICROMUX_TEST_SHIM_IN_OWN_PROCESS";

/// Runs the test `name` of this module in a process of its own, with a null stdin, and returns
/// whether it passed.
///
/// The shim's stops reap every child of their process, and a stop that hit its own process
/// group would end the test's process, which only a process of its own can tell.
fn in_own_process(name: &str) -> eyre::Result<std::process::ExitStatus> {
    Ok(std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            &format!("containment::shim::tests::{name}"),
            "--nocapture",
            "--test-threads=1",
        ])
        .env(IN_OWN_PROCESS, "1")
        .stdin(Stdio::null())
        .status()?)
}

/// Waits up to ten seconds for the pid that a process writes to `path`.
fn pid_in(path: &Path) -> eyre::Result<i32> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(pid) = std::fs::read_to_string(path)
            .ok()
            .and_then(|pid| pid.trim().parse().ok())
        {
            return Ok(pid);
        }
        eyre::ensure!(
            Instant::now() < deadline,
            "{} was never written",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Waits up to ten seconds for `pid` to be gone.
fn gone(pid: i32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// A command in a group of its own takes the stop's group signals alone when the process table
/// cannot be read: the shim, which leads its own group and owns the cleanup that follows, survives
/// them.
#[test]
fn the_group_stop_spares_the_shim() -> eyre::Result<()> {
    let status = in_own_process("group_stop_in_a_group_the_shim_leads")?;

    assert!(status.success(), "the stop ended the shim: {status}");
    Ok(())
}

/// Stops a command that ignores the stop signal through its group, as a shim without a process
/// table does, from a process that leads its own group as the shim does.
///
/// It runs only in the process of [`the_group_stop_spares_the_shim`].
#[test]
fn group_stop_in_a_group_the_shim_leads() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    rustix::process::setpgid(None, None)?;
    let directory = tempfile::tempdir()?;
    let mut command = std::process::Command::new("sh");
    command
        .args([
            "-c",
            "trap '' TERM; echo $$ > command.pid; while :; do sleep 0.05; done",
        ])
        .current_dir(directory.path());
    let child = spawn(&mut command, Placement::OwnGroup)?;
    pid_in(&directory.path().join("command.pid"))?;

    let mut ended = None;
    stop_group(
        child,
        Signal::SIGTERM,
        Duration::from_millis(200),
        None,
        &mut ended,
    );

    assert!(
        matches!(ended, Some(Ended::Signaled(signal)) if signal == Signal::SIGKILL as i32),
        "{ended:?}"
    );
    Ok(())
}

/// The stop reaches a worker in the command's group that is no longer the shim's descendant, as
/// one re-parented away from the shim on macOS is, through the group alone.
#[test]
fn the_stop_reaches_the_commands_group_beyond_the_shims_tree() -> eyre::Result<()> {
    let status = in_own_process("stop_a_worker_re_parented_away")?;

    assert!(status.success(), "the worker outlived the stop: {status}");
    Ok(())
}

/// Starts a command whose worker stays in its group while its parent exits, which re-parents it
/// away from this process, a subreaper of nothing, and stops the command.
///
/// It runs only in the process of [`the_stop_reaches_the_commands_group_beyond_the_shims_tree`].
#[test]
fn stop_a_worker_re_parented_away() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let mut command = std::process::Command::new("sh");
    command
        .args([
            "-c",
            indoc::indoc! {r"
                sh -c 'echo $$ > worker.pid; exec sleep 60' &
                while [ ! -s worker.pid ]; do sleep 0.01; done
            "},
        ])
        .current_dir(directory.path());
    let child = spawn(&mut command, Placement::OwnGroup)?;
    let worker = pid_in(&directory.path().join("worker.pid"))?;
    let mut ended = None;
    while ended.is_none() {
        reap(child.pid, &mut ended);
        std::thread::sleep(Duration::from_millis(10));
    }
    // Linux tells the worker's parent; elsewhere the check is left out.
    let worker_parent = std::fs::read_to_string(format!("/proc/{worker}/stat"))
        .ok()
        .and_then(|stat| {
            let (_, fields) = stat.rsplit_once(')')?;
            fields.split_whitespace().nth(1)?.parse::<i32>().ok()
        });

    clean_up(
        Signal::SIGTERM,
        Duration::from_secs(5),
        None,
        child,
        &mut ended,
    );
    let worker_gone = gone(worker);
    if !worker_gone {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(worker), Signal::SIGKILL);
    }

    // The worker left this process's tree, so only its group could reach it.
    assert_ne!(worker_parent, i32::try_from(std::process::id()).ok());
    assert!(worker_gone, "the worker outlived the stop");
    Ok(())
}

/// A command that a stop signal from its terminal stopped, as a `Ctrl-Z` typed into its pane
/// does, is continued: in a group of its own the signal stops it, where in the shim's group it
/// never did.
/// A command that a `SIGSTOP` stopped stays stopped.
#[test]
fn only_a_command_stopped_from_its_terminal_is_continued() -> eyre::Result<()> {
    let status = in_own_process("continue_only_after_a_terminal_stop")?;

    assert!(status.success(), "the stops were not told apart: {status}");
    Ok(())
}

/// Starts two commands in groups of their own, which stop themselves with `SIGTSTP` and with
/// `SIGSTOP`, and watches both for half a second at least, until the first exited.
///
/// It runs only in the process of [`only_a_command_stopped_from_its_terminal_is_continued`].
#[test]
fn continue_only_after_a_terminal_stop() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let start = |signal: &str| {
        let mut command = std::process::Command::new("sh");
        command
            .args([
                "-c",
                &format!("kill -{signal} $$; echo continued > {signal}"),
            ])
            .current_dir(directory.path());
        spawn(&mut command, Placement::OwnGroup)
    };
    let terminal_stopped = start("TSTP")?;
    let stopped = start("STOP")?;
    let started = Instant::now();
    let mut ended = None;
    while (ended.is_none() || started.elapsed() < Duration::from_millis(500))
        && started.elapsed() < Duration::from_secs(10)
    {
        continue_after_a_terminal_stop(terminal_stopped);
        continue_after_a_terminal_stop(stopped);
        reap(terminal_stopped.pid, &mut ended);
        std::thread::sleep(Duration::from_millis(10));
    }
    let stopped_continued = directory.path().join("STOP").exists();
    if let Some(pid) = stopped.pid {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid.as_raw_nonzero().get()),
            Signal::SIGKILL,
        );
    }

    assert!(matches!(ended, Some(Ended::Exited(0))), "{ended:?}");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("TSTP"))?,
        "continued\n"
    );
    assert!(!stopped_continued, "a command that SIGSTOP stopped went on");
    Ok(())
}
