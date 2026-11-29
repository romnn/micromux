//! Cleaning up service process trees when the supervisor itself dies.
//!
//! A supervisor killed with SIGKILL runs no cleanup, and its services' processes would live on.
//! When containment is enabled, every service and healthcheck command runs under a small shim,
//! this same binary invoked as `micromux __shim`, which starts the command as its child and owns
//! its stop:
//!
//! - It reports over its lifecycle channel whether it started the command, so a command it
//!   cannot run fails to start, as it does without the shim.
//! - It stops the command's processes once the supervisor asks for it over that channel, once the
//!   supervisor is gone, or once its terminal hung up: it sends the service's stop signal once to
//!   each process, waits up to the grace period, then SIGKILLs whatever is left, and exits.
//!   A later one of these causes changes nothing about that stop.
//! - It learns that the supervisor is gone from the channel's end of file, and from a parent
//!   other than the supervisor, which it checks before starting the command and every
//!   `POLL_INTERVAL` afterwards.
//!   A dying supervisor closes the channel and the terminal before the kernel re-parents the
//!   shim, and the hangup signal that reaches the shim as session leader starts the stop at once.
//! - On Linux it is a child subreaper, so descendants that detach into their own session (as
//!   task runners such as turborepo do) are re-parented to it and stay reachable.
//!   macOS has no subreaper: a process orphaned before the stop escapes, so cleanup there is best
//!   effort.
//!
//! The supervisor sends a contained service no stop signal itself, so the shim never has to work
//! out whether a signal it received was the stop.
//! A terminal-generated signal reaches the foreground group directly.
//! Only a signal another process sends to the shim, the pid Micromux shows for the service, is
//! forwarded to the command.
//! When the command exits on its own, the shim exits with the same status.
//!
//! A shim started without the channel serves a supervisor from before it, which on macOS can
//! start a newer shim after an upgrade, since it runs the shim from its binary's path.
//! Such a supervisor signals the process group and sweeps escaped descendants itself, so the shim
//! takes the supervisor's stop signal as the stop having started, and stops the processes itself
//! only once the supervisor is gone.
//!
//! The shim first closes every fd from 3 up that it inherited, but its end of the channel, so
//! neither it nor its commands hold an fd the supervisor leaked, see [`crate::child_process`].
//!
//! A service with a `cleanup` command also hands that command to its shim, which runs it once
//! it has stopped the service's processes after the supervisor died.
//! While the supervisor lives, the supervisor runs every cleanup through a second, cleanup-only
//! shim (`--cleanup-only`).
//! That shim starts as soon as a run's process exited, waits for the supervisor's go on its
//! stdin, and finishes the cleanup even if the supervisor dies meanwhile, since a closed stdin
//! means go as well.
//! Either shim holds the cleanup lock while it cleans up, so a restarted session can wait for it
//! (see [`crate::wait_for_previous_cleanups`]).
//!
//! For a service that needs a shared resource, the supervisor locks the resource's fence shared
//! for the whole run, and the service shim locks it too (`--fence`) for as long as it runs,
//! before it first checks the supervisor, so it never starts the command once a dead
//! supervisor's resource passed on.
//! The cleanup-only shim inherits the supervisor's locked fence as its stdout, so the lock
//! holds until the cleanup ended even when the supervisor dies first.
//! The handoff contract is in the reservation store's documentation.
//!
//! What stays outside: a process that detaches in the milliseconds between a forced stop's last
//! process walk and its group kill, if the supervisor dies right then, and descendants that a
//! probe detached before it ended.
//! Where the process table cannot be read, as in a PID namespace whose `/proc` is the host's, the
//! shim's stop reaches only its own process group.
//! Its forced step then kills the shim's whole group, the shim included, so a cleanup after it
//! does not run.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

cfg_select! {
    unix => {
        mod lifecycle;
    }
    _ => {
        mod lifecycle_unsupported;
        use lifecycle_unsupported as lifecycle;
    }
}

