//! The owner of a directly launched run's process on Unix: the launch's thread, which stops the
//! process tree as the run's task asks, kills what the stop leaves behind, reaps the process, and
//! runs the run's cleanup, see [`crate::scheduler::pty::owner`].
//!
//! Everything it does blocks, so none of it runs on the session's runtime, and losing the run's
//! task, to a shutdown that stops waiting or to a runtime that ends, cancels none of it.

use std::process::Child;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::super::owner::Finish;
use super::termination::{LeaderIdentity, ProcessTarget};
use crate::scheduler::{RunId, ServiceID};
use crate::spec::StopSignal;

/// How often the owner checks whether its process exited, between the wakes that the run's task
/// sends on every `SIGCHLD`.
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// What the run's task asks of its direct child's owner, which reads the task's end of the
/// requests as the end of the run's probe, or the loss of the task.
pub(in crate::scheduler::pty) enum Request {
    /// Stops the process tree: its stop signal, then `SIGKILL` once the grace period passed.
    Stop { signal: StopSignal, grace: Duration },
    /// A child of the supervisor exited, maybe the owner's, so it looks.
    Wake,
}

/// The owner of a direct run's process, from its spawn until it is reaped and the run's cleanup
/// ended.
pub(in crate::scheduler::pty) struct Owner {
    child: Child,
    process: ProcessTarget,
    requests: mpsc::Receiver<Request>,
    finish: Finish,
    service_id: ServiceID,
    run_id: RunId,
}

/// What [`Owner::new`] needs.
pub(in crate::scheduler::pty) struct OwnerParams<'a> {
    pub(in crate::scheduler::pty) child: Child,
    pub(in crate::scheduler::pty) requests: mpsc::Receiver<Request>,
    pub(in crate::scheduler::pty) finish: Finish,
    pub(in crate::scheduler::pty) service_id: &'a ServiceID,
    pub(in crate::scheduler::pty) run_id: RunId,
}

/// How the process's wait ended.
enum Exit {
    /// The process exited and is still unreaped; `stopped` is its stop, if one came first.
    Exited { stopped: Option<Stopped> },
    /// Another waiter in this process took its status, so its pid may name another process by
    /// now and is never signalled again.
    Retired,
}

/// A stop that came before the process exited.
struct Stopped {
    /// Until when what the stop retained may still exit on its own, or `None` once nothing waits
    /// for that any more.
    kill_deadline: Option<Instant>,
}

impl Owner {
    /// Takes over `child`, which the launch just spawned, and identifies it while its pid is sure
    /// to name it.
    pub(in crate::scheduler::pty) fn new(params: OwnerParams<'_>) -> Self {
        let OwnerParams {
            child,
            requests,
            finish,
            service_id,
            run_id,
        } = params;
        let pid = child.id();
        Self {
            child,
            process: ProcessTarget::new(Some(pid), LeaderIdentity::observe(Some(pid), service_id)),
            requests,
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
                if let Some(Stopped { kill_deadline }) = stopped {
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
            requests,
            finish,
            service_id,
            run_id,
            ..
        } = self;
        finish.run(exit_code, &requests);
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
        let mut kill_at: Option<Instant> = None;
        let mut task_gone = false;
        loop {
            match crate::child_process::has_exited(pid) {
                Ok(true) => return Exit::Exited { stopped },
                Ok(false) => {}
                Err(err) => {
                    tracing::error!(?err, pid, "cannot wait for the child; its pid is retired");
                    return Exit::Retired;
                }
            }
            let now = Instant::now();
            if kill_at.is_some_and(|kill_at| now >= kill_at) {
                self.process.kill_tree();
                kill_at = None;
                continue;
            }
            let wait = kill_at.map_or(EXIT_POLL_INTERVAL, |kill_at| {
                EXIT_POLL_INTERVAL.min(kill_at.duration_since(now))
            });
            if task_gone {
                std::thread::sleep(wait);
                continue;
            }
            match self.requests.recv_timeout(wait) {
                Ok(Request::Stop { signal, grace }) if stopped.is_none() => {
                    tracing::info!(pid, service_id = self.service_id, %signal, "killing process");
                    self.process.stop(signal);
                    let now = Instant::now();
                    let kill_deadline = now.checked_add(grace).unwrap_or(now);
                    stopped = Some(Stopped {
                        kill_deadline: Some(kill_deadline),
                    });
                    kill_at = Some(kill_deadline);
                }
                Ok(Request::Stop { .. } | Request::Wake) | Err(mpsc::RecvTimeoutError::Timeout) => {
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    task_gone = true;
                    stopped = Some(Stopped {
                        kill_deadline: None,
                    });
                    kill_at = Some(now);
                }
            }
        }
    }
}
