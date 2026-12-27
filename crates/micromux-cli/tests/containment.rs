//! Supervisor-death containment, exercised through the real binary.
#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use color_eyre::eyre;
use googletest::prelude::*;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use similar_asserts::assert_eq;
use std::os::unix::process::CommandExt as _;

mod common;

use common::MICROMUX;

/// A `micromux __shim` invocation for `command`, which travels in the environment as the
/// supervisor passes it.
fn shim(supervisor: u32, command: &[&str]) -> Command {
    let mut shim = Command::new(MICROMUX);
    shim.args(["__shim", "--supervisor-pid", &supervisor.to_string()]);
    for (index, arg) in command.iter().enumerate() {
        shim.env(format!("MICROMUX_SHIM_ARG_{index}"), arg);
    }
    shim
}

/// A spawned process group leader whose whole group is killed when the test ends, however it
/// ends.
///
/// Killing only the leader would orphan the command it started, and a command that loops until
/// signalled would then outlive the test.
struct KillGroupOnDrop(std::process::Child);

impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        // A reaped leader's pid may name an unrelated process by now, so only a live group is
        // signalled.
        if matches!(self.0.try_wait(), Ok(None))
            && let Ok(group) = i32::try_from(self.0.id())
        {
            let _ = nix::sys::signal::killpg(Pid::from_raw(group), Signal::SIGKILL);
            let _ = self.0.wait();
        }
    }
}

fn alive(pid: i32) -> bool {
    kill(Pid::from_raw(pid), None).is_ok()
}

fn read_pid(path: &Path, deadline: Instant) -> eyre::Result<i32> {
    loop {
        // The shell creates the file before it writes the pid.
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse()
        {
            return Ok(pid);
        }
        if Instant::now() >= deadline {
            // An error, unlike a panic, lets callers stop the session before they fail.
            // ast-grep-ignore: no-eyre-bail-assertion-in-test-files
            eyre::bail!("{} was never written", path.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Starts `micromux serve` in `directory`, in its own process group so its signals never reach
/// the test runner.
fn serve(program: &Path, directory: &Path) -> eyre::Result<std::process::Child> {
    Ok(common::isolated(program, directory)
        .arg("serve")
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?)
}

/// Reads every pid file, killing `supervisor` when one never appears.
fn read_pids(
    directory: &Path,
    names: &[&str],
    supervisor: &mut std::process::Child,
) -> eyre::Result<Vec<i32>> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let pids = names
        .iter()
        .map(|name| read_pid(&directory.join(name), deadline))
        .collect::<eyre::Result<Vec<_>>>();
    if pids.is_err() {
        let _ = supervisor.kill();
        let _ = supervisor.wait();
    }
    pids
}

/// A supervisor killed with `SIGKILL` takes its services' whole process trees with it: the
/// service's own process, a child in its process group, a child that detached into a session of
/// its own, and on Linux a detached process whose parent already exited.
#[test]
fn sigkilled_supervisor_takes_service_trees_with_it() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    // `perl` stands in for `setsid(1)`, which stock macOS lacks.
    std::fs::write(
        directory.path().join("tree.sh"),
        indoc::indoc! {r#"
            detach() {
                perl -MPOSIX -e 'POSIX::setsid(); open(my $f, ">", $ARGV[0]); print $f $$; close $f; exec "sleep", "300"' "$1"
            }
            detach detached.pid &
            sh -c 'echo $$ > grouped.pid; exec sleep 300' &
            if [ "$(uname)" = Linux ]; then
                (detach orphan.pid &)
            fi
            echo $$ > leader.pid
            wait
        "#},
    )?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              tree:
                command: ["sh", "./tree.sh"]
        "#},
    )?;
    let mut names = vec!["detached.pid", "grouped.pid", "leader.pid"];
    if cfg!(target_os = "linux") {
        names.push("orphan.pid");
    }

    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    let pids = read_pids(directory.path(), &names, &mut supervisor)?;
    supervisor.kill()?;
    supervisor.wait()?;

    let deadline = Instant::now() + Duration::from_secs(20);
    while pids.iter().copied().any(alive) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let survivors = pids
        .iter()
        .copied()
        .filter(|pid| alive(*pid))
        .collect::<Vec<_>>();
    for pid in &survivors {
        let _ = kill(Pid::from_raw(*pid), Signal::SIGKILL);
    }
    assert_that!(survivors, is_empty(), "survived the supervisor");
    Ok(())
}

/// A session keeps starting services after its binary was removed, as during an upgrade: the
/// shim runs from the image the supervisor was started from.
#[cfg(target_os = "linux")]
#[test]
fn services_restart_after_the_binary_is_removed() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let binary = directory.path().join("micromux-copy");
    std::fs::copy(MICROMUX, &binary)?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "echo $$ > svc.pid; exec sleep 300"]
        "#},
    )?;
    let mut supervisor = serve(&binary, directory.path())?;
    let first = read_pids(directory.path(), &["svc.pid"], &mut supervisor)?;
    std::fs::remove_file(&binary)?;
    std::fs::remove_file(directory.path().join("svc.pid"))?;

    let restarted = common::micromux(directory.path())
        .args(["ctl", "restart", "svc"])
        .current_dir(directory.path())
        .stdout(Stdio::null())
        .status()?;
    let second = read_pids(directory.path(), &["svc.pid"], &mut supervisor);
    supervisor.kill()?;
    supervisor.wait()?;

    assert!(restarted.success());
    let second = second?;
    assert_ne!(first, second);
    Ok(())
}

/// The command starts with no blocked or ignored stop signals, whatever the shim does to watch
/// its own.
#[cfg(target_os = "linux")]
#[test]
fn shim_starts_commands_with_default_signal_handling() -> eyre::Result<()> {
    let output = shim(
        std::process::id(),
        &["grep", "-E", "^Sig(Blk|Ign):", "/proc/self/status"],
    )
    .output()?;
    let status = String::from_utf8(output.stdout)?;

    let mask = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|value| u64::from_str_radix(value.trim(), 16).ok())
    };
    // Bits are signal number minus one: HUP, INT, QUIT, USR1, USR2, PIPE, TERM, CHLD.
    let stop_signals: u64 = [1, 2, 3, 10, 12, 13, 15, 17]
        .iter()
        .map(|signal| 1u64 << (signal - 1))
        .sum();
    assert_eq!(mask("SigBlk:"), Some(0), "{status}");
    assert_eq!(
        mask("SigIgn:").map(|ignored| ignored & stop_signals),
        Some(0),
        "{status}"
    );
    assert!(output.status.success());
    Ok(())
}

