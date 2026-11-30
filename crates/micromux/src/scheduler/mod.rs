use crate::cleanup::CleanupOutcome;
use crate::{
    DynamicOrigin, DynamicServiceParams, DynamicServicesPolicy, Lease, LoadedServices, LogDisplay,
    ReloadConfig, ServiceMap, ServiceOrigin, ServiceSpec,
    graph::ServiceGraph,
    health_check::Health,
    model::{
        CleanupStatus, DependencyFailure, Desired, DynamicServiceInfo, Execution,
        HealthcheckConfig, LogRetention, OriginKind, RestartState, RetiredReason, ServiceEvent,
        ServiceEventKind, ServiceSnapshot, SessionModelWriter,
    },
    service::{self, Service, StartupMode},
};
use codespan_reporting::diagnostic::Severity;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Initial delay before automatically restarting a service after it exits.
const RESTART_BACKOFF_BASE: Duration = Duration::from_millis(250);
/// Maximum delay the (exponentially doubling) restart backoff grows to.
const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(10);
/// Minimum uptime after which a service is considered stable and its backoff is reset.
const RESTART_BACKOFF_RESET: Duration = RESTART_BACKOFF_MAX;

/// Grace period for tail output before cancellation of a finished run's PTY reader is requested.
const POST_EXIT_DRAIN_GRACE: Duration = Duration::from_secs(5);

/// Minimum interval between operator-visible input-drop reports for one service.
const INPUT_DROP_REPORT_INTERVAL: Duration = Duration::from_secs(1);
const MAX_RETIRED_SERVICES: usize = 8;
const IDEMPOTENCY_WINDOW: usize = 64;

mod types;
#[cfg(test)]
pub(crate) use types::Event;
pub use types::{
    Command, MAX_PTY_INPUT_BATCH_BYTES, MAX_PTY_PASTE_BYTES, OutputStream, ReservationRequest,
    ServiceID,
};
pub(crate) use types::{LogUpdateKind, ProcessEvent, RunEnd, RunId, State};

mod input;
pub use input::{
    PreparedPtyInput, PtyInputKind, PtyInputPrepareError, PtyInputSendError, TerminalControl,
    TerminalForwarding, TerminalSize,
};

mod control;
pub use control::{
    Caller, CommandRejection, DynamicServiceAck, DynamicServiceResult, EnvironmentResult,
    ReconcileAction, ReconcileActionKind, ReconcileReceipt, ReconcileResult, ReplyAck,
    ReservationResult, ResolvedEnvironment, SchedulerStopped, ServiceCommandAck,
    ServiceCommandResult, ServiceControl,
};

mod pty;

mod reservations;

mod schedule;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DesiredState {
    Enabled,
    Disabled,
}

struct RestartTracker {
    backoff_until: Option<tokio::time::Instant>,
    backoff_delay: Option<Duration>,
    on_failure_max: Option<usize>,
    on_failure_remaining: Option<usize>,
}

impl RestartTracker {
    fn on_failure_max(policy: &service::RestartPolicy) -> Option<usize> {
        match policy {
            service::RestartPolicy::OnFailure {
                max_attempts: Some(max_attempts),
            } => Some(*max_attempts),
            service::RestartPolicy::Always
            | service::RestartPolicy::UnlessStopped
            | service::RestartPolicy::Never
            | service::RestartPolicy::OnFailure { max_attempts: None } => None,
        }
    }

    fn new(policy: &service::RestartPolicy) -> Self {
        let on_failure_max = Self::on_failure_max(policy);

        Self {
            backoff_until: None,
            backoff_delay: None,
            on_failure_max,
            on_failure_remaining: on_failure_max,
        }
    }

    fn reconfigure(&mut self, policy: &service::RestartPolicy) {
        let on_failure_max = Self::on_failure_max(policy);
        if self.on_failure_max != on_failure_max {
            self.on_failure_max = on_failure_max;
            self.on_failure_remaining = on_failure_max;
        }
    }

    fn clear_backoff(&mut self) {
        self.backoff_until = None;
        self.backoff_delay = None;
    }

    fn reset_failure_budget(&mut self) {
        self.on_failure_remaining = self.on_failure_max;
    }

    /// Delays the next restart of a run that ended at `ended_at`.
    fn apply_backoff(&mut self, stable: bool, ended_at: tokio::time::Instant) {
        if stable {
            self.backoff_delay = None;
            self.reset_failure_budget();
        }

        let next = self.backoff_delay.map_or(RESTART_BACKOFF_BASE, |delay| {
            (delay * 2).min(RESTART_BACKOFF_MAX)
        });
        self.backoff_delay = Some(next);
        self.backoff_until = Some(ended_at + next);
    }

    fn remaining_failure_restarts(&self, policy: &service::RestartPolicy) -> Option<usize> {
        match policy {
            service::RestartPolicy::OnFailure {
                max_attempts: Some(max_attempts),
            } => Some(self.on_failure_remaining.unwrap_or(*max_attempts)),
            service::RestartPolicy::Always
            | service::RestartPolicy::UnlessStopped
            | service::RestartPolicy::Never
            | service::RestartPolicy::OnFailure { max_attempts: None } => None,
        }
    }

    fn decrement_failure_restart(&mut self, policy: &service::RestartPolicy) {
        if let service::RestartPolicy::OnFailure {
            max_attempts: Some(max_attempts),
        } = policy
        {
            let remaining = self.on_failure_remaining.get_or_insert(*max_attempts);
            *remaining = remaining.saturating_sub(1);
        }
    }

    /// The currently active backoff as snapshot data, or `None` once the deadline has passed (the
    /// retained `backoff_delay` then only seeds the *next* doubling and is not an active delay).
    fn active_restart_state(&self, policy: &service::RestartPolicy) -> Option<RestartState> {
        match (self.backoff_until, self.backoff_delay) {
            (Some(deadline), Some(backoff_delay)) if deadline > tokio::time::Instant::now() => {
                Some(RestartState {
                    backoff_delay,
                    restarts_remaining: self.remaining_failure_restarts(policy),
                })
            }
            _ => None,
        }
    }
}

/// A run from its admission until its task reported its end.
pub(super) struct RunningService {
    run_id: RunId,
    pid: Option<u32>,
    terminate: CancellationToken,
    /// The run's terminal, once its process started.
    pty: Option<pty::PtyHandles>,
    /// When the run's process started, as its task saw it.
    since: Option<tokio::time::Instant>,
    /// Whether micromux asked the run to stop. The terminate token cannot tell: the run cancels
    /// it itself once its process exits.
    stop_requested: bool,
    /// The resource the run's service needed when it started, which the run keeps until it
    /// exits.
    resource: Option<String>,
    /// Whether the reader of the run's terminal finished before the run ended.
    reader_finished: bool,
    /// The run's task, which a shutdown whose drain ran out aborts.
    task: tokio::task::JoinHandle<()>,
}

impl RunningService {
    /// Requests process termination while keeping the PTY reader active.
    ///
    /// On Darwin, stopping the reader while terminal output remains queued can keep `wait` from
    /// completing and leave the service unable to restart.
    fn cancel(&mut self) {
        self.stop_requested = true;
        self.terminate.cancel();
    }

    /// Whether the process ran long enough, until it exited at `exited_at`, to reset the restart
    /// backoff.
    ///
    /// The uptime ends when the process exits, not when its cleanup does, so a slow cleanup
    /// cannot make a crash-looping service look stable.
    fn stable(&self, exited_at: tokio::time::Instant) -> bool {
        self.since.is_some_and(|since| {
            exited_at.saturating_duration_since(since) >= RESTART_BACKOFF_RESET
        })
    }
}

/// Holds a reader for a finished run and reserves its ID until `LogReaderFinished` is handled.
///
/// Without the reservation, a late completion event could match the first run of a retired service
/// that was evicted and recreated under the same ID.
struct DrainingLogReader {
    run_id: RunId,
    handle: pty::LogReaderHandle,
    cancel_at: Option<tokio::time::Instant>,
}

impl DrainingLogReader {
    fn request_cancel(&mut self) {
        if self.cancel_at.take().is_some() {
            self.handle.cancel();
        }
    }

    fn cancel_if_due(&mut self, now: tokio::time::Instant) -> bool {
        if self.cancel_at.is_none_or(|cancel_at| cancel_at > now) {
            return false;
        }
        self.request_cancel();
        true
    }
}

impl Drop for RunningService {
    fn drop(&mut self) {
        self.terminate.cancel();
    }
}

/// The definition a run was started with, captured at spawn time, so config reloads cannot
/// rewrite what an already running or exited run actually executed.
///
/// It holds every field a restart would apply to the run, so comparing it with the current
/// definition is the one staleness check behind [`ServiceRuntime::config_stale`].
/// It has no [`Debug`] implementation because the environment may hold secrets from env files.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct RunConfig {
    command: Vec<String>,
    working_dir: String,
    /// The configured environment, with env file contents and session variables resolved.
    environment: indexmap::IndexMap<String, String>,
    /// Whether the run got the color variables, which are part of its environment too.
    enable_color: bool,
    advertised_ports: Vec<u16>,
    /// The whole probe definition, because the run's probe loop keeps the one it started with.
    healthcheck: Option<crate::spec::HealthcheckSpec>,
    stop_grace_period: Duration,
    stop_signal: crate::spec::StopSignal,
    cleanup: Option<crate::spec::CleanupSpec>,
}

impl From<&Service> for RunConfig {
    fn from(service: &Service) -> Self {
        // An exhaustive pattern makes every new spec field either captured here or explicitly left
        // out, because a field a restart applies but this misses is never reported as stale.
        let crate::spec::ServiceSpec {
            // Display only.
            name: _,
            // Read when a run ends, so a change applies to the live run without a restart.
            kind: _,
            command,
            // Captured below from the validated directory the run spawns in.
            working_dir: _,
            environment,
            // Gates only when a run starts, so a change needs no restart.
            depends_on: _,
            healthcheck,
            ports,
            // A reconcile applies the policy to the runtime directly.
            restart: _,
            stop_grace_period,
            stop_signal,
            cleanup,
            // Captured by the run itself, and a reload cannot change it while the run is live.
            resource: _,
        } = &service.spec;
        Self {
            command: command.clone(),
            working_dir: service.working_dir_display(),
            environment: environment.clone(),
            enable_color: service.enable_color,
            advertised_ports: ports.clone(),
            healthcheck: healthcheck.clone(),
            stop_grace_period: *stop_grace_period,
            stop_signal: *stop_signal,
            cleanup: cleanup.clone(),
        }
    }
}

pub(super) struct ServiceRuntime {
    desired: DesiredState,
    start_requested: bool,
    clear_logs_on_start: bool,
    next_run_id: u64,
    running: Option<RunningService>,
    restart: RestartTracker,
    state: State,
    /// The id of the most recently started run, retained after `running` is cleared so an exited or
    /// disabled service can still report the generation that just ran (for `wait_for_healthy`).
    last_run_id: Option<RunId>,
    /// Monotonic start instant used to compute live uptime. `Some` iff running.
    uptime_started_at: Option<std::time::Instant>,
    /// Wall-clock start time (Unix milliseconds) used only for operator-facing runtime identity.
    /// `Some` iff running.
    started_at_unix_ms: Option<u64>,
    /// Exit code of the most recently finished run.
    last_exit_code: Option<i32>,
    /// How the most recent cleanup ended.
    last_cleanup: Option<CleanupStatus>,
    /// Fields that describe the most recent run rather than the current config.
    run_config: Option<RunConfig>,
    draining_log_readers: Vec<DrainingLogReader>,
    retired: Option<RetiredReason>,
    retired_at_unix_ms: Option<u64>,
    expires_at: Option<tokio::time::Instant>,
    /// Dependencies the last scheduling pass found unmet while this service was otherwise ready to
    /// start. Non-empty exactly while the service is held back by them, so the projection can report
    /// a blocked service as such instead of leaving it at its pre-start state.
    blocked_on: Vec<ServiceID>,
    /// Whether micromux itself stopped the last run, by a restart, a disable, or shutdown. Such a
    /// run did not finish on its own, so a job's exit status 0 does not complete it.
    last_run_stopped: bool,
    /// The blocker among `blocked_on`, possibly reached through further blocked services, that
    /// cannot meet its condition without an intervention. `Some` only while `blocked_on` is not
    /// empty.
    dependency_failure: Option<DependencyFailure>,
    /// Whether the last scheduling pass found the service's start waiting for the session's
    /// queued request for its resource.
    waiting_for_resource: bool,
    input_drops: InputDropThrottle,
}

#[derive(Default)]
struct InputDropThrottle {
    report_at: Option<tokio::time::Instant>,
    suppressed: usize,
}

impl InputDropThrottle {
    fn record(&mut self, now: tokio::time::Instant) -> bool {
        if self.report_at.is_none() {
            self.report_at = now.checked_add(INPUT_DROP_REPORT_INTERVAL);
            return true;
        }
        self.suppressed = self.suppressed.saturating_add(1);
        false
    }

    fn take_due(&mut self, now: tokio::time::Instant) -> Option<usize> {
        if self.report_at.is_none_or(|deadline| deadline > now) {
            return None;
        }
        if self.suppressed == 0 {
            self.report_at = None;
            return None;
        }

        let suppressed = std::mem::take(&mut self.suppressed);
        self.report_at = now.checked_add(INPUT_DROP_REPORT_INTERVAL);
        Some(suppressed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RosterEntryState {
    LiveConfigured,
    RetiredConfigured,
    LiveDynamic,
    RetiredDynamic,
}

fn roster_entry_state(
    runtimes: &HashMap<ServiceID, ServiceRuntime>,
    service_id: &ServiceID,
    service: &Service,
) -> Option<RosterEntryState> {
    let retired = runtimes.get(service_id)?.is_retired();
    Some(match (&service.origin, retired) {
        (ServiceOrigin::Configured, false) => RosterEntryState::LiveConfigured,
        (ServiceOrigin::Configured, true) => RosterEntryState::RetiredConfigured,
        (ServiceOrigin::Dynamic(_), false) => RosterEntryState::LiveDynamic,
        (ServiceOrigin::Dynamic(_), true) => RosterEntryState::RetiredDynamic,
    })
}

#[derive(Clone, Copy)]
struct ServiceRuntimeInit<'a> {
    restart_policy: &'a service::RestartPolicy,
    startup_mode: StartupMode,
}

impl<'a> From<&'a Service> for ServiceRuntimeInit<'a> {
    fn from(service: &'a Service) -> Self {
        Self {
            restart_policy: &service.spec.restart,
            startup_mode: service.startup_mode,
        }
    }
}

impl ServiceRuntime {
    fn new(init: ServiceRuntimeInit<'_>) -> Self {
        let desired = match init.startup_mode {
            StartupMode::Enabled | StartupMode::Manual => DesiredState::Enabled,
            StartupMode::Disabled => DesiredState::Disabled,
        };
        let state = match desired {
            DesiredState::Enabled => State::Pending,
            DesiredState::Disabled => State::Disabled,
        };

        Self {
            desired,
            start_requested: false,
            clear_logs_on_start: false,
            next_run_id: 0,
            running: None,
            restart: RestartTracker::new(init.restart_policy),
            state,
            last_run_id: None,
            uptime_started_at: None,
            started_at_unix_ms: None,
            last_exit_code: None,
            last_cleanup: None,
            run_config: None,
            draining_log_readers: Vec::new(),
            retired: None,
            retired_at_unix_ms: None,
            expires_at: None,
            blocked_on: Vec::new(),
            last_run_stopped: false,
            dependency_failure: None,
            waiting_for_resource: false,
            input_drops: InputDropThrottle::default(),
        }
    }

