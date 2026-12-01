//! What the owner of a directly launched run's process does once the service's processes are
//! gone, on every platform.
//!
//! A direct run's process has no shim to own it, so the launch's thread stays its owner: it keeps
//! the process from its spawn until it is reaped, and the run's cleanup until that ended.
//! The run's task only asks for the stop and observes the owner's reports, as it does a shim's
//! that owns the cleanup.
//! A shutdown that stops waiting for the run, or a runtime that ends, takes the task but not the
//! owner, which finishes the teardown while the host process lives.

use std::fs::File;
use std::sync::mpsc;

use tokio::sync::mpsc::UnboundedSender;

use crate::cleanup::Cleanup;
use crate::containment::Report;

/// What a direct child's owner does once the service's processes are gone.
pub(super) struct Finish {
    /// The service's cleanup, if it has one.
    pub(super) cleanup: Option<Cleanup>,
    /// The locked fence of the resource the run needs, which keeps the next holder out until the
    /// cleanup ended.
    pub(super) fence: Option<File>,
    /// Where the run's task reads the owner's reports, whose end tells it that the teardown
    /// ended.
    pub(super) reports: UnboundedSender<Report>,
}

impl Finish {
    /// Reports the service's end with `exit_code`, then runs the cleanup once the run's task ended
    /// its `requests`, and reports how the cleanup ended.
    ///
    /// The task ends its requests once the run's probe ended, so the cleanup never overlaps the
    /// probe; a task that is gone has ended them too.
    pub(super) fn run<R>(self, exit_code: i32, requests: &mpsc::Receiver<R>) {
        let Self {
            cleanup,
            fence,
            reports,
        } = self;
        let report = |report| {
            if reports.send(report).is_err() {
                tracing::debug!("the run's task is gone before the owner's report");
            }
        };
        report(Report::ServiceEnded { exit_code });
        if let Some(cleanup) = cleanup {
            while requests.recv().is_ok() {}
            let outcome = cleanup.run(|header_len| report(Report::LogReady { header_len }));
            report(Report::CleanupEnded(outcome));
        }
        drop(fence);
    }
}
