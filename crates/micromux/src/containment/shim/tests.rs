use color_eyre::eyre;
use googletest::prelude::*;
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

    assert_that!(output.status.success(), eq(true), "{output:?}");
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
    let wrapped = wrap_cleanup(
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
    Ok(own_process(name)?.status()?)
}

/// The command that runs the test `name` of this module in a process of its own, with a null
/// stdin, see [`in_own_process`].
fn own_process(name: &str) -> eyre::Result<std::process::Command> {
    let mut process = std::process::Command::new(std::env::current_exe()?);
    process
        .args([
            "--exact",
            &format!("containment::shim::tests::{name}"),
            "--nocapture",
            "--test-threads=1",
        ])
        .env(IN_OWN_PROCESS, "1")
        .stdin(Stdio::null());
    Ok(process)
}

/// Waits up to ten seconds for the pid that a process writes to `path`.
fn pid_in(path: &Path) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(pid) = std::fs::read_to_string(path)
            .ok()
            .and_then(|pid| pid.trim().parse().ok())
        {
            return pid;
        }
        assert_that!(
            Instant::now(),
            lt(deadline),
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
    let workload = Workload::spawn(&mut command, Placement::OwnGroup)?;
    pid_in(&directory.path().join("command.pid"));

    let ended = stop_group(workload, Signal::SIGTERM, Duration::from_millis(200), None);

    assert!(
        ended.and_then(|ended| ended.signal()) == Some(Signal::SIGKILL as i32),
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
    let mut workload = Workload::spawn(&mut command, Placement::OwnGroup)?;
    let worker = pid_in(&directory.path().join("worker.pid"));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !workload.has_exited() {
        assert_that!(Instant::now(), lt(deadline), "the command never exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Linux tells the worker's parent; elsewhere the check is left out.
    let worker_parent = std::fs::read_to_string(format!("/proc/{worker}/stat"))
        .ok()
        .and_then(|stat| {
            let (_, fields) = stat.rsplit_once(')')?;
            fields.split_whitespace().nth(1)?.parse::<i32>().ok()
        });

    clean_up(Signal::SIGTERM, Duration::from_secs(5), None, workload);
    let worker_gone = gone(worker);
    if !worker_gone {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(worker), Signal::SIGKILL);
    }

    // The worker left this process's tree, so only its group could reach it.
    assert_ne!(worker_parent, i32::try_from(std::process::id()).ok());
    assert!(worker_gone, "the worker outlived the stop");
    Ok(())
}

/// Whether `pid` names no child of this process any more, which its reap leaves behind.
fn reaped(pid: u32) -> bool {
    crate::child_process::has_exited(pid)
        .is_err_and(|err| err.raw_os_error() == Some(nix::libc::ECHILD))
}

/// Waits up to ten seconds until the child `pid` exited, which leaves it unreaped.
fn exited(pid: u32) -> eyre::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !crate::child_process::has_exited(pid)? {
        assert_that!(Instant::now(), lt(deadline), "{pid} never exited");
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// The shim's waits for its other children reap them on Linux, where they include the orphans it
/// adopted, and never reap the command, which stays waitable for the kills of its group; the
/// command's finish reaps it and the children that exited after it.
#[test]
fn the_shims_waits_leave_the_command_waitable() -> eyre::Result<()> {
    let status = in_own_process("reap_the_children_beside_a_command")?;

    assert!(status.success(), "a wait reaped the wrong child: {status}");
    Ok(())
}

/// Reaps the shim's other children beside a command that runs, and once it exited, and finishes
/// the command.
///
/// It runs only in the process of [`the_shims_waits_leave_the_command_waitable`].
#[test]
fn reap_the_children_beside_a_command() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", "echo $$ > command.pid; exec sleep 60"])
        .current_dir(directory.path());
    let workload = Workload::spawn(&mut command, Placement::OwnGroup)?;
    let command_pid = u32::try_from(pid_in(&directory.path().join("command.pid")))?;
    // Other children of this process, which stand for orphans the shim adopted: one exits while
    // the command runs, the other after the command exited, which hides it from the waits on
    // Linux until the command's reap.
    let early = std::process::Command::new("true").spawn()?.id();
    exited(early)?;

    // While the command runs
    workload.reap_others();
    let early_reaped = reaped(early);

    // Once the command exited
    workload.signal(Signal::SIGKILL);
    exited(command_pid)?;
    let late = std::process::Command::new("true").spawn()?.id();
    exited(late)?;
    workload.reap_others();
    let command_waitable = crate::child_process::has_exited(command_pid);

    // The finish
    let ended = workload.finish();

    // Linux reaps the early child; macOS adopts no orphan, so the wait leaves its children alone.
    assert_eq!(early_reaped, cfg!(target_os = "linux"));
    // The command stayed waitable until its finish, which reaped it.
    assert!(
        matches!(command_waitable, Ok(true)),
        "a wait reaped the command: {command_waitable:?}"
    );
    assert!(
        ended.and_then(|ended| ended.signal()) == Some(Signal::SIGKILL as i32),
        "{ended:?}"
    );
    assert!(reaped(command_pid), "the finish left the command unreaped");
    // The finish also reaped the child that exited after the command.
    assert!(reaped(late), "the finish left a child behind the command");
    Ok(())
}

/// Without a process table, a cleanup-only shim whose cleanup exited reports how it ended: the
/// stop that follows has no grace period, and kills the group that the shim shares with the
/// cleanup, the shim included, only when a child is left.
#[test]
fn a_finished_cleanup_without_a_process_table_spares_its_shim() -> eyre::Result<()> {
    let status = in_own_process("stop_a_finished_command_in_the_shims_group")?;

    assert!(status.success(), "the stop killed the shim: {status}");
    Ok(())
}

/// Stops a command that exited in the group this process leads, which watches its signals as a
/// cleanup-only shim does, without a process table and without a grace period.
///
/// It runs only in the process of [`a_finished_cleanup_without_a_process_table_spares_its_shim`].
#[test]
fn stop_a_finished_command_in_the_shims_group() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    rustix::process::setpgid(None, None)?;
    let (sender, _signals) = mpsc::channel();
    watch_signals(sender)?;
    let mut workload = Workload::spawn(
        &mut std::process::Command::new("true"),
        Placement::SharedGroup,
    )?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !workload.has_exited() {
        assert_that!(Instant::now(), lt(deadline), "the command never exited");
        std::thread::sleep(Duration::from_millis(10));
    }

    let ended = stop_group(workload, Signal::SIGTERM, Duration::ZERO, None);

    assert!(ended.and_then(|ended| ended.code()) == Some(0), "{ended:?}");
    Ok(())
}

/// Without a process table, a stop kills a command that shared the shim's process group and moved
/// into a session of its own while it ran: its pid, which the unreaped command keeps, still
/// reaches it.
#[test]
fn a_stop_without_a_process_table_reaches_a_command_that_left_the_shims_group() -> eyre::Result<()>
{
    // The stop's group kill ends the process that stops the command, so only its directory tells
    // the command's pid.
    let directory = tempfile::tempdir()?;
    let status = own_process("stop_a_command_in_a_session_of_its_own")?
        .current_dir(directory.path())
        .status()?;
    let command = pid_in(&directory.path().join("command.pid"));
    let command_gone = gone(command);
    if !command_gone {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(command), Signal::SIGKILL);
    }

    assert!(command_gone, "the command outlived the stop: {status}");
    Ok(())
}

