use std::io;
use std::time::Duration;

use filedescriptor::{POLLERR, POLLHUP, POLLIN, POLLOUT, pollfd};

pub(super) struct PtyPoller {
    queue: nix::sys::event::Kqueue,
}

impl PtyPoller {
    pub(super) fn new() -> io::Result<Self> {
        // filedescriptor emulates poll with select on macOS, inheriting FD_SETSIZE. A persistent
        // kqueue keeps readiness working above that ceiling without allocating a descriptor on
        // every wait.
        Ok(Self {
            queue: nix::sys::event::Kqueue::new().map_err(io::Error::from)?,
        })
    }

    pub(super) fn poll(
        &self,
        descriptors: &mut [pollfd],
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent};

        let mut changes = Vec::with_capacity(descriptors.len() * 2);
        for (index, descriptor) in descriptors.iter().enumerate() {
            let identifier = usize::try_from(descriptor.fd).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid poll descriptor")
            })?;
            let user_data = isize::try_from(index)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "too many descriptors"))?;
            if descriptor.events & POLLIN != 0 {
                changes.push(KEvent::new(
                    identifier,
                    EventFilter::EVFILT_READ,
                    EvFlags::EV_ADD | EvFlags::EV_ENABLE,
                    FilterFlag::empty(),
                    0,
                    user_data,
                ));
            }
            if descriptor.events & POLLOUT != 0 {
                changes.push(KEvent::new(
                    identifier,
                    EventFilter::EVFILT_WRITE,
                    EvFlags::EV_ADD | EvFlags::EV_ENABLE,
                    FilterFlag::empty(),
                    0,
                    user_data,
                ));
            }
        }
        let mut events = vec![
            KEvent::new(
                0,
                EventFilter::EVFILT_READ,
                EvFlags::empty(),
                FilterFlag::empty(),
                0,
                0,
            );
            changes.len().max(1)
        ];
        let timeout = timeout.map(|duration| nix::libc::timespec {
            tv_sec: duration
                .as_secs()
                .try_into()
                .unwrap_or(nix::libc::time_t::MAX),
            tv_nsec: duration.subsec_nanos().into(),
        });
        let count = self
            .queue
            .kevent(&changes, &mut events, timeout)
            .map_err(io::Error::from)?;
        for event in events.into_iter().take(count) {
            let Ok(index) = usize::try_from(event.udata()) else {
                continue;
            };
            let Some(descriptor) = descriptors.get_mut(index) else {
                continue;
            };
            match event.filter() {
                Ok(EventFilter::EVFILT_READ) => descriptor.revents |= POLLIN,
                Ok(EventFilter::EVFILT_WRITE) => descriptor.revents |= POLLOUT,
                _ => descriptor.revents |= POLLERR,
            }
            if event.flags().intersects(EvFlags::EV_EOF) {
                descriptor.revents |= POLLHUP;
            }
            if event.flags().intersects(EvFlags::EV_ERROR) {
                descriptor.revents |= POLLERR;
            }
        }
        Ok(count)
    }

    #[cfg(test)]
    fn raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::{AsFd as _, AsRawFd as _};

        self.queue.as_fd().as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    use std::time::Duration;

    use color_eyre::eyre::{self, OptionExt as _};
    use filedescriptor::{POLLIN, Pipe, pollfd};
    use similar_asserts::assert_eq;

    use super::PtyPoller;

    #[test]
    fn apple_poller_reuses_one_kqueue_across_waits() -> eyre::Result<()> {
        let poller = PtyPoller::new()?;
        let queue_fd = poller.raw_fd();
        let mut pipe = Pipe::new()?;
        pipe.write.write_all(b"x")?;
        let mut descriptors = [pollfd {
            fd: pipe.read.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        }];

        for _ in 0..2 {
            let descriptor = descriptors
                .first_mut()
                .ok_or_eyre("test descriptor is missing")?;
            descriptor.revents = 0;
            assert_eq!(
                poller.poll(&mut descriptors, Some(Duration::from_secs(1)))?,
                1
            );
            let descriptor = descriptors
                .first()
                .ok_or_eyre("test descriptor is missing")?;
            assert_ne!(descriptor.revents & POLLIN, 0);
            assert_eq!(poller.raw_fd(), queue_fd);
        }
        Ok(())
    }
}
