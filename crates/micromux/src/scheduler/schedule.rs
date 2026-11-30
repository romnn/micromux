use super::reservations::Standing;
use super::{
    DesiredState, Launch, ProcessEvent, RunConfig, RunningService, ServiceID, ServiceRuntime,
    SessionModelWriter, State, pty, service_event, sync_model,
};
#[cfg(test)]
use super::{Event, ServiceRuntimeInit, TestEventSink};
use crate::config::DependencyCondition;
use crate::model::{DependencyFailure, DependencyFailureReason};
use crate::service::StartupMode;
use crate::{DependencySpec, ServiceEventKind, ServiceKind, ServiceMap, health_check::Health};
use std::collections::{BTreeMap, HashMap};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(super) struct ScheduleContext<'a> {
    pub(super) services: &'a ServiceMap,
    pub(super) runtimes: &'a mut HashMap<ServiceID, ServiceRuntime>,
    pub(super) current_pty_size: portable_pty::PtySize,
    pub(super) events_tx: &'a mpsc::Sender<ProcessEvent>,
    #[cfg(test)]
    pub(super) test_events: &'a mut TestEventSink,
    pub(super) writer: &'a SessionModelWriter,
    pub(super) shutdown: &'a CancellationToken,
    /// The session's reservations, which locate each resource's fence; `None` when the session
    /// cannot hold resources.
    pub(super) resources: Option<&'a crate::session::ResourceStore>,
    /// Where this session's claims of resources stand, checked at each spawn.
    pub(super) claims: &'a BTreeMap<String, Standing>,
}

/// What `start_service_if_ready` did with a service.
enum Start {
    /// The service's run was admitted, and its task launches it.
    Admitted,
    NotStarted,
    /// The service is ready, but the session must first take its resource for it.
    NeedsGrant,
}

/// One dependency that is holding a service back, kept with its condition so the wait can be
/// reported as the operator wrote it ("waiting for `db` to become healthy") rather than as a bare
/// service name.
struct BlockedDependency {
    service: ServiceID,
    condition: DependencyCondition,
}

impl BlockedDependency {
    fn describe(&self) -> String {
        let condition = match self.condition {
            DependencyCondition::Started => "to start",
            DependencyCondition::Healthy => "to become healthy",
            DependencyCondition::CompletedSuccessfully => "to complete successfully",
        };
        format!("{} {condition}", self.service)
    }
}

