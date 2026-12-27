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
//! - It keeps the command unreaped until it last signals or scans the command's process group,
//!   so the group's number names no other group meanwhile.
//!   It scans no group that a descendant was seen in, whose number nothing keeps.
//!
//! The supervisor sends a contained service no stop signal itself, so the shim never has to work
//! out whether a signal it received was the stop.
//! A terminal-generated signal reaches the foreground group directly.
//! Only a signal another process sends to the shim, the pid Micromux shows for the service, is
//! forwarded to the command, and only until its stop is due.
//! When the command exits on its own, the shim kills what the command left in its process group at
//! once, as the owner of a direct run does, and exits with the command's status; what moved to a
//! session of its own is left alone.
//!
//! A probe's shim runs without a terminal, and its probe gets no grace period.
//! The probe's task stops it by closing its end of the channel, on a cancellation, a timeout or a
//! failed start, and waits until the shim stopped the probe's processes, those outside the
//! probe's group included, and exited.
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
//! A service with a `cleanup` command hands that command to its shim, and the supervisor offers
//! the shim the cleanup over the lifecycle channel before the shim starts.
//! A shim that accepts owns the cleanup from the command's start on, so the cleanup has exactly
//! one owner whatever happens to the supervisor or the run's task:
//!
//! - Before it starts the command, it takes the cleanup lock, which a restarted session waits
//!   for (see [`crate::wait_for_previous_cleanups`]); a shim that cannot take it starts nothing.
//! - It runs the command in a process group of its own, which on the terminal is the foreground
//!   group, so no stop of the command signals the shim.
//!   A `Ctrl-Z` typed into the terminal suspends that group, unlike the shim's orphaned one, and
//!   a restart of the service recovers it.
//! - Once the command's processes are gone, stopped or on their own, it reports their end and
//!   waits until the supervisor ends its requests by shutting its end down for writing, which it
//!   does once the run's probe ended; a closed channel ends them too.
//!   Then it runs the cleanup in a session of its own, without the service's terminal, frames the
//!   cleanup's log, and reports how the cleanup ended, before it lets go of the lock.
//!
//! A shim offered nothing, as by a supervisor from before the offer, runs the cleanup only once
//! it stopped the service's processes after the supervisor died.
//! Such a supervisor runs the cleanup of a live run through a second, cleanup-only shim
//! (`--cleanup-only`), as a newer supervisor does for a shim from before the offer, which reports
//! a start without the cleanup.
//! The cleanup-only shim starts as soon as a run's process exited, and waits for its stdin to
//! close, which the supervisor does to say go, and which a supervisor or a run's task that is gone
//! does as well, so it finishes the cleanup whatever happens to them.
//! It holds the cleanup lock while it cleans up, as the service shim does after its supervisor
//! died.
//! A shim from before the lifecycle channel rejects the channel's flag and starts nothing, which
//! fails the launch for good: an end of file alone cannot tell that the command did not run.
//!
//! For a service that needs a shared resource, the supervisor locks the resource's fence shared
//! for the whole run, and the service shim locks it too (`--fence`) for as long as it runs,
//! before it first checks the supervisor, so it never starts the command once a dead
//! supervisor's resource passed on.
//! A shim that owns the cleanup runs until the cleanup ended.
//! The cleanup-only shim inherits the supervisor's locked fence as its stdout instead, so the
//! lock holds until the cleanup ended even when the supervisor dies first.
//! The handoff contract is in the reservation store's documentation.
//!
//! What stays outside: a process that detaches in the milliseconds between a forced stop's last
//! process walk and its group kill, if the supervisor dies right then.
//! Where the process table cannot be read, as in a PID namespace whose `/proc` is the host's, the
//! shim's stop reaches only the command's process group.
//! A command in a group of its own then keeps that group to the end of the grace period, however
//! early it exits, since the shim cannot tell whether a member is left while it keeps the command
//! unreaped.
//! For a command that shares the shim's group, as without an offer, its forced step then kills
//! the shim too, so a cleanup after it does not run.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

cfg_select! {
    unix => {
        mod lifecycle;
        mod shim;
    }
    _ => {
        mod unsupported;
        use unsupported as lifecycle;
        use unsupported as shim;
    }
}