/// The shim exits with its command's status, and reports a command it cannot start like a
/// shell does.
#[test]
fn shim_reports_the_command_status() -> eyre::Result<()> {
    let run = |command: &[&str]| -> eyre::Result<Option<i32>> {
        Ok(shim(std::process::id(), command)
            .stderr(Stdio::null())
            .status()?
            .code())
    };

    assert_eq!(run(&["sh", "-c", "exit 7"])?, Some(7));
    assert_eq!(run(&["definitely-not-a-program-micromux"])?, Some(127));
    // The command does not inherit the variables that carried it.
    assert_eq!(
        run(&["sh", "-c", r#"[ -z "$MICROMUX_SHIM_ARG_0" ] || exit 9"#])?,
        Some(0)
    );
    Ok(())
}

/// A shim lets go of an fd it inherited without close-on-exec as soon as it starts, so neither
/// it nor its command keeps a leaked pipe writer, or a PTY slave, open while they run.
#[test]
fn a_running_shim_holds_no_fd_the_supervisor_leaked() -> eyre::Result<()> {
    use std::io::Read as _;
    use std::os::fd::OwnedFd;

    // A pipe whose writer the shim inherits, as it inherits whatever the supervisor leaks.
    let (mut reader, writer) = std::io::pipe()?;
    let writer = OwnedFd::from(writer);
    rustix::io::fcntl_setfd(&writer, rustix::io::FdFlags::empty())?;
    let mut shim = KillGroupOnDrop(
        shim(std::process::id(), &["sleep", "60"])
            .stdin(Stdio::null())
            .process_group(0)
            .spawn()?,
    );
    // Only the shim holds the writer from here on.
    // ast-grep-ignore: no-explicit-drop
    drop(writer);

    // The reader sees the end of the pipe once no process holds the writer, which a shim that
    // kept it would delay until it exits.
    let (ended_tx, ended_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut rest = Vec::new();
        let _ = ended_tx.send(reader.read_to_end(&mut rest).map(|_| rest));
    });
    let rest = ended_rx.recv_timeout(Duration::from_secs(10))??;

    assert_eq!(rest, Vec::<u8>::new());
    assert_that!(
        shim.0.try_wait()?,
        none(),
        "the shim exited before the pipe ended"
    );
    Ok(())
}

/// Runs `ctl wait --exit` for `service` in the session of `directory` until the session answers
/// that the service's run exited with a non-zero status, and returns what it printed about it.
fn wait_for_failed_exit(directory: &Path, service: &str) -> eyre::Result<String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let output = common::micromux(directory)
            .args(["ctl", "wait", service, "--exit", "--timeout", "20s"])
            .current_dir(directory)
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        // Exit status 3 is a run that exited with a non-zero status; any other is a session that
        // does not answer yet.
        if output.status.code() == Some(3) {
            return Ok(stderr);
        }
        if Instant::now() >= deadline {
            // An error, unlike a panic, lets callers stop the session before they fail.
            // ast-grep-ignore: no-eyre-bail-assertion-in-test-files
            eyre::bail!("{:?}: {stderr}", output.status);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A service whose script names a missing interpreter fails to start under the shim, as it does
/// without one, while a service that runs and exits with 127 starts and then exits.
#[test]
fn a_service_the_shim_cannot_exec_fails_to_start() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let script = directory.path().join("script.sh");
    std::fs::write(
        &script,
        indoc::indoc! {r"
        #!/nonexistent/interpreter
        echo started
    "},
    )?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              broken:
                command: ["./script.sh"]
                restart: "no"
              exits:
                command: ["sh", "-c", "exit 127"]
                restart: "no"
        "#},
    )?;
    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    let broken = wait_for_failed_exit(directory.path(), "broken");
    let exits = wait_for_failed_exit(directory.path(), "exits");
    supervisor.kill()?;
    supervisor.wait()?;

    // A failed start reads as the run's code -1; a command that ran reports its own status.
    assert_eq!(broken?.trim(), "broken exited with code -1 (generation 1)");
    assert_eq!(exits?.trim(), "exits exited with code 127 (generation 1)");
    Ok(())
}

/// Runs `ctl health` for `service` in the session of `directory` until it shows a finished probe,
/// and returns the probe's result and output lines.
fn finished_probe(directory: &Path, service: &str) -> eyre::Result<Vec<String>> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let output = common::micromux(directory)
            .args(["ctl", "health", service])
            .current_dir(directory)
            .output()?;
        let stdout = String::from_utf8(output.stdout)?;
        if stdout.contains("exit_code=") {
            // The result follows the attempt's number and command.
            return Ok(stdout
                .lines()
                .map(|line| line.split_once(" -> ").map_or(line, |(_, result)| result))
                .map(|line| line.trim().to_string())
                .collect());
        }
        if Instant::now() >= deadline {
            // An error, unlike a panic, lets callers stop the session before they fail.
            // ast-grep-ignore: no-eyre-bail-assertion-in-test-files
            eyre::bail!("{service} has no finished probe: {stdout}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A healthcheck probe runs under its own shim, which gets its end of the lifecycle channel and
/// reports the probe's start: a probe that starts makes its service healthy, one whose script
/// names a missing interpreter fails to spawn, and one that exits with 127 fails with that status.
#[test]
fn a_contained_probe_reports_its_start() -> eyre::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let script = directory.path().join("script.sh");
    std::fs::write(&script, "#!/nonexistent/interpreter\n")?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "echo $$ > svc.pid; exec sleep 300"]
                healthcheck:
                  test: ["sh", "-c", "exit 0"]
                  interval: 1s
              broken:
                command: ["sleep", "300"]
                healthcheck:
                  test: ["./script.sh"]
                  interval: 1s
              exits:
                command: ["sleep", "300"]
                healthcheck:
                  test: ["sh", "-c", "exit 127"]
                  interval: 1s
        "#},
    )?;
    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    read_pids(directory.path(), &["svc.pid"], &mut supervisor)?;
    let healthy = common::micromux(directory.path())
        .args(["ctl", "wait", "svc", "--timeout", "20s"])
        .current_dir(directory.path())
        .output()?;
    let broken = finished_probe(directory.path(), "broken");
    let exits = finished_probe(directory.path(), "exits");
    supervisor.kill()?;
    supervisor.wait()?;

    assert!(
        healthy.status.success(),
        "{}",
        String::from_utf8_lossy(&healthy.stderr)
    );
    // A failed spawn reads as code -1 with the spawn's error; a probe that ran reports its own
    // status.
    assert_eq!(
        broken?,
        [
            "success=false exit_code=-1",
            "No such file or directory (os error 2)"
        ]
    );
    assert_eq!(exits?, ["success=false exit_code=127"]);
    Ok(())
}

/// A script for `perl` that leaves its process group for a session of its own, writes its pid to
/// `worker.pid`, notes each delivery of the signal its argument names in `worker-signals`, and
/// exits once `release` exists.
const WORKER: &str = indoc::indoc! {r#"
    my $signal = $ARGV[0];
    POSIX::setsid();
    $SIG{$signal} = sub { open(my $f, ">>", "worker-signals"); print $f "$signal\n"; close $f; };
    open(my $f, ">", "worker.pid"); print $f $$; close $f;
    until (-e "release") { select(undef, undef, undef, 0.05); }
"#};

/// A script for `perl` that notes each delivery of the signal its argument names in `signals`,
/// starts [`WORKER`], writes its pid to `svc.pid`, and exits once `release` exists.
///
/// A shell script could miss the stop on macOS, whose `sh` is bash 3.2.
/// The shim signals the shell's running `sleep` before the shell, since the process table there
/// lists the newest process first.
/// A trapped SIGINT that reaches bash 3.2 after it reaped that `sleep`, but before its wait
/// returned, never runs the trap.
const SERVICE: &str = indoc::indoc! {r#"
    my $signal = $ARGV[0];
    $SIG{$signal} = sub { open(my $f, ">>", "signals"); print $f "$signal\n"; close $f; };
    my $worker = fork() // die "cannot fork: $!";
    exec("perl", "-MPOSIX", "./worker.pl", $signal) if $worker == 0;
    open(my $f, ">", "svc.pid"); print $f $$; close $f;
    until (-e "release") { select(undef, undef, undef, 0.05); }
"#};

/// Stops a service whose stop signal is `signal`, and kills the supervisor once the shim
/// delivered that stop to the service and to a worker that detached into a session of its own,
/// so the supervisor's death and the terminal's hangup reach the shim during the stop.
///
/// Neither process may get the signal a second time.
/// Both note every delivery and keep running until the test releases them, so a repeat would be
/// noted too.
fn stop_then_kill_the_supervisor(signal: &str) -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("worker.pl"), WORKER)?;
    std::fs::write(directory.path().join("service.pl"), SERVICE)?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::formatdoc! {r#"
            version: 1
            services:
              svc:
                command: ["perl", "./service.pl", "{signal}"]
                stop_signal: SIG{signal}
                stop_grace_period: 60s
        "#},
    )?;
    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    let pids = read_pids(
        directory.path(),
        &["svc.pid", "worker.pid"],
        &mut supervisor,
    )?;

    // The supervisor dies only once both processes saw the stop, so the stop request reached the
    // shim before the death did.
    let disabled = common::micromux(directory.path())
        .args(["ctl", "disable", "svc"])
        .current_dir(directory.path())
        .stdout(Stdio::null())
        .status()?;
    let signals = directory.path().join("signals");
    let worker_signals = directory.path().join("worker-signals");
    let service = read_lines(&signals, 1, Duration::from_secs(30));
    let worker = read_lines(&worker_signals, 1, Duration::from_secs(30));
    supervisor.kill()?;
    supervisor.wait()?;
    // Time for a repeat, which a shim reacting to the death or the hangup would send at once.
    std::thread::sleep(Duration::from_secs(1));
    std::fs::write(directory.path().join("release"), "")?;
    let survivors = survivors_after(&pids, Duration::from_secs(30));

    assert!(disabled.success());
    service?;
    worker?;
    assert_that!(survivors, is_empty(), "survived the supervisor");
    let once = format!("{signal}\n");
    assert_eq!(std::fs::read_to_string(&signals)?, once);
    assert_eq!(std::fs::read_to_string(&worker_signals)?, once);
    Ok(())
}

/// A supervisor that dies during a graceful stop leaves the stop to the shim, which interrupts
/// neither the service nor its detached worker again, since a second interrupt often means
/// "abort the cleanup".
#[test]
fn supervisor_death_during_a_stop_does_not_repeat_the_signal() -> eyre::Result<()> {
    stop_then_kill_the_supervisor("INT")
}

/// A service whose stop signal is `SIGHUP` gets it once when the supervisor dies during the stop,
/// although the terminal's hangup that follows reaches the shim with the same signal.
#[test]
fn a_hangup_after_a_hup_stop_does_not_repeat_it() -> eyre::Result<()> {
    stop_then_kill_the_supervisor("HUP")
}