    fn reconfigure(&mut self, policy: &service::RestartPolicy) {
        self.restart.reconfigure(policy);
    }

    fn is_live(&self) -> bool {
        self.retired.is_none()
    }

    /// Whether `service` has a live run whose definition differs from the current one, so a
    /// restart would change what runs.
    ///
    /// The service snapshot's `config_stale` and the environment's `stale` both come from here,
    /// so the TUI, `ctl` and `env`/`exec` always agree.
    /// Without a live run nothing is stale, because the next start runs the current definition.
    fn config_stale(&self, service: &Service) -> bool {
        self.running.is_some()
            && self
                .run_config
                .as_ref()
                .is_some_and(|captured| *captured != RunConfig::from(service))
    }

    fn is_retired(&self) -> bool {
        self.retired.is_some()
    }

    fn current_run_id(&self) -> Option<RunId> {
        self.running.as_ref().map(|running| running.run_id)
    }

    /// The public run generation: the current run's id if running, else the last run's id, else 0
    /// (never started).
    fn run_generation(&self) -> u64 {
        self.running
            .as_ref()
            .map(|running| running.run_id)
            .or(self.last_run_id)
            .map_or(0, RunId::get)
    }

    /// Records the start of the current run's process at `since`, with its pid and terminal, and
    /// returns whether the run became running.
    ///
    /// Only a run that is still starting, that nothing asked to stop, becomes running: a start
    /// never makes a stopped run ready, nor a later one.
    fn mark_started(
        &mut self,
        pid: Option<u32>,
        since: tokio::time::Instant,
        pty: pty::PtyHandles,
    ) -> bool {
        let Some(running) = &mut self.running else {
            return false;
        };
        running.pid = pid;
        running.since = Some(since);
        running.pty = Some(pty);
        let eligible = !running.stop_requested
            && self.desired == DesiredState::Enabled
            && matches!(self.state, State::Starting);
        self.uptime_started_at = Some(since.into_std());
        self.started_at_unix_ms = unix_now_ms().map(|now| {
            let elapsed = u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX);
            now.saturating_sub(elapsed)
        });
        self.input_drops = InputDropThrottle::default();
        if eligible {
            self.state = State::Running { health: None };
        }
        eligible
    }

    /// Records that `running` was admitted and its launch is in flight.
    fn mark_starting(&mut self, running: RunningService) {
        self.running = Some(running);
        self.state = State::Starting;
    }

    /// Update the cached health from a resolved probe, but only while a process is live.
    ///
    /// Returns whether the state actually changed, so callers can distinguish a real health
    /// transition from a probe result that landed after the run was cancelled (e.g. `Killed`).
    fn mark_health(&mut self, health: Health) -> bool {
        if matches!(self.state, State::Running { health: Some(current) } if current == health) {
            return false;
        }
        if matches!(self.state, State::Running { .. }) {
            self.state = State::Running {
                health: Some(health),
            };
            true
        } else {
            false
        }
    }

    /// Note that the running process was signalled (kill in flight).
    fn mark_killed(&mut self) {
        if self.desired == DesiredState::Enabled {
            self.state = State::Killed;
        }
    }

    /// Note that the run's process exited.
    ///
    /// The run stays open, reported as stopping, until its teardown and cleanup end; the process
    /// itself is gone, so the run is no longer ready and reports no pid or uptime.
    fn mark_process_exited(&mut self, exit_code: i32) {
        let Some(running) = &mut self.running else {
            return;
        };
        running.pid = None;
        self.uptime_started_at = None;
        self.started_at_unix_ms = None;
        self.last_exit_code = Some(exit_code);
        self.mark_killed();
    }

    fn allocate_run_id(&mut self) -> RunId {
        self.next_run_id = self.next_run_id.checked_add(1).unwrap_or(1);
        RunId::new(self.next_run_id)
    }

    fn request_restart(&mut self) {
        self.desired = DesiredState::Enabled;
        self.start_requested = true;
        self.clear_logs_on_start = true;
        self.restart.clear_backoff();
        self.restart.reset_failure_budget();
        if matches!(self.state, State::Disabled) && self.running.is_none() {
            self.state = State::Pending;
        }
        if let Some(running) = &mut self.running {
            running.cancel();
            self.state = State::Killed;
        }
    }

    fn request_enable(&mut self) {
        self.desired = DesiredState::Enabled;
        self.restart.clear_backoff();
        self.restart.reset_failure_budget();

        if self.running.is_some() && !matches!(self.state, State::Disabled | State::Killed) {
            return;
        }

        self.start_requested = true;
        self.clear_logs_on_start = false;
        if matches!(self.state, State::Disabled) && self.running.is_none() {
            self.state = State::Pending;
        }
        if let Some(running) = &mut self.running {
            running.cancel();
            self.state = State::Killed;
        }
    }

    /// Enable a disabled job without starting a run: it returns to its outcome, or to pending,
    /// where an on-start job is scheduled as at session start and a manual one waits.
    fn enable_without_start(&mut self) {
        self.desired = DesiredState::Enabled;
        self.start_requested = false;
        self.clear_logs_on_start = false;
        self.restart.clear_backoff();
        if matches!(self.state, State::Disabled) && self.running.is_none() {
            self.state = self.resumed_job_state();
        }
    }

    /// The state a disabled job returns to when it is enabled without a start: a job that
    /// finished on its own keeps its outcome; one that never ran, or that micromux interrupted,
    /// is pending again.
    fn resumed_job_state(&self) -> State {
        match (self.last_exit_code, self.last_run_stopped) {
            (Some(exit_code), false) => State::Exited { exit_code },
            _ => State::Pending,
        }
    }

    fn disable(&mut self) {
        self.desired = DesiredState::Disabled;
        self.start_requested = false;
        self.clear_logs_on_start = false;
        self.restart.clear_backoff();
        self.state = State::Disabled;
        if let Some(running) = &mut self.running {
            running.cancel();
        }
    }

    /// Closes the current run, which ended as `end` says with `exit_code`.
    fn finish_current_run(&mut self, spec: &ServiceSpec, exit_code: i32, end: &mut RunEnd) {
        // Preserve the generation and exit code before dropping the run handle so an exited or
        // disabled service can still be projected with an accurate `run_generation`/`last_exit_code`.
        let Some(running) = self.running.take() else {
            self.finish_run_state(spec, exit_code, None, false, false, end.finished_at);
            return;
        };
        let stopped = running.stop_requested;
        let stable = running.stable(end.exited_at);
        // A reader that finished already reserves nothing.
        if let Some(log_reader) = end.log_reader.take().filter(|_| !running.reader_finished) {
            self.draining_log_readers.push(DrainingLogReader {
                run_id: running.run_id,
                handle: log_reader,
                cancel_at: Some(tokio::time::Instant::now() + POST_EXIT_DRAIN_GRACE),
            });
        }
        self.finish_run_state(
            spec,
            exit_code,
            Some(running.run_id),
            stable,
            stopped,
            end.finished_at,
        );
    }

    fn cancel_due_drains(&mut self, service_id: &ServiceID, now: tokio::time::Instant) {
        for draining in &mut self.draining_log_readers {
            if draining.cancel_if_due(now) {
                tracing::debug!(
                    %service_id,
                    run_id = draining.run_id.get(),
                    "capping post-exit log drain"
                );
            }
        }
    }

    /// Releases a reader whether its completion arrives before or after process exit.
    ///
    /// If completion wins the race, clearing the live handle prevents `finish_current_run` from
    /// parking a reader whose only completion event has already been consumed.
    fn finish_log_reader(&mut self, run_id: RunId) {
        if let Some(running) = &mut self.running
            && running.run_id == run_id
        {
            running.reader_finished = true;
        }
        if let Some(idx) = self
            .draining_log_readers
            .iter()
            .position(|draining| draining.run_id == run_id)
        {
            self.draining_log_readers.remove(idx);
        }
    }

    fn finish_run_state(
        &mut self,
        spec: &ServiceSpec,
        exit_code: i32,
        finished_run_id: Option<RunId>,
        stable: bool,
        stopped: bool,
        ended_at: tokio::time::Instant,
    ) {
        if let Some(run_id) = finished_run_id {
            self.last_run_id = Some(run_id);
        }
        self.last_run_stopped = stopped;
        self.uptime_started_at = None;
        self.started_at_unix_ms = None;
        self.last_exit_code = Some(exit_code);
        if self.desired == DesiredState::Disabled {
            self.state = State::Disabled;
            self.restart.clear_backoff();
        } else if spec.kind == crate::ServiceKind::Job && stopped && !self.start_requested {
            // A job interrupted by micromux did not finish: it is pending again, like one that
            // never ran, whatever its exit status.
            self.state = State::Pending;
            self.restart.clear_backoff();
        } else {
            self.state = State::Exited { exit_code };
            if self.start_requested {
                self.restart.clear_backoff();
            } else if self.will_auto_restart(&spec.restart, exit_code) {
                // A job's retries count every failed attempt, however long each ran; only an
                // explicit restart or enable resets them.
                self.restart
                    .apply_backoff(stable && spec.kind == crate::ServiceKind::Service, ended_at);
            } else {
                self.restart.clear_backoff();
            }
        }
    }

    fn will_auto_restart(&self, policy: &service::RestartPolicy, exit_code: i32) -> bool {
        match policy {
            service::RestartPolicy::Always | service::RestartPolicy::UnlessStopped => true,
            service::RestartPolicy::Never => false,
            service::RestartPolicy::OnFailure { max_attempts } => {
                if exit_code == 0 {
                    false
                } else if max_attempts.is_none() {
                    true
                } else {
                    self.restart
                        .remaining_failure_restarts(policy)
                        .is_some_and(|remaining| remaining > 0)
                }
            }
        }
    }
}

/// Project a service's runtime state through the desired/execution table into a wire snapshot. Pure
/// (no lock, no writer) so it can be unit-tested in isolation. `uptime` is left `None` here and
/// refreshed at read time by the model from the returned start instant.
pub(super) fn project_snapshot(
    service: &Service,
    runtime: &ServiceRuntime,
) -> (ServiceSnapshot, Option<std::time::Instant>) {
    let running = runtime.running.is_some();
    let ran_before = runtime.last_run_id.is_some();
    let execution = project_execution(
        running,
        &runtime.state,
        ran_before,
        !runtime.blocked_on.is_empty(),
    );
    let execution = match (service.spec.kind, execution, runtime.last_exit_code) {
        (crate::ServiceKind::Job, Execution::Exited, Some(0))
            if !runtime.start_requested && !runtime.last_run_stopped =>
        {
            Execution::Completed
        }
        (crate::ServiceKind::Job, Execution::Exited, Some(exit_code))
            if !runtime.last_run_stopped
                && (runtime.desired == DesiredState::Disabled
                    || (!runtime.start_requested
                        && !runtime.will_auto_restart(&service.spec.restart, exit_code))) =>
        {
            Execution::Failed
        }
        // A job asked to run is about to, so it never reads as idle meanwhile.
        (crate::ServiceKind::Job, Execution::Pending, _) if runtime.start_requested => {
            Execution::Starting
        }
        (_, execution, _) => execution,
    };
    let health = match (execution, &runtime.state) {
        (Execution::Running, State::Running { health }) => *health,
        _ => None,
    };
    let current_config = RunConfig::from(service);
    let run_config = runtime.run_config.as_ref().unwrap_or(&current_config);
    let restart_state = runtime.restart.active_restart_state(&service.spec.restart);
    let snapshot = ServiceSnapshot {
        id: service.id.clone(),
        name: service.display_name().to_string(),
        origin: match service.origin {
            ServiceOrigin::Configured => OriginKind::Configured,
            ServiceOrigin::Dynamic(_) => OriginKind::Dynamic,
        },
        dynamic: match &service.origin {
            ServiceOrigin::Configured => None,
            ServiceOrigin::Dynamic(origin) => Some(DynamicServiceInfo {
                created_at_unix_ms: origin.created_at_unix_ms,
                expires_at_unix_ms: origin.expires_at_unix_ms,
                owner: origin.owner.clone(),
                revision: origin.revision,
            }),
        },
        retired: runtime.retired,
        retired_at_unix_ms: runtime.retired_at_unix_ms,
        kind: service.spec.kind,
        manual: service.startup_mode == StartupMode::Manual,
        desired: match runtime.desired {
            DesiredState::Enabled => Desired::Enabled,
            DesiredState::Disabled => Desired::Disabled,
        },
        execution,
        health,
        run_generation: runtime.run_generation(),
        pid: runtime.running.as_ref().and_then(|running| running.pid),
        started_at_unix_ms: runtime.started_at_unix_ms,
        advertised_ports: run_config.advertised_ports.clone(),
        healthcheck_configured: run_config.healthcheck.is_some(),
        healthcheck: run_config.healthcheck.as_ref().map(HealthcheckConfig::from),
        stop_grace_period: run_config.stop_grace_period,
        stop_signal: run_config.stop_signal,
        config_stale: runtime.config_stale(service),
        restart_state,
        last_exit_code: runtime.last_exit_code,
        command: run_config.command.clone(),
        working_dir: Some(run_config.working_dir.clone()),
        uptime: None,
        restart_policy: service.spec.restart.clone(),
        log_display: service.log_display.clone(),
        last_cleanup: runtime.last_cleanup.clone(),
        dependency_failure: if execution == Execution::Blocked {
            runtime.dependency_failure.clone()
        } else {
            None
        },
        depends_on: service.spec.depends_on.clone(),
        resource: runtime
            .running
            .as_ref()
            .and_then(|running| running.resource.clone())
            .or_else(|| service.spec.resource.clone()),
        waiting_for_resource: runtime.waiting_for_resource,
    };
    (snapshot, runtime.uptime_started_at)
}

