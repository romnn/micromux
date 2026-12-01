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

use super::lifecycle::{self, Request, ShimEnd};
use super::{CLEANUP_VARIABLE_PREFIX, COMMAND_VARIABLE_PREFIX};
use crate::cleanup::{CLEANUP_STOP_GRACE, EXIT_TIMED_OUT, Ending};
use crate::process_tree::{self, Descendant};

/// Writes a diagnostic line to the shim's stderr, the service's terminal, as `eprintln!` does.
///
/// It drops a line that cannot be written, where `eprintln!` panics: once the supervisor died, the
/// terminal has hung up, and the shim still has the service's teardown and the cleanup to finish.
macro_rules! diagnose {
    ($($arg:tt)*) => {{
        // Nobody is left to read a diagnostic that cannot be written.
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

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
        diagnose!("micromux shim: cannot close inherited fds: {err}");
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
                            diagnose!("micromux shim: cannot use the lifecycle channel: {err}");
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
            diagnose!("micromux shim: {message}");
            EXIT_USAGE
        }
    }
}

/// What a shim invocation asks for.
#[derive(Debug)]
enum Invocation {
    /// Run a service or probe command and clean up after it, when the supervisor dies or offers
    /// the shim the service's cleanup.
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
    /// The service's cleanup, which the shim runs itself once the supervisor is gone, and always
    /// once the supervisor offered it.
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
enum Supervisor<'a> {
    /// Over the lifecycle channel; the supervisor sends the service no signal itself.
    Channel(ShimEnd),
    /// Over the lifecycle channel, from a supervisor that offered the shim the service's cleanup,
    /// which the shim then owns.
    Offered(Offer<'a>),
    /// By signalling the process group itself, as a supervisor from before the channel does,
    /// with when the shim received that signal.
    Legacy { stop_signalled: Option<Instant> },
}

impl Supervisor<'_> {
    /// The shim's end of the lifecycle channel, unless the supervisor is from before it.
    fn lifecycle(&self) -> Option<&ShimEnd> {
        match self {
            Self::Channel(lifecycle) | Self::Offered(Offer { lifecycle, .. }) => Some(lifecycle),
            Self::Legacy { .. } => None,
        }
    }
}

/// A supervisor's offer of the service's cleanup, which the shim accepted.
struct Offer<'a> {
    lifecycle: ShimEnd,
    cleanup: &'a Cleanup,
    /// The run's generation, which names the run in the cleanup's log.
    run_generation: u64,
}

/// What ended the shim's watch over the command.
enum Watch {
    /// The command exited before the shim's stop was due.
    Exited,
    /// The stop was asked for, the supervisor is gone, or the terminal hung up.
    ///
    /// `supervisor_gone` already tells that the shim saw a different parent.
    Stop { supervisor_gone: bool },
}

/// Runs a service's or probe's command and stops its processes when asked to, when its
/// supervisor is gone, or when its terminal hung up, and returns the shim's exit status.
///
/// `lifecycle` is the shim's end of the lifecycle channel, which a supervisor from before the
/// channel does not pass.
/// A shim whose supervisor offered it the service's cleanup also runs the cleanup, see
/// [`finish_owned`].
/// Any other shim kills what its command left in its process group once the command exited on
/// its own, see [`kill_group_members`].
/// A supervisor from before the channel that signalled its stop ends what is left itself, with
/// the grace period of that stop.
fn run(args: &ShimArgs, lifecycle: Option<ShimEnd>) -> i32 {
    let (sender, signals) = mpsc::channel();
    let mut supervisor = match lifecycle {
        Some(mut lifecycle) => match (lifecycle.offer(), &args.cleanup) {
            (Some(run_generation), Some(cleanup)) => Supervisor::Offered(Offer {
                lifecycle,
                cleanup,
                run_generation,
            }),
            _ => Supervisor::Channel(lifecycle),
        },
        None => Supervisor::Legacy {
            stop_signalled: None,
        },
    };
    let Started {
        child,
        fence: _fence,
        lock,
    } = match start(args, &mut supervisor, sender) {
        Ok(started) => started,
        Err(status) => return status,
    };
    let mut ended = None;
    let watch = watch(args, &mut supervisor, child, &signals, &mut ended);
    // A natural exit and a stop reach the same cleanup.
    if let Supervisor::Offered(offer) = &mut supervisor {
        return finish_owned(args, offer, lock.as_ref(), child, &mut ended);
    }
    match watch {
        Watch::Stop { supervisor_gone } => {
            stop(args, &supervisor, supervisor_gone, child, &mut ended);
        }
        // The command exited after the stop signal of a supervisor from before the channel,
        // which kills what is left itself once the stop's grace period is over.
        Watch::Exited
            if matches!(
                supervisor,
                Supervisor::Legacy {
                    stop_signalled: Some(_)
                }
            ) => {}
        Watch::Exited => kill_group_members(child, &mut ended),
    }
    status(ended)
}

