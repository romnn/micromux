//! Starting a detached session and watching session processes exit on Unix.

cfg_select! {
    target_os = "linux" => {
        mod linux;
        pub(crate) use linux::ProcessExitWatch;
    }
    target_os = "macos" => {
        mod macos;
        pub(crate) use macos::ProcessExitWatch;
    }
}

use std::path::Path;
use std::time::Duration;

use super::SpawnedServe;

/// Whether a process is still alive, via a signal-0 `kill`. Used to confirm a stopped session exited
/// (so its ports are freed) before reporting success.
pub(crate) fn process_alive(pid: u32) -> bool {
    // Reject pid 0: kill(0, …) targets the caller's own process group, never a session process.
    if pid == 0 {
        return false;
    }
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // Signal 0 delivers nothing; it only checks existence/permission. ESRCH means the process is
    // gone; anything else (Ok, or EPERM) means it still exists.
    !matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
        Err(nix::errno::Errno::ESRCH)
    )
}

/// Poll until `pid` is gone or the timeout elapses; returns whether it exited.
async fn wait_until_stopped(pid: u32, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !process_alive(pid) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Spawn `micromux serve` detached for a project's config and return its child handle plus the
/// file capturing its stderr. A new process group plus null stdin/stdout detach it from this
/// ephemeral MCP server and keep it off the JSON-RPC stdio channel; stderr goes to a unique temp
/// file so a startup failure can be quoted back to the agent — the caller deletes it on success
/// (`remove_captured_stderr`) and keeps + quotes it on failure (`start_failure_message`).
/// `--config` pins the same endpoint hash the proxy derives, regardless of the child's working
/// directory. Using `tokio::process` means the runtime reaps the child in the background once it
/// exits (no zombie), so a later `kill(pid, 0)` reports it truly gone, and lets `start_session`
/// observe an early exit.
pub(crate) fn spawn_detached_serve(config_path: &Path) -> std::io::Result<SpawnedServe> {
    use std::process::Stdio;

    let exe = micromux::child_process::own_executable()?;
    let project_dir = config_path.parent().unwrap_or(config_path);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let stderr_path = std::env::temp_dir().join(format!(
        "micromux-serve-{}-{nonce}.stderr",
        std::process::id()
    ));
    let stderr = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&stderr_path)?;
    let child = tokio::process::Command::from(micromux::child_process::command(exe))
        .arg("serve")
        .arg("--config")
        .arg(config_path)
        .current_dir(project_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .process_group(0)
        .spawn();
    match child {
        Ok(child) => Ok(SpawnedServe { child, stderr_path }),
        Err(err) => {
            let _ = std::fs::remove_file(&stderr_path);
            Err(err)
        }
    }
}
