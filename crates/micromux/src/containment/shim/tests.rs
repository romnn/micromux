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