/// Stops a command that ignores the stop signal and moved from the group this process leads into
/// a session of its own, without a process table, from this process, which watches its signals
/// as the shim does.
///
/// It runs only in the process of
/// [`a_stop_without_a_process_table_reaches_a_command_that_left_the_shims_group`], in a directory
/// that the command writes its pid to.
#[test]
fn stop_a_command_in_a_session_of_its_own() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    rustix::process::setpgid(None, None)?;
    let (sender, _signals) = mpsc::channel();
    watch_signals(sender)?;
    let mut command = std::process::Command::new("perl");
    command.args([
        "-e",
        indoc::indoc! {r#"
            use POSIX;
            $SIG{TERM} = "IGNORE";
            POSIX::setsid() or die "$!";
            open(my $f, ">", "command.pid") or die "$!"; print $f $$; close $f;
            sleep 60;
        "#},
    ]);
    let workload = Workload::spawn(&mut command, Placement::SharedGroup)?;
    pid_in(Path::new("command.pid"));

    // The kill of the group this process leads ends it.
    stop_group(workload, Signal::SIGTERM, Duration::from_millis(200), None);
    Ok(())
}

/// A command that exits on `SIGTERM`, with a member of its process group that ignores the signal
/// and writes `reaped` once the command is reaped: `kill -0` finds an unreaped command, a zombie
/// included.
const WATCHED_COMMAND: &str = indoc::indoc! {r#"
    sh -c 'trap "" TERM; echo $$ > member.pid; while kill -0 "$1" 2>/dev/null; do sleep 0.01; done; echo reaped > reaped' member "$$" &
    while [ ! -s member.pid ]; do sleep 0.01; done
    exec sleep 60
"#};

/// A stop reaps a command that exits on the stop signal only once it no longer scans or signals
/// the command's process group, with a process table and without one: until then the unreaped
/// command keeps the group's number from naming another group.
#[test]
fn a_stop_reaps_the_command_after_the_last_use_of_its_group() -> eyre::Result<()> {
    let status = in_own_process("stop_a_group_whose_command_exits_first")?;

    assert!(
        status.success(),
        "a stop reaped the command too early: {status}"
    );
    Ok(())
}

/// Stops [`WATCHED_COMMAND`] through the sweep that reads the process table and through the one
/// without it.
///
/// It runs only in the process of [`a_stop_reaps_the_command_after_the_last_use_of_its_group`].
#[test]
fn stop_a_group_whose_command_exits_first() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    let grace = Duration::from_millis(500);
    stop_watched_command("with a process table", |workload| {
        clean_up(Signal::SIGTERM, grace, None, workload)
    })?;
    stop_watched_command("without a process table", |workload| {
        stop_group(workload, Signal::SIGTERM, grace, None)
    })
}

