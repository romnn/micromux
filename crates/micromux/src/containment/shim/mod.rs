//! The shim itself: it starts a contained command and stops the command's processes once its
//! supervisor asks for it or is gone, see the [`containment`](super) module.

use std::ffi::OsString;
use std::fs::File;
use std::io::{IsTerminal as _, Read as _, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nix::sys::signal::Signal;
use rustix::process::{Pid, WaitOptions, WaitStatus};

use super::lifecycle::{self, ShimEnd};
use super::{CLEANUP_VARIABLE_PREFIX, COMMAND_VARIABLE_PREFIX};
use crate::cleanup::{CLEANUP_STOP_GRACE, EXIT_TIMED_OUT, Ending};
use crate::process_tree::{self, Descendant};

#[cfg(test)]
mod tests;

/// How often the shim checks whether the supervisor still lives.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long a shim without the lifecycle channel whose terminal hung up waits for its supervisor
/// to exit before it concludes that a live supervisor hung up the terminal to stop the service.
const SUPERVISOR_EXIT_WAIT: Duration = Duration::from_secs(2);

/// How often a cleanup's shim checks whether the cleanup exited.
const CLEANUP_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Exit status of a shim whose command could not be started, as a shell reports it.
const EXIT_CANNOT_RUN: i32 = 127;

/// Exit status of a shim invoked with arguments it does not understand.
const EXIT_USAGE: i32 = 2;

/// Runs the shim with the arguments that follow [`super::SHIM_COMMAND`], see
/// [`super::run_shim`].
///
/// # Safety
///
/// The caller upholds the contract of [`super::run_shim`].
#[must_use]
#[expect(
    unsafe_code,
    reason = "the shim closes fds it does not own, which only its process's entry can vouch for"
)]
pub(super) unsafe fn run_shim(args: impl Iterator<Item = OsString>) -> i32 {
    // Parsing opens no fd, and names the inherited one to keep.
    let invocation = Invocation::parse(args, std::env::vars_os());
    let keep = match &invocation {
        Ok(Invocation::Supervise(args)) => args.lifecycle_fd,
        Ok(Invocation::CleanupOnly(_)) | Err(_) => None,
    };
    // The supervisor launches the shim without a fork hook, so the shim closes every fd from 3 up
    // it inherited before it opens any of its own; the cleanup-only shim's fence is its stdout.
    // A shim that cannot close them runs nothing, which its supervisor sees as a failed start.
    #[expect(
        unsafe_code,
        reason = "the caller guarantees that nothing owns the fds from 3 up"
    )]
    let closed = unsafe { crate::child_process::close_inherited_fds(keep) };
    if let Err(err) = closed {
        eprintln!("micromux shim: cannot close inherited fds: {err}");
        return EXIT_CANNOT_RUN;
    }
    match invocation {
        Ok(Invocation::Supervise(args)) => {
            let lifecycle = match args.lifecycle_fd {
                Some(fd) => {
                    #[expect(
                        unsafe_code,
                        reason = "the caller guarantees that nothing in the process owns an fd \
                                  from 3 up, and the shim takes this one only once"
                    )]
                    let adopted = unsafe { ShimEnd::adopt(fd) };
                    match adopted {
                        Ok(lifecycle) => Some(lifecycle),
                        Err(err) => {
                            eprintln!("micromux shim: cannot use the lifecycle channel: {err}");
                            return EXIT_USAGE;
                        }
                    }
                }
                None => None,
            };
            run(&args, lifecycle)
        }
        Ok(Invocation::CleanupOnly(args)) => run_cleanup_only(&args),
        Err(message) => {
            eprintln!("micromux shim: {message}");
            EXIT_USAGE
        }
    }
}

/// What a shim invocation asks for.
#[derive(Debug)]
enum Invocation {
    /// Run a service or probe command and clean up after it should the supervisor die.
    Supervise(ShimArgs),
    /// Run a service's cleanup after one of its processes exited.
    CleanupOnly(CleanupOnlyArgs),
}

