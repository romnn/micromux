//! The owner of a probe without a shim: a thread of its own, which keeps the probe's process from
//! its spawn until it is reaped.
//!
//! The probe's task asks for the stop by dropping its end of the owner's stop channel, and waits
//! for the owner's report of the probe's end.
//! A task that is lost, to a shutdown or to a runtime that ends, drops that end too, so the owner
//! kills what is left of the probe and reaps it whatever happens to the task.

use std::convert::Infallible;
use std::io;
use std::process::{Command, ExitStatus};
use std::sync::mpsc;
use std::time::Duration;

use tokio::sync::oneshot;

use crate::child_process::OwnedChild;

/// How often the owner checks whether the probe exited.
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// A probe without a shim, which a thread of its own owns.
pub(super) struct DirectProbe {
    /// The task's end of the owner's stop channel, which carries nothing: dropping it asks the
    /// owner to kill the probe.
    stop: mpsc::Sender<Infallible>,
    /// How the probe's command ended, which the owner reports once it reaped the probe.
    ended: oneshot::Receiver<io::Result<ExitStatus>>,
}

impl DirectProbe {
    /// Spawns `command` on a thread of its own, which owns the probe from its spawn on.
    ///
    /// # Errors
    ///
    /// Returns an error when the thread cannot be started, or the probe cannot be spawned, see
    /// [`OwnedChild::spawn`].
    pub(super) async fn spawn(command: Command) -> io::Result<Self> {
        let (stop, stopped) = mpsc::channel();
        let (spawned_tx, spawned) = oneshot::channel();
        let (ended_tx, ended) = oneshot::channel();
        std::thread::Builder::new()
            .name("micromux-probe".to_string())
            .spawn(move || own(command, &stopped, spawned_tx, ended_tx))?;
        // Built before the wait, so a task lost meanwhile stops the probe once it spawned.
        let probe = Self { stop, ended };
        spawned.await.unwrap_or_else(|_| {
            Err(io::Error::other("the probe's owner ended before the spawn"))
        })?;
        Ok(probe)
    }

    /// Waits for the probe's end, which the owner reports once it reaped the probe, and returns
    /// how the probe's command ended.
    ///
    /// It is cancel safe.
    pub(super) async fn exited(&mut self) -> io::Result<ExitStatus> {
        (&mut self.ended)
            .await
            .unwrap_or_else(|_| Err(io::Error::other("the probe's owner ended without its end")))
    }

    /// Asks the owner to kill the probe, and waits until it reaped it.
    pub(super) async fn stop(self) {
        let Self { stop, ended } = self;
        // Closing the stop channel asks the owner to kill the probe.
        // ast-grep-ignore: no-explicit-drop
        drop(stop);
        if ended.await.is_err() {
            tracing::debug!("the probe's owner ended without its end");
        }
    }
}

/// Spawns the probe, reports the spawn to `spawned`, and owns the probe until it is reaped: kills
/// it once the stop channel ends, kills what it left behind once it exited, see
/// [`OwnedChild::finish`], and reports how it ended to `ended`.
fn own(
    mut command: Command,
    stop: &mpsc::Receiver<Infallible>,
    spawned: oneshot::Sender<io::Result<()>>,
    ended: oneshot::Sender<io::Result<ExitStatus>>,
) {
    let child = OwnedChild::spawn(&mut command);
    // The launch's copies of the output pipes go, so the output ends with what holds the pipes.
    // ast-grep-ignore: no-explicit-drop
    drop(command);
    let mut child = match child {
        Ok(child) => child,
        Err(err) => {
            report(spawned, Err(err));
            return;
        }
    };
    report(spawned, Ok(()));

    // A probe whose status another waiter took is retired, which its finish reports.
    // Once the stop is asked for, the finish kills the probe and waits for it at once.
    while let Ok(false) = child.has_exited() {
        if let Err(mpsc::RecvTimeoutError::Disconnected) = stop.recv_timeout(EXIT_POLL_INTERVAL) {
            break;
        }
    }
    report(ended, child.finish());
}

/// Sends `value` to the probe's task, which may be gone.
fn report<T>(to: oneshot::Sender<T>, value: T) {
    if to.send(value).is_err() {
        tracing::debug!("the probe's task is gone before the owner's report");
    }
}
