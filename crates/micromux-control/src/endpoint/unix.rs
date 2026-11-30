//! Unix domain socket endpoints and the private per-user directories that hold them.

use std::path::{Path, PathBuf};

use super::{ControlEndpoint, coordination_dir_in, is_endpoint_hash};

/// The runtime directories the user's login session provides: `$XDG_RUNTIME_DIR`, then on Linux
/// systemd's per-user directory, which exists even where the variable is unset.
pub(super) fn session_runtime_dirs() -> Vec<PathBuf> {
    let systemd = if cfg!(target_os = "linux") {
        systemd_runtime_directory(Path::new("/run/user"), nix::unistd::Uid::current())
    } else {
        None
    };
    xdg_runtime_directory().into_iter().chain(systemd).collect()
}

pub(super) fn per_user_fallback_dir() -> PathBuf {
    let uid = nix::unistd::Uid::current();
    std::env::temp_dir().join(format!("micromux-{uid}"))
}

/// The fixed, private per-user directory for files every micromux process of the user must agree
/// on, such as session locks and the shared proxy's socket.
///
/// It deliberately ignores `$TMPDIR` and `$XDG_RUNTIME_DIR`, which differ between shells, agents,
/// and services of the same user, and stays short enough for socket paths on macOS.
/// [`micromux::STATE_DIR_VARIABLE`] replaces it explicitly (see [`coordination_dir_in`]), so a
/// test or an isolated setup never joins the user's real sessions or shared proxy.
///
/// # Errors
///
/// Returns an error when the directory cannot be created, is not a directory, or is owned by
/// another user.
pub fn coordination_dir() -> std::io::Result<PathBuf> {
    let directory = micromux::state_directory_override().map_or_else(
        || {
            let uid = nix::unistd::Uid::current();
            Path::new("/tmp").join(format!("micromux-{uid}"))
        },
        |state| coordination_dir_in(&state),
    );
    ensure_private_dir(&directory)?;
    Ok(directory)
}

fn xdg_runtime_directory() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").and_then(|directory| {
        if directory.is_empty() {
            None
        } else {
            Some(PathBuf::from(directory).join("micromux"))
        }
    })
}

fn systemd_runtime_directory(base: &Path, user_identifier: nix::unistd::Uid) -> Option<PathBuf> {
    let user_runtime_directory = base.join(user_identifier.as_raw().to_string());
    user_runtime_directory
        .is_dir()
        .then(|| user_runtime_directory.join("micromux"))
}

pub(super) fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    use nix::fcntl::{OFlag, open};
    use nix::sys::stat::{Mode, SFlag, fchmod, fstat};
    use std::os::unix::fs::DirBuilderExt;

    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;

    let fd = open(
        dir,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(nix_to_io)?;
    let metadata = fstat(&fd).map_err(nix_to_io)?;
    if !SFlag::from_bits_truncate(metadata.st_mode).contains(SFlag::S_IFDIR) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "runtime dir path is not a directory",
        ));
    }
    if metadata.st_uid != nix::unistd::Uid::current().as_raw() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "runtime dir is not owned by the current user",
        ));
    }

    // `recursive` does not re-apply the mode to a pre-existing dir; the directory mode is what gates
    // `connect`, so set it defensively.
    if metadata.st_mode & 0o777 != 0o700 {
        fchmod(&fd, Mode::from_bits_truncate(0o700)).map_err(nix_to_io)?;
    }
    Ok(())
}

fn nix_to_io(err: nix::errno::Errno) -> std::io::Error {
    std::io::Error::from_raw_os_error(err as i32)
}

/// The endpoint hash a session's socket at `path` is named after, or `None` for any other file.
///
/// A runtime directory can hold other sockets, such as the shared proxy's when it doubles as the
/// coordination directory, so discovery only takes files named `<endpoint hash>.sock` for
/// sessions.
pub(crate) fn session_socket_hash(path: &Path) -> Option<&str> {
    let hash = path.file_name()?.to_str()?.strip_suffix(".sock")?;
    is_endpoint_hash(hash).then_some(hash)
}

