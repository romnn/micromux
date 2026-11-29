use crate::session::SessionEnvironment;
use crate::{
    config::{self},
    diagnostics::{Span, ToDiagnostics},
    env,
    model::LogRetention,
    scheduler::ServiceID,
    spec::{DependencySpec, HealthcheckSpec, ServiceOrigin, ServiceSpec},
    structured_log::LogDisplay,
};
use codespan_reporting::diagnostic::{Diagnostic, Label};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;

/// Errors from materializing a runnable service definition.
///
/// Every variant names its service, or the session-wide `env_file` that every service loads,
/// and carries the span of the configured value, so the CLI and `validate_config` can point at
/// the source while the config-reload path, which reports through a single rendered line, still
/// gets a self-contained message.
/// Messages include their cause for that same reason.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A configured value references a variable that cannot be substituted.
    #[error("cannot resolve {site} of service `{service}`: {source}")]
    Interpolation {
        /// Service the value belongs to.
        service: ServiceID,
        /// Which configured value failed.
        site: Site,
        /// Span of the value in the config file.
        span: Span,
        /// The failing reference.
        #[source]
        source: env::InterpolationError,
    },
    /// An environment file could not be read or parsed.
    #[error("cannot load env_file[{index}] of service `{service}`: {source}")]
    EnvFile {
        /// Service the file belongs to.
        service: ServiceID,
        /// Position of the entry in the `env_file` list.
        index: usize,
        /// Span of the entry's path in the config file.
        span: Span,
        /// Underlying read or parse error, which names the resolved path.
        #[source]
        source: env::Error,
    },
    /// An advertised port is not a valid TCP/UDP port number.
    #[error("invalid port `{port}` in ports[{index}] of service `{service}`: {source}")]
    InvalidPort {
        /// Service the port belongs to.
        service: ServiceID,
        /// Position of the entry in the `ports` list.
        index: usize,
        /// Span of the entry in the config file.
        span: Span,
        /// Expanded port value.
        port: String,
        /// Underlying integer parse error.
        #[source]
        source: std::num::ParseIntError,
    },
    /// A path or value of the session-wide `env_file` references a variable that cannot be
    /// substituted.
    #[error("cannot resolve {site}: {source}")]
    SessionInterpolation {
        /// Which value failed.
        site: SessionSite,
        /// Span of the entry's path in the config file.
        span: Span,
        /// The failing reference.
        #[source]
        source: env::InterpolationError,
    },
    /// A file of the session-wide `env_file` could not be read or parsed.
    #[error("cannot load top-level env_file[{index}]: {source}")]
    SessionEnvFile {
        /// Position of the entry in the top-level `env_file` list.
        index: usize,
        /// Span of the entry's path in the config file.
        span: Span,
        /// Underlying read or parse error, which names the resolved path.
        #[source]
        source: env::Error,
    },
    /// The configured working directory could not be opened or is not a directory.
    #[error("cannot use working_dir of service `{service}`: {source}")]
    WorkingDirectory {
        /// Service the directory belongs to.
        service: ServiceID,
        /// Span of the `working_dir` value in the config file.
        span: Span,
        /// Underlying filesystem error, which names the resolved path.
        #[source]
        source: WorkingDirectoryError,
    },
    /// The config directory, where a service without its own `working_dir` runs, could not be
    /// opened.
    #[error("cannot run service `{service}` in the config directory: {source}")]
    ConfigDirectory {
        /// Service that runs in the config directory.
        service: ServiceID,
        /// Span of the service's name in the config file.
        span: Span,
        /// Underlying filesystem error, which names the config directory.
        #[source]
        source: WorkingDirectoryError,
    },
}

/// A working directory could not be opened or is not a directory.
#[derive(Debug, thiserror::Error)]
#[error("failed to access working directory {}: {source}", path.display())]
pub struct WorkingDirectoryError {
    /// Resolved working-directory path.
    pub path: PathBuf,
    /// Underlying filesystem error.
    #[source]
    pub source: std::io::Error,
}

/// The configured value an interpolation error refers to.
///
/// Displays as the path of the value under its service, such as `ports[1]` or
/// `env_file[0].path`, so a message can name the exact key an author has to change.
/// Argv indexes count elements after the command was split and any `CMD-SHELL` prefix
/// lowered, which is why the span, not the index, is what locates a string-form command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Site {
    /// The `working_dir` value.
    WorkingDir,
    /// The path of the `env_file` entry at `index`.
    EnvFilePath {
        /// Position in the `env_file` list.
        index: usize,
    },
    /// The value of `key` inside the loaded `env_file` entry at `index`.
    EnvFileValue {
        /// Position in the `env_file` list.
        index: usize,
        /// Resolved path of the file.
        path: Box<Path>,
        /// Dotenv key whose value failed.
        key: String,
    },

    /// The `environment` entry for `key`.
    Environment {
        /// Environment key.
        key: String,
    },
    /// The `ports` entry at `index`.
    Port {
        /// Position in the `ports` list.
        index: usize,
    },
    /// The argv element of `command` at `index`.
    Command {
        /// Position in the split command.
        index: usize,
        /// Whether the program is a shell, so the text is a script the shell expands again.
        shell: bool,
    },
    /// The argv element of `healthcheck.test` at `index`.
    HealthcheckTest {
        /// Position in the split probe command.
        index: usize,
        /// Whether the program is a shell, so the text is a script the shell expands again.
        shell: bool,
    },
    /// The argv element of `cleanup.command` at `index`.
    CleanupCommand {
        /// Position in the split cleanup command.
        index: usize,
        /// Whether the program is a shell, so the text is a script the shell expands again.
        shell: bool,
    },
}

impl std::fmt::Display for Site {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WorkingDir => f.write_str("working_dir"),
            Self::EnvFilePath { index } => write!(f, "env_file[{index}].path"),
            Self::EnvFileValue { index, path, key } => {
                write!(f, "key `{key}` in env_file[{index}] ({})", path.display())
            }

            Self::Environment { key } => write!(f, "environment.{key}"),
            Self::Port { index } => write!(f, "ports[{index}]"),
            Self::Command { index, .. } => write!(f, "command[{index}]"),
            Self::HealthcheckTest { index, .. } => write!(f, "healthcheck.test[{index}]"),
            Self::CleanupCommand { index, .. } => write!(f, "cleanup.command[{index}]"),
        }
    }
}

/// The value of the session-wide `env_file` an interpolation error refers to.
///
/// Displays like a [`Site`], under the top-level list's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionSite {
    /// The path of the top-level `env_file` entry at `index`.
    EnvFilePath {
        /// Position in the top-level `env_file` list.
        index: usize,
    },
    /// The value of `key` inside the loaded top-level `env_file` entry at `index`.
    EnvFileValue {
        /// Position in the top-level `env_file` list.
        index: usize,
        /// Resolved path of the file.
        path: Box<Path>,
        /// Dotenv key whose value failed.
        key: String,
    },
}

impl std::fmt::Display for SessionSite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EnvFilePath { index } => write!(f, "top-level env_file[{index}].path"),
            Self::EnvFileValue { index, path, key } => write!(
                f,
                "key `{key}` in top-level env_file[{index}] ({})",
                path.display()
            ),
        }
    }
}

/// An `optional` env file that was not loaded, and why.
///
/// Reported as a note so an author whose variable "is in an env file" can see that the file
/// never took part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedEnvFile {
    /// Service the entry belongs to, or `None` for the session-wide `env_file`.
    pub service: Option<ServiceID>,
    /// Position of the entry in its `env_file` list.
    pub index: usize,
    /// Span of the entry's path in the config file.
    pub span: Span,
    /// Why the file was skipped.
    pub reason: SkipReason,
}

/// Why an `optional` env file was skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// The path references a variable that is not set.
    UnsetVariable {
        /// Name of the unset variable.
        variable: String,
    },
    /// Nothing exists at the resolved path, or it is not a regular file.
    NotAFile {
        /// Resolved path.
        path: PathBuf,
    },
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsetVariable { variable } => write!(f, "variable `{variable}` is not set"),
            Self::NotAFile { path } => write!(f, "no file at {}", path.display()),
        }
    }
}

impl std::fmt::Display for SkippedEnvFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            service,
            index,
            reason,
            ..
        } = self;
        match service {
            Some(service) => write!(
                f,
                "optional env_file[{index}] of service `{service}` skipped: {reason}"
            ),
            None => write!(f, "optional top-level env_file[{index}] skipped: {reason}"),
        }
    }
}

impl ToDiagnostics for SkippedEnvFile {
    fn to_diagnostics<F: Copy + PartialEq>(&self, file_id: F) -> Vec<Diagnostic<F>> {
        vec![
            Diagnostic::note()
                .with_message(self.to_string())
                .with_labels(vec![
                    Label::primary(file_id, self.span.clone()).with_message("skipped"),
                ]),
        ]
    }
}

/// Programs whose first argument after `-c` is a script the shell expands again at run time.
const SHELL_PROGRAMS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "fish", "cmd.exe", "cmd"];