/// Starts [`WATCHED_COMMAND`] in a process group of its own, stops it with `stop`, and checks that
/// the command was reaped only by its finish, once its group's member was gone.
fn stop_watched_command(
    sweep: &str,
    stop: impl FnOnce(Workload) -> Option<ExitStatus>,
) -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", WATCHED_COMMAND])
        .current_dir(directory.path());
    let workload = Workload::spawn(&mut command, Placement::OwnGroup)?;
    let member = pid_in(&directory.path().join("member.pid"));

    let ended = stop(workload);
    let member_gone = gone(member);
    if !member_gone {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(member), Signal::SIGKILL);
    }

    // The member, which polls, saw the command unreaped until the stop killed the member itself.
    assert!(
        !directory.path().join("reaped").exists(),
        "{sweep}: the command was reaped while a member of its group lived"
    );
    assert!(member_gone, "{sweep}: the member outlived the stop");
    // Only the command's finish, which kills the group before the reap and consumes the command,
    // reaped it: a wait that reaped it before would have left the finish without its status,
    // however soon the group's kill followed.
    assert!(
        ended.and_then(|ended| ended.signal()) == Some(Signal::SIGTERM as i32),
        "{sweep}: {ended:?}"
    );
    Ok(())
}

/// Without a process table, a stop gives the members of a command's own process group the whole
/// grace period, though the command exits at once: the shim cannot tell whether a member is left
/// while it keeps the command unreaped for the group's kill.
#[test]
fn a_stop_without_a_process_table_leaves_the_group_its_grace_period() -> eyre::Result<()> {
    let status = in_own_process("stop_a_group_whose_member_stops_slowly")?;

    assert!(
        status.success(),
        "the stop cut the member's grace period short: {status}"
    );
    Ok(())
}

