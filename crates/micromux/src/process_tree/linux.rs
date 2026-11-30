//! The process table on Linux, read from `/proc`, and signal delivery through pidfds.

use nix::sys::signal::Signal;

use super::{ProcessRecord, ProcessStamp};

/// Delivers `signal` through a pidfd, which closes the verify-to-deliver window.
pub(super) fn send_signal(target: ProcessStamp, signal: Signal) -> bool {
    let Some(pid) = i32::try_from(target.pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    // Open first, verify second: the fd is pinned to whatever process owns the pid at
    // open time, so a positive identity check afterwards proves the fd refers to the
    // stamped process and the signal cannot hit a recycled pid.
    match rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()) {
        Ok(fd) => {
            if !super::is_alive(target) {
                return false;
            }
            let Some(mapped) = rustix_signal(signal) else {
                return super::verified_kill(target, signal);
            };
            match rustix::process::pidfd_send_signal(&fd, mapped) {
                Ok(()) => true,
                Err(rustix::io::Errno::SRCH) => false,
                Err(err) => {
                    tracing::debug!(
                        ?err,
                        pid = target.pid,
                        ?signal,
                        "pidfd signal failed; retrying with kill"
                    );
                    super::verified_kill(target, signal)
                }
            }
        }
        Err(rustix::io::Errno::SRCH) => false,
        // Every other error still leaves plain kill available: pre-5.3 kernels return
        // ENOSYS, container seccomp profiles that do not allowlist pidfd return EPERM,
        // and fd exhaustion returns EMFILE/ENFILE precisely when a runaway tree is being
        // killed. Without this fallback the sweep would silently do nothing.
        Err(err) => {
            tracing::debug!(
                ?err,
                pid = target.pid,
                "pidfd_open failed; falling back to kill"
            );
            super::verified_kill(target, signal)
        }
    }
}

/// Maps the closed set of termination signals onto rustix for pidfd delivery.
fn rustix_signal(signal: Signal) -> Option<rustix::process::Signal> {
    match signal {
        Signal::SIGTERM => Some(rustix::process::Signal::TERM),
        Signal::SIGINT => Some(rustix::process::Signal::INT),
        Signal::SIGHUP => Some(rustix::process::Signal::HUP),
        Signal::SIGQUIT => Some(rustix::process::Signal::QUIT),
        Signal::SIGUSR1 => Some(rustix::process::Signal::USR1),
        Signal::SIGUSR2 => Some(rustix::process::Signal::USR2),
        Signal::SIGKILL => Some(rustix::process::Signal::KILL),
        _ => None,
    }
}

/// Whether the mounted `/proc` describes the caller's own PID namespace.
///
/// A container that inherits the host's procfs reports host pids; interpreting those
/// numbers in the container's namespace would verify one process and then signal an
/// unrelated one, so the sweep is disabled entirely when the two views disagree.
fn proc_matches_pid_namespace() -> bool {
    static MATCHES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MATCHES.get_or_init(|| {
        let observed = std::fs::read_to_string("/proc/self/stat")
            .ok()
            .and_then(|stat| stat.split_whitespace().next()?.parse::<u32>().ok());
        let matches = observed == Some(std::process::id());
        if !matches {
            tracing::warn!(
                ?observed,
                own = std::process::id(),
                "/proc reports another pid namespace; descendant sweep disabled"
            );
        }
        matches
    })
}

pub(super) fn stamp(pid: u32) -> Option<ProcessStamp> {
    if !proc_matches_pid_namespace() {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = parse_stat_fields(&stat)?;
    // A zombie has already terminated; treating it as live would make termination
    // re-signal a corpse and then report it as having survived.
    if fields.zombie {
        return None;
    }
    Some(ProcessStamp {
        pid,
        start_time: Some((fields.start_time, 0)),
    })
}

/// Returns the live process table for every process listed in `/proc`.
pub(super) fn live_processes() -> Vec<ProcessRecord> {
    if !proc_matches_pid_namespace() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir("/proc") else {
        tracing::debug!("could not read /proc; descendant sweep is unavailable");
        return Vec::new();
    };
    let mut records = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        // Processes can exit between the directory listing and the stat read.
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(fields) = parse_stat_fields(&stat) else {
            continue;
        };
        if fields.zombie {
            continue;
        }
        records.push(ProcessRecord {
            pid,
            parent: fields.parent,
            process_group: Some(fields.process_group),
            start_time: Some((fields.start_time, 0)),
        });
    }
    records
}

