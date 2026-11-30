//! Running a command in the session's environment on Unix, by replacing this process.

use std::collections::BTreeMap;
use std::ffi::OsString;

use super::EXEC_FAILED;

/// Execs `command` with `variables` layered over the inherited environment.
///
/// Every descriptor micromux opened is close-on-exec, and the runtime's threads end with the
/// exec, so the command inherits only the caller's stdio and process group.
pub(super) fn replace_process(
    command: &[OsString],
    variables: BTreeMap<String, String>,
) -> crate::Error {
    use std::os::unix::process::CommandExt as _;

    /// Exit code when the command exists but cannot run, as a shell reports it.
    const CANNOT_RUN: i32 = 126;
    /// Exit code when the command is not found, as a shell reports it.
    const NOT_FOUND: i32 = 127;

    let Some((program, args)) = command.split_first() else {
        eprintln!("micromux: no command to run");
        return crate::Error::Exit(EXEC_FAILED);
    };
    let err = std::process::Command::new(program)
        .args(args)
        .envs(variables)
        .exec();
    eprintln!(
        "micromux: cannot run `{}`: {err}",
        program.to_string_lossy()
    );
    crate::Error::Exit(if err.kind() == std::io::ErrorKind::NotFound {
        NOT_FOUND
    } else {
        CANNOT_RUN
    })
}