/// A shim started without the lifecycle channel, as a supervisor from before it starts one, takes
/// that supervisor's stop signal as the stop: once the supervisor is gone, it waits out the grace
/// period without signalling the command again.
#[test]
fn a_shim_without_the_channel_takes_the_supervisors_signal_as_the_stop() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    // The shell plays the old supervisor: it interrupts the shim and the command, as its group
    // signal would, and exits.
    let mut supervised = KillGroupOnDrop(
        Command::new("sh")
            .args([
                "-c",
                indoc::indoc! {r#"
                    "$0" __shim --supervisor-pid $$ --stop-signal INT --grace-ms 60000 &
                    echo $! > shim.pid
                    while [ ! -s command.pid ]; do sleep 0.02; done
                    kill -INT "$(cat shim.pid)" "$(cat command.pid)"
                    sleep 0.5
                "#},
                MICROMUX,
            ])
            .env("MICROMUX_SHIM_ARG_0", "sh")
            .env("MICROMUX_SHIM_ARG_1", "-c")
            .env(
                "MICROMUX_SHIM_ARG_2",
                "trap 'echo int >> interrupts' INT; echo $$ > command.pid; \
                 while [ ! -e release ]; do sleep 0.05; done",
            )
            .current_dir(directory.path())
            .stdin(Stdio::null())
            .process_group(0)
            .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let pids = ["shim.pid", "command.pid"]
        .iter()
        .map(|name| read_pid(&directory.path().join(name), deadline))
        .collect::<eyre::Result<Vec<_>>>()?;
    let supervised = exit_status(&mut supervised.0, Duration::from_secs(30))?;

    // The shim saw its supervisor exit by now, and would have repeated the interrupt at once.
    std::thread::sleep(Duration::from_secs(1));
    std::fs::write(directory.path().join("release"), "")?;
    let survivors = survivors_after(&pids, Duration::from_secs(30));

    assert!(supervised.success());
    assert_that!(survivors, is_empty(), "survived the shim's cleanup");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("interrupts"))?,
        "int\n"
    );
    Ok(())
}

/// A shim without the channel whose command exits after its supervisor's stop signal leaves what
/// the command left in its group to that supervisor, which kills it only once the stop's grace
/// period is over.
#[test]
fn a_shim_without_the_channel_leaves_a_signalled_stop_to_its_supervisor() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    // This test plays the supervisor from before the channel, under which the shim leads its own
    // group, and signals the stop itself.
    // The command takes a moment to exit on the signal, so the shim records the stop first, and
    // leaves a worker in its group that ignores the signal.
    let mut shim = KillGroupOnDrop(
        shim(
            std::process::id(),
            &[
                "sh",
                "-c",
                indoc::indoc! {r#"
                    trap 'sleep 0.3; exit 0' TERM
                    sh -c 'trap "" TERM; echo $$ > worker.pid; exec sleep 60' &
                    echo $$ > command.pid
                    while :; do sleep 0.05; done
                "#},
            ],
        )
        .args(["--stop-signal", "TERM", "--grace-ms", "60000"])
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()?,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let command = read_pid(&directory.path().join("command.pid"), deadline)?;
    let worker = read_pid(&directory.path().join("worker.pid"), deadline)?;

    // The stop signal reaches the shim and the command, as the supervisor's group signal would.
    kill(Pid::from_raw(i32::try_from(shim.0.id())?), Signal::SIGTERM)?;
    kill(Pid::from_raw(command), Signal::SIGTERM)?;
    let exited = exit_status(&mut shim.0, Duration::from_secs(30));
    let worker_alive = alive(worker);
    let _ = kill(Pid::from_raw(worker), Signal::SIGKILL);

    // The shim exited as its command did, and the worker still has the stop's grace period.
    assert!(exited?.success());
    assert!(
        worker_alive,
        "the shim cut the supervisor's grace period short"
    );
    Ok(())
}

/// Waits up to `timeout` for `child` to exit.
fn exit_status(
    child: &mut std::process::Child,
    timeout: Duration,
) -> eyre::Result<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            // An error, unlike a panic, lets callers stop the session before they fail.
            // ast-grep-ignore: no-eyre-bail-assertion-in-test-files
            eyre::bail!("still running after {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A command killed by a real-time signal still ends the shim with that signal's status.
#[cfg(target_os = "linux")]
#[test]
fn shim_reports_real_time_signal_deaths() -> eyre::Result<()> {
    use std::os::unix::process::ExitStatusExt as _;

    let mut shim = shim(std::process::id(), &["sh", "-c", "kill -s RTMIN+1 $$"]).spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = shim.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = shim.kill();
            panic!("the shim kept running after its command died");
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    // Real-time signals have no default-action emulation, so the shim reports them the way a
    // shell does, as 128 plus the signal number.
    let signal = 35;
    assert!(
        status.signal() == Some(signal) || status.code() == Some(128 + signal),
        "{status:?}"
    );
    Ok(())
}

/// Waits for every pid to exit, SIGKILLs the survivors, and returns them.
fn survivors_after(pids: &[i32], timeout: Duration) -> Vec<i32> {
    let deadline = Instant::now() + timeout;
    while pids.iter().copied().any(alive) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let survivors = pids
        .iter()
        .copied()
        .filter(|pid| alive(*pid))
        .collect::<Vec<_>>();
    for pid in &survivors {
        let _ = kill(Pid::from_raw(*pid), Signal::SIGKILL);
    }
    survivors
}

/// A service stopped with `SIGHUP` gets it once from the shim when the supervisor dies, although
/// the terminal's own hangup reaches only the shim.
#[test]
fn sigkilled_supervisor_hangs_up_hup_services_once() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("hup.sh"),
        indoc::indoc! {r"
            trap 'echo hup >> hangups; exit 0' HUP
            echo $$ > svc.pid
            while :; do sleep 0.05; done
        "},
    )?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "./hup.sh"]
                stop_signal: SIGHUP
                stop_grace_period: 60s
        "#},
    )?;
    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    let pids = read_pids(directory.path(), &["svc.pid"], &mut supervisor)?;
    supervisor.kill()?;
    supervisor.wait()?;

    // Well within the grace period, so the service ended on the signal, not the SIGKILL.
    let survivors = survivors_after(&pids, Duration::from_secs(20));
    assert_that!(survivors, is_empty(), "survived the supervisor");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("hangups"))?,
        "hup\n"
    );
    Ok(())
}

/// What `ps` prints for `field` of the process `pid`.
fn ps(field: &str, pid: i32) -> eyre::Result<String> {
    let output = Command::new("ps")
        .args(["-o", &format!("{field}="), "-p", &pid.to_string()])
        .output()?;
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

/// A service gets its stop signal when the supervisor dies, also when the hangup signal that
/// reaches its shim names another process as its sender.
#[test]
fn a_hangup_that_names_another_sender_does_not_reach_the_service() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("svc.sh"),
        indoc::indoc! {r"
            trap 'echo term >> stops; exit 0' TERM
            echo $$ > svc.pid
            while :; do sleep 0.05; done
        "},
    )?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "./svc.sh"]
                stop_grace_period: 60s
        "#},
    )?;
    let mut supervisor = KillGroupOnDrop(serve(Path::new(MICROMUX), directory.path())?);
    let service = read_pid(
        &directory.path().join("svc.pid"),
        Instant::now() + Duration::from_secs(30),
    )?;
    let shim = Pid::from_raw(ps("ppid", service)?.parse()?);

    // The signal waits in the paused shim until the terminal has hung up too.
    // A shim that is not paused yet would rightly pass it on.
    kill(shim, Signal::SIGSTOP)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ps("stat", shim.as_raw())?.starts_with('T') && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    kill(shim, Signal::SIGHUP)?;
    supervisor.0.kill()?;
    supervisor.0.wait()?;
    kill(shim, Signal::SIGCONT)?;

    let survivors = survivors_after(&[service], Duration::from_secs(20));
    assert_that!(survivors, is_empty(), "survived the supervisor");
    assert_eq!(
        read_lines(&directory.path().join("stops"), 1, Duration::ZERO)?,
        "term\n"
    );
    Ok(())
}

/// A signal another process sends to the pid Micromux shows for a service reaches the command.
#[test]
fn shim_forwards_signals_from_other_processes() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    // The command loops until it receives the signal, so a failing run must kill it with the
    // shim's group.
    let mut shim = KillGroupOnDrop(
        shim(
            std::process::id(),
            &[
                "sh",
                "-c",
                "trap 'echo usr1 > got; exit 3' USR1; touch ready; while :; do sleep 0.05; done",
            ],
        )
        .current_dir(directory.path())
        .stdin(Stdio::null())
        // As under the supervisor, the shim leads its group, which the sender is not part of.
        .process_group(0)
        .spawn()?,
    );
    let ready = directory.path().join("ready");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    // `kill(1)` is a sender other than the supervisor, which this test plays.
    let sent = Command::new("kill")
        .args(["-USR1", &shim.0.id().to_string()])
        .status()?;

    let status = exit_status(&mut shim.0, Duration::from_secs(10));
    assert!(sent.success());
    // The command exits once it saw the forwarded signal.
    assert_eq!(status?.code(), Some(3));
    assert_eq!(
        std::fs::read_to_string(directory.path().join("got"))?,
        "usr1\n"
    );
    Ok(())
}