/// The `/proc/<pid>/stat` fields this module needs.
struct StatFields {
    parent: u32,
    process_group: u32,
    start_time: u64,
    zombie: bool,
}

/// Extracts the state, parent pid, process group, and start time from
/// `/proc/<pid>/stat` contents — fields 3, 4, 5, and 22.
///
/// The second field (`comm`) may itself contain spaces and parentheses, so fields are
/// counted from the last `)` rather than from the start of the line.
fn parse_stat_fields(stat: &str) -> Option<StatFields> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    let mut fields = after_comm.split_whitespace();
    let state = fields.next()?;
    let parent = fields.next()?.parse().ok()?;
    let process_group = fields.next()?.parse().ok()?;
    // The start time is field 22 overall. State, ppid, and pgrp are already consumed,
    // so 16 fields separate the cursor from it.
    let start_time = fields.nth(16)?.parse().ok()?;
    Some(StatFields {
        parent,
        process_group,
        start_time,
        zombie: state == "Z",
    })
}

#[cfg(test)]
mod tests {
    use color_eyre::eyre::{self, OptionExt as _};
    use similar_asserts::assert_eq;

    use super::parse_stat_fields;

    /// A `comm` containing spaces and a closing parenthesis must not shift the parent
    /// pid, process group, or start-time fields.
    #[test]
    fn parses_stat_fields_with_hostile_comm() -> eyre::Result<()> {
        // Fields after `)`: state, ppid, pgrp, session, tty, tpgid, flags, minflt,
        // cminflt, majflt, cmajflt, utime, stime, cutime, cstime, priority, nice,
        // num_threads, itrealvalue, starttime.
        let stat = "1234 (tmux: server) S 1 4321 1234 0 -1 4194304 5 0 0 0 2 1 0 0 20 0 1 0 4242 0";
        let fields = parse_stat_fields(stat).ok_or_eyre("expected the stat line to parse")?;
        assert_eq!(fields.parent, 1);
        assert_eq!(fields.process_group, 4321);
        assert_eq!(fields.start_time, 4242);
        assert!(!fields.zombie);

        // A zombie must be reported so callers can treat it as already dead.
        let zombie = "9 (defunct proc) Z 1 9 9 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 77 0";
        let fields = parse_stat_fields(zombie).ok_or_eyre("expected the zombie line to parse")?;
        assert!(fields.zombie);

        assert!(parse_stat_fields("garbage").is_none());
        Ok(())
    }

    /// The synthetic fixture above can drift from the kernel's actual layout, so anchor
    /// the field offsets against a real `/proc` entry. A wrong offset landing on
    /// `itrealvalue` (always 0) would silently degrade every stamp to a pid-existence
    /// check without failing any other test.
    #[test]
    fn parses_stat_fields_of_the_running_process() -> eyre::Result<()> {
        let stat = std::fs::read_to_string("/proc/self/stat")?;
        let fields = parse_stat_fields(&stat).ok_or_eyre("expected /proc/self/stat to parse")?;
        assert_eq!(
            fields.parent,
            u32::try_from(nix::unistd::getppid().as_raw())?
        );
        assert_eq!(
            fields.process_group,
            u32::try_from(nix::unistd::getpgrp().as_raw())?
        );
        assert!(
            fields.start_time > 0,
            "field 22 must be the nonzero starttime"
        );
        assert!(!fields.zombie);
        Ok(())
    }
}
