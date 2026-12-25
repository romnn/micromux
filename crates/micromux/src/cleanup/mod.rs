//! Running a service's `cleanup` command after each of its processes exits.
//!
//! A run's cleanup runs after the process exited and before the run is reported as exited, so a
//! restart or a shutdown waits for it.
//! Under containment the service's shim owns the cleanup from the command's start on: it runs the
//! cleanup once the service's processes are gone, whether the supervisor still lives or not, and
//! reports how it ended (see [`crate::containment`]).
//! A shim from before that leaves the cleanup of a live supervisor's run to the supervisor, which
//! runs it under a cleanup-only shim that keeps running when the supervisor dies.
//! Without containment, the thread that owns the run's process runs the command itself, see
//! [`Cleanup::run`], which neither a shutdown that stops waiting for the run nor the end of the
//! session's runtime cuts short.
//!
//! Each service with a cleanup keeps two files in the user's state directory:
//!
//! - `<service>.log` holds the output of the latest cleanup, framed by a header and a footer
//!   line; the supervisor also mirrors it into the run's log as `[cleanup]` lines.
//! - `<service>.lock` is held exclusively while a cleanup runs under containment, by a shim that
//!   owns the cleanup from before its command starts, so a restarted session can wait for a
//!   cleanup the previous session left to its shims.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::child_process::OwnedChild;
use crate::model::RunSink;
use crate::scheduler::{LogUpdateKind, OutputStream, ServiceID};
use crate::service::SpawnWorkingDirectory;
use crate::spec::{CleanupFiles, CleanupSpec, StopSignal};

cfg_select! {
    unix => {
        mod unix;
        use unix as platform;
        pub(crate) use unix::{lock, record_deadline, try_lock};
    }
    windows => {
        mod windows;
        use windows as platform;
    }
}

/// How long a timed-out cleanup's processes get between the stop signal and `SIGKILL`.
pub(crate) const CLEANUP_STOP_GRACE: Duration = Duration::from_secs(5);

/// Exit status of a cleanup-only shim whose cleanup ran past its timeout, as `timeout(1)`
/// reports one.
pub(crate) const EXIT_TIMED_OUT: i32 = 124;

/// How often the supervisor mirrors new cleanup output into the run's log.
const TAIL_INTERVAL: Duration = Duration::from_millis(200);

/// How often a cleanup's owner checks whether a directly run cleanup exited.
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Slack the supervisor allows a cleanup-only shim beyond its own timeout and stop grace before
/// it kills the shim's process group.
const SHIM_SLACK: Duration = Duration::from_secs(5);

/// How long a killed cleanup-only shim may take to be reaped.
const KILL_WAIT: Duration = Duration::from_secs(1);

/// How often a starting session checks whether a previous session's cleanup released its lock.
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// How the line a starting session prints while it waits for a previous session's cleanups
/// begins, for a process that only sees the session's stderr, such as the one that started it.
pub const WAITING_FOR_PREVIOUS_CLEANUP: &str = "waiting for the cleanup of";

/// Longest partial line kept while waiting for its newline.
const LINE_MAX_BYTES: usize = 16 * 1024;

/// Where the cleanup files of a session's services live.
///
/// `config_path` is the canonical path of the session's config file, or its config directory
/// when it was not loaded from a file.
/// Returns `None` when the user has no state directory.
#[must_use]
pub fn cleanup_state_directory(config_path: &Path) -> Option<PathBuf> {
    crate::session::user_state_directory().map(|state| cleanup_directory_in(&state, config_path))
}

/// Where the cleanup files of a session's services live inside `state_directory`, the directory
/// [`crate::STATE_DIR_VARIABLE`] names for an isolated session.
#[must_use]
pub fn cleanup_directory_in(state_directory: &Path, config_path: &Path) -> PathBuf {
    state_directory
        .join("cleanup")
        .join(crate::session::config_path_key(config_path))
}

/// The path that keys a config's cleanup files.
pub(crate) fn config_key_path<F>(config_file: &crate::ConfigFile<F>) -> &Path {
    config_file
        .config_path
        .as_deref()
        .unwrap_or(&config_file.config_dir)
}

/// The cleanup files of `service_id` in `directory`.
///
/// Service ids are valid file names, so they need no escaping.
pub(crate) fn files_in(directory: &Path, service_id: &str) -> CleanupFiles {
    CleanupFiles {
        log: directory.join(format!("{service_id}.log")),
        lock: directory.join(format!("{service_id}.lock")),
    }
}