/// Forwards the signals other processes send to the shim, reaps, and returns once the command
/// exited on its own or the stop is due.
fn watch(
    args: &ShimArgs,
    supervisor: &mut Supervisor,
    child: Workload,
    signals: &mpsc::Receiver<Received>,
    ended: &mut Option<Ended>,
) -> Watch {
    // Only a terminal hangs up; healthchecks run without one.
    let terminal = std::io::stdin().is_terminal();
    let own_pid = i32::try_from(std::process::id()).ok();
    let hung_up = || terminal && hung_up(std::io::stdin().as_fd());

    loop {
        match signals.recv_timeout(POLL_INTERVAL) {
            Ok(Received { signal, sender }) => {
                let from_supervisor =
                    sender.is_some_and(|sender| u32::try_from(sender) == Ok(args.supervisor));
                // The kernel's hangup signal can name the dying supervisor as its sender on
                // some systems, so a signal that comes with a hangup is never the stop.
                if let Supervisor::Legacy { stop_signalled } = supervisor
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
                    && let Some(pid) = child.pid
                {
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(pid.as_raw_nonzero().get()),
                        signal,
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // The signal watcher ended; keep polling at the same pace.
            Err(mpsc::RecvTimeoutError::Disconnected) => std::thread::sleep(POLL_INTERVAL),
        }
        let _ = reap(child.pid, ended);

        // The stop request, the supervisor's death and the hangup are all checked here, so
        // whichever comes first enters the one stop.
        let stop_requested = match supervisor {
            Supervisor::Channel(lifecycle) => lifecycle.stop_requested(),
            Supervisor::Offered(Offer { lifecycle, .. }) => matches!(
                lifecycle.next_request(),
                Some(Request::Stop | Request::Closed)
            ),
            Supervisor::Legacy { .. } => false,
        };
        let supervisor_gone = !supervisor_alive(args.supervisor);
        if stop_requested || supervisor_gone || hung_up() {
            return Watch::Stop { supervisor_gone };
        }
        if ended.is_some() {
            return Watch::Exited;
        }
    }
}

/// A command the shim started, and the process group that its stop reaches.
#[derive(Debug, Clone, Copy)]
struct Workload {
    pid: Option<Pid>,
    /// The command's process group, which the stop sweeps along with the shim's descendants: one
    /// of its own, or the shim's when the shim leads it; `None` when the command shares a group
    /// that the shim does not lead.
    group: Option<u32>,
}

/// Where a command the shim starts runs.
#[derive(Debug, Clone, Copy)]
enum Placement {
    /// In the shim's process group, which a supervisor from before the shim owned the cleanup
    /// signals, or kills as a whole.
    SharedGroup,
    /// In a process group of its own, so no stop of the command signals the shim, which owns the
    /// cleanup that follows.
    /// On the shim's terminal it is the foreground group, which the terminal's signals reach.
    OwnGroup,
    /// In a session of its own, and so in a group of its own, without a controlling terminal, as
    /// the cleanup that the shim owns runs: the service's terminal cannot stop it.
    OwnSession,
}

/// Spawns `command` where `placement` says.
fn spawn(command: &mut std::process::Command, placement: Placement) -> std::io::Result<Workload> {
    match placement {
        Placement::SharedGroup => {}
        Placement::OwnGroup => lead_own_group(command),
        Placement::OwnSession => lead_own_session(command),
    }
    let child = command.spawn()?;
    let group = match placement {
        Placement::OwnGroup | Placement::OwnSession => Some(child.id()),
        // The shim's group is the command's only when the shim leads it, as the session leader
        // of a PTY or a probe in a group of its own does; otherwise it is the caller's.
        Placement::SharedGroup => (rustix::process::getpgrp() == rustix::process::getpid())
            .then(|| u32::try_from(rustix::process::getpgrp().as_raw_nonzero().get()).ok())
            .flatten(),
    };
    Ok(Workload {
        pid: i32::try_from(child.id()).ok().and_then(Pid::from_raw),
        group,
    })
}

/// Has `command` lead a process group of its own, and on the shim's terminal makes that group
/// the foreground group, so the terminal's signals, such as an interrupt typed into it, reach the
/// command as they do in a group it shares with the shim.
fn lead_own_group(command: &mut std::process::Command) {
    use nix::sys::signal::{SigSet, SigmaskHow, sigprocmask};

    let hook = || -> std::io::Result<()> {
        rustix::process::setpgid(None, None)?;
        if rustix::termios::isatty(rustix::stdio::stdin()) {
            // A background group that takes the terminal gets `SIGTTOU`, which would stop the
            // command before its exec.
            let mut ttou = SigSet::empty();
            ttou.add(Signal::SIGTTOU);
            let mut previous = SigSet::empty();
            sigprocmask(SigmaskHow::SIG_BLOCK, Some(&ttou), Some(&mut previous))?;
            let foreground =
                rustix::termios::tcsetpgrp(rustix::stdio::stdin(), rustix::process::getpid());
            sigprocmask(SigmaskHow::SIG_SETMASK, Some(&previous), None)?;
            foreground?;
        }
        Ok(())
    };
    #[expect(
        unsafe_code,
        reason = "the hook makes only async-signal-safe calls and allocates nothing, as code \
                  between fork and exec must while the shim's signal thread runs"
    )]
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, hook);
    }
}

