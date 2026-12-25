//! Printing a command's result to stdout.

use std::io::{ErrorKind, StdoutLock, Write as _};

/// Has `write` print to stdout.
///
/// # Errors
///
/// Returns the error of `write`, or that of flushing what it wrote.
pub(crate) fn print(
    write: impl FnOnce(&mut StdoutLock<'_>) -> Result<(), crate::Error>,
) -> Result<(), crate::Error> {
    let mut stdout = std::io::stdout().lock();
    match write(&mut stdout).and_then(|()| Ok(stdout.flush()?)) {
        // A reader such as `head` that stops early is not a failure of ours.
        Err(crate::Error::Io(err)) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}