pub(crate) use lifecycle::{PendingStart, StopHandle};

/// The hidden subcommand the shim runs as.
pub const SHIM_COMMAND: &str = "__shim";

/// How often the shim checks whether the supervisor still lives.
#[cfg(unix)]
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long a shim without the lifecycle channel whose terminal hung up waits for its supervisor
/// to exit before it concludes that a live supervisor hung up the terminal to stop the service.
#[cfg(unix)]
const SUPERVISOR_EXIT_WAIT: Duration = Duration::from_secs(2);

/// How often a cleanup's shim checks whether the cleanup exited.
#[cfg(unix)]
const CLEANUP_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Exit status of a shim whose command could not be started, as a shell reports it.
#[cfg(unix)]
const EXIT_CANNOT_RUN: i32 = 127;

/// Prefix of the environment variables that carry the command's argv, one per element, numbered
/// from zero.
///
/// The command stays out of the shim's own argv, so a `pkill -f` pattern that matches the command
/// does not match the shim too, which would forward the same signal to the command a second time.
const COMMAND_VARIABLE_PREFIX: &str = "MICROMUX_SHIM_ARG_";

/// Prefix of the environment variables that carry a service's cleanup command to its shim, like
/// [`COMMAND_VARIABLE_PREFIX`] does the command itself.
const CLEANUP_VARIABLE_PREFIX: &str = "MICROMUX_SHIM_CLEANUP_";

/// Exit status of a shim invoked with arguments it does not understand.
#[cfg(unix)]
const EXIT_USAGE: i32 = 2;

static SHIM: OnceLock<PathBuf> = OnceLock::new();

/// Runs every service and healthcheck command started from now on under the shim at
/// `executable`, which must run [`run_shim`] when invoked with [`SHIM_COMMAND`].
///
/// Only the first call takes effect.
/// Has no effect on platforms without a shim.
pub fn enable(executable: PathBuf) {
    if cfg!(unix) {
        let _ = SHIM.set(executable);
    }
}

/// How the shim stops a command's processes once the supervisor is gone: the owning service's
/// `stop_signal` and `stop_grace_period`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StopPolicy {
    pub(crate) signal: crate::spec::StopSignal,
    pub(crate) grace: Duration,
}

impl Default for StopPolicy {
    fn default() -> Self {
        Self {
            signal: crate::spec::StopSignal::default(),
            grace: crate::spec::DEFAULT_STOP_GRACE_PERIOD,
        }
    }
}

/// How to start a command under the shim: the shim's program and argv, and the environment
/// variables that carry the command.
#[derive(Debug)]
pub(crate) struct Wrapped {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<OsString>,
    pub(crate) env: Vec<(String, OsString)>,
}

impl Wrapped {
    /// Returns the command that starts the shim with its argv; the caller adds the environment,
    /// then [`Self::env`].
    ///
    /// It has no fork hook, unless the `mark-fds-on-every-spawn` feature asks for one, since the
    /// shim closes the fds it inherited itself, see [`crate::child_process`].
    pub(crate) fn command(&self) -> std::process::Command {
        let mut command = if cfg!(feature = "mark-fds-on-every-spawn") {
            crate::child_process::command(&self.program)
        } else {
            std::process::Command::new(&self.program)
        };
        command.args(&self.args);
        command
    }
}

/// A command to start under the shim, and the supervisor's side of its lifecycle channel.
#[derive(Debug)]
pub(crate) struct Contained {
    pub(crate) shim: Wrapped,
    /// The channel, whose shim's end the launch passes to the shim; once the shim is spawned,
    /// [`PendingStart::wait`] reports whether it started the command.
    pub(crate) start: PendingStart,
}