/// Stops a command that exits on the stop signal at once, with a member of its group that takes a
/// moment to stop, without a process table.
///
/// It runs only in the process of
/// [`a_stop_without_a_process_table_leaves_the_group_its_grace_period`].
#[test]
fn stop_a_group_whose_member_stops_slowly() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let mut command = std::process::Command::new("sh");
    command
        .args([
            "-c",
            indoc::indoc! {r#"
                sh -c 'trap "sleep 0.2; echo done > done; exit" TERM; echo $$ > member.pid; while :; do sleep 0.01; done' &
                while [ ! -s member.pid ]; do sleep 0.01; done
                exec sleep 60
            "#},
        ])
        .current_dir(directory.path());
    let workload = Workload::spawn(&mut command, Placement::OwnGroup)?;
    let member = pid_in(&directory.path().join("member.pid"));

    let ended = stop_group(workload, Signal::SIGTERM, Duration::from_secs(1), None);
    let member_gone = gone(member);

    assert!(
        directory.path().join("done").exists(),
        "the member was killed before it stopped"
    );
    assert!(member_gone, "the member outlived the stop");
    assert!(
        ended.and_then(|ended| ended.signal()) == Some(Signal::SIGTERM as i32),
        "{ended:?}"
    );
    Ok(())
}

/// A command that exits on its own stays unreaped through the watch, until the kill of what it
/// left in its group ended, which leaves alone the session the command made for itself.
#[test]
fn a_natural_exit_reaps_the_command_after_its_group() -> eyre::Result<()> {
    let status = in_own_process("watch_a_command_exit_on_its_own")?;

    assert!(
        status.success(),
        "the command was reaped before its group: {status}"
    );
    Ok(())
}

/// Watches a command in the group this process leads, as a shim without an offer runs it, until
/// it exits on its own, and kills what it left in the group.
///
/// The command leaves a member in the group, then moves to a session of its own, which makes it
/// the leader of a group that its pid numbers, and leaves a daemon there.
///
/// It runs only in the process of [`a_natural_exit_reaps_the_command_after_its_group`].
#[test]
fn watch_a_command_exit_on_its_own() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    rustix::process::setpgid(None, None)?;
    let directory = tempfile::tempdir()?;
    let mut command = std::process::Command::new("perl");
    command
        .args([
            "-e",
            indoc::indoc! {r#"
                use POSIX;
                sub sleeper {
                    my $pid = fork() // die "$!";
                    exec "sleep", "60" if $pid == 0;
                    open(my $f, ">", $_[0]) or die "$!"; print $f $pid; close $f;
                }
                sleeper("member.pid");
                POSIX::setsid() or die "$!";
                sleeper("daemon.pid");
                open(my $f, ">", "command.pid") or die "$!"; print $f $$; close $f;
                exit 3;
            "#},
        ])
        .current_dir(directory.path());
    let mut workload = Workload::spawn(&mut command, Placement::SharedGroup)?;
    let command_pid = u32::try_from(pid_in(&directory.path().join("command.pid")))?;
    let member = pid_in(&directory.path().join("member.pid"));
    let daemon = pid_in(&directory.path().join("daemon.pid"));
    // This process's parent stands for the supervisor, which stays alive.
    let parent = rustix::process::getppid().ok_or_else(|| eyre::eyre!("no parent"))?;
    let args = ShimArgs {
        supervisor: parent.as_raw_nonzero().get().cast_unsigned(),
        stop_signal: Signal::SIGTERM,
        grace: Duration::from_secs(1),
        program: OsString::from("perl"),
        args: Vec::new(),
        cleanup: None,
        carriers: Vec::new(),
        fence: None,
        lifecycle_fd: None,
    };
    let mut supervisor = Supervisor::Legacy {
        stop_signalled: None,
    };
    let (_sender, signals) = mpsc::channel();

    let watched = watch(&args, &mut supervisor, &mut workload, &signals);
    let unreaped = crate::child_process::has_exited(command_pid);
    let ended = kill_group_members(workload);
    let member_gone = gone(member);
    // A kill of the daemon would land within moments, and a zombie counts as gone.
    let daemon = u32::try_from(daemon)?;
    let daemon_alive = (0..20).all(|_| {
        std::thread::sleep(Duration::from_millis(10));
        crate::process_tree::stamp(daemon).is_some()
    });
    let daemon = daemon.cast_signed();
    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(daemon), Signal::SIGKILL);

    assert!(matches!(watched, Watch::Exited), "the watch saw a stop");
    assert!(
        matches!(unreaped, Ok(true)),
        "the watch reaped the command: {unreaped:?}"
    );
    assert!(member_gone, "the group's member outlived the command");
    assert!(
        daemon_alive,
        "the kill reached the session the command made for itself"
    );
    assert!(ended.and_then(|ended| ended.code()) == Some(3), "{ended:?}");
    assert!(reaped(command_pid), "the command was left unreaped");
    Ok(())
}

