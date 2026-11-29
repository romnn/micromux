use std::ffi::OsStr;
use std::process::Command;

pub(super) fn command(program: &OsStr) -> Command {
    Command::new(program)
}