fn is_shell_program(program: &str) -> bool {
    let name = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    SHELL_PROGRAMS
        .iter()
        .any(|shell| shell.eq_ignore_ascii_case(name))
}

/// The reference forms, for an author whose reference is malformed.
const REFERENCE_SYNTAX: &str = "supported references are `$VAR`, `${VAR}`, `${VAR:-default}`, \
                                and `${VAR-default}`; write `$$VAR` or `$${VAR}` to keep one \
                                literal";

/// What the author can do about an `env_file` path that references the unset `variable`.
fn env_file_path_help(variable: &str) -> String {
    format!(
        "set `{variable}` in the environment micromux runs in, write `${{{variable}:-<path>}}` \
         to fall back to a default, or add `optional: true` to skip this file on machines where \
         `{variable}` is unset"
    )
}

/// What the author can do about an `env_file` value that references the unset `variable`.
fn env_file_value_help(variable: &str) -> String {
    format!(
        "define `{variable}` on an earlier line, in an earlier env_file, or in the environment \
         micromux runs in; write `${{{variable}:-<default>}}`, or single-quote the value to keep \
         it literal"
    )
}

impl Error {
    /// What the author can do about an interpolation failure in the session-wide `env_file`.
    fn session_interpolation_help(site: &SessionSite, source: &env::InterpolationError) -> String {
        let env::InterpolationError::Unset { variable } = source else {
            return REFERENCE_SYNTAX.to_string();
        };
        match site {
            SessionSite::EnvFilePath { .. } => env_file_path_help(variable),
            SessionSite::EnvFileValue { .. } => env_file_value_help(variable),
        }
    }

    /// What the author can do about an interpolation failure at `site`.
    fn interpolation_help(site: &Site, source: &env::InterpolationError) -> String {
        let syntax = REFERENCE_SYNTAX;
        let env::InterpolationError::Unset { variable } = source else {
            return match site {
                Site::Command { .. }
                | Site::HealthcheckTest { .. }
                | Site::CleanupCommand { .. } => format!(
                    "{syntax}; arguments are split before substitution, so quote a default \
                     that contains spaces: \"${{VAR:-two words}}\""
                ),
                _ => syntax.to_string(),
            };
        };
        match site {
            Site::WorkingDir => format!(
                "set `{variable}` in the environment micromux runs in, or write \
                 `${{{variable}:-<path>}}` to fall back to a default; paths only see that \
                 environment because they are resolved before any env_file is loaded"
            ),
            Site::EnvFilePath { .. } => env_file_path_help(variable),
            Site::EnvFileValue { .. } => env_file_value_help(variable),
            Site::Environment { .. } => format!(
                "set `{variable}` in the environment micromux runs in, in an `env_file`, or \
                 above this entry under `environment:` (entries resolve top to bottom), or \
                 write `${{{variable}:-<default>}}` to fall back to a default"
            ),
            Site::Port { .. } => format!(
                "set `{variable}` in the environment micromux runs in, in an `env_file`, or \
                 under `environment:`, or write `${{{variable}:-<default>}}` to fall back to a \
                 default"
            ),
            // A shell script is where a name the shell defines itself is the likely cause, so
            // the literal escape comes first there and last everywhere else.
            Site::Command { shell: true, .. }
            | Site::HealthcheckTest { shell: true, .. }
            | Site::CleanupCommand { shell: true, .. } => {
                format!(
                    "write `$${variable}` to pass a literal `${variable}` through to the shell \
                     (for a variable the script defines itself), set `{variable}` in the \
                     environment micromux runs in, in an `env_file`, or under `environment:`, \
                     or write `${{{variable}:-<default>}}` to fall back to a default"
                )
            }
            Site::Command { shell: false, .. }
            | Site::HealthcheckTest { shell: false, .. }
            | Site::CleanupCommand { shell: false, .. } => {
                format!(
                    "set `{variable}` in the environment micromux runs in, in an `env_file`, or \
                     under `environment:`, write `${{{variable}:-<default>}}` to fall back to a \
                     default, or `$${variable}` to pass a literal `${variable}` through to the \
                     process"
                )
            }
        }
    }
}

