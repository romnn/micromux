//! Running a command in the session's environment, which needs Unix to replace this process.

use std::collections::BTreeMap;
use std::ffi::OsString;

use super::EXEC_FAILED;

pub(super) fn replace_process(
    _command: &[OsString],
    _variables: BTreeMap<String, String>,
) -> crate::Error {
    eprintln!("micromux: `micromux exec` is not supported on this platform");
    crate::Error::Exit(EXEC_FAILED)
}
