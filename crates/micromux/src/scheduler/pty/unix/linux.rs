use std::io;
use std::time::Duration;

use filedescriptor::pollfd;

pub(super) struct PtyPoller;

impl PtyPoller {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the Apple poller allocates a kqueue; one constructor keeps its callers portable"
    )]
    pub(super) fn new() -> io::Result<Self> {
        Ok(Self)
    }

    #[expect(
        clippy::unused_self,
        reason = "the Apple backend reuses instance state; one instance API keeps callers target-independent"
    )]
    pub(super) fn poll(
        &self,
        descriptors: &mut [pollfd],
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        filedescriptor::poll(descriptors, timeout).map_err(|error| match error {
            filedescriptor::Error::Poll(error) | filedescriptor::Error::Io(error) => error,
            error => io::Error::other(error),
        })
    }
}