/// Has `command` lead a session of its own, which leaves it without a controlling terminal.
fn lead_own_session(command: &mut std::process::Command) {
    #[expect(
        unsafe_code,
        reason = "the hook makes one async-signal-safe call and allocates nothing, as code between \
                  fork and exec must while the shim's signal thread runs"
    )]
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(command, || {
            rustix::process::setsid()?;
            Ok(())
        });
    }
}

/// What [`start`] leaves running.
struct Started {
    child: Workload,
    /// The locked fence, which the shim holds for as long as it runs.
    fence: Option<File>,
    /// The cleanup's lock, which a shim that owns the cleanup holds from before the command's
    /// start for as long as it runs.
    lock: Option<File>,
}

/// Starts the command, after the shim watches its signals and locked the fence, and the cleanup
/// it owns, and reports to the supervisor whether it did.
///
/// Returns the shim's exit status when it could not start the command.
fn start(
    args: &ShimArgs,
    supervisor: &mut Supervisor,
    signals: mpsc::Sender<Received>,
) -> Result<Started, i32> {
    let fail = |supervisor: &Supervisor, cause: Option<&std::io::Error>| {
        if let Some(lifecycle) = supervisor.lifecycle() {
            lifecycle.report_failure(cause);
        }
    };
    // Adopt every orphan below us, so cleanup can still reach detached descendants.
    become_subreaper();

    // Handlers, unlike a blocked mask, are reset to the defaults in the command at exec.
    if let Err(err) = watch_signals(signals) {
        diagnose!("micromux shim: cannot watch signals: {err}");
        fail(supervisor, Some(&err));
        return Err(EXIT_CANNOT_RUN);
    }

    // Taken before the supervisor check, so a shim whose supervisor died before it holds the
    // fence never starts the command of a resource that may have passed on.
    let fence = match args.fence.as_deref().map(lock_fence).transpose() {
        Ok(fence) => fence,
        Err(err) => {
            diagnose!("micromux shim: cannot lock the resource fence: {err}");
            fail(supervisor, Some(&err));
            return Err(EXIT_CANNOT_RUN);
        }
    };
    // A shim that owns the cleanup holds its lock from before the command's start, so a
    // restarted session waits for the cleanup however the supervisor ends.
    let lock = match &mut *supervisor {
        Supervisor::Offered(offer) => match lock_owned_cleanup(args, offer) {
            Ok(lock) => lock,
            Err(cause) => {
                fail(supervisor, cause.as_ref());
                return Err(EXIT_CANNOT_RUN);
            }
        },
        Supervisor::Channel(_) | Supervisor::Legacy { .. } => None,
    };
    if !supervisor_alive(args.supervisor) {
        fail(supervisor, None);
        return Err(1);
    }
    let mut command = std::process::Command::new(&args.program);
    command.args(&args.args);
    for carrier in &args.carriers {
        command.env_remove(carrier);
    }
    let placement = match supervisor {
        Supervisor::Offered(_) => Placement::OwnGroup,
        Supervisor::Channel(_) | Supervisor::Legacy { .. } => Placement::SharedGroup,
    };
    let child = match spawn(&mut command, placement) {
        Ok(child) => child,
        Err(err) => {
            diagnose!(
                "micromux: cannot run `{}`: {err}",
                args.program.to_string_lossy()
            );
            fail(supervisor, Some(&err));
            return Err(EXIT_CANNOT_RUN);
        }
    };
    match supervisor {
        Supervisor::Channel(lifecycle) => lifecycle.report_started(),
        Supervisor::Offered(Offer { lifecycle, .. }) => lifecycle.report_started_owning_cleanup(),
        Supervisor::Legacy { .. } => {}
    }
    Ok(Started { child, fence, lock })
}