/// Opens a cleanup lock file, creating it and its private directory when missing.
#[cfg(any(unix, test))]
fn open_lock(path: &Path) -> std::io::Result<File> {
    if let Some(directory) = path.parent() {
        crate::session::create_private_dir(directory)?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

/// How long a shim may hold a cleanup lock beyond the stop and cleanup it holds it for: the
/// cleanup's stop grace, the supervisor's slack, and the reaping.
pub(crate) const CLEANUP_LOCK_SLACK: Duration = CLEANUP_STOP_GRACE
    .saturating_add(SHIM_SLACK)
    .saturating_add(KILL_WAIT);

/// Opens a cleanup log for writing, creating it and its private directory when missing.
///
/// With `truncate` the previous cleanup's output is dropped; otherwise writes append.
///
/// # Errors
///
/// Returns an error when the directory or the file cannot be created or opened.
pub(crate) fn open_log(path: &Path, truncate: bool) -> std::io::Result<File> {
    if let Some(directory) = path.parent() {
        crate::session::create_private_dir(directory)?;
    }
    let mut options = OpenOptions::new();
    options.create(true);
    if truncate {
        options.write(true).truncate(true);
    } else {
        options.append(true);
    }
    options.open(path)
}

/// The line that opens a cleanup's log: which run it follows, when it started, and what it runs.
///
/// `run_generation` is `None` for a cleanup a service shim runs after the supervisor died.
pub(crate) fn header(run_generation: Option<u64>, command: &[impl AsRef<OsStr>]) -> String {
    let after = run_generation.map_or_else(
        || "after micromux exited".to_string(),
        |generation| format!("after run {generation}"),
    );
    format!(
        "micromux: cleanup {after}, started {}: {}",
        humantime::format_rfc3339_seconds(std::time::SystemTime::now()),
        crate::shell_join(command)
    )
}

/// How a cleanup command ended, for the footer of its log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ending {
    /// It exited with this status.
    Exited(i32),
    /// A signal killed it.
    Signaled(String),
    /// It ran past this timeout and was stopped.
    TimedOut(Duration),
    /// It could not be started.
    CannotRun(String),
}

/// The line that closes a cleanup's log.
pub(crate) fn footer(ending: &Ending) -> String {
    match ending {
        Ending::Exited(code) => format!("micromux: cleanup exited with {code}"),
        Ending::Signaled(signal) => format!("micromux: cleanup killed by {signal}"),
        Ending::TimedOut(timeout) => format!(
            "micromux: cleanup timed out after {}",
            humantime::format_duration(*timeout)
        ),
        Ending::CannotRun(error) => format!("micromux: cannot run the cleanup: {error}"),
    }
}

/// Appends `line` to the cleanup log at `path`, which a failure leaves without it.
fn append_line(path: &Path, line: &str) {
    if let Err(err) = open_log(path, false).and_then(|mut log| writeln!(log, "{line}")) {
        tracing::warn!(?err, path = %path.display(), "cannot write the cleanup log");
    }
}

/// Why [`wait_for_previous_cleanups`] stopped before every previous cleanup finished.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CleanupWaitError {
    /// The wait was cancelled, such as by an interrupt.
    #[error("cancelled while waiting for a previous session's cleanup")]
    Cancelled,
    /// A previous cleanup still ran when the wait's bound ran out.
    #[error(
        "the cleanup of {} from the previous session did not finish within {}; check its log \
         in {} and start this session again once it is done",
        services.join(", "),
        humantime::format_duration(*bound),
        directory.display()
    )]
    TimedOut {
        /// The services whose cleanups still ran.
        services: Vec<ServiceID>,
        /// How long the session waited.
        bound: Duration,
        /// The directory holding the cleanups' logs.
        directory: PathBuf,
    },
}

/// What a starting session waits for while a previous session's cleanups still run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviousCleanupWait {
    /// The services whose cleanups still run, sorted.
    pub services: Vec<ServiceID>,
    /// How long the session waits for them at most.
    pub bound: Duration,
}

impl std::fmt::Display for PreviousCleanupWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{WAITING_FOR_PREVIOUS_CLEANUP} {} from the previous session (up to {} s)",
            self.services.join(", "),
            self.bound.as_secs()
        )
    }
}

/// The bounds of the previous-cleanup waits a starting session reported in `output`, its stderr,
/// in the order it reported them; a later one replaces an earlier one.
#[must_use]
pub fn reported_previous_cleanup_waits(output: &str) -> Vec<Duration> {
    output
        .lines()
        .filter_map(|line| {
            let (_, rest) = line.split_once(WAITING_FOR_PREVIOUS_CLEANUP)?;
            let (_, bound) = rest.rsplit_once("(up to ")?;
            let seconds = bound.strip_suffix(" s)")?.parse().ok()?;
            Some(Duration::from_secs(seconds))
        })
        .collect()
}

/// How long a starting session waits for a cleanup lock whose holder recorded no deadline.
///
/// A shim whose supervisor died holds the cleanup lock while it stops its service and then runs
/// the cleanup, each bounded by the service's settings, and records until when.
/// A shim of an older micromux records nothing, so the longest stop and cleanup of the config's
/// services stand in for it, or the defaults when those are longer, for a service the config no
/// longer has.
#[must_use]
pub fn previous_cleanup_bound<F>(config_file: &crate::ConfigFile<F>) -> Duration {
    let default = crate::spec::DEFAULT_STOP_GRACE_PERIOD + crate::spec::DEFAULT_CLEANUP_TIMEOUT;
    let longest = config_file
        .config
        .services
        .values()
        .filter_map(|service| {
            let cleanup = service.cleanup.as_ref()?;
            Some(*service.stop_grace_period.as_ref() + cleanup.timeout)
        })
        .fold(default, Duration::max);
    longest + CLEANUP_LOCK_SLACK
}

/// Waits until no earlier session of `config_file` is still running a cleanup.
///
/// A session whose supervisor died leaves its cleanups to the service shims, and a session
/// started on the same config must not start services while those cleanups tear them down.
/// Every cleanup lock of the config counts, including those of services it no longer has.
/// The wait lasts until the latest deadline the cleanups' holders recorded, or
/// [`previous_cleanup_bound`] for a holder that recorded none.
/// `on_wait` is called with what the session waits for when it starts waiting, and again when a
/// cleanup that starts later moves the end of the wait out.
///
/// # Errors
///
/// Returns [`CleanupWaitError::Cancelled`] when `cancel` is cancelled, and
/// [`CleanupWaitError::TimedOut`] when a cleanup still runs after the wait's end.
pub async fn wait_for_previous_cleanups<F>(
    config_file: &crate::ConfigFile<F>,
    cancel: &CancellationToken,
    on_wait: impl FnMut(&PreviousCleanupWait),
) -> Result<(), CleanupWaitError> {
    let Some(directory) = cleanup_state_directory(config_key_path(config_file)) else {
        return Ok(());
    };
    wait_for_locks(
        &directory,
        previous_cleanup_bound(config_file),
        cancel,
        on_wait,
    )
    .await
}