pub(crate) use lifecycle::{Lifecycle, PendingStart};
/// The shim's end of the lifecycle channel, through which the run's tests stand in for a shim.
#[cfg(all(test, unix))]
pub(crate) use lifecycle::{Request, ShimEnd};

/// What the owner of a run's processes reports: the shim of a contained launch over its lifecycle
/// channel, beyond a failed start, or the thread that owns a direct launch's process, all but the
/// start.
#[cfg_attr(
    not(unix),
    expect(
        dead_code,
        reason = "only Unix launches are contained, whose shims report their start"
    )
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Report {
    /// The shim started the command.
    ///
    /// `owns_cleanup` says that it accepted the supervisor's offer: it runs the service's cleanup
    /// itself, and reports the rest of this list.
    Started { owns_cleanup: bool },
    /// The service's processes are gone, with this exit code; the owner waits for the end of the
    /// run's requests before it runs the cleanup.
    ServiceEnded { exit_code: i32 },
    /// The cleanup's log holds its header, `header_len` bytes long, which the cleanup's output
    /// follows.
    LogReady { header_len: u64 },
    /// The cleanup ended.
    CleanupEnded(crate::cleanup::CleanupOutcome),
}

/// The hidden subcommand the shim runs as.
pub const SHIM_COMMAND: &str = "__shim";

/// Prefix of the environment variables that carry the command's argv, one per element, numbered
/// from zero.
///
/// The command stays out of the shim's own argv, so a `pkill -f` pattern that matches the command
/// does not match the shim too, which would forward the same signal to the command a second time.
const COMMAND_VARIABLE_PREFIX: &str = "MICROMUX_SHIM_ARG_";

/// Prefix of the environment variables that carry a service's cleanup command to its shim, like
/// [`COMMAND_VARIABLE_PREFIX`] does the command itself.
const CLEANUP_VARIABLE_PREFIX: &str = "MICROMUX_SHIM_CLEANUP_";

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
    #[cfg_attr(
        not(unix),
        expect(
            dead_code,
            reason = "only Unix launches a probe's or a cleanup's shim, which this command starts"
        )
    )]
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

/// The shim that launches commands, or `None` when containment is off.
pub(crate) fn executable() -> Option<&'static Path> {
    SHIM.get().map(PathBuf::as_path)
}

/// How to run `program` with `args` under the shim, which gets its end of `start`.
///
/// `cleanup` is the service's cleanup, which the shim runs itself once the supervisor offered it
/// over `start`, or should the supervisor die; probes have none.
/// `fence` is the fence of the resource the service needs, which the shim locks shared while it
/// runs.
pub(crate) fn wrap(
    program: &Path,
    args: &[String],
    stop: StopPolicy,
    cleanup: Option<&crate::spec::CleanupSpec>,
    fence: Option<&Path>,
    start: &PendingStart,
) -> Wrapped {
    let mut shim = under(start.executable(), program, args, stop, cleanup, fence);
    shim.args.extend(start.shim_args());
    shim
}

/// How to run `cleanup` under a cleanup-only shim at `shim`, the shim of the run it follows.
///
/// The shim starts the cleanup once it reads a byte from its stdin or the stdin closes, and
/// enforces the cleanup's timeout itself.
/// For a service that needs a resource, the supervisor passes the locked fence as the shim's
/// stdout, see [`crate::cleanup::CleanupTask`].
pub(crate) fn wrap_cleanup(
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
/// Only Unix has a shim: elsewhere it reports that and returns the usage error status, 2.
///
/// # Safety
///
/// The caller must be the process's dedicated shim entry: no other thread runs, and nothing in
/// the process, `args` included, owns an fd from 3 up.
/// Code a dynamic loader runs before `main` is outside that guarantee: a library a service's
/// environment preloads, through `LD_PRELOAD` for example, may own an fd the shim closes.
/// The static musl release runs no such code.
#[must_use]
#[expect(
    unsafe_code,
    reason = "the shim closes fds it does not own, which only its process's entry can vouch for"
)]
pub unsafe fn run_shim(args: impl Iterator<Item = OsString>) -> i32 {
    #[expect(
        unsafe_code,
        reason = "the caller makes the guarantees the shim's entry needs"
    )]
    unsafe {
        shim::run_shim(args)
    }
}