/// Takes the lock of the cleanup that the shim owns, before the command's start, waiting while
/// another holder has it until the supervisor asks for the stop or is gone.
///
/// Returns `None` for a cleanup without a lock, as a user without a state directory has.
/// Fails, with the cause when one is known, once the lock cannot be taken: a cleanup that a
/// restarted session would not wait for must not be owned.
fn lock_owned_cleanup(
    args: &ShimArgs,
    Offer {
        lifecycle, cleanup, ..
    }: &mut Offer<'_>,
) -> Result<Option<File>, Option<std::io::Error>> {
    let Some(path) = cleanup.lock.as_deref() else {
        return Ok(None);
    };
    loop {
        match crate::cleanup::try_lock(path, args.grace + cleanup.timeout) {
            Ok(Some(lock)) => return Ok(Some(lock)),
            Ok(None) => {}
            Err(err) => {
                diagnose!("micromux shim: cannot lock {}: {err}", path.display());
                return Err(Some(err));
            }
        }
        if matches!(
            lifecycle.next_request(),
            Some(Request::Stop | Request::Closed)
        ) || !supervisor_alive(args.supervisor)
        {
            return Err(None);
        }
        lifecycle.wait(POLL_INTERVAL);
    }
}

/// Stops the command's processes and runs the service's cleanup when the supervisor is gone,
/// which `supervisor_gone` already tells when it saw a different parent, for a shim that does not
/// own the cleanup.
fn stop(
    args: &ShimArgs,
    supervisor: &Supervisor,
    supervisor_gone: bool,
    child: Workload,
    ended: &mut Option<Ended>,
) {
    // Claim the cleanup's lock before the teardown, so a restarted session waits for all of
    // it, not just for the cleanup command.
    let lock = args.cleanup.as_ref().and_then(|cleanup| {
        crate::cleanup::try_lock(cleanup.lock.as_deref()?, args.grace + cleanup.timeout)
            .ok()
            .flatten()
    });
    let stop_signalled = match supervisor {
        Supervisor::Channel(_) | Supervisor::Offered(_) => None,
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
                Supervisor::Channel(lifecycle) | Supervisor::Offered(Offer { lifecycle, .. }) => {
                    lifecycle.supervisor_closed() || !supervisor_alive(args.supervisor)
                }
                Supervisor::Legacy { .. } => supervisor_exits(args.supervisor),
            })
    {
        let lock = lock.or_else(|| lock_or_report(cleanup));
        let log = open_cleanup_log(
            cleanup,
            Some(&crate::cleanup::header(None, &cleanup.command)),
        );
        let _ = run_cleanup(
            cleanup,
            args.stop_signal,
            &args.carriers,
            log,
            Placement::SharedGroup,
        );
        drop(lock);
    }
}