#[derive(Debug)]
struct ShimArgs {
    supervisor: u32,
    stop_signal: nix::sys::signal::Signal,
    grace: Duration,
    program: OsString,
    args: Vec<OsString>,
    /// The service's cleanup, which the shim runs itself once the supervisor is gone.
    cleanup: Option<Cleanup>,
    /// The variables that carried the commands, which neither command inherits.
    carriers: Vec<OsString>,
    /// The fence the shim locks shared for as long as it runs.
    fence: Option<PathBuf>,
    /// The fd of the shim's end of the lifecycle channel; a supervisor from before the channel
    /// passes none.
    lifecycle_fd: Option<std::os::fd::RawFd>,
}

#[derive(Debug)]
struct CleanupOnlyArgs {
    stop_signal: nix::sys::signal::Signal,
    cleanup: Cleanup,
    /// The variables that carried the command, which the command does not inherit.
    carriers: Vec<OsString>,
}

/// A cleanup command and how to run it.
#[derive(Debug)]
struct Cleanup {
    /// The program and its arguments; never empty.
    command: Vec<OsString>,
    timeout: Duration,
    log: Option<PathBuf>,
    lock: Option<PathBuf>,
}

impl Invocation {
    fn parse(
        mut args: impl Iterator<Item = OsString>,
        env: impl Iterator<Item = (OsString, OsString)>,
    ) -> Result<Self, String> {
        let mut supervisor = None;
        let mut stop_signal = nix::sys::signal::Signal::SIGTERM;
        let mut grace = Duration::from_secs(10);
        let mut cleanup_only = false;
        let mut cleanup_timeout = None;
        let mut cleanup_log = None;
        let mut cleanup_lock = None;
        let mut fence = None;
        let mut lifecycle_fd = None;
        while let Some(flag) = args.next() {
            let name = flag.to_string_lossy().into_owned();
            match name.as_str() {
                "--supervisor-pid" => supervisor = Some(number(&mut args, &name)?),
                "--stop-signal" => {
                    let signal = text(&mut args, &name)?;
                    stop_signal = format!("SIG{signal}")
                        .parse()
                        .map_err(|_| format!("unknown signal `{signal}`"))?;
                }
                "--grace-ms" => grace = Duration::from_millis(number(&mut args, &name)?),
                "--cleanup-only" => cleanup_only = true,
                "--cleanup-timeout-ms" => {
                    cleanup_timeout = Some(Duration::from_millis(number(&mut args, &name)?));
                }
                "--cleanup-log" => cleanup_log = Some(PathBuf::from(value(&mut args, &name)?)),
                "--cleanup-lock" => cleanup_lock = Some(PathBuf::from(value(&mut args, &name)?)),
                "--fence" => fence = Some(PathBuf::from(value(&mut args, &name)?)),
                lifecycle::FLAG => {
                    let fd = number(&mut args, &name)?;
                    // Fds 0 to 2 are the shim's stdio, which it never gives up.
                    if fd < 3 {
                        return Err(format!("{name} must name an fd from 3 up, not {fd}"));
                    }
                    lifecycle_fd = Some(fd);
                }
                _ => return Err(format!("unknown argument `{name}`")),
            }
        }

        let env = env.collect::<Vec<_>>();
        let (mut command, mut carriers) = numbered(&env, COMMAND_VARIABLE_PREFIX)?;
        let (cleanup_command, cleanup_carriers) = numbered(&env, CLEANUP_VARIABLE_PREFIX)?;
        carriers.extend(cleanup_carriers);
        if command.is_empty() {
            return Err(format!("missing the program in {COMMAND_VARIABLE_PREFIX}0"));
        }
        let cleanup = |command| {
            Ok::<_, String>(Cleanup {
                command,
                timeout: cleanup_timeout
                    .ok_or_else(|| "missing --cleanup-timeout-ms".to_string())?,
                log: cleanup_log.clone(),
                lock: cleanup_lock.clone(),
            })
        };
        if cleanup_only {
            return Ok(Self::CleanupOnly(CleanupOnlyArgs {
                stop_signal,
                cleanup: cleanup(command)?,
                carriers,
            }));
        }
        let program = command.remove(0);
        Ok(Self::Supervise(ShimArgs {
            supervisor: supervisor.ok_or_else(|| "missing --supervisor-pid".to_string())?,
            stop_signal,
            grace,
            program,
            args: command,
            cleanup: (!cleanup_command.is_empty())
                .then(|| cleanup(cleanup_command))
                .transpose()?,
            carriers,
            fence,
            lifecycle_fd,
        }))
    }
}