/// The lease a dynamic service actually gets, from the request and the session cap. Pure so the
/// clamp table is unit-testable: omitted or `"none"` fall to the policy default (the cap itself,
/// or unbounded when the policy is uncapped); a bounded request is clamped to the cap.
fn effective_lifetime(
    max_lifetime: Option<Duration>,
    requested: Option<Lease>,
) -> Option<Duration> {
    match (requested, max_lifetime) {
        (None | Some(Lease::Unbounded), maximum) => maximum,
        (Some(Lease::After(requested)), Some(maximum)) => Some(requested.min(maximum)),
        (Some(Lease::After(requested)), None) => Some(requested),
    }
}

/// Current wall-clock time in Unix milliseconds, matching the unix-ms convention of log-entry
/// timestamps so a run's start can be correlated with log `since` filters. `None` if the clock
/// reads before the epoch or overflows `u64` (never in practice).
fn unix_now_ms() -> Option<u64> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    u64::try_from(elapsed.as_millis()).ok()
}

/// Sleeps until `deadline`, or forever without one: an optional timer arm of a `select!`.
async fn sleep_until_some(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn service_event(
    run_generation: u64,
    kind: ServiceEventKind,
    detail: impl Into<String>,
) -> ServiceEvent {
    ServiceEvent {
        seq: 0,
        at_unix_ms: unix_now_ms().unwrap_or_default(),
        run_generation,
        kind,
        detail: detail.into(),
        exit_code: None,
        pid: None,
        delay_ms: None,
        blocked_on: None,
    }
}

/// The decisive desired/execution mapping. Two rows carry the weight: *running + Disabled →
/// Stopping*, so a disabled service that is still draining is never reported as already-Exited; and
/// *not running + blocked → Blocked*, so a service whose restart is waiting on a dependency is not
/// reported under the state it happens to be sitting in (`Pending` before its first run, `Exited`
/// after every later one).
fn project_execution(running: bool, state: &State, ran_before: bool, blocked: bool) -> Execution {
    if running {
        match state {
            State::Running { .. } => Execution::Running,
            // A process is live but a stop/restart is in flight (Killed), or it is draining after a
            // disable (Disabled). Either way: Stopping.
            State::Killed | State::Disabled => Execution::Stopping,
            // Starting, or a transient where a run handle exists while the state still reads
            // Pending/Exited.
            State::Starting | State::Pending | State::Exited { .. } => Execution::Starting,
        }
    } else {
        match state {
            State::Pending => {
                if blocked {
                    Execution::Blocked
                } else {
                    Execution::Pending
                }
            }
            State::Starting | State::Running { .. } => Execution::Starting,
            State::Killed => Execution::Stopping,
            State::Exited { .. } => {
                if blocked {
                    Execution::Blocked
                } else {
                    Execution::Exited
                }
            }
            State::Disabled => {
                if ran_before {
                    Execution::Exited
                } else {
                    Execution::Pending
                }
            }
        }
    }
}

fn load_services_from_disk(reload: &ReloadConfig) -> Result<LoadedServices, String> {
    let raw = crate::config::read_config_file(&reload.config_path)
        .map_err(|err| format!("read {}: {err}", reload.config_path.display()))?;
    let mut diagnostics = Vec::new();
    let mut config = crate::config::from_str(
        &raw,
        &reload.config_dir,
        0usize,
        reload.strict_override,
        &mut diagnostics,
    )
    .map_err(|err| format!("parse {}: {err}", reload.config_path.display()))?;
    // The config path keys per-session state such as the cleanup files, which a reload must keep.
    config.config_path = Some(reload.config_path.clone());
    let errors = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.severity == Severity::Error)
        .map(|diagnostic| diagnostic.message.clone())
        .collect::<Vec<_>>();
    if !errors.is_empty() {
        return Err(format!(
            "parse {}: {}",
            reload.config_path.display(),
            errors.join("; ")
        ));
    }
    // The running services already received values derived from the session settings, so a
    // change would leave them inconsistent with anything started afterwards.
    if !config
        .config
        .session
        .same_settings(&reload.session.settings)
    {
        return Err(format!(
            "the session settings (`session`, `allocate_ports`, `routes`, `proxy`) in {} changed; \
             restart the session to apply them",
            reload.config_path.display()
        ));
    }
    let loaded = crate::load_services(&config, &reload.session.environment)
        .map_err(|err| format!("normalize {}: {err}", reload.config_path.display()))?;
    ServiceGraph::new(&loaded.services)
        .map_err(|err| format!("validate {}: {err}", reload.config_path.display()))?;
    Ok(loaded)
}

async fn load_services_from_disk_async(reload: ReloadConfig) -> Result<LoadedServices, String> {
    tokio::task::spawn_blocking(move || load_services_from_disk(&reload))
        .await
        .map_err(|err| format!("config reload task failed: {err}"))?
}

/// Refuses `updated` definitions that add, remove, or change the resource of a service whose run
/// is live or that has a start to come.
///
/// The run keeps the resource it started with, and the session claimed the resource of the
/// current definition for the start to come, so another one in the definition would let the
/// session start or stop runs of a resource it does not hold.
fn reject_resource_changes_of_started_services(
    current: &ServiceMap,
    runtimes: &HashMap<ServiceID, ServiceRuntime>,
    updated: &ServiceMap,
) -> Result<(), String> {
    let changed = updated
        .iter()
        .filter(|(service_id, service)| {
            let (Some(runtime), Some(current)) =
                (runtimes.get(*service_id), current.get(*service_id))
            else {
                return false;
            };
            let pinned = match &runtime.running {
                Some(running) => Some(&running.resource),
                None if schedule::has_pending_start(current, runtime) => {
                    Some(&current.spec.resource)
                }
                None => None,
            };
            pinned.is_some_and(|resource| *resource != service.spec.resource)
        })
        .map(|(service_id, _)| service_id.as_str())
        .collect::<Vec<_>>();
    if changed.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the config changes the resource of services that run or are to start; disable them \
             first: {}",
            changed.join(", ")
        ))
    }
}

fn validate_reloaded_services(
    current: &ServiceMap,
    runtimes: &HashMap<ServiceID, ServiceRuntime>,
    updated: &ServiceMap,
) -> Result<(), String> {
    reject_resource_changes_of_started_services(current, runtimes, updated)?;
    if let Some(id) = updated.keys().find(|id| {
        current
            .get(*id)
            .is_some_and(|service| matches!(service.origin, ServiceOrigin::Dynamic(_)))
    }) {
        return Err(format!(
            "`{id}` exists as a dynamic service in this session; rename it or restart the session to discard dynamic entries"
        ));
    }
    let configured = current
        .iter()
        .filter_map(|(id, service)| {
            (roster_entry_state(runtimes, id, service) == Some(RosterEntryState::LiveConfigured))
                .then_some(id)
        })
        .collect::<std::collections::HashSet<_>>();
    let missing = current
        .iter()
        .filter(|(id, service)| {
            roster_entry_state(runtimes, id, service) == Some(RosterEntryState::LiveConfigured)
        })
        .map(|(id, _)| id)
        .filter(|service_id| !updated.contains_key(*service_id))
        .map(|id| (*id).clone())
        .collect::<Vec<_>>();
    let added = updated
        .keys()
        .filter(|service_id| !configured.contains(*service_id))
        .cloned()
        .collect::<Vec<_>>();

    match (missing.is_empty(), added.is_empty()) {
        (true, true) => Ok(()),
        (false, true) => Err(format!(
            "config reload cannot remove services while the session is running: {}",
            missing.join(", ")
        )),
        (true, false) => Err(format!(
            "config reload cannot add services while the session is running; use reconcile_config: {}",
            added.join(", ")
        )),
        (false, false) => Err(format!(
            "config reload cannot add/remove services while the session is running; use reconcile_config; removed: {}; added: {}",
            missing.join(", "),
            added.join(", ")
        )),
    }
}

fn sync_model(writer: &SessionModelWriter, service: &Service, runtime: &ServiceRuntime) {
    let (snapshot, started_at) = project_snapshot(service, runtime);
    writer.write_snapshot(snapshot, started_at);
}

#[cfg(test)]
struct TestEventSink {
    tx: mpsc::Sender<Event>,
}

#[cfg(test)]
impl TestEventSink {
    fn new(tx: mpsc::Sender<Event>) -> Self {
        Self { tx }
    }

    fn forward(&self, event: Event) {
        let _ = self.tx.try_send(event);
    }
}