/// A shim that does not lead its process group cleans up only its own descendants, never the
/// rest of the group it was started in.
#[test]
fn shim_spares_a_process_group_it_does_not_lead() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let mut canary = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()?;
    let group = i32::try_from(canary.id())?;
    // The shell starts the shim in the background and exits, so the shim outlives its
    // supervisor inside the canary's group.
    let started = Command::new("sh")
        .args([
            "-c",
            indoc::indoc! {r#"
                "$0" __shim --supervisor-pid $$ --grace-ms 200 &
                echo $! > shim.pid
                while [ ! -s command.pid ]; do sleep 0.02; done"#},
            MICROMUX,
        ])
        .env("MICROMUX_SHIM_ARG_0", "sh")
        .env("MICROMUX_SHIM_ARG_1", "-c")
        .env(
            "MICROMUX_SHIM_ARG_2",
            "echo $$ > command.pid; exec sleep 60",
        )
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .process_group(group)
        .status();
    let deadline = Instant::now() + Duration::from_secs(10);
    let pids = ["shim.pid", "command.pid"]
        .iter()
        .map(|name| read_pid(&directory.path().join(name), deadline))
        .collect::<eyre::Result<Vec<_>>>();
    let survivors = pids
        .as_ref()
        .map(|pids| survivors_after(pids, Duration::from_secs(10)))
        .unwrap_or_default();
    let canary_alive = alive(group);
    let _ = canary.kill();
    let _ = canary.wait();

    assert!(started?.success());
    pids?;
    assert_that!(survivors, is_empty(), "survived the shim's cleanup");
    assert!(canary_alive, "the shim signaled a group it does not lead");
    Ok(())
}

/// A signal sent to the whole process group from inside the service reaches the command once:
/// the shim, a member of that group, does not pass it on again.
#[test]
fn shim_does_not_forward_signals_from_its_own_group() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let status = shim(
        std::process::id(),
        &[
            "sh",
            "-c",
            "trap 'echo usr1 >> got' USR1; kill -USR1 0; sleep 0.5; exit 0",
        ],
    )
    .current_dir(directory.path())
    .stdin(Stdio::null())
    .process_group(0)
    .status()?;

    assert!(status.success(), "{status:?}");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("got"))?,
        "usr1\n"
    );
    Ok(())
}

/// The cleanup files of a test session, in its project's private state directory.
struct CleanupState(std::path::PathBuf);

impl CleanupState {
    /// The cleanup state of the session whose config is `micromux.yaml` in `directory`.
    fn of(directory: &Path) -> eyre::Result<Self> {
        let config = directory.join("micromux.yaml").canonicalize()?;
        Ok(Self(micromux::cleanup_directory_in(
            &common::state_directory(directory),
            &config,
        )))
    }

    fn lock(&self, service: &str) -> std::path::PathBuf {
        self.0.join(format!("{service}.lock"))
    }

    fn log(&self, service: &str) -> std::path::PathBuf {
        self.0.join(format!("{service}.log"))
    }
}

/// Waits until `path` holds at least `lines` lines, and returns its contents.
fn read_lines(path: &Path, lines: usize, timeout: Duration) -> eyre::Result<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.lines().count() >= lines {
            return Ok(text);
        }
        if Instant::now() >= deadline {
            // An error, unlike a panic, lets callers stop the session before they fail.
            // ast-grep-ignore: no-eyre-bail-assertion-in-test-files
            eyre::bail!("{} has {:?} instead of {lines} lines", path.display(), text);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A supervisor killed with `SIGKILL` while its service runs leaves the cleanup to the service's
/// shim, which runs it exactly once, after the service's processes are gone, in the service's
/// environment and working directory.
#[test]
fn sigkilled_supervisor_runs_the_cleanup_exactly_once() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let work = directory.path().join("work");
    std::fs::create_dir(&work)?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "echo $$ > svc.pid; exec sleep 300"]
                working_dir: work
                environment:
                  CLEANUP_MARKER: from-service
                cleanup:
                  command: ["sh", "-c", "echo $$CLEANUP_MARKER >> cleanups"]
        "#},
    )?;
    let state = CleanupState::of(directory.path())?;

    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    let pids = read_pids(&work, &["svc.pid"], &mut supervisor)?;
    supervisor.kill()?;
    supervisor.wait()?;

    // The shim holds the cleanup lock from before the service's start until it exits, so once the
    // lock is free, the teardown and every cleanup are over.
    std::fs::File::open(state.lock("svc"))?.lock()?;
    let survivors = survivors_after(&pids, Duration::from_secs(1));
    assert_that!(survivors, is_empty(), "survived the supervisor");
    // The cleanup ran in `work` with the service's variable, and only once.
    assert_eq!(
        std::fs::read_to_string(work.join("cleanups"))?,
        "from-service\n"
    );
    // The shim framed the cleanup's log itself, naming the run its supervisor offered it for.
    let log = std::fs::read_to_string(state.log("svc"))?;
    let lines = log.lines().collect::<Vec<_>>();
    assert!(
        lines
            .first()
            .is_some_and(|header| header.contains("after run 1")),
        "{log}"
    );
    assert_eq!(lines.last(), Some(&"micromux: cleanup exited with 0"));
    Ok(())
}

/// A service shim that outlives its supervisor holds the cleanup lock from the moment it starts
/// tearing the service down, so a restarted session waits for the old tree as well as for its
/// cleanup.
#[test]
fn shims_hold_the_cleanup_lock_through_the_whole_teardown() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("slow.sh"),
        indoc::indoc! {r"
            trap 'sleep 3; exit 0' TERM HUP
            echo $$ > svc.pid
            while :; do sleep 0.05; done
        "},
    )?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "./slow.sh"]
                cleanup:
                  command: ["sh", "-c", "echo done >> cleanups"]
        "#},
    )?;
    let state = CleanupState::of(directory.path())?;

    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    let pids = read_pids(directory.path(), &["svc.pid"], &mut supervisor)?;
    supervisor.kill()?;
    supervisor.wait()?;

    // While the service still sits in its slow trap, the cleanup has not run, and its lock is
    // already taken.
    // A probe takes a free lock for an instant, which could make the shim's own attempt find it
    // busy, so it waits for the deadline the shim records in the lock file once it holds it.
    let deadline = Instant::now() + Duration::from_secs(2);
    while std::fs::read_to_string(state.lock("svc"))
        .unwrap_or_default()
        .is_empty()
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let held = std::fs::File::open(state.lock("svc"))
        .is_ok_and(|lock| matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
    let cleaned_early = directory.path().join("cleanups").exists();
    let service_alive = pids.iter().copied().any(alive);

    read_lines(
        &directory.path().join("cleanups"),
        1,
        Duration::from_secs(20),
    )?;
    let survivors = survivors_after(&pids, Duration::from_secs(10));
    assert!(held, "the cleanup lock was free during the teardown");
    assert!(
        service_alive,
        "the service was gone before the lock was checked"
    );
    assert!(
        !cleaned_early,
        "the cleanup ran before the service was gone"
    );
    assert_that!(survivors, is_empty(), "survived the supervisor");
    Ok(())
}