fn value(args: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<OsString, String> {
    args.next().ok_or_else(|| format!("{flag} needs a value"))
}

fn text(args: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<String, String> {
    value(args, flag)?
        .into_string()
        .map_err(|_| format!("{flag} needs a UTF-8 value"))
}

fn number<T: std::str::FromStr<Err: std::fmt::Display>>(
    args: &mut impl Iterator<Item = OsString>,
    flag: &str,
) -> Result<T, String> {
    text(args, flag)?
        .parse()
        .map_err(|err| format!("{flag}: {err}"))
}

/// The values of the variables named `prefix` plus a number, in order, and the variables' names.
fn numbered(
    env: &[(OsString, OsString)],
    prefix: &str,
) -> Result<(Vec<OsString>, Vec<OsString>), String> {
    let mut entries = env
        .iter()
        .filter_map(|(name, value)| {
            let index = name.to_str()?.strip_prefix(prefix)?.parse::<usize>().ok()?;
            Some((index, name.clone(), value.clone()))
        })
        .collect::<Vec<_>>();
    entries.sort_by_key(|(index, _, _)| *index);
    // A gap in the numbering would silently drop arguments.
    if entries
        .iter()
        .enumerate()
        .any(|(position, (index, _, _))| position != *index)
    {
        return Err(format!("{prefix}* is not numbered from zero"));
    }
    Ok(entries
        .into_iter()
        .map(|(_, name, value)| (value, name))
        .unzip())
}

/// How the main command ended, with the raw signal number so real-time signals survive.
#[derive(Debug, Clone, Copy)]
enum Ended {
    Exited(i32),
    Signaled(i32),
}

/// A signal the shim received, and the process that sent it, when the system says.
struct Received {
    signal: Signal,
    sender: Option<i32>,
}

/// How the shim's supervisor asks for the stop.
enum Supervisor {
    /// Over the lifecycle channel; the supervisor sends the service no signal itself.
    Channel(ShimEnd),
    /// By signalling the process group itself, as a supervisor from before the channel does,
    /// with when the shim received that signal.
    Legacy { stop_signalled: Option<Instant> },
}

/// Runs a service's or probe's command and stops its processes when asked to, when its
/// supervisor is gone, or when its terminal hung up, and returns the shim's exit status.
///
/// `lifecycle` is the shim's end of the lifecycle channel, which a supervisor from before the
/// channel does not pass.
fn run(args: &ShimArgs, lifecycle: Option<ShimEnd>) -> i32 {
    let (sender, signals) = mpsc::channel();
    let Started {
        child,
        fence: _fence,
    } = match start(args, lifecycle.as_ref(), sender) {
        Ok(started) => started,
        Err(status) => return status,
    };
    let mut supervisor = match lifecycle {
        Some(lifecycle) => Supervisor::Channel(lifecycle),
        None => Supervisor::Legacy {
            stop_signalled: None,
        },
    };
    // Only a terminal hangs up; healthchecks run without one.
    let terminal = std::io::stdin().is_terminal();
    let own_pid = i32::try_from(std::process::id()).ok();
    let hung_up = || terminal && hung_up(std::io::stdin().as_fd());

    let mut ended = None;
    loop {
        match signals.recv_timeout(POLL_INTERVAL) {
            Ok(Received { signal, sender }) => {
                let from_supervisor =
                    sender.is_some_and(|sender| u32::try_from(sender) == Ok(args.supervisor));
                // The kernel's hangup signal can name the dying supervisor as its sender on
                // some systems, so a signal that comes with a hangup is never the stop.
                if let Supervisor::Legacy { stop_signalled } = &mut supervisor
                    && from_supervisor
                    && signal == args.stop_signal
                    && !hung_up()
                {
                    stop_signalled.get_or_insert_with(Instant::now);
                } else if !from_supervisor
                    && sender.is_some_and(|sender| sender != 0 && Some(sender) != own_pid)
                    && !sender.is_some_and(in_own_group)
                    && signal != Signal::SIGCHLD
                    && ended.is_none()
                    && let Some(child) = child
                {
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(child.as_raw_nonzero().get()),
                        signal,
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // The signal watcher ended; keep polling at the same pace.
            Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(POLL_INTERVAL),
        }
        let _ = reap(child, &mut ended);

        // The stop request, the supervisor's death and the hangup are all checked here, so
        // whichever comes first enters the one stop.
        let stop_requested = match &supervisor {
            Supervisor::Channel(lifecycle) => lifecycle.stop_requested(),
            Supervisor::Legacy { .. } => false,
        };
        let supervisor_gone = !supervisor_alive(args.supervisor);
        if stop_requested || supervisor_gone || hung_up() {
            stop(args, &supervisor, supervisor_gone, child, &mut ended);
            return status(ended);
        }
        if ended.is_some() {
            return status(ended);
        }
    }
}

/// What [`start`] leaves running.
struct Started {
    child: Option<Pid>,
    /// The locked fence, which the shim holds for as long as it runs.
    fence: Option<File>,
}

/// Starts the command, after the shim watches its signals and locked the fence, and reports to
/// the supervisor whether it did.
///
/// Returns the shim's exit status when it could not start the command.
fn start(
    args: &ShimArgs,
    lifecycle: Option<&ShimEnd>,
    signals: mpsc::Sender<Received>,
) -> Result<Started, i32> {
    let fail = |cause: Option<&std::io::Error>| {
        if let Some(lifecycle) = lifecycle {
            lifecycle.report_failure(cause);
        }
    };
    // Adopt every orphan below us, so cleanup can still reach detached descendants.
    become_subreaper();

    // Handlers, unlike a blocked mask, are reset to the defaults in the command at exec.
    if let Err(err) = watch_signals(signals) {
        eprintln!("micromux shim: cannot watch signals: {err}");
        fail(Some(&err));
        return Err(EXIT_CANNOT_RUN);
    }

    // Taken before the supervisor check, so a shim whose supervisor died before it holds the
    // fence never starts the command of a resource that may have passed on.
    let fence = match args.fence.as_deref().map(lock_fence).transpose() {
        Ok(fence) => fence,
        Err(err) => {
            eprintln!("micromux shim: cannot lock the resource fence: {err}");
            fail(Some(&err));
            return Err(EXIT_CANNOT_RUN);
        }
    };
    if !supervisor_alive(args.supervisor) {
        fail(None);
        return Err(1);
    }
    let mut command = std::process::Command::new(&args.program);
    command.args(&args.args);
    for carrier in &args.carriers {
        command.env_remove(carrier);
    }
    let child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            eprintln!(
                "micromux: cannot run `{}`: {err}",
                args.program.to_string_lossy()
            );
            fail(Some(&err));
            return Err(EXIT_CANNOT_RUN);
        }
    };
    if let Some(lifecycle) = lifecycle {
        lifecycle.report_started();
    }
    Ok(Started {
        child: i32::try_from(child.id()).ok().and_then(Pid::from_raw),
        fence,
    })
}

/// Stops the command's processes and runs the service's cleanup when the supervisor is gone,
/// which `supervisor_gone` already tells when it saw a different parent.
fn stop(
    args: &ShimArgs,
    supervisor: &Supervisor,
    supervisor_gone: bool,
    child: Option<Pid>,
    ended: &mut Option<Ended>,
) {
    // Claim the cleanup's lock before the teardown, so a restarted session waits for all of
    // it, not just for the cleanup command.
    let lock = args.cleanup.as_ref().and_then(|cleanup| {
        crate::cleanup::try_lock(cleanup.lock.as_deref()?, args.grace + cleanup.timeout)
    });
    let stop_signalled = match supervisor {
        Supervisor::Channel(_) => None,
        Supervisor::Legacy { stop_signalled } => *stop_signalled,
    };
    clean_up(args.stop_signal, args.grace, stop_signalled, child, ended);
    // A live supervisor runs the cleanup itself once it reaps this shim, and exiting releases
    // the lock before it can.
    // It keeps its end of the channel until then, so a closed end means it died, as does a
    // parent other than the supervisor by now.
    // A supervisor without the channel that hung up the terminal is given a moment to exit
    // instead.
    if let Some(cleanup) = &args.cleanup
        && (supervisor_gone
            || match supervisor {
                Supervisor::Channel(lifecycle) => {
                    lifecycle.supervisor_closed() || !supervisor_alive(args.supervisor)
                }
                Supervisor::Legacy { .. } => supervisor_exits(args.supervisor),
            })
    {
        let _ = run_cleanup(cleanup, args.stop_signal, &args.carriers, true, lock);
    }
}

/// Runs a cleanup once the supervisor says go on stdin, or once the stdin closes because the
/// supervisor died, and returns the cleanup's status.
///
/// The supervisor already started the log with a header for the run.
fn run_cleanup_only(args: &CleanupOnlyArgs) -> i32 {
    // A fenced cleanup's stdout is the locked fence, held until this shim exits; nothing
    // writes to it, and the cleanup command gets the log as its stdout instead.
    // Adopt the cleanup's orphans, so a timeout still reaches what it detached.
    become_subreaper();
    // Absorbs the stop signal that stopping the cleanup sends to the shim's own group.
    let (sender, signals) = mpsc::channel();
    if let Err(err) = watch_signals(sender) {
        eprintln!("micromux shim: cannot watch signals: {err}");
        return EXIT_CANNOT_RUN;
    }
    let lock = lock_or_report(&args.cleanup);
    let mut go = [0u8; 1];
    while let Err(err) = std::io::stdin().read(&mut go) {
        if err.kind() != std::io::ErrorKind::Interrupted {
            break;
        }
    }
    // The cleanup's timeout runs from now, which can be long after the lock was taken.
    if let Some(lock) = &lock {
        crate::cleanup::record_deadline(lock, args.cleanup.timeout);
    }
    let status = run_cleanup(&args.cleanup, args.stop_signal, &args.carriers, false, lock);
    drop(signals);
    status
}

/// Locks the resource fence at `path` shared, waiting while a session probes it.
fn lock_fence(path: &std::path::Path) -> std::io::Result<File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.lock_shared()?;
    Ok(file)
}

/// Whether the supervisor exits within [`SUPERVISOR_EXIT_WAIT`].
///
/// A dying supervisor hangs up the terminal before the kernel re-parents the shim, while a
/// live one hangs it up only to stop a service that ignores its signals.
fn supervisor_exits(supervisor: u32) -> bool {
    let deadline = Instant::now() + SUPERVISOR_EXIT_WAIT;
    loop {
        if !supervisor_alive(supervisor) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Takes the lock of `cleanup`, if it has one, waiting for its holder, or reports why it
/// cannot.
fn lock_or_report(cleanup: &Cleanup) -> Option<File> {
    let path = cleanup.lock.as_deref()?;
    crate::cleanup::lock(path, cleanup.timeout)
        .inspect_err(|err| {
            eprintln!(
                "micromux shim: cannot lock {}: {err}; running the cleanup unlocked",
                path.display()
            );
        })
        .ok()
}

/// Runs `cleanup` to completion in the shim's own process group and returns its status, 124
/// once it ran past its timeout.
///
/// Its output goes to the cleanup log, which `fresh` truncates and opens with a header, and
/// which gets a footer saying how it ended.
/// `lock` is the cleanup lock when the caller already holds it; otherwise it is taken here.
/// Whatever the cleanup leaves behind is stopped with it, and a cleanup past its timeout gets
/// the stop signal and [`CLEANUP_STOP_GRACE`] before it is killed.
///
/// The caller has watched its signals, so the stop signal sent to the shim's own group does
/// not end the shim, and on Linux it is a subreaper, so detached processes stay reachable.
fn run_cleanup(
    cleanup: &Cleanup,
    stop_signal: Signal,
    carriers: &[OsString],
    fresh: bool,
    lock: Option<File>,
) -> i32 {
    let lock = lock.or_else(|| lock_or_report(cleanup));
    let mut log = cleanup.log.as_deref().and_then(|path| {
        crate::cleanup::open_log(path, fresh)
            .inspect_err(|err| {
                eprintln!("micromux shim: cannot open {}: {err}", path.display());
            })
            .ok()
    });
    if fresh && let Some(log) = &mut log {
        let _ = writeln!(log, "{}", crate::cleanup::header(None, &cleanup.command));
    }
    let output = |log: &Option<File>| {
        log.as_ref()
            .and_then(|log| log.try_clone().ok())
            .map_or_else(Stdio::null, Stdio::from)
    };

    let spawned = match cleanup.command.split_first() {
        Some((program, args)) => {
            let mut command = std::process::Command::new(program);
            command
                .args(args)
                .stdin(Stdio::null())
                .stdout(output(&log))
                .stderr(output(&log));
            for carrier in carriers {
                command.env_remove(carrier);
            }
            command
                .spawn()
                .map_err(|err| Ending::CannotRun(err.to_string()))
        }
        None => Err(Ending::CannotRun("the command is empty".to_string())),
    };
    let (ending, status) = match spawned {
        Ok(child) => wait_for_cleanup(
            i32::try_from(child.id()).ok().and_then(Pid::from_raw),
            cleanup.timeout,
            stop_signal,
        ),
        Err(ending) => (ending, EXIT_CANNOT_RUN),
    };
    if let Some(log) = &mut log {
        let _ = writeln!(log, "{}", crate::cleanup::footer(&ending));
    }
    drop(lock);
    status
}

/// Waits for the cleanup `child` up to `timeout`, stops what it leaves behind, and returns how
/// it ended with the shim's exit status for it.
fn wait_for_cleanup(child: Option<Pid>, timeout: Duration, stop_signal: Signal) -> (Ending, i32) {
    let deadline = Instant::now() + timeout;
    let mut ended = None;
    let timed_out = loop {
        let _ = reap(child, &mut ended);
        if ended.is_some() {
            break false;
        }
        if Instant::now() >= deadline {
            break true;
        }
        std::thread::sleep(CLEANUP_POLL_INTERVAL);
    };
    // Stop all of a cleanup past its timeout, and whatever a finished one left behind.
    let grace = if timed_out {
        CLEANUP_STOP_GRACE
    } else {
        Duration::ZERO
    };
    clean_up(stop_signal, grace, None, child, &mut ended);

    match ended {
        _ if timed_out => (Ending::TimedOut(timeout), EXIT_TIMED_OUT),
        Some(Ended::Exited(code)) => (Ending::Exited(code), code),
        Some(Ended::Signaled(signal)) => {
            let name = Signal::try_from(signal).map_or_else(
                |_| format!("signal {signal}"),
                |signal| signal.as_str().to_string(),
            );
            (Ending::Signaled(name), 128 + signal)
        }
        None => (
            Ending::CannotRun("it could not be waited for".to_string()),
            1,
        ),
    }
}

/// Forwards the signals the shim cares about, with their senders, to `forward`, from a thread
/// of its own.
fn watch_signals(forward: mpsc::Sender<Received>) -> std::io::Result<()> {
    use signal_hook::consts::signal::{
        SIGCHLD, SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2,
    };
    use signal_hook::iterator::SignalsInfo;
    use signal_hook::iterator::exfiltrator::WithOrigin;

    let mut signals = SignalsInfo::<WithOrigin>::new([
        SIGTERM, SIGINT, SIGHUP, SIGQUIT, SIGUSR1, SIGUSR2, SIGCHLD,
    ])?;
    std::thread::spawn(move || {
        for origin in signals.forever() {
            let Ok(signal) = Signal::try_from(origin.signal) else {
                continue;
            };
            let received = Received {
                signal,
                sender: origin.process.map(|process| process.pid),
            };
            if forward.send(received).is_err() {
                return;
            }
        }
    });
    Ok(())
}

/// Whether `sender` shares the shim's process group, whose signals, such as a `kill 0` from
/// inside the service, reach the command directly.
fn in_own_group(sender: i32) -> bool {
    Pid::from_raw(sender).is_some_and(|sender| {
        rustix::process::getpgid(Some(sender)).ok() == Some(rustix::process::getpgrp())
    })
}

fn supervisor_alive(supervisor: u32) -> bool {
    rustix::process::getppid()
        .is_some_and(|parent| u32::try_from(parent.as_raw_nonzero().get()).ok() == Some(supervisor))
}

/// Whether the terminal `fd` has been hung up, which closing a PTY's master does.
///
/// The hangup is asked for explicitly: macOS reports only the events a poll requests.
fn hung_up(fd: BorrowedFd<'_>) -> bool {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

    let mut fds = [PollFd::new(fd, PollFlags::POLLHUP)];
    poll(&mut fds, PollTimeout::ZERO).is_ok()
        && fds[0]
            .revents()
            .is_some_and(|events| events.contains(PollFlags::POLLHUP))
}

/// Reaps every exited child, recording the main command's status, and returns whether any
/// child is left, which on Linux also covers adopted orphans.
fn reap(child: Option<Pid>, ended: &mut Option<Ended>) -> bool {
    loop {
        match rustix::process::waitpid(None, WaitOptions::NOHANG) {
            Ok(Some((pid, status))) => {
                if Some(pid) == child {
                    *ended = exit_of(status).or(*ended);
                }
            }
            Err(rustix::io::Errno::CHILD) => return false,
            Ok(None) | Err(_) => return true,
        }
    }
}

fn exit_of(status: WaitStatus) -> Option<Ended> {
    status
        .exit_status()
        .map(Ended::Exited)
        .or_else(|| status.terminating_signal().map(Ended::Signaled))
}

/// Stops every descendant: `stop_signal`, unless a supervisor without the lifecycle channel
/// already delivered it within `grace` at `stop_signalled`, then SIGKILL after `grace`, until
/// none is left.
///
/// Every process seen is remembered with its group: a process whose parent exits is
/// re-parented away from the shim on macOS, where only its recorded identity and group still
/// reach it.
/// Without a process table, as in a PID namespace whose `/proc` is the host's, the stop goes
/// to the shim's group as a whole, see [`stop_group`].
///
/// The caller has watched its signals: a shim that leads its process group signals that group,
/// itself included.
fn clean_up(
    stop_signal: Signal,
    grace: Duration,
    stop_signalled: Option<Instant>,
    child: Option<Pid>,
    ended: &mut Option<Ended>,
) {
    // The shim's group is the command's only when the shim leads it, as the session leader
    // of a PTY or a probe in a group of its own does; otherwise it is the caller's.
    let own_group = (rustix::process::getpgrp() == rustix::process::getpid())
        .then(|| u32::try_from(rustix::process::getpgrp().as_raw_nonzero().get()).ok())
        .flatten();
    let Some(own) = process_tree::stamp(std::process::id()) else {
        stop_group(own_group, stop_signal, grace, stop_signalled, child, ended);
        return;
    };
    let mut retained: Vec<Descendant> = Vec::new();
    // The newest group of a process seen before wins, so the forced pass scans the group it
    // is in.
    let observe = |retained: &mut Vec<Descendant>| {
        for descendant in process_tree::descendants(own) {
            match retained
                .iter_mut()
                .find(|seen| seen.stamp == descendant.stamp)
            {
                Some(seen) => seen.process_group = descendant.process_group,
                None => retained.push(descendant),
            }
        }
    };

    // Graceful pass: one signal to each descendant and each other member of the shim's own
    // group that one process table read finds, which lists each process once.
    // A stop older than the grace period was not the supervisor's last word, as an
    // interrupt typed into the terminal is not.
    let deadline = match stop_signalled {
        Some(signalled) if signalled.elapsed() < grace => signalled + grace,
        _ => {
            let targets = process_tree::expand_survivors(&[own], &own_group.into_iter().collect())
                .into_iter()
                .filter(|target| target.stamp.pid != own.pid)
                .collect::<Vec<_>>();
            // Nothing found means the process table could not be read, or nothing is left;
            // the group signal then reaches what it can, the shim at worst, which only
            // observes its copy.
            if targets.is_empty()
                && let Some(group) = own_group.and_then(|group| i32::try_from(group).ok())
            {
                let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group), stop_signal);
            }
            for target in &targets {
                let _ = process_tree::send_signal(target.stamp, stop_signal);
            }
            // Each is remembered at once with the group the same read saw, since one whose
            // parent exits on the signal is re-parented away from the shim on macOS before
            // the next walk.
            retained.extend(targets);
            Instant::now() + grace
        }
    };
    while Instant::now() < deadline {
        observe(&mut retained);
        let _ = reap(child, ended);
        if retained
            .iter()
            .all(|descendant| !process_tree::is_alive(descendant.stamp))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    // Forced pass: one process at a time, never the group, so the shim survives to reap and
    // to catch processes forked in the meantime.
    for _ in 0..1000 {
        observe(&mut retained);
        let stamps = retained
            .iter()
            .map(|descendant| descendant.stamp)
            .collect::<Vec<_>>();
        // The shim's own group is scanned too, for members whose parent already exited; the
        // shim itself is the one member spared.
        let groups = retained
            .iter()
            .filter_map(|descendant| descendant.process_group)
            .chain(own_group)
            .collect();
        let survivors = process_tree::expand_survivors(&stamps, &groups)
            .into_iter()
            .filter(|survivor| survivor.stamp.pid != own.pid)
            .collect::<Vec<_>>();
        if survivors.is_empty() && !reap(child, ended) {
            return;
        }
        for survivor in survivors {
            let _ = process_tree::send_signal(survivor.stamp, Signal::SIGKILL);
        }
        let _ = reap(child, ended);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Stops the command's processes without a process table: `stop_signal` to `own_group`,
/// unless a supervisor without the lifecycle channel already delivered it within `grace` at
/// `stop_signalled`, then SIGKILL to the group once `grace` is over and a child is left.
///
/// The group's SIGKILL ends the shim too, as the supervisor's group kill does.
/// A shim that does not lead its group reaches only its command.
/// On Linux the shim is a subreaper, so having no child left means that no descendant is
/// left; on macOS a group member re-parented away is spared once the shim has no child.
fn stop_group(
    own_group: Option<u32>,
    stop_signal: Signal,
    grace: Duration,
    stop_signalled: Option<Instant>,
    child: Option<Pid>,
    ended: &mut Option<Ended>,
) {
    let own_group = own_group.and_then(|group| i32::try_from(group).ok());
    let signal = |signal: Signal, ended: &Option<Ended>| match (own_group, child) {
        (Some(group), _) => {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group), signal);
        }
        // The command's pid names it until it is reaped.
        (None, Some(child)) if ended.is_none() => {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(child.as_raw_nonzero().get()),
                signal,
            );
        }
        (None, _) => {}
    };
    let deadline = match stop_signalled {
        Some(signalled) if signalled.elapsed() < grace => signalled + grace,
        _ => {
            signal(stop_signal, ended);
            Instant::now() + grace
        }
    };
    while Instant::now() < deadline {
        if !reap(child, ended) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if reap(child, ended) {
        signal(Signal::SIGKILL, ended);
    }
    // A shim that signalled only its command, or whose group kill failed, reaps what it can
    // before it exits.
    for _ in 0..100 {
        if !reap(child, ended) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The shim's own exit status for how the command ended.
fn status(ended: Option<Ended>) -> i32 {
    match ended {
        Some(Ended::Exited(code)) => code,
        Some(Ended::Signaled(signal)) => {
            // Die of the same signal, so the supervisor sees what the command saw.
            let _ = signal_hook::low_level::emulate_default_handler(signal);
            128 + signal
        }
        None => 1,
    }
}

cfg_select! {
    target_os = "linux" => {
        /// Makes the shim the subreaper of its descendants, so one that detaches is re-parented
        /// to the shim and stays reachable.
        fn become_subreaper() {
            if let Err(err) =
                rustix::process::set_child_subreaper(Some(rustix::process::getpid()))
            {
                eprintln!("micromux shim: cannot become a subreaper: {err}");
            }
        }
    }
    _ => {
        /// Does nothing, since macOS has no subreaper: a descendant orphaned before the stop
        /// escapes.
        fn become_subreaper() {}
    }
}