/// Waits until every `*.lock` file in `directory` can be locked, until the latest deadline their
/// holders recorded, or for `fallback` after the wait started for a holder that recorded none.
async fn wait_for_locks(
    directory: &Path,
    fallback: Duration,
    cancel: &CancellationToken,
    mut on_wait: impl FnMut(&PreviousCleanupWait),
) -> Result<(), CleanupWaitError> {
    let started = tokio::time::Instant::now();
    let mut announced: Option<tokio::time::Instant> = None;
    loop {
        let busy = busy_locks(directory);
        if busy.is_empty() {
            return Ok(());
        }
        let now = tokio::time::Instant::now();
        let wall_now = std::time::SystemTime::now();
        // A recorded deadline only ever extends the session's own estimate: the wall clock it is
        // recorded in runs on during a suspend, while the holder's timeouts do not, and a probe
        // can read a previous holder's deadline before the new one records its own.
        let estimate = started + fallback;
        let deadline = busy
            .iter()
            .map(|(_, recorded)| {
                recorded.map_or(estimate, |recorded| {
                    (now + recorded.duration_since(wall_now).unwrap_or_default()).max(estimate)
                })
            })
            .max()
            .unwrap_or(now);
        let services = busy
            .into_iter()
            .map(|(service, _)| service)
            .collect::<Vec<_>>();
        if now >= deadline {
            return Err(CleanupWaitError::TimedOut {
                services,
                bound: now.duration_since(started),
                directory: directory.to_path_buf(),
            });
        }
        // Announce the wait, and again whenever its end moves out by more than a poll.
        if announced.is_none_or(|announced| deadline > announced + Duration::from_secs(1)) {
            announced = Some(deadline);
            on_wait(&PreviousCleanupWait {
                services,
                // Rounded up, so a reader's bound never ends before the wait does.
                bound: Duration::from_secs(deadline.duration_since(now).as_secs() + 1),
            });
        }
        tokio::select! {
            () = cancel.cancelled() => return Err(CleanupWaitError::Cancelled),
            () = tokio::time::sleep(LOCK_POLL_INTERVAL) => {}
        }
    }
}

/// The services whose cleanup lock in `directory` is held, sorted, with the deadline the holder
/// recorded, if it recorded one.
fn busy_locks(directory: &Path) -> Vec<(ServiceID, Option<std::time::SystemTime>)> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut busy = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension() != Some(OsStr::new("lock")) {
                return None;
            }
            let service = path.file_stem()?.to_str()?.to_owned();
            let mut file = File::open(&path).ok()?;
            // A probe that takes the lock releases it when the file closes.
            match file.try_lock() {
                Err(TryLockError::WouldBlock) => {
                    let mut recorded = String::new();
                    let deadline = file
                        .read_to_string(&mut recorded)
                        .ok()
                        .and_then(|_| recorded.trim().parse::<u64>().ok())
                        .map(|millis| std::time::UNIX_EPOCH + Duration::from_millis(millis));
                    Some((service, deadline))
                }
                Ok(()) | Err(TryLockError::Error(_)) => None,
            }
        })
        .collect::<Vec<_>>();
    busy.sort();
    busy
}

/// How a run's cleanup ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CleanupOutcome {
    /// The cleanup's exit status; `None` when it timed out, was killed, or never started.
    pub(crate) exit_code: Option<i32>,
    /// Whether it ran past its timeout and was stopped.
    pub(crate) timed_out: bool,
    /// Why it could not be started, had to be killed by the supervisor, or how it ended is
    /// unknown.
    pub(crate) error: Option<String>,
}

impl CleanupOutcome {
    pub(crate) fn failed(error: String) -> Self {
        Self {
            exit_code: None,
            timed_out: false,
            error: Some(error),
        }
    }

    /// Whether the cleanup exited with status 0 within its timeout.
    pub(crate) fn succeeded(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out && self.error.is_none()
    }

    /// One line describing how the cleanup ended, given the timeout it ran under.
    pub(crate) fn describe(&self, timeout: Option<Duration>) -> String {
        if let Some(error) = &self.error {
            return format!("cleanup failed: {error}");
        }
        if self.timed_out {
            return timeout.map_or_else(
                || "cleanup timed out".to_string(),
                |timeout| {
                    format!(
                        "cleanup timed out after {}",
                        humantime::format_duration(timeout)
                    )
                },
            );
        }
        match self.exit_code {
            Some(0) => "cleanup finished".to_string(),
            Some(code) => format!("cleanup failed with exit code {code}"),
            None => "cleanup was killed by a signal".to_string(),
        }
    }
}

/// A run's cleanup: what it runs, and after which run.
pub(crate) struct Cleanup {
    pub(crate) spec: CleanupSpec,
    pub(crate) run_generation: u64,
    pub(crate) stop_signal: StopSignal,
    /// The environment the service's process was started with.
    pub(crate) environment: HashMap<String, String>,
    pub(crate) working_dir: SpawnWorkingDirectory,
}

impl Cleanup {
    /// Runs the cleanup to its end on this thread, for a run without a shim to run it.
    ///
    /// It starts the cleanup's log with its header, whose length `log_ready` gets, so the log can
    /// be mirrored from past it.
    /// The command runs without the service's terminal, in a process group of its own on Unix and
    /// in a kill-on-close job on Windows, is stopped once it runs past its timeout, and leaves
    /// nothing behind once it exited.
    /// The log's footer comes last, once nothing of the cleanup runs any more.
    pub(crate) fn run(self, log_ready: impl FnOnce(u64)) -> CleanupOutcome {
        let Self {
            spec,
            run_generation,
            stop_signal,
            environment,
            working_dir,
        } = self;
        let log = spec.files.as_ref().map(|files| files.log.as_path());
        if let Some(log) = log {
            match start_log(log, &header(Some(run_generation), &spec.command)) {
                Ok(header_len) => log_ready(header_len),
                Err(err) => {
                    tracing::warn!(?err, path = %log.display(), "cannot start the cleanup log");
                }
            }
        }
        let cannot_run = |error: String| {
            if let Some(log) = log {
                append_line(log, &footer(&Ending::CannotRun(error.clone())));
            }
            CleanupOutcome::failed(format!("cannot run the cleanup: {error}"))
        };
        let Some((program, args)) = spec.command.split_first() else {
            return cannot_run("the command is empty".to_string());
        };
        let output = || -> std::io::Result<Stdio> {
            log.map_or_else(
                || Ok(Stdio::null()),
                |log| open_log(log, false).map(Stdio::from),
            )
        };
        let (stdout, stderr) = match output().and_then(|stdout| Ok((stdout, output()?))) {
            Ok(output) => output,
            Err(err) => return cannot_run(err.to_string()),
        };
        let mut command = crate::child_process::command(program);
        command
            .args(args)
            .envs(&environment)
            .current_dir(working_dir.as_path())
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr);
        let child = match OwnedChild::spawn(&mut command) {
            Ok(child) => child,
            Err(err) => return cannot_run(err.to_string()),
        };