/// How to run `program` with `args` under the shim, or `None` when containment is off.
///
/// `cleanup` is the service's cleanup, which the shim runs itself should the supervisor die;
/// probes have none.
/// `fence` is the fence of the resource the service needs, which the shim locks shared while it
/// runs.
///
/// # Errors
///
/// Returns an error when the lifecycle channel cannot be created.
pub(crate) fn wrap(
    program: &Path,
    args: &[String],
    stop: StopPolicy,
    cleanup: Option<&crate::spec::CleanupSpec>,
    fence: Option<&Path>,
) -> std::io::Result<Option<Contained>> {
    let Some(shim) = SHIM.get() else {
        return Ok(None);
    };
    let start = PendingStart::new()?;
    let mut shim = under(shim, program, args, stop, cleanup, fence);
    shim.args.extend(start.shim_args());
    Ok(Some(Contained { shim, start }))
}

/// How to run `cleanup` under a cleanup-only shim, or `None` when containment is off.
///
/// The shim starts the cleanup once it reads a byte from its stdin or the stdin closes, and
/// enforces the cleanup's timeout itself.
/// For a service that needs a resource, the supervisor passes the locked fence as the shim's
/// stdout, see [`crate::cleanup::CleanupTask`].
pub(crate) fn wrap_cleanup(
    cleanup: &crate::spec::CleanupSpec,
    stop_signal: crate::spec::StopSignal,
) -> Option<Wrapped> {
    SHIM.get()
        .map(|shim| cleanup_under(shim, cleanup, stop_signal))
}

/// The command line that runs `cleanup` under a cleanup-only shim at `shim`.
fn cleanup_under(
    shim: &Path,
    cleanup: &crate::spec::CleanupSpec,
    stop_signal: crate::spec::StopSignal,
) -> Wrapped {
    let args = [
        SHIM_COMMAND,
        "--cleanup-only",
        "--stop-signal",
        stop_signal_name(stop_signal),
    ]
    .into_iter()
    .map(OsString::from)
    .chain(cleanup_flags(cleanup))
    .collect();
    Wrapped {
        program: shim.to_path_buf(),
        args,
        env: carriers(
            COMMAND_VARIABLE_PREFIX,
            cleanup.command.iter().map(OsString::from),
        ),
    }
}

/// The command line that runs `program` with `args` under the shim at `shim`.
fn under(
    shim: &Path,
    program: &Path,
    args: &[String],
    StopPolicy {
        signal: stop_signal,
        grace,
    }: StopPolicy,
    cleanup: Option<&crate::spec::CleanupSpec>,
    fence: Option<&Path>,
) -> Wrapped {
    let mut shim_args: Vec<OsString> = vec![
        SHIM_COMMAND.into(),
        "--supervisor-pid".into(),
        std::process::id().to_string().into(),
        "--stop-signal".into(),
        stop_signal_name(stop_signal).into(),
        "--grace-ms".into(),
        grace.as_millis().to_string().into(),
    ];
    let mut env = carriers(
        COMMAND_VARIABLE_PREFIX,
        std::iter::once(program.as_os_str().to_owned()).chain(args.iter().map(OsString::from)),
    );
    if let Some(cleanup) = cleanup {
        shim_args.extend(cleanup_flags(cleanup));
        env.extend(carriers(
            CLEANUP_VARIABLE_PREFIX,
            cleanup.command.iter().map(OsString::from),
        ));
    }
    shim_args.extend(fence_flags(fence));
    Wrapped {
        program: shim.to_path_buf(),
        args: shim_args,
        env,
    }
}

/// The shim flags that describe how to run `cleanup`, apart from its command.
fn cleanup_flags(cleanup: &crate::spec::CleanupSpec) -> Vec<OsString> {
    let mut flags: Vec<OsString> = vec![
        "--cleanup-timeout-ms".into(),
        cleanup.timeout.as_millis().to_string().into(),
    ];
    if let Some(files) = &cleanup.files {
        flags.extend([
            "--cleanup-log".into(),
            files.log.clone().into_os_string(),
            "--cleanup-lock".into(),
            files.lock.clone().into_os_string(),
        ]);
    }
    flags
}