/// A signal that arrives as the supervisor goes does not reach the command, which is about to get
/// its stop signal.
#[test]
fn a_due_stop_passes_no_signal_on() -> eyre::Result<()> {
    let status = in_own_process("watch_a_signal_that_comes_with_a_stop")?;

    assert!(status.success(), "the signal reached the command: {status}");
    Ok(())
}

/// Watches a command first without its supervisor and then with it, with a signal waiting each
/// time.
///
/// It runs only in the process of [`a_due_stop_passes_no_signal_on`].
#[test]
fn watch_a_signal_that_comes_with_a_stop() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    let mut command = std::process::Command::new("sleep");
    let mut workload = Workload::spawn(command.arg("60"), Placement::OwnGroup)?;
    let sender = Some(OUTSIDE_THE_GROUP);
    let (send, signals) = mpsc::channel();
    let mut supervisor = Supervisor::Legacy {
        stop_signalled: None,
    };

    // No process is its own parent, so this supervisor is gone.
    let args = supervised_by(std::process::id())?;
    let signal = Signal::SIGUSR1;
    send.send(Received { signal, sender })?;
    let stopped = watch(&args, &mut supervisor, &mut workload, &signals);

    // Under a live supervisor, a signal from the same sender ends the command.
    let args = supervised_by(std::os::unix::process::parent_id())?;
    let signal = Signal::SIGUSR2;
    send.send(Received { signal, sender })?;
    let exited = watch(&args, &mut supervisor, &mut workload, &signals);

    assert!(matches!(stopped, Watch::Stop { .. }), "no stop was due");
    assert!(matches!(exited, Watch::Exited), "the watch saw a stop");
    assert_eq!(ending_signal(workload), Some(Signal::SIGUSR2));
    Ok(())
}

/// A signal that a member sent to the whole group is not passed on, also when the member has
/// exited since: the command got it already.
///
/// macOS tells no group of a process that exited.
#[cfg(target_os = "linux")]
#[test]
fn a_group_signal_of_an_exited_member_is_not_passed_on() -> eyre::Result<()> {
    let status = in_own_process("watch_a_group_signal_of_an_exited_member")?;

    assert!(status.success(), "the command got it again: {status}");
    Ok(())
}

