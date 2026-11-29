//! The Unix side of a session's files: the per-user state directory and its private, durable
//! writes.

use std::borrow::Cow;
use std::fs::File;
use std::path::{Path, PathBuf};

/// The bytes a session hashes to identify `path`: its raw bytes.
pub(super) fn path_bytes(path: &Path) -> Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt as _;

    Cow::Borrowed(path.as_os_str().as_bytes())
}

/// The errors a bind reports when the host has no usable IPv6.
pub(super) const IPV6_UNSUPPORTED_ERRORS: [i32; 2] = [
    nix::errno::Errno::EAFNOSUPPORT as i32,
    nix::errno::Errno::EPROTONOSUPPORT as i32,
];

/// Makes a rename inside `directory` durable.
pub(super) fn sync_directory(directory: &Path) -> std::io::Result<()> {
    File::open(directory)?.sync_all()
}

/// The name of the unit tests' own state directory, which is per user.
pub(super) fn test_state_directory_name() -> String {
    format!("micromux-test-state-{}", nix::unistd::Uid::current())
}

pub(super) fn default_state_directory() -> Option<PathBuf> {
    let user = nix::unistd::User::from_uid(nix::unistd::Uid::current())
        .ok()
        .flatten()?;
    Some(if cfg!(target_os = "macos") {
        user.dir
            .join("Library/Application Support/com.romnn.micromux")
    } else {
        user.dir.join(".local/state/micromux")
    })
}

/// Creates `directory` and its missing parents, readable by the current user only.
pub(crate) fn create_private_dir(directory: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
}