        let DirectExit { status, timed_out } = wait_direct(child, spec.timeout, stop_signal);

        let ending = match &status {
            _ if timed_out => Ending::TimedOut(spec.timeout),
            Ok(status) => ending_of(*status),
            Err(err) => Ending::CannotRun(format!("cannot wait for it: {err}")),
        };
        if let Some(log) = log {
            append_line(log, &footer(&ending));
        }
        match status {
            Ok(status) => CleanupOutcome {
                exit_code: status.code().filter(|_| !timed_out),
                timed_out,
                error: None,
            },
            Err(err) => CleanupOutcome {
                exit_code: None,
                timed_out,
                error: Some(format!("cannot wait for the cleanup: {err}")),
            },
        }
    }
}

/// How a directly run cleanup ended.
struct DirectExit {
    status: std::io::Result<std::process::ExitStatus>,
    /// Whether it ran past its timeout and was stopped.
    timed_out: bool,
}

/// Waits for a directly run cleanup, and stops it once it runs past `timeout`: `stop_signal`,
/// then a kill after [`CLEANUP_STOP_GRACE`].
///
/// Whatever the cleanup leaves behind goes with it once it exited, see [`OwnedChild::finish`].
fn wait_direct(mut child: OwnedChild, timeout: Duration, stop_signal: StopSignal) -> DirectExit {
    // Whether the cleanup exited by `deadline`, or ever without one; only a status that another
    // waiter took fails it, see `OwnedChild::has_exited`.
    // The last check comes right at the deadline.
    let exited_by = |child: &mut OwnedChild, deadline: Option<Instant>| -> std::io::Result<bool> {
        loop {
            if child.has_exited()? {
                return Ok(true);
            }
            let now = Instant::now();
            let wait = match deadline {
                Some(deadline) if now >= deadline => return Ok(false),
                Some(deadline) => EXIT_POLL_INTERVAL.min(deadline - now),
                None => EXIT_POLL_INTERVAL,
            };
            std::thread::sleep(wait);
        }
    };
    let timed_out = exited_by(&mut child, Instant::now().checked_add(timeout)).and_then(|exited| {
        if exited {
            return Ok(false);
        }
        child.stop(stop_signal);
        // A cleanup still there once the grace period is over is killed by the finish.
        exited_by(&mut child, Instant::now().checked_add(CLEANUP_STOP_GRACE))?;
        Ok(true)
    });
    match timed_out {
        Ok(timed_out) => DirectExit {
            status: child.finish(),
            timed_out,
        },
        // Another waiter took the cleanup's status, so its pid may name another process by now,
        // and its group is never signalled again.
        Err(err) => DirectExit {
            status: Err(err),
            timed_out: false,
        },
    }
}

/// Everything the run's task needs to run the cleanup of a run whose shim from before the offer
/// does not own it, under a cleanup-only shim.
pub(crate) struct CleanupTask {
    pub(crate) cleanup: Cleanup,
    /// The shim of the run the cleanup follows, which runs it as a cleanup-only shim.
    pub(crate) shim: &'static Path,
    /// The run's log, which receives the cleanup's output as `[cleanup]` lines.
    pub(crate) sink: RunSink,
    /// The locked fence of the resource the service needs, held until the cleanup ended: the
    /// cleanup-only shim inherits it as its stdout, so the lock outlives a supervisor that dies.
    pub(crate) fence: Option<std::fs::File>,
}

/// A cleanup whose log is started and whose cleanup-only shim is waiting for its go.
pub(crate) struct PreparedCleanup {
    task: CleanupTask,
    mirror: Option<LogMirror>,
    launch: Launch,
}

enum Launch {
    /// A cleanup-only shim that runs the command once its stdin closes.
    Shim(Box<platform::ShimProcess>),
    /// The cleanup-only shim could not be started.
    Failed(String),
}

impl CleanupTask {
    /// Starts the cleanup's log and its cleanup-only shim.
    ///
    /// The shim takes the cleanup lock and waits for [`PreparedCleanup::run`] to say go, or for
    /// the supervisor or the run's task to be gone, which says go as well, so the cleanup runs
    /// whatever happens to them from here on.
    pub(crate) fn prepare(mut self) -> PreparedCleanup {
        let Cleanup {
            spec,
            run_generation,
            stop_signal,
            ..
        } = &self.cleanup;
        let mirror = spec.files.as_ref().and_then(|files| {
            start_log(&files.log, &header(Some(*run_generation), &spec.command))
                .and_then(|header_len| {
                    LogMirror::start(files.log.clone(), header_len, self.sink.clone())
                })
                .inspect_err(|err| {
                    let path = files.log.display();
                    tracing::warn!(?err, %path, "cannot start the cleanup log");
                })
                .ok()
        });
        let wrapped = crate::containment::wrap_cleanup(self.shim, spec, *stop_signal);
        let launch = platform::ShimProcess::spawn(&wrapped, &self.cleanup, self.fence.take())
            .map(|shim| Launch::Shim(Box::new(shim)))
            .unwrap_or_else(|err| {
                let error = format!("cannot start the cleanup shim: {err}");
                if let Some(files) = &self.cleanup.spec.files {
                    append_line(&files.log, &footer(&Ending::CannotRun(err.to_string())));
                }
                Launch::Failed(error)
            });
        PreparedCleanup {
            task: self,
            mirror,
            launch,
        }
    }
}