impl ToDiagnostics for Error {
    fn to_diagnostics<F: Copy + PartialEq>(&self, file_id: F) -> Vec<Diagnostic<F>> {
        // The message already carries the cause, so the label under the caret names the site.
        // That matters for a string-form command, whose span covers the whole string rather
        // than the one argument that failed.
        let (span, label, notes) = match self {
            Self::Interpolation {
                site, span, source, ..
            } => (
                span,
                site.to_string(),
                vec![Self::interpolation_help(site, source)],
            ),
            Self::SessionInterpolation { site, span, source } => (
                span,
                site.to_string(),
                vec![Self::session_interpolation_help(site, source)],
            ),
            Self::EnvFile { index, span, .. } => (span, format!("env_file[{index}].path"), vec![]),
            Self::SessionEnvFile { index, span, .. } => {
                (span, format!("top-level env_file[{index}].path"), vec![])
            }
            Self::InvalidPort {
                index, span, port, ..
            } => (
                span,
                format!("ports[{index}] resolves to `{port}`"),
                vec!["ports must resolve to a number between 0 and 65535".to_string()],
            ),
            Self::WorkingDirectory { span, .. } => (span, "working_dir".to_string(), vec![]),
            Self::ConfigDirectory { span, .. } => (
                span,
                "runs in the config directory".to_string(),
                vec!["set working_dir to run the service in another directory".to_string()],
            ),
        };
        vec![
            Diagnostic::error()
                .with_message(self.to_string())
                .with_labels(vec![
                    Label::primary(file_id, span.clone()).with_message(label),
                ])
                .with_notes(notes),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config,
        test_util::{service_config, spanned_string, unique_tmp_dir},
    };
    use color_eyre::eyre;
    use similar_asserts::assert_eq;
    use std::fs;
    use std::time::Duration;
    use yaml_spanned::Spanned;

    /// A service without its own `working_dir` runs in the config directory.
    #[test]
    fn argv_flattens_program_and_args_and_defaults_working_dir() -> eyre::Result<()> {
        let dir = unique_tmp_dir("argv");
        std::fs::create_dir_all(&dir)?;
        let cfg = service_config("ui", ("task", &["tool:rag:ui:run:release"]));
        let service = Service::new("ui", &dir, cfg)?;
        assert_eq!(service.argv(), vec!["task", "tool:rag:ui:run:release"]);
        assert_eq!(service.working_dir_display(), dir.display().to_string());
        Ok(())
    }

    /// A config directory that cannot be opened fails the service that would run in it.
    #[test]
    fn unusable_config_directory_fails_services_without_a_working_dir() {
        // Never created, so opening it fails.
        let dir = unique_tmp_dir("config-dir-missing");
        let cfg = service_config("svc", ("sh", &["-c", "true"]));

        let err = Service::new("svc", &dir, cfg).err();

        assert!(
            matches!(&err, Some(Error::ConfigDirectory { service, .. }) if service == "svc"),
            "{err:?}"
        );
    }

    /// Programs with a directory part resolve inside the anchored directory, while bare names
    /// stay for the `PATH` search and absolute paths stay as they are.
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    #[test]
    fn programs_with_a_directory_part_resolve_inside_the_anchored_directory() -> eyre::Result<()> {
        let dir = unique_tmp_dir("resolve-program");
        let working = dir.join("work");
        fs::create_dir_all(&working)?;
        let mut cfg = service_config("svc", ("sh", &["-c", "true"]));
        cfg.working_dir = Some(spanned_string(working.to_string_lossy().as_ref()));
        let service = Service::new("svc", &dir, cfg)?;

        // Move the validated directory and put another at its old path; resolution must follow
        // the directory the service anchored, not whatever the path names now.
        let moved = dir.join("moved-work");
        fs::rename(&working, &moved)?;
        fs::create_dir_all(&working)?;
        let moved = moved.canonicalize()?;
        let anchored = service.spawn_working_directory()?;

        assert_eq!(
            anchored.resolve_program("./bin/api.sh"),
            moved.join("bin/api.sh")
        );
        assert_eq!(
            anchored.resolve_program("bin/api.sh"),
            moved.join("bin/api.sh")
        );
        assert_eq!(anchored.resolve_program("../tool"), moved.join("../tool"));
        assert_eq!(anchored.resolve_program("cargo"), PathBuf::from("cargo"));
        assert_eq!(
            anchored.resolve_program("/usr/bin/env"),
            PathBuf::from("/usr/bin/env")
        );
        Ok(())
    }

    #[test]
    fn env_file_missing_is_error() -> eyre::Result<()> {
        let dir = unique_tmp_dir("env-missing");
        std::fs::create_dir_all(&dir)?;
        let mut cfg = service_config("svc", ("sh", &["-c", "true"]));
        cfg.env_file = vec![config::EnvFile {
            path: spanned_string("./definitely-not-present.env"),
            optional: false,
        }];

        match Service::new("svc", &dir, cfg) {
            Ok(_) => Err(eyre::eyre!("expected error for missing env file")),
            Err(err) => {
                let msg = err.to_string();
                assert!(msg.contains("failed to read env file"), "{msg}");
                Ok(())
            }
        }
    }

    #[test]
    fn optional_missing_env_file_is_skipped() -> eyre::Result<()> {
        let dir = unique_tmp_dir("env-optional-missing");
        std::fs::create_dir_all(&dir)?;
        let mut cfg = service_config("svc", ("sh", &["-c", "true"]));
        cfg.env_file = vec![config::EnvFile {
            path: spanned_string("./definitely-not-present.env"),
            optional: true,
        }];

        let _service = Service::new("svc", &dir, cfg)?;
        Ok(())
    }

    /// [`Service::from_config`] with the skipped-file notes discarded.
    fn materialize(
        id: &str,
        config_dir: &Path,
        config: config::Service,
        supervisor_environment: &HashMap<String, String>,
    ) -> Result<Service, Error> {
        Service::from_config(
            id,
            config_dir,
            config,
            supervisor_environment,
            &SessionEnvironment::default(),
            &env::EnvMap::new(),
            &mut Vec::new(),
        )
    }

    fn base_environment(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    /// The site and variable of the first interpolation failure, for compact assertions.
    fn unset_site(result: Result<Service, Error>) -> eyre::Result<(Site, String)> {
        match result {
            Err(Error::Interpolation {
                site,
                source: env::InterpolationError::Unset { variable },
                ..
            }) => Ok((site, variable)),
            Err(other) => Err(eyre::eyre!("unexpected error: {other}")),
            Ok(_) => Err(eyre::eyre!("expected an unset-variable error")),
        }
    }

    /// Paths resolve before any env file is loaded, so they only see the base environment and
    /// an unset variable there is an error for both `working_dir` and a required `env_file`.
    #[test]
    fn unset_variables_are_rejected_in_service_paths() -> eyre::Result<()> {
        let directory = unique_tmp_dir("unset-service-path");
        fs::create_dir_all(&directory)?;
        let base = base_environment(&[]);

        let mut working_dir = service_config("svc", ("sh", &["-c", "true"]));
        working_dir.working_dir = Some(spanned_string("${ROOT}/service"));
        assert_eq!(
            unset_site(materialize("svc", &directory, working_dir, &base))?,
            (Site::WorkingDir, "ROOT".to_string())
        );

        let mut env_file = service_config("svc", ("sh", &["-c", "true"]));
        env_file.env_file = vec![config::EnvFile {
            path: spanned_string("${ROOT}/service.env"),
            optional: false,
        }];
        assert_eq!(
            unset_site(materialize("svc", &directory, env_file, &base))?,
            (Site::EnvFilePath { index: 0 }, "ROOT".to_string())
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn working_directory_anchor_survives_path_replacement() -> eyre::Result<()> {
        let dir = unique_tmp_dir("working-dir-anchor");
        let working = dir.join("work");
        fs::create_dir_all(&working)?;
        fs::write(working.join("identity"), "original")?;
        let mut cfg = service_config("svc", ("sh", &["-c", "true"]));
        cfg.working_dir = Some(spanned_string(working.to_string_lossy().as_ref()));
        let service = Service::new("svc", &dir, cfg)?;

        fs::rename(&working, dir.join("old-work"))?;
        fs::create_dir_all(&working)?;
        fs::write(working.join("identity"), "replacement")?;

        let anchored = service.spawn_working_directory()?;
        assert_eq!(
            fs::read_to_string(anchored.as_path().join("identity"))?,
            "original"
        );
        let output = std::process::Command::new("sh")
            .args(["-c", "cat identity"])
            .current_dir(anchored.as_path())
            .output()?;
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout)?, "original");
        Ok(())
    }

    #[test]
    fn env_file_parse_error_is_error() -> eyre::Result<()> {
        let dir = unique_tmp_dir("env-parse-error");
        fs::create_dir_all(&dir)?;
        let env_path = dir.join("bad.env");
        fs::write(&env_path, "NOT_A_KV_LINE\n")?;

        let mut cfg = service_config("svc", ("sh", &["-c", "true"]));
        cfg.env_file = vec![config::EnvFile {
            path: spanned_string(env_path.to_string_lossy().as_ref()),
            optional: false,
        }];

        match Service::new("svc", &dir, cfg) {
            Ok(_) => Err(eyre::eyre!("expected error for invalid env file")),
            Err(err) => {
                let msg = err.to_string();
                assert!(msg.contains("failed to parse env file"), "{msg}");
                Ok(())
            }
        }
    }

    #[test]
    fn env_precedence_env_file_then_environment() -> eyre::Result<()> {
        let dir = unique_tmp_dir("env-precedence");
        fs::create_dir_all(&dir)?;
        let env_path = dir.join("svc.env");
        fs::write(&env_path, "FOO=from_file\n")?;

        let mut cfg = service_config("svc", ("sh", &["-c", "true"]));
        cfg.env_file = vec![config::EnvFile {
            path: spanned_string(env_path.to_string_lossy().as_ref()),
            optional: false,
        }];
        cfg.environment
            .insert(spanned_string("FOO"), spanned_string("from_config"));

        let svc = Service::new("svc", &dir, cfg)?;
        assert_eq!(
            svc.spec.environment.get("FOO").map(String::as_str),
            Some("from_config")
        );
        Ok(())
    }

    /// Session variables beat every configured definition of the same name, and later entries
    /// and the command see the pinned value rather than the shadowed one.
    #[test]
    fn pinned_session_variables_override_env_files_and_inline_entries() -> eyre::Result<()> {
        let dir = unique_tmp_dir("env-pinned");
        fs::create_dir_all(&dir)?;
        let env_path = dir.join("svc.env");
        // The shadowed line references an unset variable: it must be skipped, not expanded.
        fs::write(
            &env_path,
            indoc::indoc! {r"
                API_PORT=${UNSET_IN_TEST}
                API_URL=http://127.0.0.1:${API_PORT}
            "},
        )?;

        let mut cfg = service_config("svc", ("echo", &["${API_PORT}", "${MICROMUX_SESSION}"]));
        cfg.env_file = vec![config::EnvFile {
            path: spanned_string(env_path.to_string_lossy().as_ref()),
            optional: false,
        }];
        cfg.environment
            .insert(spanned_string("API_PORT"), spanned_string("9540"));
        cfg.ports.push(spanned_string("${API_PORT}"));

        let pinned =
            SessionEnvironment::from_pairs(&[("MICROMUX_SESSION", "luup2"), ("API_PORT", "20001")]);
        let svc = Service::from_config(
            "svc",
            &dir,
            cfg,
            &base_environment(&[("API_PORT", "1")]),
            &pinned,
            &env::EnvMap::new(),
            &mut Vec::new(),
        )?;

        let environment = &svc.spec.environment;
        assert_eq!(
            environment.get("API_PORT").map(String::as_str),
            Some("20001")
        );
        assert_eq!(
            environment.get("API_URL").map(String::as_str),
            Some("http://127.0.0.1:20001")
        );
        assert_eq!(
            environment.get("MICROMUX_SESSION").map(String::as_str),
            Some("luup2")
        );
        assert_eq!(svc.spec.command, vec!["echo", "20001", "luup2"]);
        assert_eq!(svc.spec.ports, vec![20001]);
        Ok(())
    }

    /// The session-wide files lie beneath the service's own files and inline entries, which see
    /// their values, and the session's pinned variables win in every layer, also inside the
    /// session-wide files' own references.
    #[test]
    fn session_env_files_lie_beneath_the_service_and_pins_win() -> eyre::Result<()> {
        let dir = unique_tmp_dir("session-env-files");
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("session.env"),
            indoc::indoc! {r"
                SHARED=session
                FROM_SESSION=session
                API_PORT=9540
                DATABASE_URL=postgres://127.0.0.1:${API_PORT}/app
                INLINE=session
            "},
        )?;
        fs::write(
            dir.join("svc.env"),
            indoc::indoc! {r"
                SHARED=service
                FROM_SERVICE=${FROM_SESSION}+service
            "},
        )?;
        let pinned = SessionEnvironment::from_pairs(&[("API_PORT", "20001")]);
        let supervisor = base_environment(&[("API_PORT", "1")]);
        let mut skipped = Vec::new();
        let session_files = load_session_env_files(
            &dir,
            &[config::EnvFile {
                path: spanned_string("session.env"),
                optional: false,
            }],
            &supervisor,
            &pinned,
            &mut skipped,
        )?;

        let mut cfg = service_config("svc", ("echo", &["${SHARED}", "${DATABASE_URL}"]));
        cfg.env_file = vec![config::EnvFile {
            path: spanned_string("svc.env"),
            optional: false,
        }];
        cfg.environment
            .insert(spanned_string("INLINE"), spanned_string("inline"));
        let svc = Service::from_config(
            "svc",
            &dir,
            cfg,
            &supervisor,
            &pinned,
            &session_files,
            &mut skipped,
        )?;

        let environment = svc
            .spec
            .environment
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            environment,
            std::collections::BTreeMap::from([
                ("API_PORT", "20001"),
                ("DATABASE_URL", "postgres://127.0.0.1:20001/app"),
                ("FROM_SERVICE", "session+service"),
                ("FROM_SESSION", "session"),
                ("INLINE", "inline"),
                ("SHARED", "service"),
            ])
        );
        assert_eq!(
            svc.spec.command,
            vec!["echo", "service", "postgres://127.0.0.1:20001/app"]
        );
        assert_eq!(skipped, Vec::new());
        Ok(())
    }

    /// A session-wide file's failures and skips name the top-level entry, not a service.
    #[test]
    fn session_env_file_failures_name_the_top_level_entry() -> eyre::Result<()> {
        let dir = unique_tmp_dir("session-env-file-failures");
        fs::create_dir_all(&dir)?;
        let entry = |path: &str, optional: bool| config::EnvFile {
            path: spanned_string(path),
            optional,
        };
        let load = |entries: &[config::EnvFile], skipped: &mut Vec<SkippedEnvFile>| {
            load_session_env_files(
                &dir,
                entries,
                &base_environment(&[]),
                &SessionEnvironment::default(),
                skipped,
            )
        };

        let mut skipped = Vec::new();
        let error = load(
            &[
                entry("${MICROMUX_TEST_UNSET_DIR}/.env", true),
                entry("missing.env", false),
            ],
            &mut skipped,
        )
        .err()
        .ok_or_else(|| eyre::eyre!("a missing required file must fail"))?;
        assert!(
            matches!(error, Error::SessionEnvFile { index: 1, .. }),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .starts_with("cannot load top-level env_file[1]: "),
            "{error}"
        );
        assert_eq!(
            skipped.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "optional top-level env_file[0] skipped: variable `MICROMUX_TEST_UNSET_DIR` is \
                 not set"
            ]
        );

        let error = load(
            &[entry("${MICROMUX_TEST_UNSET_DIR}/.env", false)],
            &mut Vec::new(),
        )
        .err()
        .ok_or_else(|| eyre::eyre!("an unset path variable must fail"))?;
        assert_eq!(
            error.to_string(),
            "cannot resolve top-level env_file[0].path: variable `MICROMUX_TEST_UNSET_DIR` is \
             not set"
        );
        Ok(())
    }

    #[test]
    fn environment_and_ports_interpolate_using_merged_env() -> eyre::Result<()> {
        let dir = unique_tmp_dir("env-interpolate");
        fs::create_dir_all(&dir)?;
        let env_path = dir.join("svc.env");
        fs::write(&env_path, "BASE=10\n")?;

        let mut cfg = service_config("svc", ("sh", &["-c", "true"]));
        cfg.env_file = vec![config::EnvFile {
            path: spanned_string(env_path.to_string_lossy().as_ref()),
            optional: false,
        }];
        cfg.environment
            .insert(spanned_string("PORT"), spanned_string("${BASE}23"));
        cfg.ports.push(spanned_string("${PORT}"));

        let svc = Service::new("svc", &dir, cfg)?;
        assert_eq!(
            svc.spec.environment.get("PORT").map(String::as_str),
            Some("1023")
        );
        assert_eq!(svc.spec.ports, vec![1023]);
        Ok(())
    }

    #[test]
    fn config_service_materializes_one_complete_normalized_spec() -> eyre::Result<()> {
        let dir = unique_tmp_dir("normalized-spec");
        fs::create_dir_all(dir.join("work"))?;
        fs::write(
            dir.join("service.env"),
            indoc::indoc! {r"
            BASE=10
            FROM_FILE=yes
        "},
        )?;
        let mut cfg = service_config("worker", ("sh", &["-c", "echo ok"]));
        cfg.working_dir = Some(spanned_string("work"));
        cfg.env_file = vec![config::EnvFile {
            path: spanned_string("service.env"),
            optional: false,
        }];
        cfg.environment
            .insert(spanned_string("PORT"), spanned_string("${BASE}23"));
        cfg.environment
            .insert(spanned_string("FROM_FILE"), spanned_string("overridden"));
        cfg.depends_on = vec![config::Dependency {
            name: spanned_string("database"),
            condition: Some(Spanned {
                span: yaml_spanned::spanned::Span::default(),
                inner: config::DependencyCondition::Healthy,
            }),
        }];
        cfg.healthcheck = Some(config::HealthCheck {
            test: (spanned_string("true"), Vec::new()),
            start_delay: Some(Spanned {
                span: yaml_spanned::spanned::Span::default(),
                inner: Duration::from_millis(250),
            }),
            interval: Some(Spanned {
                span: yaml_spanned::spanned::Span::default(),
                inner: Duration::from_secs(2),
            }),
            timeout: Some(Spanned {
                span: yaml_spanned::spanned::Span::default(),
                inner: Duration::from_secs(1),
            }),
            retries: Some(Spanned {
                span: yaml_spanned::spanned::Span::default(),
                inner: 0,
            }),
        });
        cfg.ports = vec![spanned_string("${PORT}")];
        cfg.restart_policy = RestartPolicy::Always;
        cfg.cleanup = Some(config::Cleanup {
            command: (
                spanned_string("down"),
                vec![spanned_string("--port=${PORT}")],
            ),
            timeout: Duration::from_secs(120),
        });

        let service = Service::new("worker", &dir, cfg)?;

        assert_eq!(
            service.spec,
            ServiceSpec {
                name: Some("worker".to_string()),
                kind: crate::ServiceKind::Service,
                command: vec!["sh".to_string(), "-c".to_string(), "echo ok".to_string()],
                working_dir: Some(dir.join("work")),
                environment: indexmap::IndexMap::from([
                    ("BASE".to_string(), "10".to_string()),
                    ("FROM_FILE".to_string(), "overridden".to_string()),
                    ("PORT".to_string(), "1023".to_string()),
                ]),
                depends_on: vec![DependencySpec {
                    service: "database".to_string(),
                    condition: Some(config::DependencyCondition::Healthy),
                }],
                healthcheck: Some(HealthcheckSpec {
                    test: vec!["true".to_string()],
                    start_delay: Some(Duration::from_millis(250)),
                    interval: Duration::from_secs(2),
                    timeout: Duration::from_secs(1),
                    retries: 1,
                }),
                ports: vec![1023],
                restart: RestartPolicy::Always,
                stop_grace_period: crate::spec::DEFAULT_STOP_GRACE_PERIOD,
                stop_signal: crate::spec::StopSignal::default(),
                cleanup: Some(crate::spec::CleanupSpec {
                    command: vec!["down".to_string(), "--port=1023".to_string()],
                    timeout: Duration::from_secs(120),
                    files: None,
                }),
                resource: None,
            }
        );
        Ok(())
    }

    #[test]
    fn env_file_path_is_relative_to_config_dir_and_expands_in_order() -> eyre::Result<()> {
        let dir = unique_tmp_dir("env-relative");
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join(".env"),
            indoc::indoc! {"
                SPICEDB_PORT=50051
                DEMO_API_SPICEDB_ENDPOINT=\"http://0.0.0.0:${SPICEDB_PORT}\"
            "},
        )?;

        let mut cfg = service_config("svc", ("sh", &["-c", "true"]));
        cfg.env_file = vec![config::EnvFile {
            path: spanned_string("./.env"),
            optional: false,
        }];

        let svc = Service::new("svc", &dir, cfg)?;
        assert_eq!(
            svc.spec
                .environment
                .get("DEMO_API_SPICEDB_ENDPOINT")
                .map(String::as_str),
            Some("http://0.0.0.0:50051")
        );
        Ok(())
    }

    /// `command` and `healthcheck.test` resolve against the same merged environment as
    /// `ports`, element by element, and `$$` reaches the process as a single `$`.
    #[test]
    fn command_and_healthcheck_interpolate_using_the_service_environment() -> eyre::Result<()> {
        let dir = unique_tmp_dir("command-interpolate");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("svc.env"), "BASE=10\n")?;

        let mut cfg = service_config(
            "svc",
            ("${SERVER}", &["--port", "${PORT}", "--name", "$$literal"]),
        );
        cfg.env_file = vec![config::EnvFile {
            path: spanned_string("svc.env"),
            optional: false,
        }];
        cfg.environment
            .insert(spanned_string("PORT"), spanned_string("${BASE}23"));
        cfg.healthcheck = Some(config::HealthCheck {
            test: (spanned_string("probe"), vec![spanned_string(":${PORT}")]),
            start_delay: None,
            interval: None,
            timeout: None,
            retries: None,
        });

        let base = base_environment(&[("SERVER", "server")]);
        let service = materialize("svc", &dir, cfg, &base)?;

        assert_eq!(
            service.spec.command,
            vec!["server", "--port", "1023", "--name", "$literal"]
        );
        assert_eq!(
            service.spec.healthcheck.map(|healthcheck| healthcheck.test),
            Some(vec!["probe".to_string(), ":1023".to_string()])
        );
        Ok(())
    }

    /// Substitution runs after argv splitting, so a quoted `"${VAR}"` in a string command stays
    /// one argument even when the value contains whitespace, and shell-lowered forms still
    /// receive the substituted text.
    #[test]
    fn string_commands_substitute_per_argument_after_splitting() -> eyre::Result<()> {
        let dir = unique_tmp_dir("command-split");
        fs::create_dir_all(&dir)?;
        let yaml = indoc::indoc! {r#"
            version: 1
            services:
              app:
                command: 'serve --token "${TOKEN}" --flag'
                environment:
                  TOKEN: "two words"
                  PORT: "8080"
                healthcheck:
                  test: ["CMD-SHELL", "curl", "-fsS", "http://localhost:${PORT}/"]
        "#};
        let mut diagnostics = Vec::new();
        let parsed = config::from_str(yaml, &dir, 0usize, None, &mut diagnostics)?;
        let (name, cfg) = parsed
            .config
            .services
            .into_iter()
            .next()
            .ok_or_else(|| eyre::eyre!("missing service"))?;

        let service = materialize(name.as_ref(), &dir, cfg, &base_environment(&[]))?;

        assert_eq!(
            service.spec.command,
            vec!["serve", "--token", "two words", "--flag"]
        );
        let test = service
            .spec
            .healthcheck
            .map(|healthcheck| healthcheck.test)
            .ok_or_else(|| eyre::eyre!("missing healthcheck"))?;
        assert_eq!(
            test.last().map(String::as_str),
            Some("curl -fsS http://localhost:8080/")
        );
        Ok(())
    }

    /// Shell syntax that is not a micromux reference reaches the process unchanged, so a
    /// deliberate `sh -c` payload keeps its positional parameters and command substitutions.
    #[test]
    fn non_reference_dollars_pass_through_to_argv() -> eyre::Result<()> {
        let dir = unique_tmp_dir("dollar-passthrough");
        fs::create_dir_all(&dir)?;
        let cfg = service_config("svc", ("sh", &["-c", "echo $1 $? $$ $(pwd) $$HOME"]));

        let service = materialize("svc", &dir, cfg, &base_environment(&[]))?;

        assert_eq!(
            service.spec.command,
            vec!["sh", "-c", "echo $1 $? $$ $(pwd) $HOME"]
        );
        Ok(())
    }

    /// Every interpolating site reports an unset variable as an error that names the site,
    /// instead of substituting an empty string.
    #[test]
    fn unset_variables_are_rejected_at_every_site() -> eyre::Result<()> {
        let dir = unique_tmp_dir("unset-sites");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("bad.env"), "URL=http://${MISSING_IN_FILE}/\n")?;
        let base = base_environment(&[]);
        let plain = || service_config("svc", ("true", &[]));

        let mut environment = plain();
        environment
            .environment
            .insert(spanned_string("KEY"), spanned_string("${MISSING_ENV}"));

        let mut port = plain();
        port.ports = vec![spanned_string("${MISSING_PORT}")];

        let command = service_config("svc", ("run", &["--flag", "${MISSING_ARG}"]));

        let mut healthcheck = plain();
        healthcheck.healthcheck = Some(config::HealthCheck {
            test: (
                spanned_string("probe"),
                vec![spanned_string("${MISSING_PROBE}")],
            ),
            start_delay: None,
            interval: None,
            timeout: None,
            retries: None,
        });

        let mut env_file = plain();
        env_file.env_file = vec![config::EnvFile {
            path: spanned_string("bad.env"),
            optional: false,
        }];

        let cases = [
            (
                environment,
                Site::Environment {
                    key: "KEY".to_string(),
                },
                "MISSING_ENV",
            ),
            (port, Site::Port { index: 0 }, "MISSING_PORT"),
            (
                command,
                Site::Command {
                    index: 2,
                    shell: false,
                },
                "MISSING_ARG",
            ),
            (
                healthcheck,
                Site::HealthcheckTest {
                    index: 1,
                    shell: false,
                },
                "MISSING_PROBE",
            ),
            (
                env_file,
                Site::EnvFileValue {
                    index: 0,
                    path: dir.join("bad.env").into_boxed_path(),
                    key: "URL".to_string(),
                },
                "MISSING_IN_FILE",
            ),
        ];
        for (cfg, expected_site, expected_variable) in cases {
            let result = materialize("svc", &dir, cfg, &base);
            assert_eq!(
                unset_site(result)?,
                (expected_site, expected_variable.to_string())
            );
        }
        Ok(())
    }

    #[test]
    fn invalid_port_error_names_the_site_and_resolved_value() -> eyre::Result<()> {
        let dir = unique_tmp_dir("invalid-port");
        fs::create_dir_all(&dir)?;
        let mut cfg = service_config("svc", ("true", &[]));
        cfg.ports = vec![spanned_string("80"), spanned_string("${PORT}")];

        let result = materialize("svc", &dir, cfg, &base_environment(&[("PORT", "http")]));

        match result {
            Err(Error::InvalidPort { index, port, .. }) => {
                assert_eq!(index, 1);
                assert_eq!(port, "http");
                Ok(())
            }
            other => Err(eyre::eyre!("expected an invalid port error, got {other:?}")),
        }
    }

    /// A machine-level env file named by a variable loads where the variable is set, layers
    /// between the committed `.env` and the local override, and is skipped elsewhere.
    #[test]
    fn optional_env_file_named_by_a_variable_is_layered_or_skipped() -> eyre::Result<()> {
        let dir = unique_tmp_dir("optional-shared-env");
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join(".env"),
            indoc::indoc! {r"
            A=repo
            B=repo
            C=repo
        "},
        )?;
        fs::write(
            dir.join("shared.env"),
            indoc::indoc! {r"
            B=shared
            C=shared
        "},
        )?;
        fs::write(dir.join(".env.local"), "C=local\n")?;
        let cfg = || {
            let mut cfg = service_config("svc", ("true", &[]));
            cfg.env_file = vec![
                config::EnvFile {
                    path: spanned_string(".env"),
                    optional: false,
                },
                config::EnvFile {
                    path: spanned_string("${SHARED_ENV_FILE}"),
                    optional: true,
                },
                config::EnvFile {
                    path: spanned_string(".env.local"),
                    optional: true,
                },
            ];
            cfg
        };
        let values = |service: Service| {
            ["A", "B", "C"].map(|key| {
                service
                    .spec
                    .environment
                    .get(key)
                    .cloned()
                    .unwrap_or_default()
            })
        };

        // Opted-in machine: the shared file overrides `.env` and loses to `.env.local`.
        let shared = dir.join("shared.env").to_string_lossy().into_owned();
        let opted_in = materialize(
            "svc",
            &dir,
            cfg(),
            &base_environment(&[("SHARED_ENV_FILE", &shared)]),
        )?;
        assert_eq!(values(opted_in), ["repo", "shared", "local"]);

        // Machine without the variable: the entry is skipped and the rest still loads.
        let skipped = materialize("svc", &dir, cfg(), &base_environment(&[]))?;
        assert_eq!(values(skipped), ["repo", "repo", "local"]);

        // Variable set but pointing nowhere: also skipped, because the file cannot be located.
        let dangling = materialize(
            "svc",
            &dir,
            cfg(),
            &base_environment(&[("SHARED_ENV_FILE", "/definitely/not/here.env")]),
        )?;
        assert_eq!(values(dangling), ["repo", "repo", "local"]);
        Ok(())
    }

    /// Optional only covers a file that cannot be located: a malformed reference in its path
    /// and a present-but-invalid file remain errors.
    #[test]
    fn optional_env_file_still_reports_syntax_and_parse_errors() -> eyre::Result<()> {
        let dir = unique_tmp_dir("optional-env-errors");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("broken.env"), "NOT_A_KV_LINE\n")?;

        let mut unterminated = service_config("svc", ("true", &[]));
        unterminated.env_file = vec![config::EnvFile {
            path: spanned_string("${SHARED"),
            optional: true,
        }];
        assert!(matches!(
            materialize("svc", &dir, unterminated, &base_environment(&[])),
            Err(Error::Interpolation {
                site: Site::EnvFilePath { index: 0 },
                source: env::InterpolationError::Unterminated,
                ..
            })
        ));

        let mut broken = service_config("svc", ("true", &[]));
        broken.env_file = vec![config::EnvFile {
            path: spanned_string("broken.env"),
            optional: true,
        }];
        assert!(matches!(
            materialize("svc", &dir, broken, &base_environment(&[])),
            Err(Error::EnvFile { index: 0, .. })
        ));
        Ok(())
    }

    /// Every skipped optional file is reported with its reason, whether or not the service
    /// materializes, so a later "variable is not set" can be traced to the file that never
    /// loaded.
    #[test]
    fn skipped_optional_env_files_are_reported() -> eyre::Result<()> {
        let dir = unique_tmp_dir("skipped-env-notes");
        fs::create_dir_all(&dir)?;
        let mut cfg = service_config("svc", ("true", &[]));
        cfg.env_file = vec![
            config::EnvFile {
                path: spanned_string("${SHARED_ENV_FILE}"),
                optional: true,
            },
            config::EnvFile {
                path: spanned_string("missing.env"),
                optional: true,
            },
        ];
        cfg.environment
            .insert(spanned_string("NEEDS"), spanned_string("${FROM_SHARED}"));

        let mut skipped = Vec::new();
        let result = Service::from_config(
            "svc",
            &dir,
            cfg,
            &base_environment(&[]),
            &SessionEnvironment::default(),
            &env::EnvMap::new(),
            &mut skipped,
        );

        assert_eq!(
            unset_site(result)?,
            (
                Site::Environment {
                    key: "NEEDS".to_string()
                },
                "FROM_SHARED".to_string()
            )
        );
        let reasons = skipped
            .iter()
            .map(|entry| (entry.index, entry.reason.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            reasons,
            vec![
                (
                    0,
                    SkipReason::UnsetVariable {
                        variable: "SHARED_ENV_FILE".to_string()
                    }
                ),
                (
                    1,
                    SkipReason::NotAFile {
                        path: dir.join("missing.env")
                    }
                ),
            ]
        );
        Ok(())
    }

    #[test]
    fn env_file_path_defaults_select_a_fallback_file() -> eyre::Result<()> {
        let dir = unique_tmp_dir("env-path-default");
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("fallback.env"), "FROM=fallback\n")?;
        let mut cfg = service_config("svc", ("true", &[]));
        cfg.env_file = vec![config::EnvFile {
            path: spanned_string("${SHARED_ENV_FILE:-./fallback.env}"),
            optional: false,
        }];

        let service = materialize("svc", &dir, cfg, &base_environment(&[]))?;

        assert_eq!(
            service.spec.environment.get("FROM").map(String::as_str),
            Some("fallback")
        );
        Ok(())
    }
}

#[derive(
    Debug,
    Default,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
/// How a service should be restarted after it exits.
pub enum RestartPolicy {
    /// Always restart the service when it exits.
    Always,
    /// Restart the service unless it was explicitly stopped.
    UnlessStopped,
    /// Never restart the service automatically.
    #[default]
    Never,
    /// Restart only after a non-zero exit.
    OnFailure {
        /// Maximum number of automatic restarts after a non-zero exit.
        ///
        /// `None` means unlimited (matching Docker Compose `on-failure` without a count).
        max_attempts: Option<usize>,
    },
}

impl std::fmt::Display for RestartPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Always => write!(f, "Always"),
            Self::UnlessStopped => write!(f, "UnlessStopped"),
            Self::Never => write!(f, "Never"),
            Self::OnFailure { max_attempts } => f
                .debug_struct("OnFailure")
                .field("max_attempts", max_attempts)
                .finish(),
        }
    }
}