pub(super) fn endpoint_from_hash(runtime_dir: &Path, hash: &str) -> ControlEndpoint {
    ControlEndpoint::Unix(runtime_dir.join(format!("{hash}.sock")))
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::{Path, PathBuf};

    use color_eyre::eyre;
    use similar_asserts::assert_eq;

    use super::super::{
        CanonicalConfigPath, ControlEndpoint, endpoint_for, endpoint_from_hash, endpoint_hash,
        hash_path,
    };
    use super::{
        ensure_private_dir, per_user_fallback_dir, session_socket_hash, systemd_runtime_directory,
    };

    /// Only sockets named after an endpoint hash count as sessions, so the proxy's socket and any
    /// other file sharing the directory are never probed.
    #[test]
    fn only_endpoint_hash_sockets_are_session_sockets() -> eyre::Result<()> {
        let directory = Path::new("/run/micromux");
        let config = CanonicalConfigPath(PathBuf::from("/home/user/project/micromux.yaml"));
        let ControlEndpoint::Unix(session) = endpoint_for(directory, &config) else {
            eyre::bail!("expected a Unix socket endpoint");
        };
        assert_eq!(
            session_socket_hash(&session),
            Some(endpoint_hash(&config).as_str())
        );

        for other in [
            "proxy.sock",
            "garbage.sock",
            "3F98F83E6E2C8D23.sock",
            "3f98f83e6e2c8d2.sock",
            "3f98f83e6e2c8d233.sock",
            "3f98f83e6e2c8d23.lock",
            "3f98f83e6e2c8d23.session.lock",
        ] {
            assert_eq!(session_socket_hash(&directory.join(other)), None, "{other}");
        }
        Ok(())
    }

    /// The invariant [`CanonicalConfigPath`] exists to enforce: a config reached through a
    /// symlink and through its real path must derive the identical endpoint.
    #[test]
    fn symlinked_and_real_config_paths_derive_the_same_endpoint() -> eyre::Result<()> {
        let root = tempfile::tempdir()?;
        let project = root.path().join("project");
        std::fs::create_dir(&project)?;
        let config = project.join("micromux.yaml");
        std::fs::write(
            &config,
            indoc::indoc! {"
                version: 1
                services: {}
            "},
        )?;
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&project, &alias)?;

        let through_real = CanonicalConfigPath::new(&config)?;
        let through_alias = CanonicalConfigPath::new(alias.join("micromux.yaml"))?;

        assert_eq!(through_real, through_alias);
        assert_eq!(
            endpoint_for(root.path(), &through_real),
            endpoint_for(root.path(), &through_alias)
        );
        Ok(())
    }

    #[test]
    fn per_user_fallback_socket_path_fits_the_darwin_sun_path_budget() -> eyre::Result<()> {
        use std::os::unix::ffi::OsStrExt;

        // macOS has the tightest `sockaddr_un` budget of the supported platforms: `sun_path` is
        // 104 bytes including the NUL terminator. The whole endpoint design (fixed 16-hex hash,
        // short per-user runtime dirs) exists to stay under it, so a regression here — a longer
        // hash, a longer dir name — must fail on every platform, not only once macOS CI runs.
        const DARWIN_SUN_PATH_LEN: usize = 104;
        // The observed shape of a real macOS per-user temp dir (`$TMPDIR`), the longest runtime
        // dir base among the supported platforms.
        let representative_macos_tmp =
            Path::new("/var/folders/8j/sfr9qqcj73j4p6nhwcfpr0th0000gn/T");

        // Worst-case the variable part of the production fallback dir name: the largest uid.
        let uid = nix::unistd::Uid::current().to_string();
        let fallback_name = per_user_fallback_dir()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| eyre::eyre!("fallback runtime dir has no final component"))?;
        assert!(
            fallback_name.contains(&uid),
            "fallback dir name {fallback_name:?} no longer embeds the uid; update this test"
        );
        let worst_case_name = fallback_name.replace(&uid, &u32::MAX.to_string());

        let worst_case_dir = representative_macos_tmp.join(worst_case_name);
        let hash = hash_path(Path::new("/any/project/micromux.yaml"));
        let ControlEndpoint::Unix(socket_path) = endpoint_from_hash(&worst_case_dir, &hash) else {
            eyre::bail!("a unix build must derive unix socket endpoints");
        };

        let len = socket_path.as_os_str().as_bytes().len();
        assert!(
            len < DARWIN_SUN_PATH_LEN,
            "worst-case fallback socket path is {len} bytes, over the {DARWIN_SUN_PATH_LEN}-byte \
             macOS sun_path budget: {}",
            socket_path.display()
        );
        Ok(())
    }

    #[test]
    fn endpoint_hash_uses_raw_unix_path_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let first = PathBuf::from(OsString::from_vec(b"/tmp/micromux-\xff.yaml".to_vec()));
        let second = PathBuf::from(OsString::from_vec(b"/tmp/micromux-\xfe.yaml".to_vec()));

        assert_ne!(hash_path(&first), hash_path(&second));
    }

    #[test]
    fn ensure_private_dir_rejects_symlink_leaf() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::Builder::new()
            .prefix("micromux-control-symlink-test-")
            .tempdir()?;

        let target = root.path().join("target");
        std::fs::create_dir_all(&target)?;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&target, &link)?;

        let err = ensure_private_dir(&link).expect_err("symlink leaf must be rejected");
        assert!(is_symlink_leaf_error(&err));
        assert_eq!(
            std::fs::metadata(&target)?.permissions().mode() & 0o777,
            0o755,
            "the symlink target must not be chmodded"
        );
        Ok(())
    }

    #[test]
    fn inferred_systemd_runtime_directory_matches_project_runtime_shape() -> io::Result<()> {
        let root = tempfile::Builder::new()
            .prefix("micromux-control-endpoint-test-")
            .tempdir()?;

        let user_identifier = nix::unistd::Uid::from_raw(4242);
        assert_eq!(
            systemd_runtime_directory(root.path(), user_identifier),
            None
        );

        let user_runtime_directory = root.path().join("4242");
        std::fs::create_dir_all(&user_runtime_directory)?;
        assert_eq!(
            systemd_runtime_directory(root.path(), user_identifier),
            Some(user_runtime_directory.join("micromux"))
        );

        Ok(())
    }

    fn is_symlink_leaf_error(err: &std::io::Error) -> bool {
        matches!(
            err.kind(),
            std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotADirectory
        ) || err.raw_os_error() == Some(nix::errno::Errno::ELOOP as i32)
    }
}
