//! Deterministic endpoint naming and runtime-dir resolution.
//!
//! The endpoint name is a fixed-length digest of the *canonical config path*, so the session and
//! the proxy derive the identical name from the same input and the common one-session-per-project
//! case needs no enumeration.

cfg_select! {
    unix => {
        mod unix;
        use unix as platform;

        pub use unix::coordination_dir;
        pub(crate) use unix::session_socket_hash;
    }
    _ => {
        mod unsupported;
        use unsupported as platform;
    }
}

use std::fmt;
use std::path::{Path, PathBuf};

/// A control endpoint, keyed by filesystem path / pipe name. The supported transports are a closed
/// set: no network transport, ever.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ControlEndpoint {
    /// A Unix domain socket (Unix/macOS).
    Unix(PathBuf),
    /// A Windows named pipe (M1-Windows; currently unsupported).
    WindowsNamedPipe(String),
}

impl fmt::Display for ControlEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix(path) => write!(f, "{}", path.display()),
            Self::WindowsNamedPipe(name) => f.write_str(name),
        }
    }
}

/// Preparation status for one plausible runtime directory.
#[derive(Debug, Clone)]
pub struct RuntimeDirStatus {
    /// Runtime directory path.
    pub path: PathBuf,
    /// Whether the directory was usable.
    pub usable: bool,
    /// Preparation error for unusable directories.
    pub error: Option<String>,
}

/// Extract the usable paths from runtime-dir preparation results.
#[must_use]
pub fn usable_runtime_dirs(statuses: &[RuntimeDirStatus]) -> Vec<PathBuf> {
    statuses
        .iter()
        .filter(|status| status.usable)
        .map(|status| status.path.clone())
        .collect()
}

/// Whether this build has a concrete control transport implementation.
#[must_use]
pub const fn transport_supported() -> bool {
    cfg!(unix)
}

/// A session config path in canonical form, the only input endpoint names are derived from.
///
/// The session binding an endpoint and every client re-deriving it must hash the exact same
/// bytes, or the two sides silently compute different socket names for the same project. A path
/// that reaches the config through a symlink diverges from its canonical form — macOS does this
/// for entire standard trees (`/tmp` and `/var` live under `/private`) — so raw user-supplied
/// paths are never acceptable input. Holding this type is proof the divergence was resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalConfigPath(PathBuf);

impl CanonicalConfigPath {
    /// Canonicalize `path` (which must exist) and wrap it.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when `path` does not exist or cannot be canonicalized.
    pub fn new(path: impl AsRef<Path>) -> std::io::Result<Self> {
        Ok(Self(std::fs::canonicalize(path)?))
    }

    /// Wrap a path that is already canonical (e.g. `tokio::fs::canonicalize` output).
    ///
    /// Crate-private on purpose: external callers must prove canonicalization through
    /// [`Self::new`], while in-crate async resolvers may trust their own canonicalize calls.
    pub(crate) fn from_canonicalized(path: PathBuf) -> Self {
        Self(path)
    }

    /// The canonical path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

impl std::ops::Deref for CanonicalConfigPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for CanonicalConfigPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

/// The deterministic short digest of a canonical config path. Fixed length keeps the macOS
/// `sun_path` budget under control.
#[must_use]
pub fn endpoint_hash(config_path: &CanonicalConfigPath) -> String {
    hash_path(config_path.as_path())
}

/// Raw digest of an arbitrary path's bytes. Crate-private: the typed [`endpoint_hash`] is the
/// public entrypoint, so endpoint names are only ever derived from canonical config paths.
pub(crate) fn hash_path(path: &Path) -> String {
    micromux::session::config_path_key(path)
}

/// Resolve the per-user runtime directory for micromux endpoints, creating it with restrictive
/// permissions. Returns `None` when no directory can be resolved (control plane disabled).
#[must_use]
pub fn runtime_dir() -> Option<PathBuf> {
    for path in runtime_dir_candidates() {
        match platform::ensure_private_dir(&path) {
            Ok(()) => return Some(path),
            Err(err) => {
                tracing::warn!(?err, dir = %path.display(), "failed to prepare runtime dir");
            }
        }
    }
    None
}

/// Report every plausible runtime directory and whether it is currently usable.
#[must_use]
pub fn runtime_dir_statuses() -> Vec<RuntimeDirStatus> {
    runtime_dir_candidates()
        .into_iter()
        .map(|path| match platform::ensure_private_dir(&path) {
            Ok(()) => RuntimeDirStatus {
                path,
                usable: true,
                error: None,
            },
            Err(err) => RuntimeDirStatus {
                path,
                usable: false,
                error: Some(err.to_string()),
            },
        })
        .collect()
}

fn runtime_dir_candidates() -> Vec<PathBuf> {
    // An isolated setup finds only its own sessions.
    if let Some(state) = micromux::state_directory_override() {
        return vec![runtime_dir_in(&state)];
    }
    let mut candidates = Vec::new();

    if let Some(directory) = micromux::project_dir()
        .and_then(|directories| directories.runtime_dir().map(Path::to_path_buf))
    {
        push_unique(&mut candidates, directory);
    }

    for directory in platform::session_runtime_dirs() {
        push_unique(&mut candidates, directory);
    }

    push_unique(&mut candidates, platform::per_user_fallback_dir());
    candidates
}

fn push_unique(candidates: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !candidates.iter().any(|existing| existing == &candidate) {
        candidates.push(candidate);
    }
}

/// The runtime directory of an isolated setup in `state_directory`, which holds its sessions'
/// control sockets.
///
/// micromux creates it and makes it private, which leaves the permissions of the state directory
/// itself alone.
#[must_use]
pub fn runtime_dir_in(state_directory: &Path) -> PathBuf {
    state_directory.join("run")
}

/// The coordination directory of an isolated setup in `state_directory`, which holds its session
/// locks and its shared proxy's socket and lock.
///
/// It is separate from [`runtime_dir_in`], so the runtime directory holds only control sockets.
#[must_use]
pub fn coordination_dir_in(state_directory: &Path) -> PathBuf {
    state_directory.join("coordination")
}

/// Length of an [`endpoint_hash`], in lowercase hex digits.
const ENDPOINT_HASH_LEN: usize = 16;

/// Whether `value` has the shape of an [`endpoint_hash`].
pub(crate) fn is_endpoint_hash(value: &str) -> bool {
    value.len() == ENDPOINT_HASH_LEN
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Build a control endpoint from a known endpoint hash within `runtime_dir`.
#[must_use]
pub fn endpoint_from_hash(runtime_dir: &Path, hash: &str) -> ControlEndpoint {
    platform::endpoint_from_hash(runtime_dir, hash)
}

/// Compute the control endpoint for a session's canonical config path within `runtime_dir`.
#[must_use]
pub fn endpoint_for(runtime_dir: &Path, config_path: &CanonicalConfigPath) -> ControlEndpoint {
    endpoint_from_hash(runtime_dir, &endpoint_hash(config_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn endpoint_hash_is_deterministic_and_fixed_length() {
        let a = hash_path(Path::new("/home/user/project/micromux.yaml"));
        let b = hash_path(Path::new("/home/user/project/micromux.yaml"));
        let c = hash_path(Path::new("/home/user/other/micromux.yaml"));
        assert_eq!(a, b);
        assert_eq!(a, "3f98f83e6e2c8d23");
        assert_eq!(a.len(), 16);
        assert_ne!(a, c);
    }
}