/// Determines how a service enters a new session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StartupMode {
    /// Start automatically once dependencies are ready.
    #[default]
    Enabled,
    /// Wait for an explicit enable request.
    Disabled,
    /// Enabled, but run only on request: a job that runs on demand.
    Manual,
}

#[derive(Debug, Clone)]
pub struct Service {
    pub id: ServiceID,
    pub spec: ServiceSpec,
    pub origin: ServiceOrigin,
    pub startup_mode: StartupMode,
    pub enable_color: bool,
    pub log_retention: LogRetention,
    pub log_display: LogDisplay,
    /// The directory the service runs in, which `spec.working_dir` names as well.
    working_directory: WorkingDirectory,
}

/// A spawn path that retains its validated directory identity where the platform supports it.
///
/// Holding a value keeps the anchored directory descriptor open, so a descriptor-backed path
/// such as `/proc/self/fd/N` stays spawnable even after the owning [`Service`] drops or
/// replaces its anchor (for example when config reconciliation replaces a live definition).
#[derive(Debug, Clone)]
pub(crate) struct SpawnWorkingDirectory {
    path: PathBuf,
    /// Where the directory really is, which stays reachable after a PTY child closes its
    /// inherited descriptors.
    real_path: PathBuf,
    #[cfg(unix)]
    #[expect(
        dead_code,
        reason = "held for RAII: the open directory keeps the descriptor-backed spawn path valid"
    )]
    directory: Arc<std::fs::File>,
}

