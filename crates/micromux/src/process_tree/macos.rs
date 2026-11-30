//! The process table on macOS, read through libproc.

use nix::libc;
use nix::sys::signal::Signal;

use super::{ProcessRecord, ProcessStamp};

pub(super) fn stamp(pid: u32) -> Option<ProcessStamp> {
    let pid = i32::try_from(pid).ok()?;
    let info = bsdinfo(pid)?;
    Some(ProcessStamp {
        pid: u32::try_from(pid).ok()?,
        start_time: Some((info.pbi_start_tvsec, info.pbi_start_tvusec)),
    })
}

/// Delivers `signal` through a plain, re-verified `kill`, since macOS has no pidfd.
pub(super) fn send_signal(target: ProcessStamp, signal: Signal) -> bool {
    super::verified_kill(target, signal)
}

/// Reads the BSD process-info record for `pid`.
///
/// Returns `None` when the process is gone, is a zombie, or denies inspection —
/// `proc_pidinfo` is uid-gated, so processes owned by another user are invisible.
pub(crate) fn bsdinfo(pid: i32) -> Option<libc::proc_bsdinfo> {
    use std::mem::MaybeUninit;

    let Ok(info_size) = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()) else {
        return None;
    };
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    #[expect(
        unsafe_code,
        reason = "`info` is valid for writes of `info_size` bytes as PROC_PIDTBSDINFO \
                  requires"
    )]
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            info_size,
        )
    };
    // A short write means the process exited or denied inspection.
    if written != info_size {
        return None;
    }
    #[expect(
        unsafe_code,
        reason = "a full-size PROC_PIDTBSDINFO write initializes every field of \
                  proc_bsdinfo"
    )]
    let info = unsafe { info.assume_init() };
    // A zombie has already terminated; treating it as live would make termination
    // re-signal a corpse and then report it as having survived.
    if info.pbi_status == libc::SZOMB {
        return None;
    }
    Some(info)
}

/// Lists every pid visible through libproc, growing the buffer until it is not truncated.
///
/// `proc_listallpids` fills at most the supplied capacity and reports no overflow, so a
/// result that exactly fills the buffer may have silently dropped entries.
fn list_all_pids() -> Vec<libc::pid_t> {
    #[expect(
        unsafe_code,
        reason = "libproc is the only unprivileged process-table source on macOS; a \
                  null buffer makes proc_listallpids return the current pid count \
                  without writing anywhere"
    )]
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let Ok(count) = usize::try_from(count) else {
        return Vec::new();
    };

    // Headroom absorbs processes forked between the sizing call and the fill call.
    let mut capacity = count.saturating_add(64);
    for _ in 0..4 {
        let mut pids = vec![0 as libc::pid_t; capacity];
        let Ok(buffer_bytes) = i32::try_from(std::mem::size_of_val(pids.as_slice())) else {
            return Vec::new();
        };
        #[expect(
            unsafe_code,
            reason = "`pids` is valid for writes of `buffer_bytes` bytes and \
                      proc_listallpids writes at most that many"
        )]
        let filled = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), buffer_bytes) };
        let Ok(filled) = usize::try_from(filled) else {
            return Vec::new();
        };
        // A strictly shorter fill proves the buffer was large enough.
        if filled < pids.len() {
            pids.truncate(filled);
            return pids;
        }
        capacity = capacity.saturating_mul(2);
    }
    tracing::debug!("process table kept growing while enumerating; sweep may be incomplete");
    Vec::new()
}

/// Returns the live process table for every process visible through libproc.
pub(super) fn live_processes() -> Vec<ProcessRecord> {
    let pids = list_all_pids();
    let mut records = Vec::with_capacity(pids.len());
    let mut unreadable = 0usize;
    for pid in pids {
        if pid <= 0 {
            continue;
        }
        // Processes can exit, become zombies, or deny inspection between the two calls.
        // A denied process also breaks the parent chain through it, hiding its own
        // children from the walk; nothing unprivileged can recover that on macOS.
        let Some(info) = bsdinfo(pid) else {
            unreadable = unreadable.saturating_add(1);
            continue;
        };
        if let Ok(pid) = u32::try_from(pid) {
            records.push(ProcessRecord {
                pid,
                parent: info.pbi_ppid,
                process_group: Some(info.pbi_pgid),
                start_time: Some((info.pbi_start_tvsec, info.pbi_start_tvusec)),
            });
        }
    }
    if unreadable > 0 {
        tracing::debug!(
            unreadable,
            visible = records.len(),
            "some processes could not be inspected; their children are hidden from the sweep"
        );
    }
    records
}
