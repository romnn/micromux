//! The CLI's process setup on Windows, which has neither termination signals nor an open-file
//! limit to raise.

/// Never resolves, since Windows sends no `SIGTERM`.
pub(crate) async fn terminated() {
    std::future::pending::<()>().await;
}

/// Never resolves, since Windows sends no `SIGHUP`.
pub(crate) async fn hung_up() {
    std::future::pending::<()>().await;
}

/// Does nothing, since Windows has no open-file limit of this kind.
pub(crate) fn raise_file_descriptor_limit() {}