impl SpawnWorkingDirectory {
    pub(crate) fn as_path(&self) -> &Path {
        &self.path
    }

    /// Resolves a program that names a path inside this directory, such as `./bin/api.sh` or
    /// `bin/api.sh`, to a path a PTY child can still execute.
    ///
    /// Bare names such as `cargo` stay as they are for the `PATH` search, and absolute paths need
    /// no resolution, matching how a shell runs a command.
    ///
    /// A PTY spawn closes every inherited descriptor before it executes the program.
    /// A program path below a descriptor-backed directory such as `/proc/self/fd/N` is gone by
    /// then, so the result starts from the directory's real path instead.
    pub(crate) fn resolve_program(&self, program: &str) -> PathBuf {
        let program = Path::new(program);
        // A bare name has an empty parent, and `join` keeps an absolute path as it is.
        let has_directory_part = program
            .parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty());
        if has_directory_part {
            self.real_path
                .join(program.strip_prefix(".").unwrap_or(program))
        } else {
            program.to_path_buf()
        }
    }
}

impl Service {
    /// Builds a dynamic service that runs in `working_dir`, which the scheduler resolved and
    /// checked against its policy.
    ///
    /// # Errors
    ///
    /// Returns an error when `working_dir` cannot be opened or is not a directory.
    pub(crate) fn dynamic(
        id: ServiceID,
        mut spec: ServiceSpec,
        working_dir: PathBuf,
        origin: ServiceOrigin,
        log_retention: LogRetention,
        log_display: LogDisplay,
    ) -> Result<Self, WorkingDirectoryError> {
        let working_directory = WorkingDirectory::open(working_dir)?;
        spec.working_dir = Some(working_directory.path.clone());
        Ok(Self {
            id,
            spec,
            origin,
            startup_mode: StartupMode::Enabled,
            enable_color: true,
            log_retention,
            log_display,
            working_directory,
        })
    }

