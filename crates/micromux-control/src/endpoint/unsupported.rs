//! Endpoint names and directories on platforms without a control transport.
//!
//! The names follow the Windows named pipes a transport there would use.

use std::path::{Path, PathBuf};

use super::ControlEndpoint;

pub(super) fn session_runtime_dirs() -> Vec<PathBuf> {
    Vec::new()
}

pub(super) fn per_user_fallback_dir() -> PathBuf {
    std::env::temp_dir().join("micromux")
}

pub(super) fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

pub(super) fn endpoint_from_hash(_runtime_dir: &Path, hash: &str) -> ControlEndpoint {
    ControlEndpoint::WindowsNamedPipe(format!(r"\\.\pipe\micromux-{hash}"))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use similar_asserts::assert_eq;

    use super::super::{ControlEndpoint, endpoint_from_hash, hash_path, transport_supported};

    #[test]
    fn non_unix_endpoints_are_named_pipes_and_transport_is_unsupported() {
        let hash = hash_path(Path::new("C:/project/micromux.yaml"));
        let endpoint = endpoint_from_hash(Path::new("ignored"), &hash);

        assert_eq!(
            endpoint,
            ControlEndpoint::WindowsNamedPipe(format!(r"\\.\pipe\micromux-{hash}"))
        );
        assert!(!transport_supported());
    }
}
