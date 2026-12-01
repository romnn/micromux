//! The shim's other children on Linux, where the shim is the subreaper of its descendants.

use std::io::Write as _;

use nix::sys::wait::{Id, WaitPidFlag, waitid};

/// Makes the shim the subreaper of its descendants, so one that detaches is re-parented to the
/// shim and stays reachable.
pub(in crate::containment::shim) fn become_subreaper() {
    if let Err(err) = rustix::process::set_child_subreaper(Some(rustix::process::getpid())) {
        diagnose!("micromux shim: cannot become a subreaper: {err}");
    }
}

/// Reaps every child of the shim that exited but `command`, which stays waitable.
///
/// A wait that leaves the child waitable finds an exited child, and only one other than `command`
/// is then reaped, by its pid.
/// That wait finds the children in the order they became the shim's, so once `command` exited,
/// the children that exit after it are left for [`super::reap_children`], after the command's
/// reap.
pub(super) fn reap_children_but(command: u32) {
    loop {
        let exited = waitid(
            Id::All,
            WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
        );
        // Nothing exited, no child is left, or the wait failed.
        let Some(pid) = exited.ok().and_then(|status| status.pid()) else {
            return;
        };
        if pid.as_raw().cast_unsigned() == command
            || waitid(Id::Pid(pid), WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG).is_err()
        {
            return;
        }
    }
}
