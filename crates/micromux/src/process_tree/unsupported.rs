//! The fallback for Unix platforms without a supported process-table source.
//!
//! [`stamp`] returning `None` disables the descendant sweep entirely, leaving the
//! process-group kill as the only mechanism.

use nix::sys::signal::Signal;

use super::{ProcessRecord, ProcessStamp};

pub(super) fn stamp(_pid: u32) -> Option<ProcessStamp> {
    None
}

pub(super) fn send_signal(target: ProcessStamp, signal: Signal) -> bool {
    super::verified_kill(target, signal)
}

pub(super) fn live_processes() -> Vec<ProcessRecord> {
    Vec::new()
}
