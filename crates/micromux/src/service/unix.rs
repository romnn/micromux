//! Anchoring a service's working directory on Unix with an open descriptor, so every spawn runs
//! in the directory that passed validation even after its path is replaced.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::SpawnWorkingDirectory;

/// The open directory a service's spawns run in.
#[derive(Debug, Clone)]
pub(super) struct Anchor(Arc<File>);

impl Anchor {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let anchor = File::open(path)?;
        super::ensure_directory(&anchor.metadata()?)?;
        Ok(Self(Arc::new(anchor)))
    }

    /// Returns a path that names the anchored directory itself, whatever its configured path
    /// names now.
    pub(super) fn spawn_directory(&self, _configured: &Path) -> io::Result<SpawnWorkingDirectory> {
        let SpawnPaths { path, real_path } = spawn_paths(&self.0)?;
        Ok(SpawnWorkingDirectory {
            path,
            real_path,
            anchor: self.clone(),
        })
    }
}

/// Where a spawn finds the anchored directory, see [`SpawnWorkingDirectory`].
struct SpawnPaths {
    path: PathBuf,
    real_path: PathBuf,
}

cfg_select! {
    target_vendor = "apple" => {
        fn spawn_paths(anchor: &File) -> io::Result<SpawnPaths> {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt as _;

            // macOS exposes `/dev/fd/N` as the directory itself but does not allow path
            // traversal below it, so recover the anchored vnode's current path.
            let path = rustix::fs::getpath(anchor)?;
            let path = PathBuf::from(OsString::from_vec(path.into_bytes()));
            // macOS already spawns from the real path.
            Ok(SpawnPaths {
                real_path: path.clone(),
                path,
            })
        }
    }
    target_os = "linux" => {
        fn spawn_paths(anchor: &File) -> io::Result<SpawnPaths> {
            use std::os::fd::AsRawFd as _;

            let path = Path::new("/proc/self/fd").join(anchor.as_raw_fd().to_string());
            // Linux spawns from the descriptor path, so read back where the directory really is
            // for the program paths a PTY child resolves without it.
            let real_path = std::fs::read_link(&path)?;
            Ok(SpawnPaths { path, real_path })
        }
    }
    _ => {
        fn spawn_paths(anchor: &File) -> io::Result<SpawnPaths> {
            use std::os::fd::AsRawFd as _;

            let path = Path::new("/dev/fd").join(anchor.as_raw_fd().to_string());
            // Other Unix systems offer no portable way to read the real path back.
            Ok(SpawnPaths {
                real_path: path.clone(),
                path,
            })
        }
    }
}
