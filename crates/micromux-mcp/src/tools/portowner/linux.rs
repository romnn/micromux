//! Finds a port's listener on Linux through `/proc`: the socket's inode in `/proc/net/tcp{,6}`,
//! then the process holding a descriptor for it.

use std::path::Path;

use super::PortOwner;

/// Whether a `/proc/net/tcp{,6}` hex local address is loopback or unspecified (wildcard).
///
/// The diagnostic connection probe targets `127.0.0.1`, so only a loopback or wildcard listener
/// can actually be the holder; naming a listener bound to some other interface would be wrong.
fn is_loopback_or_unspecified(addr_hex: &str) -> bool {
    let upper = addr_hex.to_ascii_uppercase();
    match upper.len() {
        // IPv4, little-endian hex: 127.0.0.1 or 0.0.0.0.
        8 => upper == "00000000" || upper == "0100007F",
        // IPv6: `::`, `::1`, or an IPv4-mapped loopback/wildcard.
        32 => {
            upper.bytes().all(|byte| byte == b'0')
                || upper == "00000000000000000000000001000000"
                || upper.ends_with("FFFF00000100007F")
                || upper.ends_with("FFFF000000000000")
        }
        _ => false,
    }
}

fn listening_inode(line: &str, port: u16) -> Option<u64> {
    let fields = line.split_whitespace().collect::<Vec<_>>();
    if fields.get(3).copied()? != "0A" {
        return None;
    }
    let local = fields.get(1).copied()?;
    let (encoded_addr, encoded_port) = local.rsplit_once(':')?;
    if !is_loopback_or_unspecified(encoded_addr) {
        return None;
    }
    (u16::from_str_radix(encoded_port, 16).ok()? == port).then(|| fields.get(9)?.parse().ok())?
}

fn socket_inode(port: u16) -> Option<u64> {
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .into_iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .flat_map(|table| {
            table
                .lines()
                .filter_map(move |line| listening_inode(line, port))
                .collect::<Vec<_>>()
        })
        .next()
}

fn command_for_pid(pid_dir: &Path) -> String {
    let command = std::fs::read(pid_dir.join("cmdline"))
        .ok()
        .map(|bytes| {
            // Empty parts are dropped: besides the terminating NUL, a process that rewrites its
            // title pads `cmdline` with NULs, which would otherwise show as runs of `''`.
            micromux::shell_join(
                bytes
                    .split(|byte| *byte == 0)
                    .filter(|part| !part.is_empty())
                    .map(|part| String::from_utf8_lossy(part).into_owned()),
            )
        })
        .filter(|command| !command.is_empty())
        .or_else(|| std::fs::read_to_string(pid_dir.join("comm")).ok())
        .unwrap_or_else(|| "unknown command".to_string());
    command.chars().take(120).collect()
}

pub(crate) fn listening_owner(port: u16) -> Option<PortOwner> {
    let inode = socket_inode(port)?;
    let target = format!("socket:[{inode}]");
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let pid_dir = entry.path();
        let Ok(fds) = std::fs::read_dir(pid_dir.join("fd")) else {
            continue;
        };
        if fds
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|link| link == Path::new(&target)))
        {
            return Some(PortOwner {
                pid,
                command: command_for_pid(&pid_dir),
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{listening_inode, listening_owner};
    use similar_asserts::assert_eq;

    #[test]
    fn parses_listening_proc_socket() {
        let line = "  0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 123456 1 0000000000000000 100 0 0 10 0";
        assert_eq!(listening_inode(line, 8080), Some(123_456));
        assert_eq!(listening_inode(line, 8081), None);
        assert_eq!(
            listening_inode(&line.replacen(" 0A ", " 01 ", 1), 8080),
            None
        );
        // A listener bound to a specific non-loopback interface cannot hold 127.0.0.1.
        assert_eq!(
            listening_inode(&line.replacen("0100007F", "0101A8C0", 1), 8080),
            None
        );
        // A wildcard listener does.
        assert_eq!(
            listening_inode(&line.replacen("0100007F:1F90", "00000000:1F90", 1), 8080),
            Some(123_456)
        );
    }

    #[test]
    fn identifies_current_process_listener() -> std::io::Result<()> {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        let owner = listening_owner(port)
            .ok_or_else(|| std::io::Error::other("listener owner was not found"))?;
        assert_eq!(owner.pid, std::process::id());
        assert_ne!(owner.command, "");
        Ok(())
    }
}