    /// Materialize a configured service against the environment micromux itself runs in.
    ///
    /// Config loads go through [`Service::from_config`] so that one environment snapshot serves
    /// every service; this convenience reads the process environment for a single service and
    /// discards the skipped-file notes.
    ///
    /// # Errors
    ///
    /// Same as [`Service::from_config`].
    #[cfg(test)]
    pub fn new(
        id: impl Into<ServiceID>,
        config_dir: &Path,
        config: config::Service,
    ) -> Result<Self, Error> {
        Self::from_config(
            id,
            config_dir,
            config,
            &std::env::vars().collect(),
            &SessionEnvironment::default(),
            &env::EnvMap::new(),
            &mut Vec::new(),
        )
    }

    /// Materialize a configured service, resolving variable references against
    /// `supervisor_environment`, the environment micromux itself runs in.
    ///
    /// Values resolve in layers so that no field can depend on something not yet known:
    ///
    /// - `working_dir` and every `env_file` path see only `supervisor_environment`, because the
    ///   files have to be located before anything can be loaded from them.
    /// - `session_files`, the session-wide `env_file` that [`load_session_env_files`] loaded,
    ///   lie beneath everything the service defines itself.
    /// - Each of the service's env files sees `supervisor_environment`, `session_files`, the
    ///   files before it, and its own earlier lines.
    /// - `environment` entries additionally see every loaded env file and their earlier siblings.
    /// - `ports`, `command`, and `healthcheck.test` see the complete environment the service
    ///   process receives.
    ///
    /// The `pinned` session variables count as part of `supervisor_environment`, and every
    /// `env_file` line or `environment` entry of the same name is ignored, so the pinned value is
    /// what each layer and the process see.
    ///
    /// Every `optional` env file that was not loaded is appended to `skipped_env_files`, on
    /// success and on failure alike, because a skipped file often explains a later unset
    /// variable.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Interpolation`] when a configured value references a variable that
    /// cannot be substituted, [`Error::EnvFile`] when an environment file cannot be loaded,
    /// [`Error::InvalidPort`] when a port does not resolve to a number, and
    /// [`Error::WorkingDirectory`] when the working directory is not usable, and
    /// [`Error::ConfigDirectory`] when a service without one cannot use the config directory.
    pub(crate) fn from_config(
        id: impl Into<ServiceID>,
        config_dir: &Path,
        config: config::Service,
        supervisor_environment: &HashMap<String, String>,
        pinned: &SessionEnvironment,
        session_files: &env::EnvMap,
        skipped_env_files: &mut Vec<SkippedEnvFile>,
    ) -> Result<Self, Error> {
        let id: ServiceID = id.into();
        let resolver = Resolver {
            service: &id,
            config_dir,
            pinned,
        };
        // Session variables are part of the base every value sees, and no definition can
        // replace them.
        let supervisor_environment = &pinned.layered_over(supervisor_environment);

        // Paths: supervisor environment only.
        // A service without its own working_dir runs in the config directory, which every other
        // relative path in the config resolves against too.
        let working_directory = match config.working_dir.as_ref() {
            Some(dir) => resolver.working_directory(dir, supervisor_environment)?,
            None => resolver.config_directory(&config.name)?,
        };

        let ServiceEnvironment {
            process: environment,
            references: service_environment,
        } = resolver.environment(
            &config,
            supervisor_environment,
            session_files,
            skipped_env_files,
        )?;

        // Everything else: the environment the process receives
        let ports = config
            .ports
            .iter()
            .enumerate()
            .map(|(index, port)| resolver.port(index, port, &service_environment))
            .collect::<Result<Vec<_>, _>>()?;
        let command = resolver.command(
            |index, shell| Site::Command { index, shell },
            &config.command,
            &service_environment,
        )?;
        let cleanup = config
            .cleanup
            .map(|cleanup| {
                Ok::<_, Error>(crate::spec::CleanupSpec {
                    command: resolver.command(
                        |index, shell| Site::CleanupCommand { index, shell },
                        &cleanup.command,
                        &service_environment,
                    )?,
                    timeout: cleanup.timeout,
                    files: None,
                })
            })
            .transpose()?;
        let healthcheck = config
            .healthcheck
            .map(|healthcheck| {
                let test = resolver.command(
                    |index, shell| Site::HealthcheckTest { index, shell },
                    &healthcheck.test,
                    &service_environment,
                )?;
                Ok::<_, Error>(HealthcheckSpec::from_config(healthcheck, test))
            })
            .transpose()?;

        let depends_on = config
            .depends_on
            .into_iter()
            .map(|dependency| DependencySpec {
                service: dependency.name.into_inner(),
                condition: dependency.condition.map(yaml_spanned::Spanned::into_inner),
            })
            .collect();

        Ok(Self {
            id,
            spec: ServiceSpec {
                name: Some(config.name.into_inner()),
                kind: config.kind,
                command,
                working_dir: Some(working_directory.path.clone()),
                environment,
                depends_on,
                healthcheck,
                ports,
                restart: config.restart_policy,
                stop_grace_period: config.stop_grace_period.into_inner(),
                stop_signal: config.stop_signal.into_inner(),
                cleanup,
                resource: config.resource.map(yaml_spanned::Spanned::into_inner),
            },
            origin: ServiceOrigin::Configured,
            startup_mode: config.startup_mode,
            enable_color: config.color.as_deref().copied().unwrap_or(true),
            log_retention: config.log_retention,
            log_display: config.log_display,
            working_directory,
        })
    }