fn sorted_variables(
    variables: &indexmap::IndexMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    variables
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// The session's own environment: the session-wide `env_file`, read from disk now with the
/// resolver every configured service uses, and the session's variables over it.
///
/// It blocks on the filesystem, so the scheduler runs it on a blocking thread.
fn session_environment(
    config_dir: &Path,
    entries: &[crate::config::EnvFile],
    session: &crate::SessionEnvironment,
) -> EnvironmentResult {
    let supervisor_environment = std::env::vars().collect();
    let files = crate::service::load_session_env_files(
        config_dir,
        entries,
        &supervisor_environment,
        session,
        &mut Vec::new(),
    )
    .map_err(|err| {
        CommandRejection::ConfigReload(format!("cannot resolve the session environment: {err}"))
    })?;
    let mut variables = files.into_iter().collect();
    session.apply_to(&mut variables);
    Ok(ResolvedEnvironment {
        variables: sorted_variables(&variables),
        stale: false,
    })
}

/// A command's acknowledgement, held back until the scheduling pass the command triggers has run.
enum Reply {
    Service(
        Option<ReplyAck<Vec<ServiceCommandAck>>>,
        ServiceCommandResult,
    ),
    Dynamic(Option<ReplyAck<DynamicServiceAck>>, DynamicServiceResult),
    Reconcile(ReplyAck<ReconcileReceipt>, ReconcileResult),
    Reservation(
        ReplyAck<crate::session::ReservationReply>,
        Box<ReservationResult>,
    ),
}

impl Reply {
    fn send(self) {
        match self {
            Self::Service(ack, result) => SchedulerRuntime::reply(ack, result),
            Self::Dynamic(ack, result) => SchedulerRuntime::reply_dynamic(ack, result),
            Self::Reconcile(ack, result) => ack.send(result),
            Self::Reservation(ack, result) => ack.send(*result),
        }
    }
}

struct SchedulerRuntime {
    services: HashMap<ServiceID, ServiceRuntime>,
    reload_config: Option<ReloadConfig>,
    /// The size of the session's terminals, which every run's terminal follows.
    pty_size: watch::Sender<portable_pty::PtySize>,
    events_tx: mpsc::UnboundedSender<ProcessEvent>,
    /// Whether a run started since the last scan for services to start, which gets to admit its
    /// dependents before any later run event is handled, such as the same run's exit.
    start_unscanned: bool,
    #[cfg(test)]
    test_events: TestEventSink,
    writer: SessionModelWriter,
    shutdown: CancellationToken,
    config_dir: PathBuf,
    /// The session-wide `env_file` of the config last loaded, which follows config reloads.
    session_env_files: crate::SessionEnvFiles,
    dynamic_policy: DynamicServicesPolicy,
    /// The latched session; holding it keeps the session registered until the scheduler has
    /// drained every service.
    session: std::sync::Arc<crate::session::SessionContext>,
    /// The live summary adapters read, whose route owners follow config reloads.
    session_status: crate::SessionStatus,
    default_log_retention: LogRetention,
    default_log_display: LogDisplay,
    idempotency: VecDeque<IdempotencyRecord>,
    /// This session's requests for resources, by resource.
    claims: std::collections::BTreeMap<String, reservations::Standing>,
    /// When the poll timer next checks on queued requests and releases.
    next_reservation_poll: Option<tokio::time::Instant>,
}

struct SchedulerResources {
    reload_config: Option<ReloadConfig>,
    events_tx: mpsc::UnboundedSender<ProcessEvent>,
    #[cfg(test)]
    test_events: TestEventSink,
    writer: SessionModelWriter,
    shutdown: CancellationToken,
    config_dir: PathBuf,
    session_env_files: crate::SessionEnvFiles,
    dynamic_policy: DynamicServicesPolicy,
    /// The latched session; holding it keeps the session registered until the scheduler has
    /// drained every service.
    session: std::sync::Arc<crate::session::SessionContext>,
    session_status: crate::SessionStatus,
    default_log_retention: LogRetention,
    default_log_display: LogDisplay,
}

#[derive(Clone)]
struct IdempotencyRecord {
    key: String,
    digest: u64,
    service: ServiceID,
    revision: u64,
    ack: DynamicServiceAck,
}

/// A dynamic service definition whose working directory passed policy and whose lease is decided.
struct MaterializedSpec {
    spec: ServiceSpec,
    /// Canonical directory the service runs in, which [`Service`] records in the spec as well.
    working_dir: PathBuf,
    lifetime: Option<Duration>,
}

impl SchedulerRuntime {
    fn new(services: &ServiceMap, resources: SchedulerResources) -> Self {
        let services = services
            .iter()
            .map(|(service_id, service)| {
                (
                    service_id.clone(),
                    ServiceRuntime::new(ServiceRuntimeInit::from(service)),
                )
            })
            .collect();
        let SchedulerResources {
            reload_config,
            events_tx,
            #[cfg(test)]
            test_events,
            writer,
            shutdown,
            config_dir,
            session_env_files,
            dynamic_policy,
            session,
            session_status,
            default_log_retention,
            default_log_display,
        } = resources;

        Self {
            services,
            reload_config,
            pty_size: watch::Sender::new(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            }),
            events_tx,
            start_unscanned: false,
            #[cfg(test)]
            test_events,
            writer,
            shutdown,
            config_dir,
            session_env_files,
            dynamic_policy,
            session,
            session_status,
            default_log_retention,
            default_log_display,
            idempotency: VecDeque::new(),
            claims: std::collections::BTreeMap::new(),
            next_reservation_poll: None,
        }
    }

    /// Recomputes which service owns each route from the live configured services and publishes
    /// it to the session summary, which the control plane, the TUI and the proxy lease follow.
    ///
    /// Dynamic and retired services never own a route, so the owners match those of a session
    /// started with the current config.
    fn publish_route_owners(&self, services: &ServiceMap) {
        let live_configured = services
            .iter()
            .filter(|(service_id, service)| {
                roster_entry_state(&self.services, service_id, service)
                    == Some(RosterEntryState::LiveConfigured)
            })
            .collect::<Vec<_>>();
        self.session_status.set_route_owners(|port| {
            crate::session::route_owner(port, live_configured.iter().copied())
        });
    }

    /// Re-project a single service into the model. Both shared borrows (`services` meta and the
    /// runtime map) are disjoint from the writer field, so this never holds a lock across an await.
    fn sync(&self, services: &ServiceMap, service_id: &ServiceID) {
        if let (Some(service), Some(runtime)) =
            (services.get(service_id), self.services.get(service_id))
        {
            sync_model(&self.writer, service, runtime);
        }
    }

    fn sync_all(&self, services: &ServiceMap) {
        for service_id in services.keys() {
            self.sync(services, service_id);
        }
    }

    fn append_event(
        &self,
        service_id: &ServiceID,
        kind: ServiceEventKind,
        detail: impl Into<String>,
    ) {
        let generation = self
            .services
            .get(service_id)
            .map_or(0, ServiceRuntime::run_generation);
        self.writer
            .append_event(service_id, service_event(generation, kind, detail));
    }

    /// The terminal of the service's live run, when it is the run `run` names, if any.
    fn running_pty(
        &self,
        service_id: &ServiceID,
        run: Option<u64>,
    ) -> Result<&pty::PtyHandles, pty::PtyInputDrop> {
        self.services
            .get(service_id)
            .and_then(|runtime| runtime.running.as_ref())
            .filter(|running| run.is_none_or(|run| running.run_id.get() == run))
            .and_then(|running| running.pty.as_ref())
            .ok_or(pty::PtyInputDrop::WriterStopped)
    }

    fn report_input_drop(
        &mut self,
        service_id: &ServiceID,
        input_kind: &str,
        result: Result<(), pty::PtyInputDrop>,
    ) {
        if let Err(err) = result {
            self.record_input_drop(service_id, input_kind, &err.to_string());
        }
    }

    fn record_input_drop(&mut self, service_id: &ServiceID, input_kind: &str, reason: &str) {
        let Some(runtime) = self.services.get_mut(service_id) else {
            tracing::warn!(
                service_id,
                input_kind,
                error = %reason,
                "terminal input was discarded for an unknown service"
            );
            return;
        };
        if !runtime.input_drops.record(tokio::time::Instant::now()) {
            return;
        }

        tracing::warn!(
            service_id,
            input_kind,
            error = %reason,
            "terminal input was discarded before reaching the service"
        );
        self.append_event(
            service_id,
            ServiceEventKind::InputDropped,
            format!("terminal {input_kind} discarded: {reason}"),
        );
    }

    fn next_input_drop_report(&self) -> Option<tokio::time::Instant> {
        self.services
            .values()
            .filter_map(|runtime| runtime.input_drops.report_at)
            .min()
    }

    fn report_due_input_drops(&mut self) {
        let now = tokio::time::Instant::now();
        let due = self
            .services
            .iter_mut()
            .filter_map(|(service_id, runtime)| {
                runtime
                    .input_drops
                    .take_due(now)
                    .map(|count| (service_id.clone(), count))
            })
            .collect::<Vec<_>>();
        for (service_id, count) in due {
            tracing::warn!(
                %service_id,
                count,
                "additional terminal input was discarded"
            );
            self.append_event(
                &service_id,
                ServiceEventKind::InputDropped,
                format!(
                    "{count} additional terminal input {} discarded",
                    if count == 1 {
                        "batch was"
                    } else {
                        "batches were"
                    }
                ),
            );
        }
    }

    async fn run(
        &mut self,
        services: &mut ServiceMap,
        commands_rx: &mut mpsc::Receiver<Command>,
        pty_input_rx: &mut mpsc::Receiver<PreparedPtyInput>,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
    ) {
        let mut pty_input_closed = false;
        // The initial scheduling pass is the first one due.
        let mut pass_due = true;
        loop {
            tracing::debug!("waiting for scheduling event");
            // Snapshot time-based work before selecting. Without explicit timer arms, restart
            // backoffs, lease expiry, and capped reader drains would wait for an unrelated event.
            let next_backoff = self.next_backoff();
            let next_expiry = self.next_expiry();
            let next_drain_deadline = self.next_drain_deadline();
            let next_input_drop_report = self.next_input_drop_report();
            let next_grant_check = self.next_grant_check();
            self.next_reservation_poll = self.needs_poll().then(|| {
                self.next_reservation_poll
                    .unwrap_or_else(|| tokio::time::Instant::now() + reservations::POLL_INTERVAL)
            });
            let next_reservation_poll = self.next_reservation_poll;
            let mut replies = Vec::new();
            let needs_schedule = tokio::select! {
                () = self.shutdown.cancelled() => {
                    tracing::debug!("exiting scheduler");
                    break;
                }
                command = commands_rx.recv() => {
                    let Some(command) = command else {
                        break;
                    };
                    replies.extend(self.handle_command(services, events_rx, command).await);
                    !replies.is_empty()
                }
                input = async {
                    if pty_input_closed {
                        std::future::pending().await
                    } else {
                        pty_input_rx.recv().await
                    }
                } => {
                    let Some(input) = input else {
                        pty_input_closed = true;
                        continue;
                    };
                    let service_id = input.service_id().to_string();
                    let input_kind = input.kind().as_str();
                    let result = self
                        .running_pty(&service_id, input.run())
                        .and_then(|pty| pty.write_input(input));
                    self.report_input_drop(&service_id, input_kind, result);
                    false
                }
                // A scan owed to a start comes first, see `start_unscanned`.
                event = events_rx.recv(), if !self.start_unscanned => {
                    let Some(event) = event else {
                        break;
                    };
                    self.handle_event(services, event)
                }
                () = sleep_until_some(next_backoff) => true,
                () = sleep_until_some(next_expiry) => self.expire_due(services),
                () = sleep_until_some(next_drain_deadline) => {
                    self.cancel_due_drains();
                    false
                },
                () = sleep_until_some(next_input_drop_report) => {
                    self.report_due_input_drops();
                    false
                }
                // Before a deadline this only looks at the wall clock and sleeps again.
                () = sleep_until_some(next_grant_check) => {
                    self.check_due_grants(services, events_rx).await
                }
                () = sleep_until_some(next_reservation_poll) => {
                    self.next_reservation_poll = None;
                    self.poll_reservations(services, events_rx).await;
                    true
                }
                // A pass that ended at a store transaction wakes the scheduler again, as late as
                // any other source, so timers and commands get their turn in between.
                // So does a start that a store await took in, whose scan is owed.
                () = std::future::ready(()), if pass_due || self.start_unscanned => true,
            } || pass_due
                || self.start_unscanned;

            if !self.shutdown.is_cancelled() && needs_schedule {
                // The commands that arrived meanwhile apply before the pass, so it starts nothing
                // they turn off, such as a service a grant the poll just noticed would start but
                // a disable waiting here cancels. Only those present now: later ones wait for the
                // next wake, so they cannot hold back the pass and the replies.
                for _ in 0..commands_rx.len() {
                    if self.shutdown.is_cancelled() {
                        break;
                    }
                    let Ok(command) = commands_rx.try_recv() else {
                        break;
                    };
                    replies.extend(self.handle_command(services, events_rx, command).await);
                }
            }
            if !self.shutdown.is_cancelled() {
                // Retirement can become evictable only after later process/log-reader events
                // arrive, so enforce the bounded tombstone roster after every scheduler wake
                // rather than only on insertion.
                self.evict_retired(services);
                pass_due = needs_schedule && self.schedule_pass(services, events_rx).await;
            }
            // Acknowledge only once the pass the commands trigger has run, so a caller that reads
            // the session right after the reply sees the command's effects, such as a restarted
            // dependency's dependents no longer failed.
            for reply in replies {
                reply.send();
            }
            if self.shutdown.is_cancelled() {
                break;
            }
        }
    }

    fn require_dynamic_enabled(&self) -> Result<(), CommandRejection> {
        if self.dynamic_policy.enabled {
            Ok(())
        } else {
            Err(CommandRejection::PolicyDenied(
                "set control.dynamic_services.enabled: true in micromux.yaml and restart the session"
                    .to_string(),
            ))
        }
    }

    /// Actionable guidance for a command that hit a retired service, matched to how it retired:
    /// a reconcile-removed configured service revives through the config file, everything else
    /// through `replace_dynamic_service`.
    fn retired_guidance(reason: RetiredReason) -> &'static str {
        match reason {
            RetiredReason::Removed => {
                "the service was removed from micromux.yaml; re-add it and run reconcile_config to revive it"
            }
            RetiredReason::Stopped | RetiredReason::Expired | RetiredReason::Unknown => {
                "the dynamic service is retired; use replace_dynamic_service to revive it"
            }
        }
    }

    fn validate_service_id(id: &str) -> Result<(), CommandRejection> {
        if crate::spec::service_id_is_valid(id) {
            Ok(())
        } else {
            Err(CommandRejection::InvalidSpec(format!(
                "service id `{id}` must match [A-Za-z0-9._-]{{1,64}}"
            )))
        }
    }

    fn request_digest(
        operation: &str,
        expected_revision: Option<u64>,
        params: &DynamicServiceParams,
    ) -> Result<u64, CommandRejection> {
        let bytes = serde_json::to_vec(&(operation, expected_revision, params)).map_err(|err| {
            CommandRejection::InvalidSpec(format!("failed to encode request: {err}"))
        })?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        Ok(hasher.finish())
    }

    fn replay_idempotent(
        &self,
        key: Option<&str>,
        digest: u64,
        services: &ServiceMap,
    ) -> Result<Option<DynamicServiceAck>, CommandRejection> {
        let Some(key) = key else {
            return Ok(None);
        };
        let Some(record) = self.idempotency.iter().find(|record| record.key == key) else {
            return Ok(None);
        };
        if record.digest != digest {
            return Err(CommandRejection::PolicyDenied(
                "idempotency key reused with a different request".to_string(),
            ));
        }
        let revision_matches =
            services
                .get(&record.service)
                .and_then(|service| match &service.origin {
                    ServiceOrigin::Configured => None,
                    ServiceOrigin::Dynamic(origin) => Some(origin.revision),
                })
                == Some(record.revision);
        if !revision_matches {
            return Ok(None);
        }
        let mut ack = record.ack.clone();
        ack.idempotent_replay = true;
        Ok(Some(ack))
    }

    fn remember_idempotent(&mut self, key: Option<String>, digest: u64, ack: &DynamicServiceAck) {
        let Some(key) = key else {
            return;
        };
        self.idempotency.retain(|record| record.key != key);
        while self.idempotency.len() >= IDEMPOTENCY_WINDOW {
            self.idempotency.pop_front();
        }
        self.idempotency.push_back(IdempotencyRecord {
            key,
            digest,
            service: ack.service.clone(),
            revision: ack.revision,
            ack: ack.clone(),
        });
    }

    fn effective_lifetime(&self, requested: Option<Lease>) -> Option<Duration> {
        effective_lifetime(self.dynamic_policy.max_lifetime, requested)
    }

    fn expiry_deadline(lifetime: Duration) -> Result<tokio::time::Instant, CommandRejection> {
        tokio::time::Instant::now()
            .checked_add(lifetime)
            .ok_or_else(|| {
                CommandRejection::InvalidSpec(
                    "effective expires_after is too large for the monotonic clock".to_string(),
                )
            })
    }

    fn lease_deadlines(
        lifetime: Option<Duration>,
    ) -> Result<(Option<tokio::time::Instant>, Option<u64>), CommandRejection> {
        let expires_at = lifetime.map(Self::expiry_deadline).transpose()?;
        let now = unix_now_ms().unwrap_or_default();
        let expires_at_unix_ms = lifetime.map(|lifetime| {
            let lifetime_ms = u64::try_from(lifetime.as_millis()).unwrap_or(u64::MAX);
            now.saturating_add(lifetime_ms)
        });
        Ok((expires_at, expires_at_unix_ms))
    }

    fn lease_detail(expires_at_unix_ms: Option<u64>) -> String {
        expires_at_unix_ms.map_or_else(
            || "lease is unbounded".to_string(),
            |expires_at| format!("lease expires at {expires_at}"),
        )
    }

    fn materialize_spec(
        &self,
        services: &ServiceMap,
        params: &DynamicServiceParams,
    ) -> Result<MaterializedSpec, CommandRejection> {
        let base = if let Some(from_service) = &params.from_service {
            services
                .get(from_service)
                .map(|service| service.spec.clone())
                .ok_or_else(|| {
                    CommandRejection::InvalidSpec(format!(
                        "from_service `{from_service}` does not exist"
                    ))
                })?
        } else {
            ServiceSpec::default()
        };
        let mut spec = params.spec.clone().apply_to(base);
        // A cleanup belongs to the configured service: run for a clone started `from_service`, it
        // would tear down what the original still uses, such as its Compose project.
        spec.cleanup = None;
        spec.normalize()
            .map_err(|err| CommandRejection::InvalidSpec(err.to_string()))?;
        spec.command.extend(params.extra_args.clone());
        // Like a configured service, a dynamic one sits on the session-wide env files as the
        // last config load resolved them, and sees the session variables too, which it cannot
        // shadow.
        let mut environment = self.session_env_files.values.clone();
        environment.extend(std::mem::take(&mut spec.environment));
        spec.environment = environment;
        self.session.environment.apply_to(&mut spec.environment);

        let working_dir = spec
            .working_dir
            .clone()
            .unwrap_or_else(|| self.config_dir.clone());
        let working_dir = if working_dir.is_absolute() {
            working_dir
        } else {
            self.config_dir.join(working_dir)
        };
        let working_dir = std::fs::canonicalize(&working_dir).map_err(|err| {
            CommandRejection::InvalidSpec(format!(
                "working directory `{}` cannot be resolved: {err}",
                working_dir.display()
            ))
        })?;
        if !self
            .dynamic_policy
            .allowed_working_roots
            .iter()
            .filter_map(|root| std::fs::canonicalize(root).ok())
            .any(|root| working_dir.starts_with(root))
        {
            return Err(CommandRejection::PolicyDenied(format!(
                "working directory `{}` is outside control.dynamic_services.allowed_working_roots",
                working_dir.display()
            )));
        }
        Ok(MaterializedSpec {
            spec,
            working_dir,
            lifetime: self.effective_lifetime(params.expires_after),
        })
    }

    fn validate_candidate(
        &self,
        services: &ServiceMap,
        candidate: &Service,
    ) -> Result<(), CommandRejection> {
        if matches!(candidate.origin, ServiceOrigin::Dynamic(_)) {
            // Recheck the opened directory: its path could have been replaced between the policy
            // check and `Service` anchoring it.
            let working_dir = candidate
                .spawn_working_directory()
                .map_err(|err| CommandRejection::InvalidSpec(err.to_string()))?;
            let working_dir = std::fs::canonicalize(working_dir.as_path()).map_err(|err| {
                CommandRejection::InvalidSpec(format!(
                    "anchored working directory `{}` cannot be resolved: {err}",
                    working_dir.as_path().display()
                ))
            })?;
            if !self
                .dynamic_policy
                .allowed_working_roots
                .iter()
                .filter_map(|root| std::fs::canonicalize(root).ok())
                .any(|root| working_dir.starts_with(root))
            {
                return Err(CommandRejection::PolicyDenied(format!(
                    "anchored working directory `{}` is outside control.dynamic_services.allowed_working_roots",
                    working_dir.display()
                )));
            }
        }
        for dependency in &candidate.spec.depends_on {
            if dependency.service == candidate.id {
                return Err(CommandRejection::InvalidSpec(format!(
                    "service `{}` cannot depend on itself",
                    candidate.id
                )));
            }
            let Some(runtime) = self.services.get(&dependency.service) else {
                return Err(CommandRejection::InvalidSpec(format!(
                    "service `{}` depends on unknown `{}`",
                    candidate.id, dependency.service
                )));
            };
            if let Some(reason) = runtime.retired {
                return Err(CommandRejection::InvalidSpec(format!(
                    "service `{}` depends on retired service `{}`; {}",
                    candidate.id,
                    dependency.service,
                    Self::retired_guidance(reason)
                )));
            }
        }
        let mut union = services.clone();
        union.insert(candidate.id.clone(), candidate.clone());
        ServiceGraph::new(&union).map_err(|err| CommandRejection::InvalidSpec(err.to_string()))?;
        Ok(())
    }

    fn dynamic_origin(service: &Service) -> Result<&DynamicOrigin, CommandRejection> {
        match &service.origin {
            ServiceOrigin::Dynamic(origin) => Ok(origin),
            ServiceOrigin::Configured => Err(CommandRejection::InvalidState(
                "the service is configured, not dynamic".to_string(),
            )),
        }
    }

    fn live_dynamic_count(&self, services: &ServiceMap) -> usize {
        services
            .iter()
            .filter(|(id, service)| {
                roster_entry_state(&self.services, id, service)
                    == Some(RosterEntryState::LiveDynamic)
            })
            .count()
    }

    fn require_dynamic_slot(&self, services: &ServiceMap) -> Result<(), CommandRejection> {
        let live = self.live_dynamic_count(services);
        if live < self.dynamic_policy.max_services {
            Ok(())
        } else {
            Err(CommandRejection::LimitExceeded(format!(
                "control.dynamic_services.max_services is {}; {live} dynamic services are live",
                self.dynamic_policy.max_services
            )))
        }
    }

    async fn start_dynamic(
        &mut self,
        services: &mut ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
        caller: &Caller,
        params: DynamicServiceParams,
    ) -> Result<DynamicServiceAck, CommandRejection> {
        self.require_dynamic_enabled()?;
        Self::validate_service_id(&params.service)?;
        let digest = Self::request_digest("start", None, &params)?;
        if let Some(ack) =
            self.replay_idempotent(params.idempotency_key.as_deref(), digest, services)?
        {
            return Ok(ack);
        }
        if services.contains_key(&params.service) {
            let retired_dynamic = services.get(&params.service).is_some_and(|service| {
                roster_entry_state(&self.services, &params.service, service)
                    == Some(RosterEntryState::RetiredDynamic)
            });
            let guidance = if retired_dynamic {
                "; use replace_dynamic_service to revive the retired entry"
            } else {
                ""
            };
            return Err(CommandRejection::InvalidSpec(format!(
                "service `{}` already exists{guidance}",
                params.service,
            )));
        }
        self.require_dynamic_slot(services)?;

        let MaterializedSpec {
            spec,
            working_dir,
            lifetime,
        } = self.materialize_spec(services, &params)?;
        let (expires_at, expires_at_unix_ms) = Self::lease_deadlines(lifetime)?;
        let now = unix_now_ms().unwrap_or_default();
        let origin = DynamicOrigin {
            created_at_unix_ms: now,
            expires_at_unix_ms,
            owner: params.owner.clone(),
            revision: 1,
        };
        let service = Service::dynamic(
            params.service.clone(),
            spec,
            working_dir,
            ServiceOrigin::Dynamic(origin),
            self.default_log_retention,
            self.default_log_display.clone(),
        )
        .map_err(|err| CommandRejection::InvalidSpec(err.to_string()))?;
        self.validate_candidate(services, &service)?;
        self.require_own_start(services, caller, &service)?;
        // The resource is taken before the service exists, so a refusal leaves no trace of it.
        if let Some(resource) = service.spec.resource.clone() {
            let reason = format!("taken by the start of {}", params.service);
            self.admit(services, events_rx, &resource, reason).await?;
        }

        let mut runtime = ServiceRuntime::new(ServiceRuntimeInit::from(&service));
        runtime.expires_at = expires_at;
        runtime.request_enable();
        let (snapshot, _) = project_snapshot(&service, &runtime);
        services.insert(params.service.clone(), service.clone());
        self.services.insert(params.service.clone(), runtime);
        self.writer.insert_service(snapshot, service.log_retention);
        self.append_event(
            &params.service,
            ServiceEventKind::Created,
            format!(
                "dynamic service created with revision 1; {}",
                Self::lease_detail(expires_at_unix_ms)
            ),
        );

        let ack = DynamicServiceAck::new(
            params.service,
            1,
            0,
            expires_at_unix_ms,
            &service.spec,
            false,
            false,
        );
        self.remember_idempotent(params.idempotency_key, digest, &ack);
        Ok(ack)
    }

    async fn replace_dynamic(
        &mut self,
        services: &mut ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
        caller: &Caller,
        service_id: &ServiceID,
        expected_revision: u64,
        params: DynamicServiceParams,
    ) -> Result<DynamicServiceAck, CommandRejection> {
        self.require_dynamic_enabled()?;
        if params.service != *service_id {
            return Err(CommandRejection::InvalidSpec(format!(
                "params.service `{}` does not match target `{service_id}`",
                params.service
            )));
        }
        let digest = Self::request_digest("replace", Some(expected_revision), &params)?;
        if let Some(ack) =
            self.replay_idempotent(params.idempotency_key.as_deref(), digest, services)?
        {
            return Ok(ack);
        }
        let current = services
            .get(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        let current_origin = Self::dynamic_origin(current)?;
        if current_origin.revision != expected_revision {
            return Err(CommandRejection::RevisionMismatch {
                expected: expected_revision,
                actual: current_origin.revision,
            });
        }
        let reviving = roster_entry_state(&self.services, service_id, current)
            == Some(RosterEntryState::RetiredDynamic);
        if reviving {
            self.require_dynamic_slot(services)?;
        }
        let created_at_unix_ms = current_origin.created_at_unix_ms;
        let owner = params
            .owner
            .clone()
            .or_else(|| current_origin.owner.clone());
        let revision = current_origin.revision.checked_add(1).ok_or_else(|| {
            CommandRejection::InvalidSpec(format!(
                "service `{service_id}` has exhausted its revision counter"
            ))
        })?;
        let MaterializedSpec {
            mut spec,
            working_dir,
            lifetime,
        } = self.materialize_spec(services, &params)?;
        spec.resource = reservations::replacement_resource(
            service_id,
            spec.resource.take(),
            current.spec.resource.clone(),
        )?;
        let (expires_at, expires_at_unix_ms) = Self::lease_deadlines(lifetime)?;
        let origin = DynamicOrigin {
            created_at_unix_ms,
            expires_at_unix_ms,
            owner,
            revision,
        };
        let mut candidate = current.clone();
        candidate
            .replace_spec(spec, working_dir)
            .map_err(|err| CommandRejection::InvalidSpec(err.to_string()))?;
        candidate.origin = ServiceOrigin::Dynamic(origin.clone());
        self.validate_candidate(services, &candidate)?;
        self.require_own_start(services, caller, &candidate)?;
        // The resource is taken before the live run, revision, or lease change, so a refusal
        // leaves them as they were.
        if let Some(resource) = candidate.spec.resource.clone() {
            let reason = format!("taken by the replacement of {service_id}");
            self.admit(services, events_rx, &resource, reason).await?;
        }

        let runtime = self
            .services
            .get_mut(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        let observed_generation = runtime.run_generation();
        runtime.retired = None;
        runtime.retired_at_unix_ms = None;
        runtime.expires_at = expires_at;
        runtime.reconfigure(&candidate.spec.restart);
        runtime.request_restart();
        let ack = DynamicServiceAck::new(
            service_id.clone(),
            revision,
            observed_generation,
            expires_at_unix_ms,
            &candidate.spec,
            false,
            false,
        );
        // The service exists, so it keeps its place in the map.
        services.insert(service_id.clone(), candidate);
        self.sync(services, service_id);
        self.append_event(
            service_id,
            ServiceEventKind::Replaced,
            format!(
                "dynamic service replaced with revision {revision}; {}",
                Self::lease_detail(expires_at_unix_ms)
            ),
        );

        self.remember_idempotent(params.idempotency_key, digest, &ack);
        Ok(ack)
    }

    fn stop_dynamic(
        &mut self,
        services: &ServiceMap,
        caller: &Caller,
        service_id: &ServiceID,
    ) -> Result<DynamicServiceAck, CommandRejection> {
        self.require_dynamic_enabled()?;
        let service = services
            .get(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        self.require_own(
            caller,
            service_id,
            self.resource_of(services, service_id).as_deref(),
        )?;
        let origin = Self::dynamic_origin(service)?;
        let runtime = self
            .services
            .get_mut(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        let observed_generation = runtime.run_generation();
        let already_retired = runtime.is_retired();
        if !already_retired {
            runtime.disable();
            runtime.retired = Some(RetiredReason::Stopped);
            runtime.retired_at_unix_ms = unix_now_ms();
            runtime.expires_at = None;
            self.sync(services, service_id);
            self.append_event(
                service_id,
                ServiceEventKind::Retired,
                "dynamic service retired because stop was requested",
            );
        }
        Ok(DynamicServiceAck::new(
            service_id.clone(),
            origin.revision,
            observed_generation,
            origin.expires_at_unix_ms,
            &service.spec,
            already_retired,
            false,
        ))
    }

    fn renew_dynamic(
        &mut self,
        services: &mut ServiceMap,
        caller: &Caller,
        service_id: &ServiceID,
        expected_revision: u64,
        expires_after: Option<Lease>,
    ) -> Result<DynamicServiceAck, CommandRejection> {
        self.require_dynamic_enabled()?;
        let service = services
            .get(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        self.require_own(
            caller,
            service_id,
            self.resource_of(services, service_id).as_deref(),
        )?;
        let origin = Self::dynamic_origin(service)?;
        if origin.revision != expected_revision {
            return Err(CommandRejection::RevisionMismatch {
                expected: expected_revision,
                actual: origin.revision,
            });
        }
        let runtime = self
            .services
            .get(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        if runtime.is_retired() {
            return Err(CommandRejection::InvalidState(
                "the dynamic service is retired; use replace_dynamic_service to revive it"
                    .to_string(),
            ));
        }

        let lifetime = self.effective_lifetime(expires_after);
        let (expires_at, expires_at_unix_ms) = Self::lease_deadlines(lifetime)?;
        let observed_generation = runtime.run_generation();
        let revision = origin.revision;
        let spec = service.spec.clone();

        // Re-borrowing mutably what the checks above already validated; the scheduler is
        // single-threaded, so neither entry can have changed in between.
        if let Some(runtime) = self.services.get_mut(service_id) {
            runtime.expires_at = expires_at;
        }
        if let Some(ServiceOrigin::Dynamic(origin)) = services
            .get_mut(service_id)
            .map(|service| &mut service.origin)
        {
            origin.expires_at_unix_ms = expires_at_unix_ms;
        }
        self.sync(services, service_id);
        self.append_event(
            service_id,
            ServiceEventKind::LeaseRenewed,
            format!(
                "dynamic service lease renewed; {}",
                Self::lease_detail(expires_at_unix_ms)
            ),
        );

        Ok(DynamicServiceAck::new(
            service_id.clone(),
            revision,
            observed_generation,
            expires_at_unix_ms,
            &spec,
            false,
            false,
        ))
    }

    fn expire_due(&mut self, services: &ServiceMap) -> bool {
        let now = tokio::time::Instant::now();
        let due = self
            .services
            .iter()
            .filter(|(_, runtime)| {
                runtime.is_live() && runtime.expires_at.is_some_and(|deadline| deadline <= now)
            })
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for service_id in &due {
            if let Some(runtime) = self.services.get_mut(service_id) {
                runtime.disable();
                runtime.retired = Some(RetiredReason::Expired);
                runtime.retired_at_unix_ms = unix_now_ms();
                runtime.expires_at = None;
            }
            self.sync(services, service_id);
            self.append_event(
                service_id,
                ServiceEventKind::Retired,
                "dynamic service retired because its lease expired",
            );
        }
        !due.is_empty()
    }

    fn next_drain_deadline(&self) -> Option<tokio::time::Instant> {
        self.services
            .values()
            .flat_map(|runtime| runtime.draining_log_readers.iter())
            .filter_map(|draining| draining.cancel_at)
            .min()
    }

    fn cancel_due_drains(&mut self) {
        let now = tokio::time::Instant::now();
        for (service_id, runtime) in &mut self.services {
            runtime.cancel_due_drains(service_id, now);
        }
    }

    fn next_expiry(&self) -> Option<tokio::time::Instant> {
        self.services
            .values()
            .filter(|runtime| runtime.is_live())
            .filter_map(|runtime| runtime.expires_at)
            .min()
    }

    fn evict_retired(&mut self, services: &mut ServiceMap) {
        loop {
            let retired_count = self
                .services
                .values()
                .filter(|runtime| runtime.is_retired())
                .count();
            if retired_count <= MAX_RETIRED_SERVICES {
                return;
            }
            let depended_on = services
                .values()
                .flat_map(|service| {
                    service
                        .spec
                        .depends_on
                        .iter()
                        .map(|dependency| dependency.service.clone())
                })
                .collect::<std::collections::HashSet<_>>();
            let candidate = services
                .keys()
                .filter_map(|id| {
                    let runtime = self.services.get(id)?;
                    (runtime.is_retired()
                        && runtime.running.is_none()
                        && runtime.draining_log_readers.is_empty()
                        && !depended_on.contains(id))
                    .then_some((runtime.retired_at_unix_ms.unwrap_or_default(), id.clone()))
                })
                .min();
            let Some((_, id)) = candidate else {
                return;
            };
            self.services.remove(&id);
            services.shift_remove(&id);
            self.writer.remove_service(&id);
        }
    }

    async fn await_loaded_services<F, T>(
        &mut self,
        services: &ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
        load: F,
    ) -> Result<T, String>
    where
        F: Future<Output = Result<T, String>>,
    {
        // Shutdown must stop waiting so service termination is not coupled to filesystem
        // liveness.
        let shutdown = self.shutdown.clone();
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                Err("config reload interrupted by session shutdown".to_string())
            }
            result = self.await_handling_events(services, events_rx, load) => result,
        }
    }

    /// Awaits `task` while handling process events, so the runs' exits keep applying meanwhile;
    /// applying its result remains serialized on this task.
    ///
    /// After a start it handles no further run event until the scan for services to start that
    /// the start is due, so a dependent sees the start even of a run that exits right after.
    async fn await_handling_events<F, T>(
        &mut self,
        services: &ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
        task: F,
    ) -> T
    where
        F: Future<Output = T>,
    {
        tokio::pin!(task);
        let mut events_open = true;
        loop {
            tokio::select! {
                biased;
                result = &mut task => return result,
                event = events_rx.recv(), if events_open && !self.start_unscanned => {
                    if let Some(event) = event {
                        let _ = self.handle_event(services, event);
                    } else {
                        events_open = false;
                    }
                }
            }
        }
    }

    async fn reload_services(
        &mut self,
        services: &mut ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
    ) -> Result<(), CommandRejection> {
        if let Some(pending) = self.load_reload(services, events_rx).await? {
            self.publish_reload(services, pending);
        }
        Ok(())
    }

    /// Loads and validates the config on disk, without applying it; `None` without a config to
    /// reload.
    async fn load_reload(
        &mut self,
        services: &ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
    ) -> Result<Option<LoadedServices>, CommandRejection> {
        let Some(reload) = self.reload_config.clone() else {
            return Ok(None);
        };
        let LoadedServices {
            services: updated,
            session_env_files,
        } = self
            .await_loaded_services(services, events_rx, load_services_from_disk_async(reload))
            .await
            .map_err(CommandRejection::ConfigReload)?;
        validate_reloaded_services(services, &self.services, &updated)
            .map_err(CommandRejection::ConfigReload)?;

        let mut merged = updated;
        for (service_id, service) in services.iter().filter(|(service_id, service)| {
            matches!(
                roster_entry_state(&self.services, service_id, service),
                Some(
                    RosterEntryState::RetiredConfigured
                        | RosterEntryState::LiveDynamic
                        | RosterEntryState::RetiredDynamic
                )
            )
        }) {
            merged.insert(service_id.clone(), service.clone());
        }
        ServiceGraph::new(&merged)
            .map_err(|err| CommandRejection::ConfigReload(err.to_string()))?;
        Ok(Some(LoadedServices {
            services: merged,
            session_env_files,
        }))
    }

    /// Applies a config `load_reload` validated.
    fn publish_reload(&mut self, services: &mut ServiceMap, loaded: LoadedServices) {
        let LoadedServices {
            services: merged,
            session_env_files,
        } = loaded;
        let changed = services
            .iter()
            .filter(|(service_id, service)| {
                roster_entry_state(&self.services, service_id, service)
                    == Some(RosterEntryState::LiveConfigured)
            })
            .filter_map(|(service_id, service)| {
                merged
                    .get(service_id)
                    .filter(|updated| updated.spec != service.spec)
                    .map(|_| service_id.clone())
            })
            .collect::<Vec<_>>();

        for (service_id, runtime) in &mut self.services {
            if let Some(service) = merged
                .get(service_id)
                .filter(|service| matches!(service.origin, ServiceOrigin::Configured))
            {
                runtime.reconfigure(&service.spec.restart);
                self.writer
                    .reconfigure_log_retention(service_id, service.log_retention);
            }
        }
        *services = merged;
        self.session_env_files = session_env_files;
        self.sync_all(services);
        self.writer.reorder_services(services.keys());
        self.publish_route_owners(services);
        if !changed.is_empty() {
            let detail = format!("reloaded changed service specs: {}", changed.join(", "));
            for service_id in &changed {
                self.append_event(service_id, ServiceEventKind::ConfigReloaded, detail.clone());
            }
        }
    }

    fn reconcile_actions(
        &self,
        services: &ServiceMap,
        updated: &ServiceMap,
    ) -> Vec<ReconcileAction> {
        let mut actions = Vec::new();
        // Additions and removals shift indices without changing the relative order of survivors.
        let current_order = services
            .iter()
            .filter(|(id, service)| {
                updated.contains_key(*id)
                    && roster_entry_state(&self.services, id, service)
                        == Some(RosterEntryState::LiveConfigured)
            })
            .enumerate()
            .map(|(position, (id, _))| (id, position))
            .collect::<HashMap<_, _>>();
        let mut position = 0;
        for (service_id, updated_service) in updated {
            let current = services.get(service_id).filter(|service| {
                roster_entry_state(&self.services, service_id, service)
                    == Some(RosterEntryState::LiveConfigured)
            });
            let Some(current) = current else {
                actions.push(ReconcileAction {
                    service: service_id.clone(),
                    action: ReconcileActionKind::Added,
                    detail: "configured service added".to_string(),
                });
                continue;
            };

            let mut changed = Vec::new();
            if current_order.get(service_id) != Some(&position) {
                changed.push("service order");
            }
            position += 1;
            if current.spec != updated_service.spec {
                changed.push("service spec");
            }
            if current.startup_mode != updated_service.startup_mode {
                changed.push("startup mode");
            }
            if current.log_retention != updated_service.log_retention {
                changed.push("log retention");
            }
            if current.log_display != updated_service.log_display {
                changed.push("log display");
            }
            if current.enable_color != updated_service.enable_color {
                changed.push("color");
            }
            if !changed.is_empty() {
                actions.push(ReconcileAction {
                    service: service_id.clone(),
                    action: ReconcileActionKind::Changed,
                    detail: format!("changed {}", changed.join(", ")),
                });
            }
        }
        actions.extend(
            services
                .iter()
                .filter(|(service_id, service)| {
                    roster_entry_state(&self.services, service_id, service)
                        == Some(RosterEntryState::LiveConfigured)
                        && !updated.contains_key(*service_id)
                })
                .map(|(service_id, _)| ReconcileAction {
                    service: service_id.clone(),
                    action: ReconcileActionKind::Removed,
                    detail: "configured service removed".to_string(),
                }),
        );
        actions.sort_by(|left, right| left.service.cmp(&right.service));
        actions
    }

    fn validate_reconcile_candidate(
        &self,
        services: &ServiceMap,
        updated: &ServiceMap,
        actions: &[ReconcileAction],
    ) -> Result<(), CommandRejection> {
        if let Some(service_id) = updated.keys().find(|service_id| {
            services
                .get(*service_id)
                .is_some_and(|service| matches!(service.origin, ServiceOrigin::Dynamic(_)))
        }) {
            return Err(CommandRejection::InvalidSpec(format!(
                "service `{service_id}` exists as a live or retired dynamic service; stop it or rename the configured service"
            )));
        }

        reject_resource_changes_of_started_services(services, &self.services, updated)
            .map_err(CommandRejection::ConfigReload)?;

        let removed = actions
            .iter()
            .filter(|action| action.action == ReconcileActionKind::Removed)
            .map(|action| action.service.as_str())
            .collect::<std::collections::HashSet<_>>();
        let mut dependents = services
            .iter()
            .filter(|(service_id, service)| {
                roster_entry_state(&self.services, service_id, service)
                    == Some(RosterEntryState::LiveDynamic)
                    && service
                        .spec
                        .depends_on
                        .iter()
                        .any(|dependency| removed.contains(dependency.service.as_str()))
            })
            .map(|(service_id, _)| service_id.clone())
            .collect::<Vec<_>>();
        dependents.sort();
        if !dependents.is_empty() {
            return Err(CommandRejection::InvalidSpec(format!(
                "cannot remove configured services while live dynamic services depend on them: {}",
                dependents.join(", ")
            )));
        }

        let mut candidate = updated.clone();
        for (service_id, service) in services {
            let state = roster_entry_state(&self.services, service_id, service);
            let preserved_dynamic = matches!(
                state,
                Some(RosterEntryState::LiveDynamic | RosterEntryState::RetiredDynamic)
            );
            let already_retired_configured = state == Some(RosterEntryState::RetiredConfigured)
                && !updated.contains_key(service_id);
            let retained_tombstone =
                removed.contains(service_id.as_str()) || already_retired_configured;
            if preserved_dynamic || retained_tombstone {
                candidate.insert(service_id.clone(), service.clone());
            }
        }
        ServiceGraph::new(&candidate)
            .map(|_| ())
            .map_err(|err| CommandRejection::InvalidSpec(err.to_string()))
    }

    fn apply_reconcile(
        &mut self,
        services: &mut ServiceMap,
        updated: &ServiceMap,
        actions: &[ReconcileAction],
    ) {
        let by_service = actions
            .iter()
            .map(|action| (action.service.as_str(), action))
            .collect::<HashMap<_, _>>();
        for (service_id, service) in updated {
            let Some(action) = by_service.get(service_id.as_str()) else {
                continue;
            };
            match action.action {
                ReconcileActionKind::Added => {
                    let reviving = services.get(service_id).is_some_and(|current| {
                        roster_entry_state(&self.services, service_id, current)
                            == Some(RosterEntryState::RetiredConfigured)
                    });
                    if reviving {
                        if let Some(runtime) = self.services.get_mut(service_id) {
                            runtime.retired = None;
                            runtime.retired_at_unix_ms = None;
                            runtime.expires_at = None;
                            runtime.reconfigure(&service.spec.restart);
                            match service.startup_mode {
                                StartupMode::Enabled => runtime.request_restart(),
                                StartupMode::Disabled => runtime.disable(),
                                StartupMode::Manual => runtime.enable_without_start(),
                            }
                        }
                        services.insert(service_id.clone(), service.clone());
                        self.writer
                            .reconfigure_log_retention(service_id, service.log_retention);
                        self.sync(services, service_id);
                    } else {
                        let runtime = ServiceRuntime::new(ServiceRuntimeInit::from(service));
                        let (snapshot, _) = project_snapshot(service, &runtime);
                        services.insert(service_id.clone(), service.clone());
                        self.services.insert(service_id.clone(), runtime);
                        self.writer.insert_service(snapshot, service.log_retention);
                    }
                    self.append_event(
                        service_id,
                        ServiceEventKind::Created,
                        if reviving {
                            "configured service revived by config reconciliation"
                        } else {
                            "configured service added by config reconciliation"
                        },
                    );
                }
                ReconcileActionKind::Changed => {
                    if let Some(runtime) = self.services.get_mut(service_id) {
                        runtime.reconfigure(&service.spec.restart);
                    }
                    services.insert(service_id.clone(), service.clone());
                    self.writer
                        .reconfigure_log_retention(service_id, service.log_retention);
                    self.sync(services, service_id);
                    self.append_event(
                        service_id,
                        ServiceEventKind::ConfigReloaded,
                        format!("config reconciliation {}", action.detail),
                    );
                }
                ReconcileActionKind::Removed => {}
            }
        }
        for action in actions
            .iter()
            .filter(|action| action.action == ReconcileActionKind::Removed)
        {
            let service_id = &action.service;
            if let Some(runtime) = self.services.get_mut(service_id) {
                runtime.disable();
                runtime.retired = Some(RetiredReason::Removed);
                runtime.retired_at_unix_ms = unix_now_ms();
                runtime.expires_at = None;
            }
            self.sync(services, service_id);
            self.append_event(
                service_id,
                ServiceEventKind::Retired,
                "configured service retired because it was removed by config reconciliation",
            );
        }
        // Configured services lead in file order; dynamic services and tombstones keep their
        // relative order after them, with their runtime and retained model entries intact.
        services.sort_by_cached_key(|id, _| updated.get_index_of(id).unwrap_or(usize::MAX));
        self.writer.reorder_services(services.keys());
    }

    async fn reconcile_config(
        &mut self,
        services: &mut ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
        caller: &Caller,
        dry_run: bool,
    ) -> Result<ReconcileReceipt, CommandRejection> {
        let reload = self.reload_config.clone().ok_or_else(|| {
            CommandRejection::ConfigReload(
                "session has no config path; config reconciliation is unavailable".to_string(),
            )
        })?;
        let config_path = reload.config_path.display().to_string();
        let LoadedServices {
            services: updated,
            session_env_files,
        } = self
            .await_loaded_services(services, events_rx, load_services_from_disk_async(reload))
            .await
            .map_err(CommandRejection::ConfigReload)?;
        let actions = self.reconcile_actions(services, &updated);
        // Validate on dry runs too: a preview that reports actions the apply would then
        // reject (dynamic-id collision, orphaned dependents, graph failure) is not a preview.
        self.validate_reconcile_candidate(services, &updated, &actions)?;
        if !dry_run {
            for action in &actions {
                let resource = self.resource_of(services, &action.service).or_else(|| {
                    updated
                        .get(&action.service)
                        .and_then(|service| service.spec.resource.clone())
                });
                self.require_own(caller, &action.service, resource.as_deref())?;
            }
            self.apply_reconcile(services, &updated, &actions);
            self.session_env_files = session_env_files;
            self.publish_route_owners(services);
        }
        Ok(ReconcileReceipt {
            config_path,
            dry_run,
            actions,
        })
    }

    fn has_due_auto_restart(&self, services: &ServiceMap) -> bool {
        let now = tokio::time::Instant::now();
        services.iter().any(|(service_id, service)| {
            let Some(runtime) = self.services.get(service_id) else {
                return false;
            };
            if runtime.desired == DesiredState::Disabled
                || runtime.running.is_some()
                || runtime.start_requested
            {
                return false;
            }
            if runtime
                .restart
                .backoff_until
                .is_some_and(|deadline| now < deadline)
            {
                return false;
            }
            match runtime.state {
                State::Exited { exit_code } => {
                    runtime.will_auto_restart(&service.spec.restart, exit_code)
                }
                State::Pending
                | State::Starting
                | State::Running { .. }
                | State::Killed
                | State::Disabled => false,
            }
        })
    }

    async fn reload_before_auto_restart(
        &mut self,
        services: &mut ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
    ) {
        if self.reload_config.is_none() || !self.has_due_auto_restart(services) {
            return;
        }
        if let Err(err) = self.reload_services(services, events_rx).await
            && !self.shutdown.is_cancelled()
        {
            tracing::warn!(
                ?err,
                "config reload before automatic restart failed; keeping previous service definitions"
            );
        }
    }

    /// Runs one scheduling pass, and returns whether it ended at a store transaction, after which
    /// another pass is due.
    ///
    /// A pass ends at its first store transaction, so a command that arrives meanwhile applies
    /// before the next pass starts anything it turns off.
    async fn schedule_pass(
        &mut self,
        services: &mut ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
    ) -> bool {
        self.reload_before_auto_restart(services, events_rx).await;
        if self.shutdown.is_cancelled() {
            return false;
        }
        self.start_ready(services, events_rx).await
    }

    fn reply(ack: Option<ReplyAck<Vec<ServiceCommandAck>>>, result: ServiceCommandResult) {
        match ack {
            Some(ack) => ack.send(result),
            // Fire-and-forget senders (the TUI) have nowhere to surface a rejection; leave a
            // trace so an inert keypress is diagnosable.
            None => {
                if let Err(rejection) = result {
                    tracing::debug!(?rejection, "fire-and-forget command rejected");
                }
            }
        }
    }

    fn reply_dynamic(ack: Option<ReplyAck<DynamicServiceAck>>, result: DynamicServiceResult) {
        match ack {
            Some(ack) => ack.send(result),
            None => {
                if let Err(rejection) = result {
                    tracing::debug!(?rejection, "fire-and-forget dynamic command rejected");
                }
            }
        }
    }

    /// Restart a service, latching the run generation *before* the restart. Restarting a disabled
    /// service is invalid for every caller: `enable` is the operation that starts disabled services.
    async fn apply_restart(
        &mut self,
        services: &mut ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
        caller: &Caller,
        service_id: &ServiceID,
    ) -> ServiceCommandResult {
        if !self.services.contains_key(service_id) {
            return Err(CommandRejection::UnknownService);
        }
        let runtime = self
            .services
            .get(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        if let Some(reason) = runtime.retired {
            return Err(CommandRejection::InvalidState(
                Self::retired_guidance(reason).to_string(),
            ));
        }
        if runtime.desired == DesiredState::Disabled {
            return Err(CommandRejection::InvalidState(
                "the service is disabled; enable it before restarting".to_string(),
            ));
        }
        // `DynamicServicesPolicy` is session-latched, so config reload cannot narrow a dynamic
        // service's accepted working roots between its creation and a later restart.
        let pending = self.load_reload(services, events_rx).await?;
        let definition = pending
            .as_ref()
            .map_or(&*services, |pending| &pending.services)
            .get(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        self.require_own_start(services, caller, definition)?;
        if let Some(pending) = &pending {
            self.require_own_reload(services, caller, &pending.services)?;
        }
        // The run takes or queues for the resource of the definition it starts with, before
        // anything changes.
        let resource = definition.spec.resource.clone();
        if let Some(resource) = &resource {
            let reason = format!("requested by restart {service_id}");
            self.queue_for(services, events_rx, resource, reason)
                .await?;
        }
        if let Some(pending) = pending {
            self.publish_reload(services, pending);
        }
        let runtime = self
            .services
            .get_mut(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        let observed_generation = runtime.run_generation();
        // Logs are cleared when the service is actually (re)started in `start_service_if_ready`,
        // after the old process has drained its output.
        runtime.request_restart();
        self.sync(services, service_id);
        self.append_event(
            service_id,
            ServiceEventKind::RestartRequested,
            self.request_detail("service restart requested", resource.as_deref()),
        );
        Ok(vec![ServiceCommandAck {
            service: service_id.clone(),
            observed_generation,
        }])
    }

    async fn apply_enable(
        &mut self,
        services: &mut ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
        caller: &Caller,
        service_id: &ServiceID,
    ) -> ServiceCommandResult {
        if !self.services.contains_key(service_id) {
            return Err(CommandRejection::UnknownService);
        }
        if let Some(reason) = self
            .services
            .get(service_id)
            .and_then(|runtime| runtime.retired)
        {
            return Err(CommandRejection::InvalidState(
                Self::retired_guidance(reason).to_string(),
            ));
        }
        let pending = self.load_reload(services, events_rx).await?;
        let definition = pending
            .as_ref()
            .map_or(&*services, |pending| &pending.services)
            .get(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        self.require_own_start(services, caller, definition)?;
        // Enabling a job never starts or cancels a run of it: an enabled job is left alone, and a
        // disabled one returns to where it was. Only a restart runs a job on request, so enabling
        // one takes no resource. A service takes or queues for its resource now, even while it
        // still waits for its dependencies.
        let job = definition.spec.kind == crate::ServiceKind::Job;
        if let Some(pending) = &pending {
            self.require_own_reload(services, caller, &pending.services)?;
        }
        let resource = definition.spec.resource.clone().filter(|_| !job);
        if let Some(resource) = &resource {
            let reason = format!("requested by enable {service_id}");
            self.queue_for(services, events_rx, resource, reason)
                .await?;
        }
        if let Some(pending) = pending {
            self.publish_reload(services, pending);
        }
        let runtime = self
            .services
            .get_mut(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        let observed_generation = runtime.run_generation();
        match (job, runtime.desired) {
            (false, _) => runtime.request_enable(),
            (true, DesiredState::Disabled) => runtime.enable_without_start(),
            (true, DesiredState::Enabled) => {}
        }
        self.sync(services, service_id);
        self.append_event(
            service_id,
            ServiceEventKind::EnableRequested,
            self.request_detail("service enable requested", resource.as_deref()),
        );
        Ok(vec![ServiceCommandAck {
            service: service_id.clone(),
            observed_generation,
        }])
    }

    fn apply_disable(
        &mut self,
        services: &ServiceMap,
        caller: &Caller,
        service_id: &ServiceID,
    ) -> ServiceCommandResult {
        if !self.services.contains_key(service_id) {
            return Err(CommandRejection::UnknownService);
        }
        self.require_own(
            caller,
            service_id,
            self.resource_of(services, service_id).as_deref(),
        )?;
        let Some(runtime) = self.services.get_mut(service_id) else {
            return Err(CommandRejection::UnknownService);
        };
        let observed_generation = runtime.run_generation();
        runtime.disable();
        self.sync(services, service_id);
        self.append_event(
            service_id,
            ServiceEventKind::DisableRequested,
            "service disable requested",
        );
        Ok(vec![ServiceCommandAck {
            service: service_id.clone(),
            observed_generation,
        }])
    }

    async fn apply_restart_all(
        &mut self,
        services: &mut ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
        caller: &Caller,
    ) -> ServiceCommandResult {
        let pending = self.load_reload(services, events_rx).await?;
        let definitions = pending
            .as_ref()
            .map_or(&*services, |pending| &pending.services);
        // A service whose start waits for its resource keeps waiting: it starts with its current
        // definition once the session gets the resource, and has no run to restart.
        let restart_set = definitions
            .iter()
            .filter(|(service_id, service)| {
                self.services.get(*service_id).is_some_and(|runtime| {
                    runtime.desired == DesiredState::Enabled
                        && runtime.is_live()
                        && !services.get(*service_id).is_some_and(|current| {
                            self.start_is_queued(current, runtime)
                        })
                })
                    // A manual job runs only when asked for by name.
                    && service.startup_mode != StartupMode::Manual
            })
            .map(|(service_id, _)| service_id.clone())
            .collect::<Vec<_>>();
        // Refuse the whole command before restarting anything.
        if let Some(pending) = &pending {
            self.require_own_reload(services, caller, &pending.services)?;
        }
        for service in restart_set
            .iter()
            .filter_map(|service_id| definitions.get(service_id))
        {
            self.require_own_start(services, caller, service)?;
        }
        let resources = restart_set
            .iter()
            .filter_map(|service_id| definitions.get(service_id)?.spec.resource.clone())
            .collect::<std::collections::BTreeSet<_>>();
        // Every resource is taken before anything restarts, and only while it is free: a queue
        // entry for one resource could make its holder hand it over although a later one refuses
        // the command. A grant taken before a refusal goes again once the command's scheduling
        // pass finds nothing that needs it.
        for resource in &resources {
            let reason = "taken by restart-all".to_string();
            self.admit(services, events_rx, resource, reason).await?;
        }
        if let Some(pending) = pending {
            self.publish_reload(services, pending);
        }
        let mut acks = Vec::new();
        for service_id in &restart_set {
            let restart = self.services.get_mut(service_id).map(|runtime| {
                let observed_generation = runtime.run_generation();
                runtime.request_restart();
                observed_generation
            });
            if let Some(observed_generation) = restart {
                self.sync(services, service_id);
                self.append_event(
                    service_id,
                    ServiceEventKind::RestartRequested,
                    "service restart requested by restart_all",
                );
                acks.push(ServiceCommandAck {
                    service: service_id.clone(),
                    observed_generation,
                });
            }
        }
        Ok(acks)
    }

    /// The session's variables, or a service's environment as its live run got it.
    fn environment(&self, services: &ServiceMap, service: Option<&ServiceID>) -> EnvironmentResult {
        let Some(service_id) = service else {
            return Ok(ResolvedEnvironment {
                variables: sorted_variables(self.session.environment.variables()),
                stale: false,
            });
        };
        self.service_environment(services, service_id)
    }

    /// Answers `ack` with the session's own environment, which reads the session-wide `env_file`
    /// from disk, on a blocking thread so a slow filesystem never stalls the scheduler.
    fn session_environment(&self, ack: ReplyAck<ResolvedEnvironment>) {
        let config_dir = self.config_dir.clone();
        let entries = self.session_env_files.entries.clone();
        let session = std::sync::Arc::clone(&self.session);
        tokio::task::spawn_blocking(move || {
            ack.send(session_environment(
                &config_dir,
                &entries,
                &session.environment,
            ));
        });
    }

    /// A service's environment as its live run got it.
    ///
    /// Without a live run, a service reports its current definition, which its next run gets.
    fn service_environment(
        &self,
        services: &ServiceMap,
        service_id: &ServiceID,
    ) -> EnvironmentResult {
        let service = services
            .get(service_id)
            .ok_or(CommandRejection::UnknownService)?;
        let live_run = self
            .services
            .get(service_id)
            .filter(|runtime| runtime.running.is_some())
            .and_then(|runtime| Some((runtime, runtime.run_config.as_ref()?)));
        Ok(match live_run {
            Some((runtime, run_config)) => ResolvedEnvironment {
                variables: sorted_variables(&run_config.environment),
                stale: runtime.config_stale(service),
            },
            None => ResolvedEnvironment {
                variables: sorted_variables(&service.spec.environment),
                stale: false,
            },
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one flat arm per command variant; splitting the dispatch would scatter it"
    )]
    async fn handle_command(
        &mut self,
        services: &mut ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
        command: Command,
    ) -> Option<Reply> {
        let reply = match command {
            Command::Restart {
                caller,
                service,
                ack,
            } => Reply::Service(
                ack,
                self.apply_restart(services, events_rx, &caller, &service)
                    .await,
            ),
            Command::Enable {
                caller,
                service,
                ack,
            } => Reply::Service(
                ack,
                self.apply_enable(services, events_rx, &caller, &service)
                    .await,
            ),
            Command::RestartAll { caller, ack } => Reply::Service(
                ack,
                self.apply_restart_all(services, events_rx, &caller).await,
            ),
            Command::Disable {
                caller,
                service,
                ack,
            } => {
                let result = self.apply_disable(services, &caller, &service);
                #[cfg(test)]
                if result.is_ok() {
                    self.test_events.forward(Event::Disabled(service.clone()));
                }
                Reply::Service(ack, result)
            }
            Command::ReconcileConfig {
                caller,
                dry_run,
                ack,
            } => Reply::Reconcile(
                ack,
                self.reconcile_config(services, events_rx, &caller, dry_run)
                    .await,
            ),
            Command::StartDynamic {
                caller,
                params,
                ack,
            } => Reply::Dynamic(
                ack,
                self.start_dynamic(services, events_rx, &caller, params)
                    .await,
            ),
            Command::ReplaceDynamic {
                caller,
                service,
                expected_revision,
                params,
                ack,
            } => Reply::Dynamic(
                ack,
                self.replace_dynamic(
                    services,
                    events_rx,
                    &caller,
                    &service,
                    expected_revision,
                    params,
                )
                .await,
            ),
            Command::RenewDynamic {
                caller,
                service,
                expected_revision,
                expires_after,
                ack,
            } => Reply::Dynamic(
                ack,
                self.renew_dynamic(
                    services,
                    &caller,
                    &service,
                    expected_revision,
                    expires_after,
                ),
            ),
            Command::StopDynamic {
                caller,
                service,
                ack,
            } => Reply::Dynamic(ack, self.stop_dynamic(services, &caller, &service)),
            Command::Reservation {
                caller,
                request,
                ack,
            } => {
                let result = self
                    .reservation(services, events_rx, &caller, request)
                    .await;
                Reply::Reservation(ack, Box::new(result))
            }
            Command::Shutdown { caller, ack } => {
                ack.send(self.shutdown_for(&caller));
                return None;
            }
            // A read changes nothing, so it skips the scheduling pass a reply waits for.
            Command::Environment { service, ack } => {
                ack.send(self.environment(services, service.as_ref()));
                return None;
            }
            Command::SessionEnvironment { ack } => {
                self.session_environment(ack);
                return None;
            }
            Command::ResizeAll { cols, rows } => {
                // Each run resizes its own terminal.
                self.pty_size.send_replace(portable_pty::PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                });
                return None;
            }
        };
        Some(reply)
    }

    /// Applies a run's health, and acknowledges it, which lets its probe send the next.
    fn handle_health_event(
        &mut self,
        services: &ServiceMap,
        service_id: &ServiceID,
        health: Health,
    ) -> bool {
        let changed = self
            .services
            .get_mut(service_id)
            .is_some_and(|runtime| runtime.mark_health(health));
        self.sync(services, service_id);
        if changed {
            match health {
                Health::Healthy => self.append_event(
                    service_id,
                    ServiceEventKind::Healthy,
                    "service became healthy",
                ),
                Health::Unhealthy | Health::Unknown => self.append_event(
                    service_id,
                    ServiceEventKind::Unhealthy,
                    "service became unhealthy",
                ),
            }
        }
        true
    }

    /// Applies the start of the current run's process, and returns whether it made the run
    /// running, which the scan for services to start gets to see before any later run event.
    fn handle_started(
        &mut self,
        services: &ServiceMap,
        service_id: &ServiceID,
        run_id: RunId,
        pid: Option<u32>,
        since: tokio::time::Instant,
        handles: pty::PtyHandles,
    ) -> bool {
        let running = self
            .services
            .get_mut(service_id)
            .is_some_and(|runtime| runtime.mark_started(pid, since, handles));
        self.sync(services, service_id);
        let mut event = service_event(
            run_id.get(),
            ServiceEventKind::Spawned,
            pid.map_or_else(
                || "spawned service process".to_string(),
                |pid| format!("spawned service process with pid {pid}"),
            ),
        );
        event.pid = pid;
        self.writer.append_event(service_id, event);
        if running {
            self.start_unscanned = true;
            #[cfg(test)]
            self.test_events.forward(Event::Started {
                service_id: service_id.clone(),
            });
        }
        running
    }

    /// Records that the current run failed to start; its run stays until its task reports its
    /// end.
    fn handle_launch_failed(
        &mut self,
        services: &ServiceMap,
        service_id: &ServiceID,
        run_id: RunId,
        error: &pty::Error,
    ) {
        tracing::error!(?error, service_id, "failed to start service");
        if let Some(runtime) = self.services.get_mut(service_id) {
            runtime.mark_killed();
        }
        self.sync(services, service_id);
        self.writer.append_event(
            service_id,
            service_event(
                run_id.get(),
                ServiceEventKind::SpawnFailed,
                format!("failed to spawn service: {error}"),
            ),
        );
    }

    /// Applies the exit of the current run's process, and records the start of its cleanup when
    /// `cleanup` says it started one.
    fn handle_process_exited(
        &mut self,
        services: &ServiceMap,
        service_id: &ServiceID,
        run_id: RunId,
        exit_code: i32,
        cleanup: bool,
    ) {
        let command = self.services.get_mut(service_id).and_then(|runtime| {
            runtime.mark_process_exited(exit_code);
            runtime
                .run_config
                .as_ref()
                .and_then(|config| config.cleanup.as_ref())
                .map(|cleanup| crate::shell_join(&cleanup.command))
        });
        self.sync(services, service_id);
        if !cleanup {
            return;
        }
        self.writer.append_event(
            service_id,
            service_event(
                run_id.get(),
                ServiceEventKind::CleanupStarted,
                command.map_or_else(
                    || "cleanup".to_string(),
                    |command| format!("cleanup: {command}"),
                ),
            ),
        );
    }

    /// Records how a run's cleanup ended, before the run's exit is handled.
    fn record_cleanup(&mut self, service_id: &ServiceID, run_id: RunId, outcome: &CleanupOutcome) {
        let Some(runtime) = self.services.get_mut(service_id) else {
            return;
        };
        let timeout = runtime
            .run_config
            .as_ref()
            .and_then(|config| config.cleanup.as_ref())
            .map(|cleanup| cleanup.timeout);
        let success = outcome.succeeded();
        runtime.last_cleanup = Some(CleanupStatus {
            run_generation: run_id.get(),
            success,
            exit_code: outcome.exit_code,
            timed_out: outcome.timed_out,
        });
        if let Some(error) = &outcome.error {
            tracing::warn!(%service_id, run_id = run_id.get(), error, "cleanup failed");
        }
        let mut event = service_event(
            run_id.get(),
            if success {
                ServiceEventKind::CleanupFinished
            } else {
                ServiceEventKind::CleanupFailed
            },
            outcome.describe(timeout),
        );
        event.exit_code = outcome.exit_code;
        self.writer.append_event(service_id, event);
    }

    fn handle_exit_event(
        &mut self,
        services: &ServiceMap,
        service_id: &ServiceID,
        run_id: RunId,
        mut end: RunEnd,
    ) -> bool {
        if let Some(cleanup) = &end.cleanup {
            self.record_cleanup(service_id, run_id, cleanup);
        }
        // A run that failed to start, or started no process, closes like a failed spawn.
        let (exit_code, detail) = match end.exit_code {
            Some(exit_code) if !end.launch_failed => (
                exit_code,
                format!("service process exited with code {exit_code}"),
            ),
            _ if end.launch_failed => (-1, "service spawn failed".to_string()),
            _ => (-1, "the run stopped before its process started".to_string()),
        };
        if let Some(service) = services.get(service_id)
            && let Some(runtime) = self.services.get_mut(service_id)
        {
            runtime.finish_current_run(&service.spec, exit_code, &mut end);
        }
        self.sync(services, service_id);
        let generation = run_id.get();
        let mut exited = service_event(generation, ServiceEventKind::Exited, detail);
        exited.exit_code = Some(exit_code);
        self.writer.append_event(service_id, exited);
        if let Some(delay) = self.services.get(service_id).and_then(|runtime| {
            runtime
                .restart
                .backoff_until
                .and(runtime.restart.backoff_delay)
        }) {
            let mut backoff = service_event(
                generation,
                ServiceEventKind::BackoffScheduled,
                format!("automatic restart scheduled after {} ms", delay.as_millis()),
            );
            backoff.delay_ms = u64::try_from(delay.as_millis()).ok();
            self.writer.append_event(service_id, backoff);
        }
        true
    }

    /// Applies a run's event, and returns whether a scan for services to start is due.
    ///
    /// Every event names its run, and an event of a run that is no longer current changes
    /// nothing, apart from the end of a draining reader and the dropped input of the last run.
    fn handle_event(&mut self, services: &ServiceMap, event: ProcessEvent) -> bool {
        tracing::debug!(?event, "received process event");

        let service_id = event.service_id().clone();
        let run_id = event.run_id();
        let Some(runtime) = self.services.get(&service_id) else {
            return false;
        };
        let current_run_id = runtime.current_run_id();
        let log_reader_finished = matches!(event, ProcessEvent::LogReaderFinished { .. })
            && runtime
                .draining_log_readers
                .iter()
                .any(|draining| draining.run_id == run_id);
        let latest_run_input_drop = matches!(event, ProcessEvent::InputDropped { .. })
            && current_run_id.is_none()
            && runtime.last_run_id == Some(run_id);
        if current_run_id != Some(run_id) && !log_reader_finished && !latest_run_input_drop {
            tracing::debug!(
                service_id,
                event_run_id = ?run_id,
                current_run_id = ?current_run_id,
                "ignoring stale process event"
            );
            return false;
        }

        #[cfg(test)]
        let test_event = event.to_test_event();
        let needs_schedule = match event {
            ProcessEvent::Started {
                pid,
                since,
                handles,
                ..
            } => self.handle_started(services, &service_id, run_id, pid, since, handles),
            ProcessEvent::LaunchFailed { error, .. } => {
                self.handle_launch_failed(services, &service_id, run_id, &error);
                false
            }
            ProcessEvent::Health { health, ack, .. } => {
                let needs_schedule = self.handle_health_event(services, &service_id, health);
                // A probe that is gone sends no further notice anyway.
                let _ = ack.send(());
                needs_schedule
            }
            ProcessEvent::Killed { .. } => {
                if let Some(runtime) = self.services.get_mut(&service_id) {
                    runtime.mark_killed();
                }
                self.sync(services, &service_id);
                true
            }
            ProcessEvent::ProcessExited {
                exit_code, cleanup, ..
            } => {
                self.handle_process_exited(services, &service_id, run_id, exit_code, cleanup);
                false
            }
            ProcessEvent::Exited { end, .. } => {
                self.handle_exit_event(services, &service_id, run_id, end)
            }
            ProcessEvent::LogReaderFinished { .. } => {
                if let Some(runtime) = self.services.get_mut(&service_id) {
                    runtime.finish_log_reader(run_id);
                }
                false
            }
            ProcessEvent::InputDropped {
                input_kind, reason, ..
            } => {
                self.record_input_drop(&service_id, input_kind, &reason);
                false
            }
        };
        #[cfg(test)]
        if let Some(test_event) = test_event {
            self.test_events.forward(test_event);
        }
        needs_schedule
    }

    fn next_backoff(&self) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        self.services
            .values()
            .filter_map(|runtime| runtime.restart.backoff_until)
            .filter(|deadline| *deadline > now)
            .min()
    }

    fn running_count(&self) -> usize {
        self.services
            .values()
            .filter(|runtime| runtime.running.is_some())
            .count()
    }

    fn cancel_all_running(&mut self) {
        for runtime in self.services.values_mut() {
            if let Some(running) = &mut runtime.running {
                running.cancel();
            }
        }
    }

    /// Keep the runtime alive after shutdown so the runs' tasks can finish their configured
    /// graceful-stop window, forced termination, PTY hangup, and child reap.
    ///
    /// Without this drain the tokio runtime would be dropped the instant the scheduler returns,
    /// cutting those tasks short mid-escalation. Each matching `Exited` event removes the
    /// service's run handle, so the drain ends as soon as every child has been reaped.
    /// Runs still open at its deadline lose their tasks, see [`Self::abandon_runs`].
    async fn drain_on_shutdown(
        &mut self,
        services: &ServiceMap,
        events_rx: &mut mpsc::UnboundedReceiver<ProcessEvent>,
    ) {
        if self.running_count() == 0 {
            return;
        }
        tracing::debug!(
            remaining = self.running_count(),
            "draining services on shutdown"
        );
        let max_stop_grace = self
            .services
            .values()
            .filter(|runtime| runtime.running.is_some())
            .filter_map(|runtime| runtime.run_config.as_ref())
            .map(|config| config.stop_grace_period)
            .max()
            .unwrap_or(crate::spec::DEFAULT_STOP_GRACE_PERIOD);
        // Healthcheck teardown and final event delivery begin only after the child wait completes,
        // so their budget is separate from the PTY-close window.
        let mut drain_budget = max_stop_grace
            .saturating_add(pty::PTY_HANGUP_AFTER_ESCALATION)
            .saturating_add(pty::HEALTH_TASK_STOP_TIMEOUT)
            .saturating_add(Duration::from_secs(2));
        // A cleanup runs after its process exits and ignores the shutdown, bounded by its timeout,
        // the stop grace of a timed-out cleanup, and some slack.
        if let Some(cleanup_timeout) = self
            .services
            .values()
            .filter(|runtime| runtime.running.is_some())
            .filter_map(|runtime| runtime.run_config.as_ref()?.cleanup.as_ref())
            .map(|cleanup| cleanup.timeout)
            .max()
        {
            drain_budget = drain_budget
                .saturating_add(cleanup_timeout)
                .saturating_add(Duration::from_secs(10));
        }
        let now = tokio::time::Instant::now();
        let deadline = now.checked_add(drain_budget).unwrap_or(now);
        while self.running_count() > 0 {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {
                    tracing::warn!(
                        remaining = self.running_count(),
                        "timed out waiting for services to exit"
                    );
                    self.abandon_runs().await;
                    break;
                }
                event = events_rx.recv() => {
                    let Some(event) = event else { break };
                    let _ = self.handle_event(services, event);
                }
            }
        }
    }

    /// Ends the tasks of the runs still open, which hands their processes over, and returns once
    /// every kill they owed was issued or left to an owner that outlives the scheduler.
    ///
    /// A run's task blocks on nothing, so it ends at once, and no run's task outlives the
    /// scheduler, which an embedding runtime would keep running.
    /// A direct process it loses goes to the reaper, which acknowledges once it killed the
    /// process's tree; reaping a process stuck in the kernel goes on afterwards.
    /// A contained one's shim, whose channel closes, stops it on its own.
    /// A run whose process exited left its kills and cleanup to its teardown's thread, which issues
    /// the kills first, by their stop's deadline, which a drain that ran out has passed.
    ///
    /// A launch still inside its spawn hands its process to the reaper only once the spawn
    /// returns, which nothing waits for: a process that must not outlive the session needs
    /// containment, whose shim stops it once the session is gone.
    async fn abandon_runs(&mut self) {
        let tasks = self
            .services
            .values_mut()
            .filter_map(|runtime| runtime.running.as_mut())
            .map(|running| {
                running.task.abort();
                &mut running.task
            })
            .collect::<Vec<_>>();
        for task in tasks {
            if let Err(err) = task.await
                && !err.is_cancelled()
            {
                tracing::warn!(?err, "a run's task failed");
            }
        }
        if let Some(killed) = pty::orphans_killed()
            && killed.await.is_err()
        {
            tracing::warn!("the reaper is gone before it killed the abandoned processes");
        }
    }
}

pub(crate) struct SchedulerInput {
    pub(crate) services: ServiceMap,
    pub(crate) reload_config: Option<ReloadConfig>,
    pub(crate) commands_rx: mpsc::Receiver<Command>,
    pub(crate) pty_input_rx: mpsc::Receiver<PreparedPtyInput>,
    pub(crate) events_rx: mpsc::UnboundedReceiver<ProcessEvent>,
    pub(crate) events_tx: mpsc::UnboundedSender<ProcessEvent>,
    #[cfg(test)]
    pub(crate) test_events_tx: Option<mpsc::Sender<Event>>,
    pub(crate) writer: SessionModelWriter,
    pub(crate) shutdown: CancellationToken,
    pub(crate) config_dir: PathBuf,
    pub(crate) session_env_files: crate::SessionEnvFiles,
    pub(crate) dynamic_policy: DynamicServicesPolicy,
    pub(crate) session: std::sync::Arc<crate::session::SessionContext>,
    pub(crate) session_status: crate::SessionStatus,
    pub(crate) default_log_retention: LogRetention,
    pub(crate) default_log_display: LogDisplay,
}

pub(crate) async fn scheduler(input: SchedulerInput) -> Result<(), crate::graph::Error> {
    let SchedulerInput {
        mut services,
        reload_config,
        mut commands_rx,
        mut pty_input_rx,
        mut events_rx,
        events_tx,
        #[cfg(test)]
        test_events_tx,
        writer,
        shutdown,
        config_dir,
        session_env_files,
        dynamic_policy,
        session,
        session_status,
        default_log_retention,
        default_log_display,
    } = input;
    ServiceGraph::new(&services)?;
    #[cfg(test)]
    let test_events = {
        let tx = test_events_tx.unwrap_or_else(|| {
            let (tx, _rx) = mpsc::channel(1);
            tx
        });
        TestEventSink::new(tx)
    };
    let mut rt = SchedulerRuntime::new(
        &services,
        SchedulerResources {
            reload_config,
            events_tx,
            #[cfg(test)]
            test_events,
            writer,
            shutdown: shutdown.clone(),
            config_dir,
            session_env_files,
            dynamic_policy,
            session,
            session_status,
            default_log_retention,
            default_log_display,
        },
    );

    rt.run(
        &mut services,
        &mut commands_rx,
        &mut pty_input_rx,
        &mut events_rx,
    )
    .await;

    rt.remove_idle_claims_on_stop().await;
    rt.cancel_all_running();
    rt.drain_on_shutdown(&services, &mut events_rx).await;
    rt.remove_claims_on_stop().await;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests;