/// Watches a command with a signal waiting from an exited member of the shim's group, and one from
/// outside the group.
///
/// It runs only in the process of [`a_group_signal_of_an_exited_member_is_not_passed_on`].
#[cfg(target_os = "linux")]
#[test]
fn watch_a_group_signal_of_an_exited_member() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    let member = std::process::Command::new("true").spawn()?.id();
    exited(member)?;
    let mut command = std::process::Command::new("sleep");
    let mut workload = Workload::spawn(command.arg("60"), Placement::OwnGroup)?;
    let (send, signals) = mpsc::channel();
    send.send(Received {
        signal: Signal::SIGUSR1,
        sender: Some(i32::try_from(member)?),
    })?;
    send.send(Received {
        signal: Signal::SIGUSR2,
        sender: Some(OUTSIDE_THE_GROUP),
    })?;
    let mut supervisor = Supervisor::Legacy {
        stop_signalled: None,
    };

    let args = supervised_by(std::os::unix::process::parent_id())?;
    let watched = watch(&args, &mut supervisor, &mut workload, &signals);

    assert!(matches!(watched, Watch::Exited), "the watch saw a stop");
    assert_eq!(ending_signal(workload), Some(Signal::SIGUSR2));
    assert!(reaped(member), "the member was left unreaped");
    Ok(())
}

/// A sender that is in no process group, since no system gives a process this pid.
const OUTSIDE_THE_GROUP: i32 = i32::MAX;

/// The arguments of a shim that the process `supervisor` supervises.
fn supervised_by(supervisor: u32) -> eyre::Result<ShimArgs> {
    let supervisor = supervisor.to_string();
    supervise(os(&["--supervisor-pid", &supervisor]), env(&["sleep"])).map_err(eyre::Report::msg)
}

/// The signal that ended the command, which has exited.
fn ending_signal(workload: Workload) -> Option<Signal> {
    use std::os::unix::process::ExitStatusExt as _;

    Signal::try_from(workload.finish()?.signal()?).ok()
}

/// A stop leaves alone a process that only the process group a descendant was seen in reaches: a
/// group that emptied may have its number taken by an unrelated group.
#[test]
fn a_stop_spares_the_group_a_descendant_was_seen_in() -> eyre::Result<()> {
    let status = in_own_process("stop_beside_a_process_in_a_descendants_group")?;

    assert!(
        status.success(),
        "the stop swept a descendant's group: {status}"
    );
    Ok(())
}

/// Stops a command whose descendant leads a process group of its own, which a process outside
/// this process's tree joined.
///
/// It runs only in the process of [`a_stop_spares_the_group_a_descendant_was_seen_in`].
#[test]
fn stop_beside_a_process_in_a_descendants_group() -> eyre::Result<()> {
    if std::env::var_os(IN_OWN_PROCESS).is_none() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    // The descendant leads a group of its own in this session, and outlives the stop signal.
    let mut command = std::process::Command::new("sh");
    command
        .args([
            "-c",
            indoc::indoc! {r#"
                perl -e '$SIG{TERM} = "IGNORE"; setpgrp(0, 0) or die "$!"; open(my $f, ">", "descendant.pid"); print $f $$; close $f; sleep 60' &
                wait
            "#},
        ])
        .current_dir(directory.path());
    let workload = Workload::spawn(&mut command, Placement::OwnGroup)?;
    let descendant = pid_in(&directory.path().join("descendant.pid"));
    // The outsider joins the descendant's group, and its parent exits at once, which re-parents
    // it away from this process's tree.
    let mut parent = std::process::Command::new("sh")
        .args([
            "-c",
            r#"perl -e 'setpgrp(0, $ARGV[0]) or die "$!"; open(my $f, ">", "outsider.pid"); print $f $$; close $f; sleep 60' "$1" &"#,
            "sh",
            &descendant.to_string(),
        ])
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    parent.wait()?;
    let outsider = pid_in(&directory.path().join("outsider.pid"));

    let ended = clean_up(Signal::SIGTERM, Duration::from_millis(200), None, workload);
    // A zombie counts as gone.
    let outsider_alive = crate::process_tree::stamp(u32::try_from(outsider)?).is_some();
    for pid in [outsider, descendant] {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), Signal::SIGKILL);
    }

    assert!(
        outsider_alive,
        "the stop killed a process that only the descendant's group reached"
    );
    assert!(
        ended.and_then(|ended| ended.signal()) == Some(Signal::SIGTERM as i32),
        "{ended:?}"
    );
    Ok(())
}