/// The shim flag that names a resource's fence.
fn fence_flags(fence: Option<&Path>) -> Vec<OsString> {
    fence
        .map(|fence| vec!["--fence".into(), fence.as_os_str().to_owned()])
        .unwrap_or_default()
}

/// The variables that carry `argv`, one per element, named `prefix` plus its position.
fn carriers(prefix: &str, argv: impl Iterator<Item = OsString>) -> Vec<(String, OsString)> {
    argv.enumerate()
        .map(|(index, arg)| (format!("{prefix}{index}"), arg))
        .collect()
}

fn stop_signal_name(signal: crate::spec::StopSignal) -> &'static str {
    use crate::spec::StopSignal;
    match signal {
        StopSignal::Term => "TERM",
        StopSignal::Int => "INT",
        StopSignal::Hup => "HUP",
        StopSignal::Quit => "QUIT",
        StopSignal::Usr1 => "USR1",
        StopSignal::Usr2 => "USR2",
    }
}

/// Runs the shim with the arguments that follow [`SHIM_COMMAND`] and returns its exit status.
///
/// Call it before starting an async runtime or anything else: the shim is meant to stay a small,
/// single-purpose process.
///
/// It first closes every fd from 3 up, which the supervisor may have leaked into it, and runs
/// nothing if it cannot.
/// The one fd it keeps is its end of the lifecycle channel, which `--lifecycle-fd` names and which
/// the shim then owns.
///
/// # Safety
///
/// The caller must be the process's dedicated shim entry: no other thread runs, and nothing in
/// the process, `args` included, owns an fd from 3 up.
/// Code a dynamic loader runs before `main` is outside that guarantee: a library a service's
/// environment preloads, through `LD_PRELOAD` for example, may own an fd the shim closes.
/// The static musl release runs no such code.
#[cfg(unix)]
#[must_use]
#[expect(
    unsafe_code,
    reason = "the shim closes fds it does not own, which only its process's entry can vouch for"
)]
pub unsafe fn run_shim(args: impl Iterator<Item = OsString>) -> i32 {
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
                    let adopted = unsafe { lifecycle::ShimEnd::adopt(fd) };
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
            shim::run(&args, lifecycle)
        }
        Ok(Invocation::CleanupOnly(args)) => shim::run_cleanup_only(&args),
        Err(message) => {
            eprintln!("micromux shim: {message}");
            EXIT_USAGE
        }
    }
}

/// The shim only exists on Unix.
///
/// # Safety
///
/// None here; it is `unsafe` only to match the Unix shim, whose caller vouches for its fd table.
#[cfg(not(unix))]
#[must_use]
#[expect(
    unsafe_code,
    reason = "the same signature as the Unix shim, so its one caller compiles on every platform"
)]
pub unsafe fn run_shim(_args: impl Iterator<Item = OsString>) -> i32 {
    eprintln!("micromux shim: not supported on this platform");
    2
}

/// What a shim invocation asks for.
#[cfg(unix)]
#[derive(Debug)]
enum Invocation {
    /// Run a service or probe command and clean up after it should the supervisor die.
    Supervise(ShimArgs),
    /// Run a service's cleanup after one of its processes exited.
    CleanupOnly(CleanupOnlyArgs),
}

#[cfg(unix)]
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

#[cfg(unix)]
#[derive(Debug)]
struct CleanupOnlyArgs {
    stop_signal: nix::sys::signal::Signal,
    cleanup: Cleanup,
    /// The variables that carried the command, which the command does not inherit.
    carriers: Vec<OsString>,
}

/// A cleanup command and how to run it.
#[cfg(unix)]
#[derive(Debug)]
struct Cleanup {
    /// The program and its arguments; never empty.
    command: Vec<OsString>,
    timeout: Duration,
    log: Option<PathBuf>,
    lock: Option<PathBuf>,
}

