//! The Windows side of a session's files: the per-user state directory and its writes.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

/// The bytes a session hashes to identify `path`: its lossy UTF-8 form.
pub(super) fn path_bytes(path: &Path) -> Cow<'_, [u8]> {
    Cow::Owned(path.to_string_lossy().into_owned().into_bytes())
}

/// The errors a bind reports when the host has no usable IPv6: WSAEAFNOSUPPORT and
/// WSAEPROTONOSUPPORT.
pub(super) const IPV6_UNSUPPORTED_ERRORS: [i32; 2] = [10047, 10043];

/// Does nothing: Windows makes a rename durable without syncing its directory.
#[expect(
    clippy::unnecessary_wraps,
    reason = "syncing a Unix directory is fallible; one signature keeps the caller portable"
)]
pub(super) fn sync_directory(_directory: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The name of the unit tests' own state directory.
pub(super) fn test_state_directory_name() -> String {
    "micromux-test-state".to_string()
}

pub(super) fn default_state_directory() -> Option<PathBuf> {
    crate::project_dir().map(|directories| directories.data_local_dir().to_path_buf())
}

/// Creates `directory` and its missing parents.
pub(crate) fn create_private_dir(directory: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(directory)
}
