use std::io;

use nix::libc;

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

/// Closes every fd from 3 up with one `close_range`, or by listing them where the kernel refuses
/// that.
pub(crate) fn close_inherited_fds() -> io::Result<()> {
    #[expect(
        unsafe_code,
        reason = "`close_range` takes plain integers, and only a process that owns none of its \
                  fds from 3 up closes them"
    )]
    let closed = unsafe { libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, 0) };
    if closed == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // Kernels before 5.9 lack `close_range`, and a seccomp filter may deny it.
        Some(libc::ENOSYS | libc::EPERM) => super::close_listed_fds(),
        _ => Err(error),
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
    use color_eyre::eyre;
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
}