#[cfg(unix)]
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

#[cfg(unix)]
fn value(args: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<OsString, String> {
    args.next().ok_or_else(|| format!("{flag} needs a value"))
}

#[cfg(unix)]
fn text(args: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<String, String> {
    value(args, flag)?
        .into_string()
        .map_err(|_| format!("{flag} needs a UTF-8 value"))
}

#[cfg(unix)]
fn number<T: std::str::FromStr<Err: std::fmt::Display>>(
    args: &mut impl Iterator<Item = OsString>,
    flag: &str,
) -> Result<T, String> {
    text(args, flag)?
        .parse()
        .map_err(|err| format!("{flag}: {err}"))
}

/// The values of the variables named `prefix` plus a number, in order, and the variables' names.
#[cfg(unix)]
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

#[cfg(unix)]
mod shim {
    use std::ffi::OsString;
    use std::fs::File;
    use std::io::{IsTerminal as _, Read as _, Write as _};
    use std::os::fd::{AsFd as _, BorrowedFd};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use nix::sys::signal::Signal;
    use rustix::process::{Pid, WaitOptions, WaitStatus};

    use super::lifecycle::ShimEnd;
    use super::{
        CLEANUP_POLL_INTERVAL, Cleanup, CleanupOnlyArgs, EXIT_CANNOT_RUN, POLL_INTERVAL,
        SUPERVISOR_EXIT_WAIT, ShimArgs,
    };
    use crate::cleanup::{CLEANUP_STOP_GRACE, EXIT_TIMED_OUT, Ending};
    use crate::process_tree::{self, Descendant};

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
    pub(super) fn run(args: &ShimArgs, lifecycle: Option<ShimEnd>) -> i32 {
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
        #[cfg(target_os = "linux")]
        if let Err(err) = rustix::process::set_child_subreaper(Some(rustix::process::getpid())) {
            eprintln!("micromux shim: cannot become a subreaper: {err}");
        }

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
    pub(super) fn run_cleanup_only(args: &CleanupOnlyArgs) -> i32 {
        // A fenced cleanup's stdout is the locked fence, held until this shim exits; nothing
        // writes to it, and the cleanup command gets the log as its stdout instead.
        // Adopt the cleanup's orphans, so a timeout still reaches what it detached.
        #[cfg(target_os = "linux")]
        if let Err(err) = rustix::process::set_child_subreaper(Some(rustix::process::getpid())) {
            eprintln!("micromux shim: cannot become a subreaper: {err}");
        }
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
    fn wait_for_cleanup(
        child: Option<Pid>,
        timeout: Duration,
        stop_signal: Signal,
    ) -> (Ending, i32) {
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
        rustix::process::getppid().is_some_and(|parent| {
            u32::try_from(parent.as_raw_nonzero().get()).ok() == Some(supervisor)
        })
    }

    /// Whether the terminal `fd` has been hung up, which closing a PTY's master does.
    ///
    /// The hangup is asked for explicitly: macOS reports only the events a poll requests.
    pub(super) fn hung_up(fd: BorrowedFd<'_>) -> bool {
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
                let targets =
                    process_tree::expand_survivors(&[own], &own_group.into_iter().collect())
                        .into_iter()
                        .filter(|target| target.stamp.pid != own.pid)
                        .collect::<Vec<_>>();
                // Nothing found means the process table could not be read, or nothing is left;
                // the group signal then reaches what it can, the shim at worst, which only
                // observes its copy.
                if targets.is_empty()
                    && let Some(group) = own_group.and_then(|group| i32::try_from(group).ok())
                {
                    let _ =
                        nix::sys::signal::killpg(nix::unistd::Pid::from_raw(group), stop_signal);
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
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use similar_asserts::assert_eq;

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
        assert!(!shim::hung_up(pty.slave.as_fd()));
        drop(pty.master);
        assert!(shim::hung_up(pty.slave.as_fd()));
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
}