    /// The resolved program and arguments this service runs, as a single argv vector.
    #[must_use]
    pub fn argv(&self) -> Vec<String> {
        self.spec.command.clone()
    }

    /// The directory the service runs in as a display string.
    #[must_use]
    pub fn working_dir_display(&self) -> String {
        self.working_directory.path.display().to_string()
    }

    pub fn display_name(&self) -> &str {
        self.spec.name.as_deref().unwrap_or(&self.id)
    }

    /// The directory a spawn runs in, tied to the directory that passed validation.
    ///
    /// # Errors
    ///
    /// Returns an error when the anchored directory's current path cannot be read back.
    #[cfg_attr(
        not(unix),
        expect(
            clippy::unnecessary_wraps,
            reason = "only the unix anchor resolution can fail; the fallible signature is shared across platforms"
        )
    )]
    pub(crate) fn spawn_working_directory(
        &self,
    ) -> Result<SpawnWorkingDirectory, WorkingDirectoryError> {
        #[cfg(unix)]
        {
            let WorkingDirectory {
                path: configured,
                anchor,
            } = &self.working_directory;

            #[cfg(target_vendor = "apple")]
            let path = {
                use std::ffi::OsString;
                use std::os::unix::ffi::OsStringExt as _;

                // macOS exposes `/dev/fd/N` as the directory itself but does not allow path
                // traversal below it, so recover the anchored vnode's current path.
                let path = rustix::fs::getpath(anchor.as_ref()).map_err(|source| {
                    WorkingDirectoryError {
                        path: configured.clone(),
                        source: source.into(),
                    }
                })?;
                PathBuf::from(OsString::from_vec(path.into_bytes()))
            };

            #[cfg(not(target_vendor = "apple"))]
            let path = {
                use std::os::fd::AsRawFd as _;

                let fd = anchor.as_raw_fd().to_string();
                #[cfg(target_os = "linux")]
                let base = "/proc/self/fd";
                #[cfg(not(target_os = "linux"))]
                let base = "/dev/fd";
                Path::new(base).join(fd)
            };

            // Linux spawns from the descriptor path, so read back where the directory really is
            // for the program paths a PTY child resolves without it.
            #[cfg(target_os = "linux")]
            let real_path = std::fs::read_link(&path).map_err(|source| WorkingDirectoryError {
                path: configured.clone(),
                source,
            })?;
            // macOS already spawns from the real path, and other Unix systems offer no portable
            // way to read one back.
            #[cfg(not(target_os = "linux"))]
            let real_path = path.clone();

            Ok(SpawnWorkingDirectory {
                path,
                real_path,
                directory: Arc::clone(anchor),
            })
        }

        #[cfg(not(unix))]
        {
            let path = self.working_directory.path.clone();
            Ok(SpawnWorkingDirectory {
                real_path: path.clone(),
                path,
            })
        }
    }

    /// Replaces the definition of a dynamic service, which runs in `working_dir` from its next
    /// start.
    ///
    /// # Errors
    ///
    /// Returns an error when `working_dir` cannot be opened or is not a directory.
    pub(crate) fn replace_spec(
        &mut self,
        mut spec: ServiceSpec,
        working_dir: PathBuf,
    ) -> Result<(), WorkingDirectoryError> {
        let working_directory = WorkingDirectory::open(working_dir)?;
        spec.working_dir = Some(working_directory.path.clone());
        self.working_directory = working_directory;
        self.spec = spec;
        Ok(())
    }
}

/// A working directory that resolved and exists.
#[derive(Debug, Clone)]
struct WorkingDirectory {
    path: PathBuf,
    /// Keeps each spawn tied to the directory that passed validation even if its path is
    /// replaced.
    #[cfg(unix)]
    anchor: Arc<std::fs::File>,
}

impl WorkingDirectory {
    fn open(path: PathBuf) -> Result<Self, WorkingDirectoryError> {
        let error = |source| WorkingDirectoryError {
            path: path.clone(),
            source,
        };
        #[cfg(unix)]
        let anchor = std::fs::File::open(&path).map_err(error)?;
        #[cfg(unix)]
        let metadata = anchor.metadata().map_err(error)?;
        #[cfg(not(unix))]
        let metadata = std::fs::metadata(&path).map_err(error)?;
        if !metadata.is_dir() {
            return Err(error(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "path is not a directory",
            )));
        }
        Ok(Self {
            path,
            #[cfg(unix)]
            anchor: Arc::new(anchor),
        })
    }
}

/// A service's resolved environment.
struct ServiceEnvironment {
    /// What the service's process receives, with the session's variables applied.
    process: indexmap::IndexMap<String, String>,
    /// What its other values resolve against: the supervisor environment beneath `process`.
    references: HashMap<String, String>,
}

/// Labels every failure of one service's configured values with its site and span.
struct Resolver<'a> {
    service: &'a ServiceID,
    config_dir: &'a Path,
    pinned: &'a SessionEnvironment,
}