fn describe_blockers(blocked: &[BlockedDependency]) -> String {
    blocked
        .iter()
        .map(BlockedDependency::describe)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether `target` meets `condition` right now.
///
/// A target that is disabled, or whose start was requested, meets nothing until it runs again.
/// A job meets `started` while it runs and after it completed.
/// A target that started since the last scan for services to start meets `started` in that scan
/// even if its run ended already.
pub(super) fn condition_met(
    condition: DependencyCondition,
    target: &crate::service::Service,
    runtime: &ServiceRuntime,
) -> bool {
    if runtime.desired == DesiredState::Disabled || runtime.start_requested {
        return false;
    }
    let completed =
        matches!(runtime.state, State::Exited { exit_code: 0, .. }) && !runtime.last_run_stopped;
    match condition {
        DependencyCondition::Started => {
            matches!(runtime.state, State::Running { .. })
                || runtime.unscheduled_start
                || (target.spec.kind == ServiceKind::Job && completed)
        }
        DependencyCondition::Healthy => matches!(
            runtime.state,
            State::Running {
                health: Some(Health::Healthy),
                ..
            }
        ),
        DependencyCondition::CompletedSuccessfully => completed,
    }
}

fn blocking_dependencies(
    ctx: &ScheduleContext<'_>,
    service: &crate::service::Service,
) -> Vec<BlockedDependency> {
    service
        .spec
        .depends_on
        .iter()
        .filter_map(|dep| {
            let Some((target, runtime)) = ctx
                .services
                .get(dep.service.as_str())
                .zip(ctx.runtimes.get(dep.service.as_str()))
            else {
                return Some(BlockedDependency {
                    service: dep.service.clone(),
                    condition: dep.condition_for(ServiceKind::Service),
                });
            };
            let condition = dep.condition_for(target.spec.kind);
            (!condition_met(condition, target, runtime)).then(|| BlockedDependency {
                service: dep.service.clone(),
                condition,
            })
        })
        .collect()
}

/// Find a dependency of `service` that cannot meet its condition until someone intervenes.
///
/// Dependencies are checked in declaration order and the first failure wins. A dependency that
/// still has to start but is itself stuck behind such a dependency fails as well, so the result
/// names the root cause and the chain of blocked services leading to it.
pub(super) fn dependency_failure(
    services: &ServiceMap,
    runtimes: &HashMap<ServiceID, ServiceRuntime>,
    service: &crate::service::Service,
) -> Option<DependencyFailure> {
    let mut visiting = vec![service.id.clone()];
    service
        .spec
        .depends_on
        .iter()
        .find_map(|dependency| unmeetable_dependency(services, runtimes, dependency, &mut visiting))
}

fn unmeetable_dependency(
    services: &ServiceMap,
    runtimes: &HashMap<ServiceID, ServiceRuntime>,
    dependency: &DependencySpec,
    visiting: &mut Vec<ServiceID>,
) -> Option<DependencyFailure> {
    let target = services.get(&dependency.service);
    let condition =
        dependency.condition_for(target.map_or(ServiceKind::Service, |target| target.spec.kind));
    let failure = |reason, exit_code| DependencyFailure {
        service: dependency.service.clone(),
        condition,
        reason,
        exit_code,
        via: Vec::new(),
    };
    let (Some(runtime), Some(service)) = (runtimes.get(&dependency.service), target) else {
        return Some(failure(DependencyFailureReason::Missing, None));
    };
    if runtime.is_retired() {
        return Some(failure(
            DependencyFailureReason::Retired,
            runtime.last_exit_code,
        ));
    }
    if runtime.desired == DesiredState::Disabled {
        return Some(failure(
            DependencyFailureReason::Disabled,
            runtime.last_exit_code,
        ));
    }
    // A live run keeps the healthcheck it started with; the configured one applies to the next
    // run, including one a pending restart is about to start.
    let has_healthcheck = match (&runtime.running, &runtime.run_config) {
        (Some(_), Some(run_config)) if !runtime.start_requested => run_config.healthcheck.is_some(),
        _ => service.spec.healthcheck.is_some(),
    };
    if condition == DependencyCondition::Healthy && !has_healthcheck {
        return Some(failure(
            DependencyFailureReason::NoHealthcheck,
            runtime.last_exit_code,
        ));
    }
    if runtime.running.is_some() || condition_met(condition, service, runtime) {
        return None;
    }
    // A requested start still waits for the dependency's own dependencies.
    match runtime.state {
        _ if runtime.start_requested => {}
        State::Exited { exit_code } => {
            if !runtime.will_auto_restart(&service.spec.restart, exit_code) {
                return Some(failure(DependencyFailureReason::Exited, Some(exit_code)));
            }
        }
        State::Pending if service.startup_mode == StartupMode::Manual => {
            return Some(failure(DependencyFailureReason::NotRun, None));
        }
        State::Pending => {}
        State::Starting | State::Running { .. } | State::Killed | State::Disabled => return None,
    }

    // The dependency still has to start, which it never will while one of its own dependencies
    // is stuck. The graph is acyclic, but a cycle guard costs nothing.
    if visiting.contains(&dependency.service) {
        return None;
    }
    visiting.push(dependency.service.clone());
    let nested = service
        .spec
        .depends_on
        .iter()
        .find_map(|nested| unmeetable_dependency(services, runtimes, nested, visiting));
    visiting.pop();
    nested.map(|mut failure| {
        failure.via.insert(0, dependency.service.clone());
        failure
    })
}

enum StartCheck {
    Skip,
    Consider { exited_code: Option<i32> },
}

/// Whether `service` has a start to come: it is enabled, and its start was requested, it never
/// ran and starts with the session, or its restart policy restarts it.
///
/// A requested restart waits for the live run to end, and a restart backoff or unmet
/// dependencies only delay a start.
/// A dynamic service whose lease ran out has none, even before it is retired.
/// The session's claim of a resource lasts as long as a service that names it has a start to come
/// or a live run, so this is the one place that decides it.
pub(super) fn has_pending_start(
    service: &crate::service::Service,
    runtime: &ServiceRuntime,
) -> bool {
    if runtime.desired == DesiredState::Disabled
        || runtime
            .expires_at
            .is_some_and(|deadline| deadline <= tokio::time::Instant::now())
    {
        return false;
    }
    if runtime.running.is_some() {
        return runtime.start_requested;
    }
    match runtime.state {
        // A manual job runs only when asked.
        State::Pending => service.startup_mode != StartupMode::Manual || runtime.start_requested,
        State::Exited { exit_code } => {
            runtime.start_requested || runtime.will_auto_restart(&service.spec.restart, exit_code)
        }
        State::Starting | State::Running { .. } | State::Killed | State::Disabled => false,
    }
}

fn should_consider_start(
    ctx: &ScheduleContext<'_>,
    service_id: &ServiceID,
    service: &crate::service::Service,
) -> StartCheck {
    let Some(runtime) = ctx.runtimes.get(service_id) else {
        return StartCheck::Skip;
    };
    if runtime.running.is_some() || !has_pending_start(service, runtime) {
        return StartCheck::Skip;
    }
    if !runtime.start_requested
        && let Some(until) = runtime.restart.backoff_until
        && tokio::time::Instant::now() < until
    {
        return StartCheck::Skip;
    }
    let exited_code = match runtime.state {
        State::Exited { exit_code } => Some(exit_code),
        _ => None,
    };
    StartCheck::Consider { exited_code }
}

fn decrement_failure_budget(
    runtime: &mut ServiceRuntime,
    service: &crate::service::Service,
    explicit_start: bool,
    exited_code: Option<i32>,
) {
    if !explicit_start
        && exited_code.is_some_and(|exit_code| exit_code != 0)
        && matches!(
            service.spec.restart,
            crate::service::RestartPolicy::OnFailure { .. }
        )
    {
        runtime
            .restart
            .decrement_failure_restart(&service.spec.restart);
    }
}

fn record_dependency_block(
    ctx: &mut ScheduleContext<'_>,
    service_id: &ServiceID,
    service: &crate::service::Service,
    blocked: &[BlockedDependency],
) {
    let blocked_on = blocked
        .iter()
        .map(|dependency| dependency.service.clone())
        .collect::<Vec<_>>();
    let failure = dependency_failure(ctx.services, ctx.runtimes, service);
    let Some(runtime) = ctx.runtimes.get_mut(service_id) else {
        return;
    };
    let blockers_changed = runtime.blocked_on != blocked_on;
    let failure_changed = runtime.dependency_failure != failure;
    if !blockers_changed && !failure_changed {
        return;
    }
    runtime.blocked_on.clone_from(&blocked_on);
    runtime.dependency_failure.clone_from(&failure);
    let generation = runtime.run_generation();
    sync_model(ctx.writer, service, runtime);

    if blockers_changed {
        let mut event = service_event(
            generation,
            ServiceEventKind::DependencyBlocked,
            format!("waiting for {}", describe_blockers(blocked)),
        );
        event.blocked_on = Some(blocked_on.clone());
        ctx.writer.append_event(service_id, event);
    }
    if failure_changed && let Some(failure) = failure {
        let mut event = service_event(
            generation,
            ServiceEventKind::DependencyFailed,
            failure.describe(),
        );
        event.exit_code = failure.exit_code;
        event.blocked_on = Some(blocked_on);
        ctx.writer.append_event(service_id, event);
    }
}

/// Records that the dependencies that held `service` back are ready.
fn record_dependencies_ready(
    ctx: &mut ScheduleContext<'_>,
    service_id: &ServiceID,
    service: &crate::service::Service,
) {
    let Some(runtime) = ctx.runtimes.get_mut(service_id) else {
        return;
    };
    if runtime.blocked_on.is_empty() {
        return;
    }
    runtime.blocked_on.clear();
    runtime.dependency_failure = None;
    sync_model(ctx.writer, service, runtime);
    ctx.writer.append_event(
        service_id,
        service_event(
            runtime.run_generation(),
            ServiceEventKind::DependencyReady,
            "dependencies are ready",
        ),
    );
}

/// Forget a recorded dependency block once the service stops being a start candidate — it was
/// disabled, retired, or parked in a restart backoff. Without this the snapshot would keep
/// reporting `Blocked` for a service nothing is waiting to start.
fn clear_dependency_block(
    ctx: &mut ScheduleContext<'_>,
    service_id: &ServiceID,
    service: &crate::service::Service,
) {
    let Some(runtime) = ctx.runtimes.get_mut(service_id) else {
        return;
    };
    if runtime.blocked_on.is_empty() {
        return;
    }
    runtime.blocked_on.clear();
    runtime.dependency_failure = None;
    sync_model(ctx.writer, service, runtime);
}

fn start_service_if_ready(
    ctx: &mut ScheduleContext<'_>,
    service_id: &ServiceID,
    service: &crate::service::Service,
    exited_code: Option<i32>,
) -> Start {
    if !blocking_dependencies(ctx, service).is_empty() {
        return Start::NotStarted;
    }
    // The dependencies are ready, also for a start that still waits for its resource.
    record_dependencies_ready(ctx, service_id, service);
    // A service that needs a resource starts only while the session holds it, and waits while the
    // session's request is queued.
    let resources = match &service.spec.resource {
        None => None,
        Some(resource) => match (ctx.claims.get(resource), ctx.resources) {
            (Some(Standing::Waiting), _) => return Start::NotStarted,
            (Some(standing), Some(store)) if standing.may_start() => Some(store.clone()),
            _ => return Start::NeedsGrant,
        },
    };

    tracing::info!(service_id, "starting service");

    let Some(runtime) = ctx.runtimes.get_mut(service_id) else {
        return Start::NotStarted;
    };
    let explicit_start = runtime.start_requested;
    let clear_logs = runtime.clear_logs_on_start;
    decrement_failure_budget(runtime, service, explicit_start, exited_code);

    runtime.start_requested = false;
    runtime.clear_logs_on_start = false;
    // Bound the old run's tail capture before starting its replacement. The entry remains until
    // acknowledgement so a late completion cannot alias a reused run ID; non-Unix readers still
    // rely on EOF because their PTY reads are not cancellable.
    for draining in &mut runtime.draining_log_readers {
        draining.request_cancel();
    }
    let run_id = runtime.allocate_run_id();
    let terminate = CancellationToken::new();
    ctx.writer.begin_run(service_id, run_id.get());
    if clear_logs {
        ctx.writer.clear_logs(service_id);
        #[cfg(test)]
        ctx.test_events
            .forward(Event::ClearLogs(service_id.clone()));
    }
    runtime.mark_starting(RunningService {
        run_id,
        pid: None,
        terminate: terminate.clone(),
        launch: Launch::Pending,
        log_reader: None,
        stop_requested: false,
        resource: service.spec.resource.clone(),
    });
    runtime.run_config = Some(RunConfig::from(service));
    sync_model(ctx.writer, service, runtime);

    pty::launch(pty::LaunchParams {
        service: service.clone(),
        run_id,
        sink: ctx.writer.run_sink(service_id, run_id.get()),
        events_tx: ctx.events_tx.clone(),
        shutdown: ctx.shutdown.clone(),
        terminate,
        pty_size: ctx.current_pty_size,
        resources,
    });
    Start::Admitted
}

/// Records the blockers of every start candidate once every admission of the pass is done.
///
/// Recording during the scan would expose the order in which it visits services as a short-lived
/// `Blocked` state, since an admission can block a candidate visited before.
/// For the same reason a dependency about to start blocks nothing visibly, so a candidate left
/// with no other blocker has its dependencies ready.
fn record_dependency_blocks(ctx: &mut ScheduleContext<'_>) {
    for (service_id, service) in ctx.services {
        let StartCheck::Consider { .. } = should_consider_start(ctx, service_id, service) else {
            continue;
        };
        let blocked = blocking_dependencies(ctx, service)
            .into_iter()
            .filter(|dependency| !about_to_start(ctx, dependency))
            .collect::<Vec<_>>();
        if blocked.is_empty() {
            record_dependencies_ready(ctx, service_id, service);
        } else {
            record_dependency_block(ctx, service_id, service, &blocked);
        }
    }
}

/// Whether `dependency` waits only for a `started` condition of a service whose launch is in
/// flight and that nothing asked to stop, which meets it once its process started.
fn about_to_start(ctx: &ScheduleContext<'_>, dependency: &BlockedDependency) -> bool {
    dependency.condition == DependencyCondition::Started
        && ctx
            .runtimes
            .get(&dependency.service)
            .is_some_and(|runtime| {
                runtime.desired == DesiredState::Enabled
                    && runtime.running.as_ref().is_some_and(|running| {
                        matches!(running.launch, Launch::Pending) && !running.stop_requested
                    })
            })
}

/// Records whether `service`, a start candidate when `candidate` holds, waits for the session's
/// queued request for its resource.
///
/// It is kept apart from dependency blocks, so a service can show both.
fn record_resource_wait(
    ctx: &mut ScheduleContext<'_>,
    service_id: &ServiceID,
    service: &crate::service::Service,
    candidate: bool,
) {
    let waiting = candidate
        && service
            .spec
            .resource
            .as_ref()
            .is_some_and(|resource| ctx.claims.get(resource) == Some(&Standing::Waiting));
    let Some(runtime) = ctx.runtimes.get_mut(service_id) else {
        return;
    };
    if runtime.waiting_for_resource != waiting {
        runtime.waiting_for_resource = waiting;
        sync_model(ctx.writer, service, runtime);
    }
}

/// Starts every service that is ready, and returns the first ready one that needs a resource the
/// session may not start it with yet, with that resource.
///
/// It visits every service before returning, so the state the caller replies with is current for
/// all of them, though taking that resource is left to the caller.
///
/// One scan admits every service that is ready: an admitted run meets no condition before its
/// start arrives as an event, so an admission never unblocks another candidate.
pub(super) fn schedule_ready(ctx: &mut ScheduleContext<'_>) -> Option<(ServiceID, String)> {
    let mut grant_candidates = Vec::new();
    for (service_id, service) in ctx.services {
        // A session that stops admits nothing more, even within one pass.
        if ctx.shutdown.is_cancelled() {
            return None;
        }
        let exited_code = match should_consider_start(ctx, service_id, service) {
            StartCheck::Skip => {
                clear_dependency_block(ctx, service_id, service);
                record_resource_wait(ctx, service_id, service, false);
                continue;
            }
            StartCheck::Consider { exited_code } => exited_code,
        };
        record_resource_wait(ctx, service_id, service, true);

        tracing::debug!(
            service_id,
            state = ?ctx.runtimes.get(service_id).map(|runtime| &runtime.state),
            "evaluating service"
        );

        if let Start::NeedsGrant = start_service_if_ready(ctx, service_id, service, exited_code) {
            grant_candidates.push(service);
        }
    }

    // An admission can block a candidate again, such as the next run of a completed job that a
    // candidate visited before waits for, so the blockers and the resource to take are read once
    // the scan is done.
    record_dependency_blocks(ctx);
    let needs_grant = grant_candidates
        .into_iter()
        .find(|service| blocking_dependencies(ctx, service).is_empty())
        .and_then(|service| Some((service.id.clone(), service.spec.resource.clone()?)));
    // The scan let the dependents of every service that started before it start.
    for runtime in ctx.runtimes.values_mut() {
        runtime.unscheduled_start = false;
    }
    needs_grant
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{Dependency, DependencyCondition},
        model::SessionModelWriter,
        service::Service,
        test_util::{service_config, spanned_string},
    };
    use color_eyre::eyre;
    use similar_asserts::assert_eq;
    use std::collections::HashMap;
    use std::path::Path;
    use tokio::sync::mpsc;
    use yaml_spanned::Spanned;

    fn test_service(id: &str) -> eyre::Result<Service> {
        let cfg = service_config(id, ("true", &[]));
        Ok(Service::new(id, Path::new("."), cfg)?)
    }

    fn dependency(name: &str, condition: DependencyCondition) -> Dependency {
        Dependency {
            name: spanned_string(name),
            condition: Some(Spanned {
                span: yaml_spanned::spanned::Span::default(),
                inner: condition,
            }),
        }
    }

    fn test_context<'a>(
        services: &'a ServiceMap,
        runtimes: &'a mut HashMap<ServiceID, ServiceRuntime>,
        events_tx: &'a mpsc::Sender<ProcessEvent>,
        writer: &'a SessionModelWriter,
        shutdown: &'a CancellationToken,
        #[cfg(test)] test_events: &'a mut TestEventSink,
    ) -> ScheduleContext<'a> {
        ScheduleContext {
            services,
            runtimes,
            current_pty_size: portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            },
            events_tx,
            #[cfg(test)]
            test_events,
            writer,
            shutdown,
            resources: None,
            claims: const { &BTreeMap::new() },
        }
    }

    #[test]
    fn dependencies_ready_honors_each_duplicate_entry_condition() -> eyre::Result<()> {
        let dep = test_service("dep")?;
        let mut svc = test_service("svc")?;
        svc.spec.depends_on = vec![
            dependency("dep", DependencyCondition::Started),
            dependency("dep", DependencyCondition::Healthy),
        ]
        .into_iter()
        .map(|dependency| crate::DependencySpec {
            service: dependency.name.into_inner(),
            condition: dependency.condition.map(Spanned::into_inner),
        })
        .collect();

        let mut services = ServiceMap::new();
        services.insert("dep".to_string(), dep.clone());
        services.insert("svc".to_string(), svc.clone());

        let mut runtimes = HashMap::new();
        let mut runtime = ServiceRuntime::new(ServiceRuntimeInit::from(&dep));
        runtime.state = State::Running { health: None };
        runtimes.insert("dep".to_string(), runtime);
        runtimes.insert(
            "svc".to_string(),
            ServiceRuntime::new(ServiceRuntimeInit::from(&svc)),
        );

        let (events_tx, _events_rx) = mpsc::channel(1);
        let (_reader, writer) = crate::model::new([]);
        let shutdown = CancellationToken::new();
        let (test_tx, _test_rx) = mpsc::channel(1);
        let mut test_events = TestEventSink::new(test_tx);
        let ctx = test_context(
            &services,
            &mut runtimes,
            &events_tx,
            &writer,
            &shutdown,
            &mut test_events,
        );

        // Only the `healthy` entry blocks: `dep` is running, so its `started` entry is satisfied.
        assert_eq!(
            describe_blockers(&blocking_dependencies(&ctx, &svc)),
            "dep to become healthy"
        );

        if let Some(runtime) = ctx.runtimes.get_mut("dep") {
            runtime.state = State::Running {
                health: Some(Health::Healthy),
            };
        }
        assert!(blocking_dependencies(&ctx, &svc).is_empty());
        Ok(())
    }
}