/// Finishes a run whose cleanup the shim owns, once the command exited or the stop is due, and
/// returns the shim's exit status.
///
/// A natural exit and a stop reach the same teardown and cleanup: the shim stops what is left of
/// the service's processes, reports their end, waits until the supervisor ends its requests, runs
/// the cleanup, and reports how it ended.
/// It holds the cleanup's `lock` and the fence until it has reaped the cleanup.
fn finish_owned(
    args: &ShimArgs,
    Offer {
        lifecycle,
        cleanup,
        run_generation,
    }: &mut Offer<'_>,
    lock: Option<&File>,
    child: Workload,
    ended: &mut Option<Ended>,
) -> i32 {
    // The deadlines a restarted session reads are its wait budget, which the wait for the end of
    // the requests can outlast.
    if let Some(lock) = lock {
        crate::cleanup::record_deadline(lock, args.grace + cleanup.timeout);
    }
    clean_up(args.stop_signal, args.grace, None, child, ended);
    lifecycle.report_service_ended(exit_code(*ended));
    wait_for_the_end_of_requests(lifecycle, args.supervisor);
    if let Some(lock) = lock {
        crate::cleanup::record_deadline(lock, cleanup.timeout);
    }

    let header = crate::cleanup::header(Some(*run_generation), &cleanup.command);
    let log = open_cleanup_log(cleanup, Some(&header));
    if log.is_some() {
        // The header's line, with its newline.
        lifecycle.report_log_ready(header.len().saturating_add(1));
    }
    let (ending, _) = run_cleanup(
        cleanup,
        args.stop_signal,
        &args.carriers,
        log,
        Placement::OwnSession,
    );
    lifecycle.report_cleanup(&ending);
    status(*ended)
}

/// Waits until the supervisor ends its requests, which it does once the run's probe ended.
///
/// The wait has no deadline, since a probe that still runs may use what the cleanup tears down.
/// A stop request that crossed the service's end is skipped.
/// A closed channel ends the requests too: a supervisor or a run's task that is gone sends
/// nothing more, and the probe's own shim stops the probe once its channel closes as well.
fn wait_for_the_end_of_requests(lifecycle: &mut ShimEnd, supervisor: u32) {
    while lifecycle.next_request() != Some(Request::Closed) && supervisor_alive(supervisor) {
        lifecycle.wait(POLL_INTERVAL);
    }
}

/// The exit code that a supervisor reads from a shim that exits as its command did, where a
/// signal's death reads as 1.
fn exit_code(ended: Option<Ended>) -> i32 {
    match ended {
        Some(Ended::Exited(code)) => code,
        Some(Ended::Signaled(_)) | None => 1,
    }
}

/// Runs a cleanup once its stdin closes, which the supervisor does to say go and a supervisor
/// that died does too, or once it reads a byte there, the go of a supervisor from before, and
/// returns the cleanup's status.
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
        diagnose!("micromux shim: cannot watch signals: {err}");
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
    // The cleanup runs in this shim's group, which the supervisor kills as a whole should the
    // shim stop enforcing the cleanup's timeout.
    let (_, status) = run_cleanup(
        &args.cleanup,
        args.stop_signal,
        &args.carriers,
        open_cleanup_log(&args.cleanup, None),
        Placement::SharedGroup,
    );
    drop(lock);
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
            diagnose!(
                "micromux shim: cannot lock {}: {err}; running the cleanup unlocked",
                path.display()
            );
        })
        .ok()
}