impl PreparedCleanup {
    /// Runs the cleanup to its end, mirroring its output into the run's log.
    ///
    /// Neither the run's termination nor a session shutdown cuts it short: its own timeout bounds
    /// it, and the supervisor kills a cleanup-only shim that overstays that by
    /// [`CLEANUP_STOP_GRACE`] plus some slack.
    pub(crate) async fn run(self) -> CleanupOutcome {
        let Self {
            task,
            mirror,
            launch,
        } = self;
        let outcome = match launch {
            Launch::Shim(shim) => run_shim(&task.cleanup, *shim).await,
            Launch::Failed(error) => CleanupOutcome::failed(error),
        };
        if let Some(mirror) = mirror {
            mirror.finish().await;
        }
        outcome
    }
}

async fn run_shim(cleanup: &Cleanup, mut shim: platform::ShimProcess) -> CleanupOutcome {
    shim.go();
    let started = tokio::time::Instant::now();
    let bound = cleanup
        .spec
        .timeout
        .saturating_add(CLEANUP_STOP_GRACE)
        .saturating_add(SHIM_SLACK);
    let (status, error) = match tokio::time::timeout(bound, shim.wait()).await {
        Ok(Ok(status)) => (Some(status), None),
        Ok(Err(err)) => (None, Some(format!("cannot wait for the cleanup: {err}"))),
        Err(_) => {
            // Last resort for a shim that stopped enforcing its own timeout.
            shim.kill();
            let status = tokio::time::timeout(KILL_WAIT, shim.wait())
                .await
                .ok()
                .and_then(Result::ok);
            (
                status,
                Some(format!(
                    "the cleanup ran past {}; killed it",
                    humantime::format_duration(bound)
                )),
            )
        }
    };
    let code = status.and_then(|status| status.code());
    // The shim reports a timeout as 124, which a fast cleanup could also exit with.
    let timed_out = code == Some(EXIT_TIMED_OUT) && started.elapsed() >= cleanup.spec.timeout;
    CleanupOutcome {
        exit_code: code.filter(|_| !timed_out),
        timed_out,
        error,
    }
}

pub(crate) fn ending_of(status: std::process::ExitStatus) -> Ending {
    if let Some(signal) = platform::signal_name(status) {
        return Ending::Signaled(signal);
    }
    Ending::Exited(status.code().unwrap_or(-1))
}

/// Truncates the cleanup log at `path`, writes `header`, which stays out of the run's log, and
/// returns the header's length, from which the cleanup's output follows.
fn start_log(path: &Path, header: &str) -> std::io::Result<u64> {
    let mut log = open_log(path, true)?;
    writeln!(log, "{header}")?;
    Ok(log.metadata()?.len())
}

/// A thread that mirrors a cleanup's log into the run's log, line by line.
///
/// The reads run on a thread of their own, so a filesystem that holds one up holds up neither the
/// session's runtime nor the cleanup's owner.
/// What such a mirror did not read by the end of the session is lost.
pub(crate) struct LogMirror {
    /// Dropped to have the thread mirror what is left and end.
    stop: mpsc::Sender<std::convert::Infallible>,
    /// What the thread says once it ended.
    ended: tokio::sync::oneshot::Receiver<()>,
}

impl LogMirror {
    /// Starts mirroring the log at `path` from `offset` on, past the header, which stays out of
    /// the run's log; the log itself is left as it is.
    ///
    /// # Errors
    ///
    /// Returns an error when the mirror's thread cannot be started.
    pub(crate) fn start(path: PathBuf, offset: u64, sink: RunSink) -> std::io::Result<Self> {
        let (stop, stopped) = mpsc::channel();
        let (ended_tx, ended) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("micromux-cleanup-log".to_string())
            .spawn(move || {
                match LogTail::open(&path, offset) {
                    Ok(mut tail) => {
                        while let Err(mpsc::RecvTimeoutError::Timeout) =
                            stopped.recv_timeout(TAIL_INTERVAL)
                        {
                            tail.poll(&sink);
                        }
                        tail.finish(&sink);
                    }
                    Err(err) => {
                        let path = path.display();
                        tracing::warn!(?err, %path, "cannot mirror the cleanup log");
                    }
                }
                if ended_tx.send(()).is_err() {
                    tracing::debug!("nobody waits for the cleanup log's mirror any more");
                }
            })?;
        Ok(Self { stop, ended })
    }

    /// Mirrors what is left of the log, a last line without its newline included, and waits
    /// until that is done.
    pub(crate) async fn finish(self) {
        let Self { stop, ended } = self;
        // Closing the stop channel asks the mirror to finish.
        // ast-grep-ignore: no-explicit-drop
        drop(stop);
        if ended.await.is_err() {
            tracing::debug!("the cleanup log's mirror ended early");
        }
    }
}

/// Reads a cleanup log into the run's log, line by line.
struct LogTail {
    /// Read handle positioned after what was already mirrored.
    file: File,
    partial: Vec<u8>,
}

impl LogTail {
    /// Opens the log at `path` positioned at `offset`.
    fn open(path: &Path, offset: u64) -> std::io::Result<Self> {
        let mut file = File::open(path)?;
        std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(offset))?;
        Ok(Self {
            file,
            partial: Vec::new(),
        })
    }

    /// Mirrors the lines written since the last poll.
    fn poll(&mut self, sink: &RunSink) {
        if let Err(err) = self.file.read_to_end(&mut self.partial) {
            tracing::debug!(?err, "cannot read the cleanup log");
        }
        // Only the unfinished rest moves, once, so a burst costs no more than its length.
        let finished = self
            .partial
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |newline| newline + 1);
        let rest = self.partial.split_off(finished);
        let lines = std::mem::replace(&mut self.partial, rest);
        for line in lines.split_inclusive(|byte| *byte == b'\n') {
            emit(sink, line.strip_suffix(b"\n").unwrap_or(line));
        }
        if self.partial.len() > LINE_MAX_BYTES {
            emit(sink, &std::mem::take(&mut self.partial));
        }
    }

    /// Mirrors what is left, a last line without its newline included.
    fn finish(mut self, sink: &RunSink) {
        self.poll(sink);
        if !self.partial.is_empty() {
            emit(sink, &self.partial);
        }
    }
}

