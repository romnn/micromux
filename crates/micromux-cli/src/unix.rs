//! The CLI's process setup on Unix: termination signals and the open-file limit.

use tokio::signal::unix::{SignalKind, signal};

/// Resolves once the process receives `SIGTERM`.
pub(crate) async fn terminated() {
    received(SignalKind::terminate(), "SIGTERM").await;
}

/// Resolves once the process receives `SIGHUP`, such as when its terminal closes.
pub(crate) async fn hung_up() {
    received(SignalKind::hangup(), "SIGHUP").await;
}

/// Resolves once the process receives `kind`, or never when its handler cannot be installed.
async fn received(kind: SignalKind, name: &str) {
    match signal(kind) {
        Ok(mut signals) => {
            signals.recv().await;
        }
        Err(err) => {
            tracing::warn!(?err, "failed to install {name} handler");
            std::future::pending::<()>().await;
        }
    }
}

pub(crate) fn raise_file_descriptor_limit() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    // A live run owns several PTY, cancellation, and log descriptors. macOS commonly starts at
    // 256; its PTY readiness path uses kqueue, so raising the limit does not hit select's ceiling.
    const TARGET: u64 = 4096;
    let current = getrlimit(Resource::Nofile);
    let desired = current
        .maximum
        .map_or(TARGET, |maximum| TARGET.min(maximum));
    if current.current.is_none_or(|limit| limit >= desired) {
        return;
    }
    if let Err(err) = setrlimit(
        Resource::Nofile,
        Rlimit {
            current: Some(desired),
            maximum: current.maximum,
        },
    ) {
        eprintln!("warning: could not raise the open-file limit to {desired}: {err}");
    }
}
