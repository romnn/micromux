//! The shim's other children on macOS, which has no subreaper.

/// Does nothing, since macOS has no subreaper: a descendant orphaned before the stop escapes.
pub(in crate::containment::shim) fn become_subreaper() {}

/// Does nothing: without a subreaper the shim adopts no orphan, so its children are the commands
/// it starts, which it reaps itself.
pub(super) fn reap_children_but(_command: u32) {}
