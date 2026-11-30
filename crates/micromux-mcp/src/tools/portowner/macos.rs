//! Finds a port's listener on macOS through `lsof`.

use super::PortOwner;

// MCP may inherit a project-controlled PATH, so attribution executes only known absolute
// candidates.
const LSOF_PATHS: [&str; 4] = [
    "/usr/sbin/lsof",
    "/usr/bin/lsof",
    "/opt/homebrew/bin/lsof",
    "/usr/local/bin/lsof",
];

fn lsof_path() -> Option<&'static str> {
    LSOF_PATHS
        .into_iter()
        .find(|candidate| std::path::Path::new(candidate).is_file())
}

pub(crate) fn listening_owner(port: u16) -> Option<PortOwner> {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let mut child = micromux::child_process::command(lsof_path()?)
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fpc"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            // Reap on the error path too, or the lsof child lingers as a zombie.
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let pid = text
        .lines()
        .find_map(|line| line.strip_prefix('p'))?
        .parse()
        .ok()?;
    let command = text
        .lines()
        .find_map(|line| line.strip_prefix('c'))
        .unwrap_or("unknown command")
        .chars()
        .take(120)
        .collect();
    Some(PortOwner { pid, command })
}

#[cfg(test)]
mod tests {
    use super::LSOF_PATHS;
    use similar_asserts::assert_eq;
    use std::path::Path;

    #[test]
    fn lsof_candidates_are_absolute_and_prefer_the_system_location() {
        assert!(LSOF_PATHS.iter().all(|path| Path::new(path).is_absolute()));
        assert_eq!(LSOF_PATHS.first(), Some(&"/usr/sbin/lsof"));
        assert!(LSOF_PATHS.contains(&"/opt/homebrew/bin/lsof"));
    }
}
