use std::io;

use nix::libc;

/// The directory that lists the process's open fds; `/dev/fd` may be missing, as in a minimal
/// chroot, or be an empty directory.
const FD_LISTING: &str = "/proc/self/fd";

/// Marks every fd from 3 up close-on-exec with one `close_range`, or by walking `/proc/self/fd`
/// where the kernel refuses that.
pub(super) fn mark_inherited_fds_cloexec() -> io::Result<()> {
    #[expect(
        unsafe_code,
        reason = "`close_range` takes plain integers, and with `CLOSE_RANGE_CLOEXEC` it only \
                  sets fd flags"
    )]
    let marked = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };
    if marked == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // Kernels before 5.11 lack `close_range` or its `CLOSE_RANGE_CLOEXEC` flag, and a seccomp
        // filter may deny it.
        Some(libc::ENOSYS | libc::EINVAL | libc::EPERM) => mark_listed_fds_cloexec(),
        _ => Err(error),
    }
}

/// Closes every fd from 3 up except `keep` with `close_range`, or by listing `/proc/self/fd` where
/// the kernel refuses that.
///
/// # Safety
///
/// Nothing in the process may own an fd from 3 up other than `keep`, since it would go on to use
/// or close a number that is closed or names another file by then.
#[expect(
    unsafe_code,
    reason = "closing fds that something owns breaks I/O safety, so the caller vouches that \
              nothing does"
)]
pub(crate) unsafe fn close_inherited_fds(keep: Option<libc::c_int>) -> io::Result<()> {
    let closed = match keep.and_then(|fd| libc::c_uint::try_from(fd).ok()) {
        Some(keep @ 3..) => {
            close_range(3, keep - 1).and_then(|()| close_range(keep + 1, libc::c_uint::MAX))
        }
        _ => close_range(3, libc::c_uint::MAX),
    };
    let Err(error) = closed else {
        return Ok(());
    };
    match error.raw_os_error() {
        // Kernels before 5.9 lack `close_range`, and a seccomp filter may deny it.
        Some(libc::ENOSYS | libc::EPERM) => {
            #[expect(
                unsafe_code,
                reason = "the caller guarantees that nothing but `keep` owns the fds from 3 up"
            )]
            unsafe {
                super::close_listed_fds(std::path::Path::new(FD_LISTING), keep)
            }
        }
        _ => Err(error),
    }
}

/// Closes the fds from `first` through `last` with one `close_range`, none when `last` is below
/// `first`.
///
/// Only [`close_inherited_fds`] calls it, whose caller vouches that nothing owns these fds.
fn close_range(first: libc::c_uint, last: libc::c_uint) -> io::Result<()> {
    if last < first {
        return Ok(());
    }
    #[expect(
        unsafe_code,
        reason = "`close_range` takes plain integers, and the caller of `close_inherited_fds` \
                  guarantees that nothing owns the fds it closes"
    )]
    let closed = unsafe { libc::syscall(libc::SYS_close_range, first, last, 0) };
    if closed == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Marks the fds from 3 up that `/proc/self/fd` lists close-on-exec, reading the directory into
/// a buffer on the stack.
fn mark_listed_fds_cloexec() -> io::Result<()> {
    let dir = rustix::fs::open(
        c"/proc/self/fd",
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?;
    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 1024];
    let mut entries = rustix::fs::RawDir::new(&dir, &mut buf);
    while let Some(entry) = entries.next() {
        // `.` and `..` are no fds and parse to none.
        let entry = entry?;
        let Some(fd) = entry
            .file_name()
            .to_str()
            .ok()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        if fd >= 3 {
            super::set_cloexec(fd)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::fd::IntoRawFd as _;

    use color_eyre::eyre::{self, OptionExt as _};
    use googletest::prelude::*;
    use nix::libc;
    use similar_asserts::assert_eq;

    /// The fallback for kernels without `close_range` covers an fd above a lowered fd limit too.
    #[test]
    fn the_listed_fds_cover_fds_above_a_lowered_fd_limit() -> eyre::Result<()> {
        assert_eq!(
            super::super::tests::leaked_past(super::mark_listed_fds_cloexec)?,
            "clean"
        );
        Ok(())
    }

    /// The fallback for kernels without `close_range` closes a leaked fd in the process itself,
    /// not only for the program it starts, and keeps its stdio open.
    ///
    /// It runs in a forked child of this test process, which exits without returning to the test
    /// harness, so closing its fds harms nothing else.
    /// The listing allocates there, which glibc's fork handlers keep safe.
    #[cfg(target_env = "gnu")]
    #[test]
    fn closing_the_listed_fds_keeps_only_stdio_open() -> eyre::Result<()> {
        // Ownership is given up, so nothing in the forked child owns the fd its close takes.
        let leaked = super::super::tests::leaked_fd()?.into_raw_fd();

        #[expect(
            unsafe_code,
            reason = "the child only closes fds, reads fd flags and exits, as checked below"
        )]
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // Child
            #[expect(
                unsafe_code,
                reason = "the forked child owns nothing that holds an fd, and exits without \
                          returning to code that does"
            )]
            unsafe {
                let closed =
                    super::super::close_listed_fds(std::path::Path::new(super::FD_LISTING), None);
                let open = |fd| libc::fcntl(fd, libc::F_GETFD) != -1;
                let status = if closed.is_err() {
                    1
                } else if open(leaked)
                    || std::io::Error::last_os_error().raw_os_error() != Some(libc::EBADF)
                {
                    2
                } else if !(0..=2).all(open) {
                    3
                } else {
                    0
                };
                libc::_exit(status);
            }
        }

        // Parent: 1 is a failed close, 2 a leaked fd still open, 3 a closed stdio fd.
        assert_that!(
            pid,
            gt(0),
            "fork failed: {}",
            std::io::Error::last_os_error()
        );
        let pid = rustix::process::Pid::from_raw(pid).ok_or_eyre("the child has no pid")?;
        let (_, status) =
            rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty())?
                .ok_or_eyre("the child reported no status")?;
        assert_eq!(status.exit_status(), Some(0));
        Ok(())
    }
}
