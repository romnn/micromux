use std::io;

use nix::libc;

/// Marks every fd from 3 up close-on-exec, trying each entry of the process's fd table.
pub(super) fn mark_inherited_fds_cloexec() -> io::Result<()> {
    // The kernel reports how many entries the process's fd table holds, open or not.
    let info = crate::process_tree::bsdinfo(rustix::process::getpid().as_raw_nonzero().get())
        // An error with an errno, as constructing one with a message allocates.
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EPERM))?;
    let entries = libc::c_int::try_from(info.pbi_nfiles).unwrap_or(libc::c_int::MAX);
    for fd in 3..entries {
        super::set_cloexec(fd)?;
    }
    Ok(())
}

/// Closes every fd from 3 up that the process holds.
pub(crate) fn close_inherited_fds() -> io::Result<()> {
    super::close_listed_fds()
}