/// A service stopped while its supervisor lives is cleaned up exactly once, by its shim once the
/// supervisor ended its requests, before the run reads as exited.
/// The cleanup runs without a terminal, though the service ran on one, and its output reaches the
/// run's log as well as the cleanup's log, which the shim frames.
#[test]
fn a_stopped_services_cleanup_runs_once_by_the_live_supervisor() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "echo $$ > svc.pid; exec sleep 300"]
                cleanup:
                  command:
                    - sh
                    - -c
                    - echo cleaning; if (true < /dev/tty) 2> /dev/null; then echo on a terminal; else echo cleaned; fi >> cleanups
        "#},
    )?;
    let state = CleanupState::of(directory.path())?;
    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    let pids = read_pids(directory.path(), &["svc.pid"], &mut supervisor)?;

    let disabled = common::micromux(directory.path())
        .args(["ctl", "disable", "svc"])
        .current_dir(directory.path())
        .stdout(Stdio::null())
        .status()?;
    // The run reads as exited only once the shim that ran the cleanup was reaped.
    let exited = common::micromux(directory.path())
        .args(["ctl", "wait", "svc", "--exit", "--timeout", "60s"])
        .current_dir(directory.path())
        .output();
    let listed = common::micromux(directory.path())
        .args(["ctl", "ls"])
        .current_dir(directory.path())
        .output();
    let logged = common::micromux(directory.path())
        .args(["ctl", "logs", "svc"])
        .current_dir(directory.path())
        .output();
    let cleanups = std::fs::read_to_string(directory.path().join("cleanups"));
    let log = std::fs::read_to_string(state.log("svc"));
    supervisor.kill()?;
    supervisor.wait()?;

    assert!(disabled.success());
    let exited = exited?;
    // Status 0 is a run that exited with code 0. Status 3 is one that exited with a non-zero or
    // unknown status instead; either way the wait completed.
    assert!(
        matches!(exited.status.code(), Some(0 | 3)),
        "{:?}: {}",
        exited.status,
        String::from_utf8_lossy(&exited.stderr)
    );
    // The wait also ends on a completed or failed run, but a stopped service must read as exited.
    let listed = String::from_utf8(listed?.stdout)?;
    assert!(
        listed.lines().any(|line| {
            line.split_whitespace().next() == Some("svc") && line.contains(" execution=Exited ")
        }),
        "{listed}"
    );
    assert_eq!(cleanups?, "cleaned\n");
    // The run's log mirrors the cleanup's output from past the header on.
    let logged = String::from_utf8(logged?.stdout)?;
    assert!(
        logged.lines().any(|line| line == "[cleanup] cleaning"),
        "{logged}"
    );
    // The cleanup's log names the run the cleanup followed, and says how the cleanup ended.
    let log = log?;
    let lines = log.lines().collect::<Vec<_>>();
    assert!(
        lines
            .first()
            .is_some_and(|header| header.starts_with("micromux: cleanup after run 1, started ")),
        "{log}"
    );
    assert_eq!(
        lines.get(1..),
        Some(&["cleaning", "micromux: cleanup exited with 0"][..])
    );
    assert_eq!(
        survivors_after(&pids, Duration::from_secs(1)),
        Vec::<i32>::new()
    );
    Ok(())
}

/// A live supervisor that stops a service ends its probe by closing the probe's channel, and its
/// shim stops what the probe started, a worker that detached into a session of its own and
/// ignores the stop signal included, at once and before the service's cleanup runs.
///
/// Linux keeps the worker within the probe's shim's reach, which is a subreaper.
#[cfg(target_os = "linux")]
#[test]
fn a_cancelled_probes_detached_worker_is_gone_before_the_cleanup() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("worker.pl"), WORKER)?;
    // The service's long grace period would hold the probe's stop for half a minute, were the
    // probe's shim to wait it out.
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "echo $$ > svc.pid; exec sleep 300"]
                stop_grace_period: 30s
                healthcheck:
                  test: ["sh", "-c", "perl -MPOSIX ./worker.pl TERM & exec sleep 300"]
                  timeout: 300s
                cleanup:
                  command:
                    - sh
                    - -c
                    - if kill -0 $(cat worker.pid) 2> /dev/null; then echo running; else echo gone; fi >> probe-worker
        "#},
    )?;
    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    let pids = read_pids(
        directory.path(),
        &["svc.pid", "worker.pid"],
        &mut supervisor,
    )?;

    let disabled = common::micromux(directory.path())
        .args(["ctl", "disable", "svc"])
        .current_dir(directory.path())
        .stdout(Stdio::null())
        .status()?;
    let exited = common::micromux(directory.path())
        .args(["ctl", "wait", "svc", "--exit", "--timeout", "20s"])
        .current_dir(directory.path())
        .output();
    let probe_worker = std::fs::read_to_string(directory.path().join("probe-worker"));
    supervisor.kill()?;
    supervisor.wait()?;
    std::fs::write(directory.path().join("release"), "")?;
    let survivors = survivors_after(&pids, Duration::from_secs(10));

    assert!(disabled.success());
    // The run ended well within the service's grace period, so the probe's stop did not wait.
    let exited = exited?;
    assert!(
        matches!(exited.status.code(), Some(0 | 3)),
        "{:?}: {}",
        exited.status,
        String::from_utf8_lossy(&exited.stderr)
    );
    // The cleanup found the probe's worker gone, and nothing outlived the session.
    assert_eq!(probe_worker?, "gone\n");
    assert_that!(survivors, is_empty(), "survived the stop");
    Ok(())
}

