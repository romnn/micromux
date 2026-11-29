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
        mod shim;
    }
    _ => {
        mod unsupported;
        use unsupported as lifecycle;
        use unsupported as shim;
    }
}

pub(crate) use lifecycle::{PendingStart, StopHandle};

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