/// Opens the cleanup's log for the cleanup's output: afresh with `header` as its first line, or
/// for appending to the header the supervisor wrote.
fn open_cleanup_log(cleanup: &Cleanup, header: Option<&str>) -> Option<File> {
    let path = cleanup.log.as_deref()?;
    let opened = crate::cleanup::open_log(path, header.is_some()).and_then(|mut log| {
        if let Some(header) = header {
            writeln!(log, "{header}")?;
        }
        Ok(log)
    });
    opened
        .inspect_err(|err| {
            diagnose!("micromux shim: cannot open {}: {err}", path.display());
        })
        .ok()
}

/// Runs `cleanup` to completion where `placement` says, with its output in `log`, and returns
/// how it ended with the shim's exit status for it, 124 once it ran past its timeout.
///
/// The log gets a footer saying how the cleanup ended.
/// Whatever the cleanup leaves behind is stopped with it, and a cleanup past its timeout gets
/// the stop signal and [`CLEANUP_STOP_GRACE`] before it is killed.
///
/// The caller has watched its signals, so a stop signal sent to the shim's own group does not
/// end the shim, and on Linux it is a subreaper, so detached processes stay reachable.
fn run_cleanup(
    cleanup: &Cleanup,
    stop_signal: Signal,
    carriers: &[OsString],
    mut log: Option<File>,
    placement: Placement,
) -> (Ending, i32) {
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
            spawn(&mut command, placement).map_err(|err| Ending::CannotRun(err.to_string()))
        }
        None => Err(Ending::CannotRun("the command is empty".to_string())),
    };
    let (ending, status) = match spawned {
        Ok(child) => wait_for_cleanup(child, cleanup.timeout, stop_signal),
        Err(ending) => (ending, EXIT_CANNOT_RUN),
    };
    if let Some(log) = &mut log {
        let _ = writeln!(log, "{}", crate::cleanup::footer(&ending));
    }
    (ending, status)
}

