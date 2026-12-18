//! The owner of a directly launched run's process, the parts that every platform shares: what the
//! run's task and the owner tell each other, and what the owner does once the service's processes
//! are gone.
//!
//! A direct run's process has no shim to own it, so the launch's thread stays its owner: it keeps
//! the process from its spawn until it is reaped, and the run's cleanup until that ended.
//! The run's task only asks for the stop and observes the owner's reports, as it does a shim's
//! that owns the cleanup.
//! A shutdown that stops waiting for the run, or a runtime that ends, takes the task but not the
//! owner, which finishes the teardown while the host process lives.

use std::fs::File;
use std::sync::mpsc;
use std::time::Duration;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use super::ChildEvent;
use crate::cleanup::Cleanup;
use crate::containment::{Report, StopPolicy};

/// How often an owner checks whether its process exited while it waits for the run's requests.
pub(super) const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// What the run's task asks of its direct child's owner.
///
/// The owner reads the end of the requests as the end of the run's probe, or as the loss of the
/// task, which a process still running cannot outlive.
#[derive(Clone, Copy)]
pub(super) enum Request {
    /// Stop the process tree as the service's stop policy says.
    Stop(StopPolicy),
}

/// What a direct child's owner tells the run's task.
pub(super) enum Progress {
    /// The owner force-killed the process tree, which hangs the run's terminal up a little later
    /// should the process still be there.
    ForceKilled,
    /// How the service and the cleanup went on, as a shim that owns the cleanup reports it.
    Report(Report),
}

/// The run's task's handle on its direct child's owner.
pub(super) struct Direct {
    pid: Option<u32>,
    /// The requests to the owner, until the task ended them.
    requests: Option<mpsc::Sender<Request>>,
    progress: UnboundedReceiver<Progress>,
}

/// The owner's side of a [`Direct`] handle.
pub(super) struct OwnerEnd {
    pub(super) requests: mpsc::Receiver<Request>,
    pub(super) progress: UnboundedSender<Progress>,
}

/// A direct child's handle and the owner's end of it, which [`channel`] connects.
pub(super) struct Channel {
    pub(super) handle: Direct,
    pub(super) owner: OwnerEnd,
}

/// Connects the run's task's handle on the direct child `pid` to the child's owner.
pub(super) fn channel(pid: Option<u32>) -> Channel {
    let (requests_tx, requests) = mpsc::channel();
    let (progress_tx, progress) = tokio::sync::mpsc::unbounded_channel();
    Channel {
        handle: Direct {
            pid,
            requests: Some(requests_tx),
            progress,
        },
        owner: OwnerEnd {
            requests,
            progress: progress_tx,
        },
    }
}

impl Direct {
    pub(super) fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Waits for the owner's next word, and else its end, which reads as the exit, with the exit
    /// code it reported before, or -1 for an owner that reported none.
    ///
    /// It is cancel safe.
    pub(super) async fn next(&mut self) -> ChildEvent {
        match self.progress.recv().await {
            Some(Progress::ForceKilled) => ChildEvent::ForceKilled,
            Some(Progress::Report(report)) => ChildEvent::Reported(Ok(report)),
            None => ChildEvent::Exited(-1),
        }
    }

    /// Asks the owner to stop the process tree as `stop` says.
    pub(super) fn stop(&self, stop: StopPolicy) {
        if let Some(requests) = &self.requests
            && requests.send(Request::Stop(stop)).is_err()
        {
            tracing::debug!(
                pid = self.pid,
                "the owner of the child ended before its stop"
            );
        }
    }

    /// Ends the run's requests, which the owner takes as its cue to run the cleanup, once the
    /// run's probe ended.
    pub(super) fn end_requests(&mut self) {
        drop(self.requests.take());
    }
}

/// What a direct child's owner does once the service's processes are gone.
pub(super) struct Finish {
    /// The service's cleanup, if it has one.
    pub(super) cleanup: Option<Cleanup>,
    /// The locked fence of the resource the run needs, which keeps the next holder out until the
    /// cleanup ended.
    pub(super) fence: Option<File>,
}

impl Finish {
    /// Reports the service's end with `exit_code`, then runs the cleanup once the run's task ended
    /// its requests, and reports how the cleanup ended.
    ///
    /// The task ends its requests once the run's probe ended, so the cleanup never overlaps the
    /// probe; a task that is gone has ended them too.
    /// The owner's end goes last, which tells the task that the teardown ended.
    pub(super) fn run(self, exit_code: i32, task: OwnerEnd) {
        let Self { cleanup, fence } = self;
        let OwnerEnd { requests, progress } = task;
        let report = |report| send(&progress, Progress::Report(report));
        report(Report::ServiceEnded { exit_code });
        if let Some(cleanup) = cleanup {
            while requests.recv().is_ok() {}
            let outcome = cleanup.run(|header_len| report(Report::LogReady { header_len }));
            report(Report::CleanupEnded(outcome));
        }
        // The fence goes once the cleanup ended, and before the owner's end.
        // ast-grep-ignore: no-explicit-drop
        drop(fence);
    }
}

/// Tells the run's task `progress`, unless it is gone.
pub(super) fn send(to: &UnboundedSender<Progress>, progress: Progress) {
    if to.send(progress).is_err() {
        tracing::debug!("the run's task is gone before the owner's report");
    }
}
