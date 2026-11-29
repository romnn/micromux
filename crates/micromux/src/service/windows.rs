//! A service's working directory on Windows, which spawns reach by its path alone.

use std::io;
use std::path::Path;

use super::SpawnWorkingDirectory;

/// Holds nothing: Windows offers no descriptor-backed path to spawn in.
#[derive(Debug, Clone)]
pub(super) struct Anchor;

impl Anchor {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        super::ensure_directory(&std::fs::metadata(path)?)?;
        Ok(Self)
    }

    /// Returns the configured path, which is all a spawn can name here.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "only the Unix anchor resolution can fail; the fallible signature is shared \
                  across platforms"
    )]
    pub(super) fn spawn_directory(&self, configured: &Path) -> io::Result<SpawnWorkingDirectory> {
        Ok(SpawnWorkingDirectory {
            path: configured.to_path_buf(),
            real_path: configured.to_path_buf(),
            anchor: self.clone(),
        })
    }
}