/// Waits for the cleanup `child` up to `timeout`, stops what it leaves behind, and returns how
/// it ended with the shim's exit status for it.
fn wait_for_cleanup(child: Workload, timeout: Duration, stop_signal: Signal) -> (Ending, i32) {
    let deadline = Instant::now() + timeout;
    let mut ended = None;
    let timed_out = loop {
        let _ = reap(child.pid, &mut ended);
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
///
/// It waits for any child, whatever its process group, as a command in a group of its own is.
fn reap(child: Option<Pid>, ended: &mut Option<Ended>) -> bool {
    loop {
        match rustix::process::wait(WaitOptions::NOHANG) {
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

/// Kills what the command left in its process group once it exited on its own: every member of
/// the group but the shim, with `SIGKILL` at once, until none is left, and reaps what died.
///
/// It is the boundary of what the owner of a direct run kills once its leader exited (ADR 9, D5),
/// so a process that left the group, such as one in a session of its own, is left alone.
/// The command shares the group the shim leads, whose number the live shim keeps, and the members
/// are found in the process table, which spares the shim; without one nothing is killed.
fn kill_group_members(child: Workload, ended: &mut Option<Ended>) {
    if let Some(group) = child.group {
        for _ in 0..1000 {
            let members = process_tree::group_members(group);
            if members.is_empty() {
                break;
            }
            for member in members {
                let _ = process_tree::send_signal(member, Signal::SIGKILL);
            }
            let _ = reap(child.pid, ended);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    // A child that died since the last reap, such as an orphan the shim adopted, is a zombie
    // that the table leaves out, and is reaped before the shim exits.
    let _ = reap(child.pid, ended);
}

/// Stops every descendant and every member of the command's group: `stop_signal`, unless a
/// supervisor without the lifecycle channel already delivered it within `grace` at
/// `stop_signalled`, then SIGKILL after `grace`, until none is left.
///
/// Every process seen is remembered with its group: a process whose parent exits is
/// re-parented away from the shim on macOS, where only its recorded identity and group still
/// reach it.
/// Without a process table, as in a PID namespace whose `/proc` is the host's, the stop goes
/// to the command's group as a whole, see [`stop_group`].
///
/// The caller has watched its signals: a command that shares the group the shim leads has the
/// group's signal reach the shim too.
fn clean_up(
    stop_signal: Signal,
    grace: Duration,
    stop_signalled: Option<Instant>,
    child: Workload,
    ended: &mut Option<Ended>,
) {
    let Some(own) = process_tree::stamp(std::process::id()) else {
        stop_group(child, stop_signal, grace, stop_signalled, ended);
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

    // Graceful pass: one signal to each descendant and each other member of the command's group
    // that one process table read finds, which lists each process once.
    // A stop older than the grace period was not the supervisor's last word, as an
    // interrupt typed into the terminal is not.
    let deadline = match stop_signalled {
        Some(signalled) if signalled.elapsed() < grace => signalled + grace,
        _ => {
            let targets =
                process_tree::expand_survivors(&[own], &child.group.into_iter().collect())
                    .into_iter()
                    .filter(|target| target.stamp.pid != own.pid)
                    .collect::<Vec<_>>();
            // Nothing found means the process table could not be read, or nothing is left;
            // the group signal then reaches what it can, the shim at worst when the command
            // shares its group, which only observes its copy.
            if targets.is_empty()
                && let Some(group) = child.group.and_then(|group| i32::try_from(group).ok())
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
        let _ = reap(child.pid, ended);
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
        // The command's group is scanned too, for members whose parent already exited; the
        // shim itself is the one member spared, when the command shares its group.
        let groups = retained
            .iter()
            .filter_map(|descendant| descendant.process_group)
            .chain(child.group)
            .collect();
        let survivors = process_tree::expand_survivors(&stamps, &groups)
            .into_iter()
            .filter(|survivor| survivor.stamp.pid != own.pid)
            .collect::<Vec<_>>();
        if survivors.is_empty() && !reap(child.pid, ended) {
            return;
        }
        for survivor in survivors {
            let _ = process_tree::send_signal(survivor.stamp, Signal::SIGKILL);
        }
        let _ = reap(child.pid, ended);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Stops the command's processes without a process table: `stop_signal` to the command's group,
/// unless a supervisor without the lifecycle channel already delivered it within `grace` at
/// `stop_signalled`, then SIGKILL to the group once `grace` is over and a child is left.
///
/// A command in a group of its own takes the group's SIGKILL alone.
/// One that shares the group the shim leads takes the shim with it, as the supervisor's group
/// kill does.
/// A command without a group of its own or of the shim's reaches only the command itself.
/// On Linux the shim is a subreaper, so having no child left means that no descendant is
/// left; on macOS a group member re-parented away is spared once the shim has no child.
fn stop_group(
    child: Workload,
    stop_signal: Signal,
    grace: Duration,
    stop_signalled: Option<Instant>,
    ended: &mut Option<Ended>,
) {
    let group = child.group.and_then(|group| i32::try_from(group).ok());
    let signal = |signal: Signal, ended: &Option<Ended>| match (group, child.pid) {
        (Some(group), _) => {
            let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group), signal);
        }
        // The command's pid names it until it is reaped.
        (None, Some(pid)) if ended.is_none() => {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid.as_raw_nonzero().get()),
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
        if !reap(child.pid, ended) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if reap(child.pid, ended) {
        signal(Signal::SIGKILL, ended);
    }
    // A shim that signalled only its command, or whose group kill failed, reaps what it can
    // before it exits.
    for _ in 0..100 {
        if !reap(child.pid, ended) {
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
                diagnose!("micromux shim: cannot become a subreaper: {err}");
            }
        }
    }
    _ => {
        /// Does nothing, since macOS has no subreaper: a descendant orphaned before the stop
        /// escapes.
        fn become_subreaper() {}
    }
}