fn emit(sink: &RunSink, line: &[u8]) {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let line = String::from_utf8_lossy(line);
    let line = if line.is_empty() {
        "[cleanup]".to_string()
    } else {
        format!("[cleanup] {line}")
    };
    sink.append_log(OutputStream::Stdout, LogUpdateKind::Append, line);
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use similar_asserts::assert_eq;

    /// A burst of cleanup output reaches the run's log line by line, and a line that is still
    /// being written only once it ends or the cleanup does.
    #[test]
    fn the_log_tail_mirrors_whole_lines() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("cleanup.log");
        std::fs::write(&path, "header\none\r\n\ntwo\nthr")?;
        let (reader, writer) = crate::model::new([crate::test_util::initial_model_entry("svc")]);
        writer.begin_run(&"svc".to_string(), 1);
        let sink = writer.run_sink(&"svc".to_string(), 1);
        let mirrored = || {
            let lines = reader.logs("svc", None);
            lines.into_iter().map(|line| line.line).collect::<Vec<_>>()
        };

        let mut tail = LogTail::open(&path, 7)?;
        tail.poll(&sink);
        assert_eq!(mirrored(), ["[cleanup] one", "[cleanup]", "[cleanup] two"]);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"ee\nfour")?;
        tail.poll(&sink);
        assert_eq!(
            mirrored().last().map(String::as_str),
            Some("[cleanup] three")
        );

        tail.finish(&sink);
        assert_eq!(
            mirrored().last().map(String::as_str),
            Some("[cleanup] four")
        );
        Ok(())
    }

    /// A starting session waits for every cleanup lock a previous session still holds, names the
    /// services it waits for once, and goes on as soon as the lock is released.
    #[tokio::test]
    async fn restarted_session_waits_for_a_held_cleanup_lock() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        // A lock nobody holds, as a finished cleanup leaves it, never delays a start.
        let finished = files_in(directory.path(), "done");
        drop(open_lock(&finished.lock)?);
        let held = files_in(directory.path(), "infra");
        let holder = open_lock(&held.lock)?;
        holder.lock()?;

        let cancel = CancellationToken::new();
        let (waited_tx, mut waited_rx) = tokio::sync::mpsc::unbounded_channel();
        let wait = tokio::spawn({
            let directory = directory.path().to_path_buf();
            let cancel = cancel.clone();
            async move {
                wait_for_locks(&directory, Duration::from_secs(60), &cancel, |wait| {
                    let _ = waited_tx.send(wait.services.clone());
                })
                .await
            }
        });

        // The wait reports the busy service and keeps waiting while the lock is held.
        let busy = tokio::time::timeout(Duration::from_secs(5), waited_rx.recv())
            .await?
            .ok_or_else(|| eyre::eyre!("the wait never reported the busy lock"))?;
        assert_eq!(busy, vec!["infra".to_string()]);
        tokio::time::sleep(LOCK_POLL_INTERVAL * 2).await;
        assert!(
            !wait.is_finished(),
            "the wait ended while the lock was held"
        );

        // Releasing the lock ends the wait without a second report.
        // ast-grep-ignore: no-explicit-drop
        drop(holder);
        tokio::time::timeout(Duration::from_secs(5), wait).await???;
        assert!(waited_rx.recv().await.is_none());
        Ok(())
    }

    /// Cancelling the token ends a wait for a lock that is never released.
    #[tokio::test]
    async fn waiting_for_a_previous_cleanup_can_be_cancelled() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let held = files_in(directory.path(), "infra");
        let holder = open_lock(&held.lock)?;
        holder.lock()?;

        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            wait_for_locks(directory.path(), Duration::from_secs(60), &cancel, |_| {}),
        )
        .await?;
        assert_eq!(result, Err(CleanupWaitError::Cancelled));
        Ok(())
    }

    /// A cleanup whose holder recorded no deadline is waited for `fallback`, and one that still
    /// runs then ends the wait with an error naming it.
    #[tokio::test]
    async fn waiting_for_a_previous_cleanup_is_bounded() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let held = files_in(directory.path(), "infra");
        let holder = open_lock(&held.lock)?;
        holder.lock()?;

        let fallback = Duration::from_millis(300);
        let result = wait_for_locks(
            directory.path(),
            fallback,
            &CancellationToken::new(),
            |_| {},
        )
        .await;
        let Err(CleanupWaitError::TimedOut {
            services,
            bound,
            directory: logs,
        }) = result
        else {
            eyre::bail!("{result:?}");
        };
        assert_eq!(services, vec!["infra".to_string()]);
        assert!(bound >= fallback, "{bound:?}");
        assert_eq!(logs, directory.path());
        Ok(())
    }

    /// The deadline a cleanup's holder records extends the wait: a later one keeps the session
    /// waiting past its own estimate, while a past one, as after a suspend, leaves the estimate.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_holders_deadline_bounds_the_wait() -> eyre::Result<()> {
        use std::io::Seek as _;

        let directory = tempfile::tempdir()?;
        let held = files_in(directory.path(), "db");
        let holder = try_lock(&held.lock, Duration::ZERO)?
            .ok_or_else(|| eyre::eyre!("the lock was taken"))?;

        // Recorded deadline later than the session's estimate
        let fallback = Duration::from_millis(100);
        let (waits_tx, mut waits_rx) = tokio::sync::mpsc::unbounded_channel();
        let wait = tokio::spawn({
            let directory = directory.path().to_path_buf();
            async move {
                wait_for_locks(&directory, fallback, &CancellationToken::new(), |wait| {
                    let _ = waits_tx.send(wait.bound);
                })
                .await
            }
        });
        let reported = tokio::time::timeout(Duration::from_secs(5), waits_rx.recv())
            .await?
            .ok_or_else(|| eyre::eyre!("the wait was never reported"))?;
        assert!(reported >= CLEANUP_LOCK_SLACK, "{reported:?}");
        tokio::time::sleep(fallback * 5).await;
        assert!(
            !wait.is_finished(),
            "the wait ended before the holder's deadline"
        );
        // Releasing the lock ends the wait.
        // ast-grep-ignore: no-explicit-drop
        drop(holder);
        tokio::time::timeout(Duration::from_secs(5), wait).await???;

        // Recorded deadline already past
        let mut holder = try_lock(&held.lock, Duration::ZERO)?
            .ok_or_else(|| eyre::eyre!("the lock was taken"))?;
        holder.set_len(0)?;
        holder.rewind()?;
        write!(holder, "1000")?;
        let fallback = Duration::from_millis(300);
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            wait_for_locks(
                directory.path(),
                fallback,
                &CancellationToken::new(),
                |_| {},
            ),
        )
        .await?;
        assert!(started.elapsed() >= fallback, "{:?}", started.elapsed());
        assert!(
            matches!(result, Err(CleanupWaitError::TimedOut { .. })),
            "{result:?}"
        );
        Ok(())
    }

    /// The line a waiting session prints carries the wait's bound, which a process that only reads
    /// the session's stderr gets back from it.
    #[test]
    fn the_wait_line_reports_its_bound() {
        let wait = PreviousCleanupWait {
            services: vec!["db".to_string(), "infra".to_string()],
            bound: Duration::from_secs(85),
        };
        assert_eq!(
            wait.to_string(),
            "waiting for the cleanup of db, infra from the previous session (up to 85 s)"
        );
        let later = PreviousCleanupWait {
            bound: Duration::from_secs(120),
            ..wait.clone()
        };
        assert_eq!(
            reported_previous_cleanup_waits(&indoc::formatdoc! {"
                starting
                {wait}
                more
                {later}
            "}),
            vec![Duration::from_secs(85), Duration::from_secs(120)]
        );
        assert_eq!(reported_previous_cleanup_waits("starting\n"), Vec::new());
    }

    /// The bound covers the longest stop and cleanup of the config's services, and at least the
    /// defaults, which a cleanup of a service the config no longer has may still run under.
    #[test]
    fn the_wait_is_bounded_by_the_longest_cleanup() -> eyre::Result<()> {
        let config = |cleanup: &str| -> eyre::Result<crate::ConfigFile<usize>> {
            // The cleanup's keys, which the template indents below `db`.
            let cleanup = cleanup
                .lines()
                .flat_map(|line| ["    ", line, "\n"])
                .collect::<String>();
            let yaml = indoc::formatdoc!(
                r#"
                    version: 1
                    services:
                      db:
                        command: ["true"]
                        stop_grace_period: 30s
                    {cleanup}"#
            );
            Ok(crate::from_str(
                &yaml,
                Path::new("."),
                0,
                None,
                &mut Vec::new(),
            )?)
        };
        let slack = CLEANUP_STOP_GRACE + SHIM_SLACK + KILL_WAIT;
        let default = crate::spec::DEFAULT_STOP_GRACE_PERIOD + crate::spec::DEFAULT_CLEANUP_TIMEOUT;

        // No cleanup, or a short one
        assert_eq!(previous_cleanup_bound(&config("")?), default + slack);
        let short = indoc::indoc! {r#"
            cleanup:
              command: ["true"]
              timeout: 5s
        "#};
        assert_eq!(previous_cleanup_bound(&config(short)?), default + slack);

        // A long cleanup counts with its service's stop grace period.
        let long = indoc::indoc! {r#"
            cleanup:
              command: ["true"]
              timeout: 10m
        "#};
        assert_eq!(
            previous_cleanup_bound(&config(long)?),
            Duration::from_secs(30 + 600) + slack
        );
        Ok(())
    }

    /// A direct cleanup that exits after its timeout, before the next check would have come
    /// without one, still times out: the wait checks again right at the deadline.
    ///
    /// The cleanup exits well after its timeout, which leaves the wait most of a poll interval to
    /// reach its check at the deadline on a loaded host.
    #[cfg(unix)]
    #[test]
    fn a_cleanup_that_ends_past_its_timeout_times_out() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let config = crate::test_util::service_config("svc", ("true", &[]));
        let service = crate::service::Service::new("svc", directory.path(), config)?;
        let cleanup = Cleanup {
            spec: CleanupSpec {
                command: ["sh", "-c", "sleep 0.018"].map(str::to_string).to_vec(),
                timeout: Duration::from_millis(1),
                files: None,
            },
            run_generation: 1,
            stop_signal: StopSignal::default(),
            environment: HashMap::new(),
            working_dir: service.spawn_working_directory()?,
        };

        let outcome = cleanup.run(|_| {});

        assert!(outcome.timed_out, "{outcome:?}");
        Ok(())
    }

    /// Runs `script` as a direct cleanup in `directory` with a timeout of `timeout`, and returns
    /// how it ended and how long that took.
    ///
    /// The timeout starts once the script created the file `ready`, so a script that sets up its
    /// handling of the stop signal first never gets the signal before it is ready for it.
    #[cfg(unix)]
    fn run_direct(
        directory: &std::path::Path,
        script: &str,
        timeout: Duration,
    ) -> eyre::Result<(DirectExit, Duration)> {
        use googletest::prelude::*;

        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", script])
            .current_dir(directory)
            .stdin(Stdio::null());
        let child = OwnedChild::spawn(&mut command)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !directory.join("ready").exists() {
            assert_that!(Instant::now(), lt(deadline), "the cleanup never got ready");
            std::thread::sleep(Duration::from_millis(10));
        }
        let started = Instant::now();
        let exit = wait_direct(child, timeout, StopSignal::Term);
        Ok((exit, started.elapsed()))
    }

    /// A direct cleanup past its timeout gets the stop signal, and one that exits on it ends
    /// there, within the grace period, with its own status.
    #[cfg(unix)]
    #[test]
    fn a_cleanup_that_stops_on_the_signal_ends_within_the_grace_period() -> eyre::Result<()> {
        use std::os::unix::process::ExitStatusExt as _;

        let directory = tempfile::tempdir()?;

        let (DirectExit { status, timed_out }, took) = run_direct(
            directory.path(),
            "trap 'echo term > stopped; exit 0' TERM; touch ready; while :; do sleep 0.05; done",
            Duration::from_secs(1),
        )?;

        // The cleanup took the signal it was configured with and exited on it, well before the
        // grace period would have run out.
        let status = status?;
        assert!(timed_out);
        assert_eq!(status.code(), Some(0), "{status:?}, {:?}", status.signal());
        assert_eq!(
            std::fs::read_to_string(directory.path().join("stopped"))?,
            "term\n"
        );
        assert!(
            took < Duration::from_secs(1) + CLEANUP_STOP_GRACE,
            "{took:?}"
        );
        Ok(())
    }

    /// A direct cleanup that ignores the stop signal is killed once the grace period is over, and
    /// not before.
    #[cfg(unix)]
    #[test]
    fn a_cleanup_that_ignores_the_signal_is_killed_after_the_grace_period() -> eyre::Result<()> {
        use std::os::unix::process::ExitStatusExt as _;

        let directory = tempfile::tempdir()?;
        let timeout = Duration::from_millis(100);

        let (DirectExit { status, timed_out }, took) = run_direct(
            directory.path(),
            "trap '' TERM; touch ready; while :; do sleep 0.05; done",
            timeout,
        )?;

        let status = status?;
        assert!(timed_out);
        assert_eq!(status.signal(), Some(nix::libc::SIGKILL), "{status:?}");
        assert!(took >= timeout + CLEANUP_STOP_GRACE, "{took:?}");
        Ok(())
    }

    /// A cleanup-only shim whose run lost its task and its runtime before the go still runs the
    /// cleanup, since its stdin closed, and is reaped once it exited, though nothing waits for it
    /// on a runtime any more.
    #[cfg(unix)]
    #[test]
    fn a_cleanup_only_shim_of_a_lost_run_is_reaped() -> eyre::Result<()> {
        use googletest::prelude::*;

        let directory = tempfile::tempdir()?;
        // `bash` runs this stand-in for the cleanup-only shim as `__shim` from the cleanup's
        // working directory: it records its pid, waits for the go, and runs the cleanup.
        std::fs::write(
            directory.path().join("__shim"),
            indoc::indoc! {r#"
                echo $$ > shim-pid
                read -r _
                "$MICROMUX_SHIM_ARG_0" "$MICROMUX_SHIM_ARG_1" "$MICROMUX_SHIM_ARG_2"
            "#},
        )?;
        let service = crate::service::Service::new(
            "svc",
            directory.path(),
            crate::test_util::service_config("svc", ("true", &[])),
        )?;
        let id = "svc".to_string();
        let (_reader, writer) = crate::model::new([crate::test_util::initial_model_entry(&id)]);
        writer.begin_run(&id, 1);
        let task = CleanupTask {
            cleanup: Cleanup {
                spec: CleanupSpec {
                    command: ["sh", "-c", "echo cleaned > cleaned"]
                        .map(str::to_string)
                        .to_vec(),
                    timeout: Duration::from_secs(10),
                    files: None,
                },
                run_generation: 1,
                stop_signal: StopSignal::default(),
                environment: HashMap::new(),
                working_dir: service.spawn_working_directory()?,
            },
            shim: Path::new("/bin/bash"),
            sink: writer.run_sink(&id, 1),
            fence: None,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let prepared = {
            let _entered = runtime.enter();
            task.prepare()
        };
        let pid_path = directory.path().join("shim-pid");
        let deadline = Instant::now() + Duration::from_secs(10);
        let shim = loop {
            if let Ok(pid) = std::fs::read_to_string(&pid_path)
                && let Ok(pid) = pid.trim().parse::<i32>()
            {
                break pid;
            }
            assert_that!(Instant::now(), lt(deadline), "the shim never wrote its pid");
            std::thread::sleep(Duration::from_millis(10));
        };

        // The run's task goes, and the runtime with it, before the go.
        // ast-grep-ignore: no-explicit-drop
        drop(prepared);
        // ast-grep-ignore: no-explicit-drop
        drop(runtime);
        let reaped = || {
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(shim), None)
                == Err(nix::errno::Errno::ESRCH)
        };
        while !reaped() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(reaped(), "the lost run's cleanup-only shim was not reaped");
        assert_eq!(
            std::fs::read_to_string(directory.path().join("cleaned"))?,
            "cleaned\n"
        );
        Ok(())
    }

    /// An outcome is a success only when the cleanup exited 0 in time, and its description names
    /// what went wrong otherwise.
    #[test]
    fn outcomes_describe_how_the_cleanup_ended() {
        let exited = |code| CleanupOutcome {
            exit_code: Some(code),
            timed_out: false,
            error: None,
        };
        assert!(exited(0).succeeded());
        assert_eq!(exited(0).describe(None), "cleanup finished");
        assert!(!exited(5).succeeded());
        assert_eq!(exited(5).describe(None), "cleanup failed with exit code 5");

        let timed_out = CleanupOutcome {
            exit_code: None,
            timed_out: true,
            error: None,
        };
        assert!(!timed_out.succeeded());
        assert_eq!(
            timed_out.describe(Some(Duration::from_secs(120))),
            "cleanup timed out after 2m"
        );

        let failed = CleanupOutcome::failed("cannot run the cleanup: not found".to_string());
        assert!(!failed.succeeded());
        assert_eq!(
            failed.describe(None),
            "cleanup failed: cannot run the cleanup: not found"
        );
    }
}