/// A run that loses its owner while the supervisor lives on, which closes the supervisor's end of
/// the lifecycle channel, leaves the stop to the shim: it takes the service's whole tree down and
/// runs the cleanup exactly once, since the supervisor no longer will.
#[test]
fn a_lost_owner_leaves_the_teardown_and_the_cleanup_to_the_shim() -> eyre::Result<()> {
    use std::io::Read as _;
    use std::os::fd::{AsRawFd as _, OwnedFd};
    use std::os::unix::net::UnixStream;

    let directory = tempfile::tempdir()?;
    // `perl` stands in for `setsid(1)`, which stock macOS lacks.
    std::fs::write(
        directory.path().join("tree.sh"),
        indoc::indoc! {r#"
            perl -MPOSIX -e 'POSIX::setsid(); open(my $f, ">", $ARGV[0]); print $f $$; close $f; exec "sleep", "300"' detached.pid &
            echo $$ > leader.pid
            wait
        "#},
    )?;
    // The test is the supervisor: the shim's parent, which holds the other end of the channel.
    let (supervisor, shim_end) = UnixStream::pair()?;
    supervisor.set_read_timeout(Some(Duration::from_secs(30)))?;
    let shim_end = OwnedFd::from(shim_end);
    rustix::io::fcntl_setfd(&shim_end, rustix::io::FdFlags::empty())?;
    let mut shim = KillGroupOnDrop(
        shim(std::process::id(), &["sh", "./tree.sh"])
            .args(["--grace-ms", "2000", "--cleanup-timeout-ms", "10000"])
            .args(["--lifecycle-fd", &shim_end.as_raw_fd().to_string()])
            .env("MICROMUX_SHIM_CLEANUP_0", "sh")
            .env("MICROMUX_SHIM_CLEANUP_1", "-c")
            .env("MICROMUX_SHIM_CLEANUP_2", "echo cleaned >> cleanups")
            .current_dir(directory.path())
            .stdin(Stdio::null())
            .process_group(0)
            .spawn()?,
    );
    // Only the shim holds its end of the channel from here on.
    // ast-grep-ignore: no-explicit-drop
    drop(shim_end);
    let mut report = [0; 5];
    (&supervisor).read_exact(&mut report)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let pids = ["leader.pid", "detached.pid"]
        .iter()
        .map(|name| read_pid(&directory.path().join(name), deadline))
        .collect::<eyre::Result<Vec<_>>>()?;

    // The owner is lost, and its end of the channel with it, while the supervisor lives on.
    // ast-grep-ignore: no-explicit-drop
    drop(supervisor);
    let exited = exit_status(&mut shim.0, Duration::from_secs(30));
    let survivors = survivors_after(&pids, Duration::from_secs(10));
    // The cleanup ran, and only once even after settling.
    let cleaned = read_lines(
        &directory.path().join("cleanups"),
        1,
        Duration::from_secs(20),
    );
    std::thread::sleep(Duration::from_secs(1));

    assert_eq!(report, [1, 0, 0, 0, 0], "the shim did not report a start");
    exited?;
    assert_that!(survivors, is_empty(), "survived the lost owner");
    cleaned?;
    assert_eq!(
        std::fs::read_to_string(directory.path().join("cleanups"))?,
        "cleaned\n"
    );
    Ok(())
}

/// A cleanup that started finishes, exactly once and within its timeout, when the supervisor is
/// killed while it runs.
#[test]
fn cleanup_outlives_a_supervisor_killed_during_it() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "echo $$ > svc.pid; exec sleep 300"]
                cleanup:
                  command: ["sh", "-c", "echo started >> cleanups; sleep 2; echo done >> cleanups"]
                  timeout: 30s
        "#},
    )?;
    let state = CleanupState::of(directory.path())?;
    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    let pids = read_pids(directory.path(), &["svc.pid"], &mut supervisor)?;

    // Stopping the service starts its cleanup; the supervisor dies while it runs.
    let disabled = common::micromux(directory.path())
        .args(["ctl", "disable", "svc"])
        .current_dir(directory.path())
        .stdout(Stdio::null())
        .status()?;
    let started = read_lines(
        &directory.path().join("cleanups"),
        1,
        Duration::from_secs(20),
    );
    supervisor.kill()?;
    supervisor.wait()?;
    started?;

    let cleanups = read_lines(
        &directory.path().join("cleanups"),
        2,
        Duration::from_secs(20),
    )?;
    std::thread::sleep(Duration::from_secs(1));
    assert!(disabled.success());
    assert_eq!(
        cleanups,
        indoc::indoc! {r"
        started
        done
    "}
    );
    assert_eq!(
        std::fs::read_to_string(directory.path().join("cleanups"))?,
        indoc::indoc! {r"
            started
            done
        "}
    );
    assert_eq!(
        survivors_after(&pids, Duration::from_secs(1)),
        Vec::<i32>::new()
    );
    // The shim that ran the cleanup exited, releasing the lock that would hold back a restarted
    // session.
    let lock = std::fs::File::open(state.lock("svc"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while lock.try_lock().is_err() {
        assert_that!(
            Instant::now(),
            lt(deadline),
            "the cleanup's shim never exited"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// A cleanup-only shim stops a cleanup that ignores the stop signal past its timeout with
/// `SIGKILL` after the stop grace, kills it, and reports the timeout as status 124.
#[test]
fn cleanup_only_shim_kills_a_cleanup_past_its_timeout() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let log = directory.path().join("cleanup.log");
    let started = Instant::now();
    let mut shim = Command::new(MICROMUX)
        .args([
            "__shim",
            "--cleanup-only",
            "--stop-signal",
            "TERM",
            "--cleanup-timeout-ms",
            "500",
            "--cleanup-log",
        ])
        .arg(&log)
        .env("MICROMUX_SHIM_ARG_0", "sh")
        .env("MICROMUX_SHIM_ARG_1", "-c")
        .env(
            "MICROMUX_SHIM_ARG_2",
            "trap '' TERM; echo $$ > cleanup.pid; exec sleep 60",
        )
        .current_dir(directory.path())
        // A closed stdin starts the cleanup at once, as the death of a supervisor does.
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()?;

    // The timeout, the stop grace, and slack for a loaded machine.
    // The bound only catches a shim that never stops the cleanup; the status below tells a
    // timed-out cleanup from one that ran to its end.
    let deadline = started + Duration::from_millis(500) + Duration::from_secs(5 + 20);
    let status = loop {
        if let Some(status) = shim.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = kill(Pid::from_raw(-i32::try_from(shim.id())?), Signal::SIGKILL);
            let _ = shim.wait();
            panic!("the cleanup-only shim outlived its cleanup's timeout");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let pid = read_pid(
        &directory.path().join("cleanup.pid"),
        Instant::now() + Duration::from_secs(1),
    )?;

    assert_eq!(status.code(), Some(124));
    assert_eq!(
        survivors_after(&[pid], Duration::from_secs(1)),
        Vec::<i32>::new()
    );
    assert_eq!(
        std::fs::read_to_string(&log)?.lines().last(),
        Some("micromux: cleanup timed out after 500ms")
    );
    Ok(())
}

/// A session waits to start its services while an earlier session's cleanup still holds its
/// cleanup lock, even for a service the config no longer has.
#[test]
fn sessions_wait_for_a_previous_sessions_cleanup() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "echo $$ > svc.pid; exec sleep 300"]
        "#},
    )?;
    let state = CleanupState::of(directory.path())?;
    let lock_path = state.lock("removed");
    if let Some(parent) = lock_path.parent() {
        use std::os::unix::fs::DirBuilderExt as _;

        // As private as micromux creates it, since it lives in the user's state directory.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let lock = std::fs::File::create(&lock_path)?;
    lock.lock()?;

    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    std::thread::sleep(Duration::from_secs(2));
    let started_early = directory.path().join("svc.pid").exists();
    // The lock goes once the start was seen to wait for it.
    // ast-grep-ignore: no-explicit-drop
    drop(lock);
    let pids = read_pids(directory.path(), &["svc.pid"], &mut supervisor);
    supervisor.kill()?;
    supervisor.wait()?;

    let pids = pids?;
    assert!(
        !started_early,
        "the service started while the lock was held"
    );
    let _ = survivors_after(&pids, Duration::from_secs(20));
    Ok(())
}

/// Runs a holding session and a queued session of `config` in one shared registry, kills the
/// holder's supervisor with `SIGKILL` once `kill_after` exists, and returns how long the queued
/// session's service took to start on its own after the kill.
///
/// `config`'s service names resource `desk` and writes `app.pid` in its project as it starts.
/// A `ctl wait --reservation desk` after the start reports the grant.
fn handover_after_a_kill(root: &Path, config: &str, kill_after: &Path) -> eyre::Result<Duration> {
    // Both sessions share one registry; the name is short, since control sockets live inside it.
    let state = root.join("s");
    let session = |project: &Path| {
        let mut command = Command::new(MICROMUX);
        command
            .env(micromux::STATE_DIR_VARIABLE, &state)
            .current_dir(project)
            .stdin(Stdio::null());
        command
    };
    let holder = root.join("a");
    let queued_project = root.join("b");
    for project in [&holder, &queued_project] {
        std::fs::create_dir(project)?;
        std::fs::write(project.join("micromux.yaml"), config)?;
    }

    let mut first = session(&holder)
        .arg("serve")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    read_pids(&holder, &["app.pid"], &mut first)?;
    let second = KillGroupOnDrop(
        session(&queued_project)
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?,
    );
    let ctl = |args: &[&str]| session(&queued_project).arg("ctl").args(args).output();

    // The second session queues behind the first; its reservation requests its service's start,
    // so nothing has to run once the resource passes on.
    let deadline = Instant::now() + Duration::from_secs(30);
    let queued = loop {
        let output = ctl(&["reserve", "desk"])?;
        if output.status.success() || Instant::now() >= deadline {
            break output;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let text = String::from_utf8_lossy(&queued.stdout);
    assert_that!(
        queued.status.success(),
        eq(true),
        "{text}{}",
        String::from_utf8_lossy(&queued.stderr)
    );
    assert_that!(
        text,
        contains_substring("waiting at position 1"),
        "{text}{}",
        String::from_utf8_lossy(&queued.stderr)
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    while !kill_after.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let killed = Instant::now();
    first.kill()?;
    first.wait()?;
    let started = queued_project.join("app.pid");
    let deadline = killed + Duration::from_secs(60);
    while !started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let waited = killed.elapsed();
    let granted = ctl(&["wait", "--reservation", "desk", "--timeout", "10s"])?;

    let _ = ctl(&["stop"]);
    // The second session goes before the checks.
    // ast-grep-ignore: no-explicit-drop
    drop(second);
    assert_that!(
        started.exists(),
        eq(true),
        "the queued session's service never started"
    );
    let text = String::from_utf8_lossy(&granted.stdout);
    assert_that!(
        granted.status.success(),
        eq(true),
        "{text}{}",
        String::from_utf8_lossy(&granted.stderr)
    );
    assert_that!(
        text,
        contains_substring("desk: granted"),
        "{text}{}",
        String::from_utf8_lossy(&granted.stderr)
    );
    Ok(waited)
}

/// A resource held by a session whose supervisor is killed with `SIGKILL` passes to the waiting
/// session, which starts its service on its own, only once the dead session's service, which
/// takes seconds to stop, has ended.
#[test]
fn a_killed_holder_hands_its_resource_on_only_after_its_teardown() -> eyre::Result<()> {
    let root = tempfile::tempdir()?;
    let stopped = root.path().join("stopped");
    // The service notes as it starts whether the holder's service had stopped by then, and on
    // the stop signal takes three seconds before it notes its stop and exits. It ends on its own
    // after a minute in any case.
    let config = indoc::formatdoc!(
        r"
            version: 1
            services:
              app:
                resource: desk
                command:
                  - sh
                  - -c
                  - trap 'sleep 3; echo > {stopped}; exit 0' TERM; test -e {stopped} && echo after > order || echo before > order; echo $$ > app.pid; sleep 60 & wait
        ",
        stopped = stopped.display()
    );
    let started = root.path().join("a/app.pid");
    let waited = handover_after_a_kill(root.path(), &config, &started)?;
    assert_eq!(
        std::fs::read_to_string(root.path().join("b/order"))?.trim(),
        "after",
        "the queued session's service started before the holder's service stopped"
    );
    assert!(waited < Duration::from_secs(30), "waited {waited:?}");
    Ok(())
}

/// A resource whose holder's supervisor is killed with `SIGKILL` during a cleanup passes on only
/// once the cleanup ended: the service's shim, which owns the cleanup, keeps the fence locked.
#[test]
fn a_killed_holder_hands_its_resource_on_only_after_its_cleanup() -> eyre::Result<()> {
    let root = tempfile::tempdir()?;
    let cleaning = root.path().join("cleaning");
    let cleaned = root.path().join("cleaned");
    // The service notes as it starts whether the holder's cleanup had ended by then, and exits
    // on its own after a second; its cleanup takes three seconds.
    let config = indoc::formatdoc!(
        r#"
            version: 1
            services:
              app:
                resource: desk
                restart: "no"
                command:
                  - sh
                  - -c
                  - test -e {cleaned} && echo after > order || echo before > order; echo $$ > app.pid; sleep 1
                cleanup:
                  command:
                    - sh
                    - -c
                    - echo > {cleaning}; sleep 3; echo > {cleaned}
        "#,
        cleaning = cleaning.display(),
        cleaned = cleaned.display()
    );
    let waited = handover_after_a_kill(root.path(), &config, &cleaning)?;
    assert_eq!(
        std::fs::read_to_string(root.path().join("b/order"))?.trim(),
        "after",
        "the queued session's service started before the holder's cleanup ended"
    );
    assert!(waited < Duration::from_secs(30), "waited {waited:?}");
    Ok(())
}

/// The tags of the lifecycle channel's records.
///
/// These tests drive the real binary from outside its crate, as a supervisor of another version
/// would after an upgrade, so they pin the wire format rather than share its code.
mod tag {
    /// The supervisor's offer of the cleanup, with the run's generation.
    pub const OFFER: u8 = 1;
    /// The supervisor's stop request, to a shim that owns the cleanup.
    pub const STOP: u8 = 2;
    /// The shim started the command, without the cleanup.
    pub const STARTED: u8 = 1;
    /// The shim could not start the command, with the errno.
    pub const FAILED: u8 = 2;
    /// The shim started the command, and owns the cleanup.
    pub const STARTED_OWNING_CLEANUP: u8 = 3;
    /// The service's processes are gone, with their exit code.
    pub const SERVICE_ENDED: u8 = 4;
    /// The cleanup exited, with its status.
    pub const CLEANUP_EXITED: u8 = 6;
}

/// A shim's report: its tag and its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Report {
    tag: u8,
    value: i32,
}

/// A shim and the supervisor's end of its lifecycle channel, which the test holds as the
/// supervisor.
struct Channel {
    supervisor: std::os::unix::net::UnixStream,
    shim: KillGroupOnDrop,
    /// Where the shim's command records its pid, `svc.pid` in the test's directory.
    service_pid: std::path::PathBuf,
}

impl Drop for Channel {
    /// Closes the supervisor's end, as the supervisor's death does, and gives the shim ten seconds
    /// to stop what its command started and to finish the cleanup, then kills the command's
    /// process group, which the shim's own group no longer holds.
    /// A test that fails midway so leaves nothing behind.
    fn drop(&mut self) {
        let _ = self.supervisor.shutdown(std::net::Shutdown::Both);
        let _ = exit_status(&mut self.shim.0, Duration::from_secs(10));
        if let Ok(pid) = std::fs::read_to_string(&self.service_pid)
            && let Ok(pid) = pid.trim().parse()
            && alive(pid)
        {
            let _ = nix::sys::signal::killpg(Pid::from_raw(pid), Signal::SIGKILL);
        }
    }
}

impl Channel {
    /// Sends the supervisor's request `tag` with `value`.
    fn request(&self, tag: u8, value: u64) -> eyre::Result<()> {
        request(&self.supervisor, tag, value)
    }

    /// Shuts the supervisor's end down for writing, which ends its requests, as a live supervisor
    /// does once the run's probe ended.
    fn end_requests(&self) -> eyre::Result<()> {
        Ok(self.supervisor.shutdown(std::net::Shutdown::Write)?)
    }

    /// Closes the supervisor's end, as the supervisor's death does.
    fn close(&self) -> eyre::Result<()> {
        Ok(self.supervisor.shutdown(std::net::Shutdown::Both)?)
    }

    /// Reads the shim's next report.
    fn report(&self) -> eyre::Result<Report> {
        use std::io::Read as _;

        let mut record = [0; 5];
        (&self.supervisor).read_exact(&mut record)?;
        let [tag, value @ ..] = record;
        Ok(Report {
            tag,
            value: i32::from_ne_bytes(value),
        })
    }
}

/// Sends the supervisor's request `tag` with `value` over its end, `supervisor`.
fn request(supervisor: &std::os::unix::net::UnixStream, tag: u8, value: u64) -> eyre::Result<()> {
    use std::io::Write as _;

    let mut request = vec![tag];
    request.extend(value.to_ne_bytes());
    Ok((&*supervisor).write_all(&request)?)
}

/// Starts the shim of `command` in `directory` with a lifecycle channel, a grace period of two
/// seconds, and `cleanup`, with a timeout of ten seconds unless `args` say otherwise.
///
/// When `offer` is set, the supervisor offers the shim the cleanup of run 7 before its start, as
/// it does for a service with a cleanup.
fn channel_shim(
    directory: &Path,
    command: &[&str],
    cleanup: &[&str],
    args: &[&str],
    offer: bool,
) -> eyre::Result<Channel> {
    use std::os::fd::{AsRawFd as _, OwnedFd};

    let (supervisor, shim_end) = std::os::unix::net::UnixStream::pair()?;
    supervisor.set_read_timeout(Some(Duration::from_secs(30)))?;
    // The offer is queued before the spawn, as the supervisor queues it, so the shim finds it as
    // it starts.
    if offer {
        request(&supervisor, tag::OFFER, 7)?;
    }
    let shim_end = OwnedFd::from(shim_end);
    rustix::io::fcntl_setfd(&shim_end, rustix::io::FdFlags::empty())?;
    let mut launch = shim(std::process::id(), command);
    launch
        .args(["--grace-ms", "2000", "--cleanup-timeout-ms", "10000"])
        .args(args)
        .args(["--lifecycle-fd", &shim_end.as_raw_fd().to_string()]);
    for (index, arg) in cleanup.iter().enumerate() {
        launch.env(format!("MICROMUX_SHIM_CLEANUP_{index}"), arg);
    }
    let channel = Channel {
        service_pid: directory.join("svc.pid"),
        shim: KillGroupOnDrop(
            launch
                .current_dir(directory)
                .stdin(Stdio::null())
                .process_group(0)
                .spawn()?,
        ),
        supervisor,
    };
    // Only the shim holds its end of the channel from here on.
    // ast-grep-ignore: no-explicit-drop
    drop(shim_end);
    Ok(channel)
}

/// Starts the shim as [`channel_shim`] does, and checks that it started the command and owns the
/// cleanup.
fn owning_shim(
    directory: &Path,
    command: &[&str],
    cleanup: &[&str],
    args: &[&str],
) -> eyre::Result<Channel> {
    let channel = channel_shim(directory, command, cleanup, args, true)?;
    let started = channel.report()?;
    assert_that!(
        started,
        eq(Report {
            tag: tag::STARTED_OWNING_CLEANUP,
            value: 0,
        }),
        "the shim does not own the cleanup"
    );
    Ok(channel)
}

/// The cleanup the shim tests run, which notes each run in `cleanups`.
const NOTE_CLEANUP: [&str; 3] = ["sh", "-c", "echo cleaned >> cleanups"];

/// Starts a shim that owns the cleanup of `script`, which records its pid in `svc.pid`, with
/// `args`, lets `before` act as the shim's supervisor with the service's pid, and then loses the
/// supervisor, whose end closes.
///
/// Returns the shim's exit status, once it checked that the service is gone and that the shim
/// ran the cleanup exactly once before it exited.
fn lose_the_supervisor(
    directory: &Path,
    script: &str,
    args: &[&str],
    before: impl FnOnce(&Channel, i32) -> eyre::Result<()>,
) -> eyre::Result<std::process::ExitStatus> {
    let mut channel = owning_shim(directory, &["sh", "-c", script], &NOTE_CLEANUP, args)?;
    let pid = read_pid(
        &directory.join("svc.pid"),
        Instant::now() + Duration::from_secs(30),
    )?;
    before(&channel, pid)?;

    channel.close()?;
    let exited = exit_status(&mut channel.shim.0, Duration::from_secs(30))?;

    assert_eq!(
        survivors_after(&[pid], Duration::from_secs(1)),
        Vec::<i32>::new()
    );
    assert_eq!(
        std::fs::read_to_string(directory.join("cleanups"))?,
        "cleaned\n"
    );
    Ok(exited)
}

/// A supervisor that dies right after the service exited on its own, before it read the shim's
/// reports, leaves the cleanup to the shim, which runs it exactly once.
#[test]
fn a_supervisor_lost_after_the_service_exits_leaves_the_cleanup_to_its_shim() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;

    let exited = lose_the_supervisor(
        directory.path(),
        "echo $$ > svc.pid; exit 3",
        &[],
        |_, pid| {
            assert_eq!(
                survivors_after(&[pid], Duration::from_secs(10)),
                Vec::<i32>::new(),
                "the service did not exit on its own"
            );
            Ok(())
        },
    )?;

    // The shim exits with the service's status once it cleaned up.
    assert_eq!(exited.code(), Some(3));
    Ok(())
}

/// Waits up to five seconds for the deadline a shim recorded in the cleanup's `lock`, which it
/// rewrites in place, so a read can find the file empty for a moment.
fn recorded_deadline(lock: &Path) -> eyre::Result<u64> {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        match std::fs::read_to_string(lock)?.parse() {
            Ok(deadline) => return Ok(deadline),
            Err(err) if Instant::now() >= until => return Err(err.into()),
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

/// A shim that owns the cleanup holds it until the supervisor ends its requests, and a supervisor
/// that dies during that wait leaves the cleanup to run exactly once.
/// The deadline the shim records in the cleanup's lock, a restarted session's wait budget, starts
/// afresh with the teardown.
#[test]
fn a_supervisor_lost_while_its_requests_go_on_leaves_the_cleanup_to_its_shim() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let lock = directory.path().join("svc.lock");
    let cleanups = directory.path().join("cleanups");

    lose_the_supervisor(
        directory.path(),
        "echo $$ > svc.pid; exec sleep 60",
        &["--cleanup-lock", &lock.to_string_lossy()],
        |channel, _| {
            let started_deadline = recorded_deadline(&lock)?;
            // The teardown's deadline is recorded a second later, so it moves measurably.
            std::thread::sleep(Duration::from_secs(1));
            channel.request(tag::STOP, 0)?;
            let ended = channel.report()?;
            let teardown_deadline = recorded_deadline(&lock)?;
            // A shim that ran the cleanup without waiting for the end of the requests would run
            // it meanwhile.
            std::thread::sleep(Duration::from_secs(1));

            // A service killed by its stop signal reads as 128 plus the signal's number, as from a
            // shim that dies of it.
            assert_eq!(
                ended,
                Report {
                    tag: tag::SERVICE_ENDED,
                    value: 143,
                }
            );
            assert!(
                !cleanups.exists(),
                "the cleanup ran before the requests ended"
            );
            assert!(
                teardown_deadline >= started_deadline + 900,
                "the deadline moved from {started_deadline} to {teardown_deadline} ms"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// A shim that cannot take the cleanup's lock never starts the command, so a cleanup that a
/// restarted session would not wait for is never owned; one that waits for a busy lock gives up
/// once its supervisor is gone.
#[test]
fn an_owning_shim_starts_nothing_without_the_cleanup_lock() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let command = ["sh", "-c", "echo $$ > svc.pid; exec sleep 60"];

    // A lock that cannot be created, under a file
    std::fs::write(directory.path().join("file"), "")?;
    let unusable = directory.path().join("file/svc.lock");
    let mut failed = channel_shim(
        directory.path(),
        &command,
        &NOTE_CLEANUP,
        &["--cleanup-lock", &unusable.to_string_lossy()],
        true,
    )?;
    let report = failed.report()?;
    let failed_status = exit_status(&mut failed.shim.0, Duration::from_secs(30))?;

    // A lock that another holder keeps
    let held = directory.path().join("held.lock");
    let holder = std::fs::File::create(&held)?;
    holder.lock()?;
    let mut waiting = channel_shim(
        directory.path(),
        &command,
        &NOTE_CLEANUP,
        &["--cleanup-lock", &held.to_string_lossy()],
        true,
    )?;
    waiting
        .supervisor
        .set_read_timeout(Some(Duration::from_millis(500)))?;
    let report_while_held = waiting.report();
    waiting.close()?;
    let waiting_status = exit_status(&mut waiting.shim.0, Duration::from_secs(30))?;
    // The holder releases the lock once the waiting shim reported.
    // ast-grep-ignore: no-explicit-drop
    drop(holder);

    // The failure carries the errno of the lock's directory, which cannot be created.
    assert_eq!(report.tag, tag::FAILED, "{report:?}");
    assert_ne!(report.value, 0, "{report:?}");
    assert_eq!(failed_status.code(), Some(127));
    assert!(report_while_held.is_err(), "{report_while_held:?}");
    assert_eq!(waiting_status.code(), Some(127));
    assert!(
        !directory.path().join("svc.pid").exists(),
        "the command started without the lock"
    );
    Ok(())
}

/// A shim offered nothing, as by a supervisor from before the offer, keeps its earlier division
/// of work: it reports a plain start, and leaves the cleanup of a service that exits on its own to
/// its live supervisor.
#[test]
fn a_shim_offered_nothing_leaves_a_live_supervisors_cleanup_to_it() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let mut channel = channel_shim(
        directory.path(),
        &["sh", "-c", "exit 3"],
        &NOTE_CLEANUP,
        &[],
        false,
    )?;

    let started = channel.report()?;
    let exited = exit_status(&mut channel.shim.0, Duration::from_secs(30))?;

    assert_eq!(
        started,
        Report {
            tag: tag::STARTED,
            value: 0,
        }
    );
    assert_eq!(exited.code(), Some(3));
    // A shim runs a cleanup before it exits.
    assert!(
        !directory.path().join("cleanups").exists(),
        "the shim ran the live supervisor's cleanup"
    );
    Ok(())
}

/// A service that exits on its own has what it left running stopped before the cleanup, as a
/// stopped service has, and the shim reports how the cleanup ended once the supervisor ended its
/// requests.
#[test]
fn an_owning_shim_stops_what_a_service_leaves_before_the_cleanup() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    let channel = owning_shim(
        directory.path(),
        &["sh", "-c", "sleep 30 & echo $! > left.pid; exit 0"],
        &[
            "sh",
            "-c",
            "if kill -0 $(cat left.pid); then echo running; else echo gone; fi >> cleanups",
        ],
        &[],
    )?;

    let ended = channel.report()?;
    channel.end_requests()?;
    let cleaned = channel.report()?;
    let left = read_pid(
        &directory.path().join("left.pid"),
        Instant::now() + Duration::from_secs(1),
    )?;

    assert_eq!(ended.tag, tag::SERVICE_ENDED);
    assert_eq!(
        cleaned,
        Report {
            tag: tag::CLEANUP_EXITED,
            value: 0,
        }
    );
    assert_eq!(
        survivors_after(&[left], Duration::from_secs(1)),
        Vec::<i32>::new()
    );
    assert_eq!(
        std::fs::read_to_string(directory.path().join("cleanups"))?,
        "gone\n"
    );
    Ok(())
}

/// A shim whose command exits on its own kills what the command left in its process group, a
/// member that ignores the hangup included, and leaves alone what moved to a session of its own,
/// as the owner of a direct run does.
#[test]
fn a_shim_kills_what_its_command_leaves_in_its_group() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    // `perl` stands in for `setsid(1)`, which stock macOS lacks.
    let mut channel = channel_shim(
        directory.path(),
        &[
            "sh",
            "-c",
            indoc::indoc! {r#"
                trap '' HUP
                sleep 60 &
                echo $! > member.pid
                perl -MPOSIX -e 'POSIX::setsid(); open(my $f, ">", $ARGV[0]); print $f $$; close $f; exec "sleep", "60"' outsider.pid &
                while [ ! -s outsider.pid ]; do sleep 0.01; done
            "#},
        ],
        &[],
        &[],
        false,
    )?;

    let started = channel.report()?;
    let exited = exit_status(&mut channel.shim.0, Duration::from_secs(30));
    let deadline = Instant::now() + Duration::from_secs(1);
    let member = read_pid(&directory.path().join("member.pid"), deadline)?;
    let outsider = read_pid(&directory.path().join("outsider.pid"), deadline)?;
    let outsider_alive = alive(outsider);
    let survivors = survivors_after(&[member, outsider], Duration::from_secs(1));

    assert_eq!(started.tag, tag::STARTED);
    assert!(exited?.success());
    assert!(
        outsider_alive,
        "the kill reached beyond the command's group"
    );
    assert_eq!(
        survivors,
        [outsider],
        "the group's member outlived the command"
    );
    Ok(())
}

/// A service without a cleanup whose command exits on its own has what it left in its process
/// group killed, which the terminal's hangup does not end.
#[test]
fn a_service_that_exits_on_its_own_leaves_nothing_in_its_group() -> eyre::Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("micromux.yaml"),
        indoc::indoc! {r#"
            version: 1
            services:
              svc:
                command: ["sh", "-c", "trap '' HUP; sleep 300 & echo $! > left.pid; exit 0"]
        "#},
    )?;
    let mut supervisor = serve(Path::new(MICROMUX), directory.path())?;
    let pids = read_pids(directory.path(), &["left.pid"], &mut supervisor)?;

    let exited = common::micromux(directory.path())
        .args(["ctl", "wait", "svc", "--exit", "--timeout", "20s"])
        .current_dir(directory.path())
        .output();
    let survivors = survivors_after(&pids, Duration::from_secs(5));
    supervisor.kill()?;
    supervisor.wait()?;

    let exited = exited?;
    assert!(
        matches!(exited.status.code(), Some(0 | 3)),
        "{:?}: {}",
        exited.status,
        String::from_utf8_lossy(&exited.stderr)
    );
    assert_eq!(
        survivors,
        Vec::<i32>::new(),
        "the service's leftover survived it"
    );
    Ok(())
}
