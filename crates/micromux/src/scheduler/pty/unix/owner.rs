//! The owner of a directly launched run's process on Unix: the launch's thread, which stops the
//! process tree as the run's task asks, kills what the stop leaves behind, reaps the process, and
//! runs the run's cleanup, see [`crate::scheduler::pty::owner`].
//!
//! Everything it does blocks, so none of it runs on the session's runtime, and losing the run's
//! task, to a shutdown that stops waiting or to a runtime that ends, cancels none of it.

use std::process::Child;
use std::sync::mpsc;
use std::time::Instant;

use super::super::owner::{EXIT_POLL_INTERVAL, Finish, OwnerEnd, Progress, Request};
use super::termination::{LeaderIdentity, ProcessTarget};
use crate::scheduler::{RunId, ServiceID};

/// The owner of a direct run's process, from its spawn until it is reaped and the run's cleanup
/// ended.
pub(in crate::scheduler::pty) struct Owner {
    child: Child,
    process: ProcessTarget,
    /// The requests from the run's task, and the reports to it.
    task: OwnerEnd,
    finish: Finish,
    service_id: ServiceID,
    run_id: RunId,
}

/// What [`Owner::new`] needs.
pub(in crate::scheduler::pty) struct OwnerParams<'a> {
    pub(in crate::scheduler::pty) child: Child,
    pub(in crate::scheduler::pty) task: OwnerEnd,
    pub(in crate::scheduler::pty) finish: Finish,
    pub(in crate::scheduler::pty) service_id: &'a ServiceID,
    pub(in crate::scheduler::pty) run_id: RunId,
}

/// How the process's wait ended.
enum Exit {
    /// The process exited and is still unreaped; `stopped` is its stop, if one came first or
    /// with the exit.
    Exited { stopped: Option<Stopped> },
    /// Another waiter in this process took its status, so its pid may name another process by
    /// now and is never signalled again.
    Retired,
}

/// A stop of the process, which the run's task asked for or which its loss started.
struct Stopped {
    /// Until when what the stop signalled may exit on its own, or `None` once nothing waits for
    /// that any more.
    kill_deadline: Option<Instant>,
    /// Whether the process tree was force-killed already.
    killed: bool,
}

impl Owner {
    /// Takes over `child`, which the launch just spawned, and identifies it while its pid is sure
    /// to name it.
    pub(in crate::scheduler::pty) fn new(params: OwnerParams<'_>) -> Self {
        let OwnerParams {
            child,
            task,
            finish,
            service_id,
            run_id,
        } = params;
        let pid = child.id();
        Self {
            child,
            process: ProcessTarget::new(Some(pid), LeaderIdentity::observe(Some(pid), service_id)),
            task,
            finish,
            service_id: service_id.clone(),
            run_id,
        }
    }

    /// Owns the process until it is reaped and the run's cleanup ended.
    pub(in crate::scheduler::pty) fn run(mut self) {
        let exit_code = match self.wait_for_exit() {
            Exit::Exited { stopped } => {
                #[cfg(test)]
                super::super::stalls::wait(&self.service_id, super::super::stalls::Stage::Teardown);
                if let Some(Stopped { kill_deadline, .. }) = stopped {
                    self.process
                        .reap_escapees(&self.service_id, self.run_id, kill_deadline);
                }
                match self.child.wait() {
                    // A signal's death reads as 1.
                    Ok(status) => status.code().unwrap_or(1),
                    Err(err) => {
                        tracing::error!(?err, pid = self.child.id(), "cannot reap the child");
                        -1
                    }
                }
            }
            Exit::Retired => -1,
        };
        let Self {
            mut process,
            task,
            finish,
            service_id,
            run_id,
            ..
        } = self;
        finish.run(exit_code, task);
        // Best-effort tail: the kills themselves landed before the run's end.
        process.verify_kills(&service_id, run_id);
    }

    /// Stops the process as the run's task asks, until it exited, which leaves it unreaped.
    ///
    /// The stop's grace period ends in a force-kill of the process tree, and so does the loss of
    /// the task, after which nothing waits for a graceful stop any more.
    fn wait_for_exit(&mut self) -> Exit {
        let pid = self.child.id();
        let mut stopped: Option<Stopped> = None;
        let mut task_gone = false;
        let mut check_failed = false;
        loop {
            match crate::child_process::has_exited(pid) {
                Ok(true) => {
                    // A stop, or the loss of the task, that came with the exit still settles what
                    // the process left in its group, whose number the unreaped process keeps.
                    while !task_gone {
                        match self.task.requests.try_recv() {
                            Ok(request) => self.take(request, &mut stopped),
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => {
                                task_gone = true;
                                lose_task(&mut stopped);
                            }
                        }
                    }
                    return Exit::Exited { stopped };
                }
                Ok(false) => check_failed = false,
                Err(err) if err.raw_os_error() == Some(nix::libc::ECHILD) => {
                    tracing::error!(?err, pid, "cannot wait for the child; its pid is retired");
                    return Exit::Retired;
                }
                // Only a status that another waiter took retires the pid; anything else is
                // checked again.
                Err(err) => {
                    if !std::mem::replace(&mut check_failed, true) {
                        tracing::warn!(?err, pid, "cannot check whether the child exited");
                    }
                }
            }
            let now = Instant::now();
            if let Some(stop) = &mut stopped
                && !stop.killed
                && stop.kill_deadline.is_none_or(|deadline| now >= deadline)
            {
                self.process.kill_tree();
                stop.killed = true;
                super::super::owner::send(&self.task.progress, Progress::ForceKilled);
                continue;
            }
            let wait = match &stopped {
                Some(Stopped {
                    kill_deadline: Some(deadline),
                    killed: false,
                }) => EXIT_POLL_INTERVAL.min(deadline.duration_since(now)),
                _ => EXIT_POLL_INTERVAL,
            };
            if task_gone {
                std::thread::sleep(wait);
                continue;
            }
            match self.task.requests.recv_timeout(wait) {
                Ok(request) => self.take(request, &mut stopped),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    task_gone = true;
                    lose_task(&mut stopped);
                }
            }
        }
    }

    /// Takes in what the run's task asked: the first stop sends the stop signal and starts the
    /// grace period, and a later one changes nothing.
    fn take(&mut self, request: Request, stopped: &mut Option<Stopped>) {
        let Request::Stop(stop) = request;
        if stopped.is_some() {
            return;
        }
        tracing::info!(
            pid = self.child.id(),
            service_id = self.service_id,
            signal = %stop.signal,
            "killing process"
        );
        #[cfg(test)]
        super::super::stalls::wait(&self.service_id, super::super::stalls::Stage::Stop);
        self.process.stop(stop.signal);
        let now = Instant::now();
        *stopped = Some(Stopped {
            kill_deadline: Some(now.checked_add(stop.grace).unwrap_or(now)),
            killed: false,
        });
    }
}

/// Settles a stop for a run whose task is gone: what is left of the process tree is force-killed
/// at once, since nothing waits for a graceful stop any more.
fn lose_task(stopped: &mut Option<Stopped>) {
    stopped
        .get_or_insert(Stopped {
            kill_deadline: None,
            killed: false,
        })
        .kill_deadline = None;
}