impl Resolver<'_> {
    fn interpolation_error(
        &self,
        site: Site,
        value: &yaml_spanned::Spanned<String>,
        source: env::InterpolationError,
    ) -> Error {
        Error::Interpolation {
            service: self.service.clone(),
            site,
            span: value.span.into(),
            source,
        }
    }

    fn resolve_path(
        &self,
        site: Site,
        value: &yaml_spanned::Spanned<String>,
        environment: &HashMap<String, String>,
    ) -> Result<PathBuf, Error> {
        env::resolve_path(self.config_dir, value.as_ref(), environment)
            .map_err(|source| self.interpolation_error(site, value, source))
    }

    fn working_directory(
        &self,
        value: &yaml_spanned::Spanned<String>,
        environment: &HashMap<String, String>,
    ) -> Result<WorkingDirectory, Error> {
        let path = self.resolve_path(Site::WorkingDir, value, environment)?;
        WorkingDirectory::open(path).map_err(|source| Error::WorkingDirectory {
            service: self.service.clone(),
            span: value.span.into(),
            source,
        })
    }

    /// The config directory, where a service without its own `working_dir` runs.
    ///
    /// Failures point at the service's name because there is no `working_dir` value to blame.
    fn config_directory(
        &self,
        name: &yaml_spanned::Spanned<String>,
    ) -> Result<WorkingDirectory, Error> {
        // A config path given as a bare file name has an empty parent, meaning the current
        // directory.
        let path = if self.config_dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            self.config_dir.to_path_buf()
        };
        WorkingDirectory::open(path).map_err(|source| Error::ConfigDirectory {
            service: self.service.clone(),
            span: name.span.into(),
            source,
        })
    }

    fn interpolate(
        &self,
        site: Site,
        value: &yaml_spanned::Spanned<String>,
        environment: &HashMap<String, String>,
    ) -> Result<String, Error> {
        env::interpolate(value.as_ref(), environment)
            .map_err(|source| self.interpolation_error(site, value, source))
    }

    fn port(
        &self,
        index: usize,
        value: &yaml_spanned::Spanned<String>,
        environment: &HashMap<String, String>,
    ) -> Result<u16, Error> {
        let port = self.interpolate(Site::Port { index }, value, environment)?;
        port.parse::<u16>().map_err(|source| Error::InvalidPort {
            service: self.service.clone(),
            index,
            span: value.span.into(),
            port,
            source,
        })
    }

    /// Interpolates every argument of a split command, telling each argument's site whether the
    /// program is a shell, whose script expands the text again.
    fn command(
        &self,
        site: impl Fn(usize, bool) -> Site,
        (program, args): &(
            yaml_spanned::Spanned<String>,
            Vec<yaml_spanned::Spanned<String>>,
        ),
        environment: &HashMap<String, String>,
    ) -> Result<Vec<String>, Error> {
        let shell = is_shell_program(program.as_ref());
        std::iter::once(program)
            .chain(args)
            .enumerate()
            .map(|(index, part)| self.interpolate(site(index, shell), part, environment))
            .collect()
    }

    /// The service's environment: the session-wide env files, then its own, then its inline
    /// entries, each layered over everything resolved before it, with the session's variables
    /// over all of them.
    ///
    /// `supervisor_environment` already holds the session's variables, and is all that the
    /// service's env file paths see.
    fn environment(
        &self,
        config: &config::Service,
        supervisor_environment: &HashMap<String, String>,
        session_files: &env::EnvMap,
        skipped: &mut Vec<SkippedEnvFile>,
    ) -> Result<ServiceEnvironment, Error> {
        let mut process: indexmap::IndexMap<String, String> = session_files
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let mut beneath = supervisor_environment.clone();
        beneath.extend(process.clone());
        process.extend(self.load_env_files(
            &config.env_file,
            supervisor_environment,
            &beneath,
            skipped,
        )?);
        let mut references = supervisor_environment.clone();
        references.extend(process.clone());
        for (key, value) in &config.environment {
            if self.pinned.pins(key.as_ref()) {
                continue;
            }
            let site = Site::Environment {
                key: key.as_ref().clone(),
            };
            let expanded = self.interpolate(site, value, &references)?;
            process.insert(key.as_ref().clone(), expanded.clone());
            references.insert(key.as_ref().clone(), expanded);
        }
        self.pinned.apply_to(&mut process);
        Ok(ServiceEnvironment {
            process,
            references,
        })
    }

    /// Load the service's own env files in order, each expanded over `base` and the files
    /// before it, with their paths resolved against `paths`.
    ///
    /// An `optional` entry that is skipped is recorded in `skipped`.
    fn load_env_files(
        &self,
        entries: &[config::EnvFile],
        paths: &HashMap<String, String>,
        base: &HashMap<String, String>,
        skipped: &mut Vec<SkippedEnvFile>,
    ) -> Result<env::EnvMap, Error> {
        let skip = |index: usize, entry: &config::EnvFile, reason: SkipReason| {
            tracing::info!(
                service_id = %self.service,
                index,
                %reason,
                "skipping optional env file"
            );
            skipped.push(SkippedEnvFile {
                service: Some(self.service.clone()),
                index,
                span: entry.path.span.into(),
                reason,
            });
        };
        load_env_files(self.config_dir, entries, paths, base, self.pinned, skip).map_err(
            |EnvFileFailure {
                 index,
                 entry,
                 cause,
             }| match cause {
                EnvFileCause::Path(source) => {
                    self.interpolation_error(Site::EnvFilePath { index }, &entry.path, source)
                }
                EnvFileCause::Load(source) => Error::EnvFile {
                    service: self.service.clone(),
                    index,
                    span: entry.path.span.into(),
                    source,
                },
                EnvFileCause::Value { path, key, source } => {
                    let site = Site::EnvFileValue {
                        index,
                        path: path.into_boxed_path(),
                        key,
                    };
                    self.interpolation_error(site, &entry.path, source)
                }
            },
        )
    }
}

/// The session-wide `env_file`, loaded the way every service loads its own and layered beneath
/// each service's.
///
/// Paths and values see `supervisor_environment` with the session's `pinned` variables on top,
/// and each file also sees the files before it and its own earlier lines.
/// A line `pinned` names is dropped, so the pinned value is what later lines see.
/// Every `optional` entry that was not loaded is appended to `skipped`.
///
/// # Errors
///
/// Returns [`Error::SessionInterpolation`] when a path or value references a variable that
/// cannot be substituted, and [`Error::SessionEnvFile`] when a file cannot be loaded.
pub(crate) fn load_session_env_files(
    config_dir: &Path,
    entries: &[config::EnvFile],
    supervisor_environment: &HashMap<String, String>,
    pinned: &SessionEnvironment,
    skipped: &mut Vec<SkippedEnvFile>,
) -> Result<env::EnvMap, Error> {
    let environment = pinned.layered_over(supervisor_environment);
    let skip = |index: usize, entry: &config::EnvFile, reason: SkipReason| {
        tracing::info!(index, %reason, "skipping optional top-level env file");
        skipped.push(SkippedEnvFile {
            service: None,
            index,
            span: entry.path.span.into(),
            reason,
        });
    };
    load_env_files(
        config_dir,
        entries,
        &environment,
        &environment,
        pinned,
        skip,
    )
    .map_err(
        |EnvFileFailure {
             index,
             entry,
             cause,
         }| {
            let span = entry.path.span.into();
            match cause {
                EnvFileCause::Path(source) => Error::SessionInterpolation {
                    site: SessionSite::EnvFilePath { index },
                    span,
                    source,
                },
                EnvFileCause::Load(source) => Error::SessionEnvFile {
                    index,
                    span,
                    source,
                },
                EnvFileCause::Value { path, key, source } => Error::SessionInterpolation {
                    site: SessionSite::EnvFileValue {
                        index,
                        path: path.into_boxed_path(),
                        key,
                    },
                    span,
                    source,
                },
            }
        },
    )
}

/// Why the `env_file` entry at `index` could not be loaded, before the caller says whose list
/// it belongs to.
struct EnvFileFailure<'a> {
    index: usize,
    entry: &'a config::EnvFile,
    cause: EnvFileCause,
}

/// What went wrong with one `env_file` entry.
enum EnvFileCause {
    /// The path references a variable that cannot be substituted.
    Path(env::InterpolationError),
    /// The file could not be read or parsed.
    Load(env::Error),
    /// The value of `key` in the file at `path` references a variable that cannot be substituted.
    Value {
        path: PathBuf,
        key: String,
        source: env::InterpolationError,
    },
}

/// Load one `env_file` list in order, the way every list loads: the session-wide one and each
/// service's own.
///
/// Each path resolves against `paths`.
/// Each file's values expand over `base`, the files before it, and its own earlier lines.
/// A line `pinned` names is dropped, so the pinned value `base` holds is what later lines see.
/// An `optional` entry whose path references an unset variable, or that does not point at a
/// file, goes to `skip` instead of being loaded; a present optional file participates fully,
/// including parse errors.
fn load_env_files<'a>(
    config_dir: &Path,
    entries: &'a [config::EnvFile],
    paths: &HashMap<String, String>,
    base: &HashMap<String, String>,
    pinned: &SessionEnvironment,
    mut skip: impl FnMut(usize, &config::EnvFile, SkipReason),
) -> Result<env::EnvMap, EnvFileFailure<'a>> {
    let mut loaded = env::EnvMap::new();
    let mut current = base.clone();
    for (index, entry) in entries.iter().enumerate() {
        let failure = |cause| EnvFileFailure {
            index,
            entry,
            cause,
        };
        let path = match env::resolve_path(config_dir, entry.path.as_ref(), paths) {
            Ok(path) => path,
            Err(env::InterpolationError::Unset { variable }) if entry.optional => {
                skip(index, entry, SkipReason::UnsetVariable { variable });
                continue;
            }
            Err(source) => return Err(failure(EnvFileCause::Path(source))),
        };
        if entry.optional && !path.is_file() {
            skip(index, entry, SkipReason::NotAFile { path });
            continue;
        }
        let parsed = env::load_env_files_sync(std::slice::from_ref(&path))
            .map_err(|source| failure(EnvFileCause::Load(source)))?;
        let expanded = env::expand_env_values(&parsed, &current, &|key| pinned.pins(key)).map_err(
            |env::ValueError { key, source }| {
                failure(EnvFileCause::Value {
                    path: path.clone(),
                    key,
                    source,
                })
            },
        )?;
        current.extend(expanded.clone());
        loaded.extend(expanded);
    }
    Ok(loaded)
}
