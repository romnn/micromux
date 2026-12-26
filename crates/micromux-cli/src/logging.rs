use std::path::Path;
use std::time::Duration;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Filter(#[from] tracing_subscriber::filter::ParseError),
    #[error(transparent)]
    Subscriber(#[from] tracing::subscriber::SetGlobalDefaultError),
}

#[derive(Debug)]
pub enum LogFile<'a> {
    RollingLog { cache_dir: &'a Path },
    LogFile { path: &'a Path },
}

fn prune_old_rolling_logs(cache_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("micromux.log") {
            continue;
        }
        let expired = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .map(|modified| {
                modified
                    .elapsed()
                    .is_ok_and(|age| age > Duration::from_hours(168))
            })
            .unwrap_or(false);
        if expired && let Err(err) = std::fs::remove_file(entry.path()) {
            tracing::debug!(?err, "failed to remove old rolling log file");
        }
    }
}

/// The filter used unless `RUST_LOG` replaces it.
///
/// The MCP SDK records requests and responses at `debug` and their payloads at `trace`, and a
/// `get_session_env` result holds environment values, so its `rmcp` target never logs below
/// `info` however verbose the level.
fn default_log_directive(level: tracing::metadata::Level) -> String {
    let level_name = |level: tracing::metadata::Level| level.to_string().to_ascii_lowercase();
    ["none".to_string()]
        .into_iter()
        .chain(
            ["micromux_cli", "micromux_tui", "micromux"]
                .into_iter()
                .map(|pkg| format!("{pkg}={}", level_name(level))),
        )
        .chain(std::iter::once(format!(
            "rmcp={}",
            level_name(level.min(tracing::metadata::Level::INFO))
        )))
        .collect::<Vec<String>>()
        .join(",")
}

/// Opens the log file that `--log-file` or `MICROMUX_LOG_FILE` names.
///
/// Every process that got the name adds to the file, such as a session and the proxy it starts,
/// so none of them may remove or truncate it.
fn open_log_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// Setup logging
///
/// # Errors
/// - If the logging directive cannot be parsed.
/// - If the global tracing subscriber cannot be installed.
pub fn setup(
    log_level: Option<tracing::metadata::Level>,
    log_file: &LogFile<'_>,
) -> Result<tracing_appender::non_blocking::WorkerGuard, Error> {
    let (log_writer, guard) = match log_file {
        LogFile::RollingLog { cache_dir } => {
            prune_old_rolling_logs(cache_dir);
            let file_appender =
                RollingFileAppender::new(Rotation::DAILY, cache_dir, "micromux.log");
            tracing_appender::non_blocking(file_appender)
        }
        LogFile::LogFile { path } => tracing_appender::non_blocking(open_log_file(path)?),
    };

    let default_log_level = log_level.unwrap_or(tracing::metadata::Level::WARN);
    let default_env_filter = tracing_subscriber::filter::EnvFilter::builder()
        .with_regex(true)
        .with_default_directive(default_log_level.into())
        .parse(default_log_directive(default_log_level))?;

    // Only honor RUST_LOG when it is set *and* non-empty; an empty value must fall back to the
    // default filter rather than building an empty directive that silences everything.
    let use_rust_log_override = std::env::var(EnvFilter::DEFAULT_ENV).is_ok_and(|s| !s.is_empty());
    let env_filter = if use_rust_log_override {
        match tracing_subscriber::filter::EnvFilter::builder()
            .with_env_var(EnvFilter::DEFAULT_ENV)
            .try_from_env()
        {
            Ok(env_filter) => env_filter,
            Err(err) => {
                eprintln!("invalid log filter: {err}");
                eprintln!("falling back to default logging");
                default_env_filter
            }
        }
    } else {
        default_env_filter
    };

    let fmt_layer_pretty_compact = tracing_subscriber::fmt::Layer::new()
        .compact()
        .with_ansi(false)
        .with_writer(log_writer);

    let subscriber = tracing_subscriber::registry()
        .with(fmt_layer_pretty_compact)
        .with(env_filter);
    tracing::subscriber::set_global_default(subscriber)?;
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use color_eyre::eyre;
    use similar_asserts::assert_eq;
    use tracing::metadata::Level;

    use super::{default_log_directive, open_log_file};

    /// A process that opens a log file another one still writes to loses neither's lines.
    #[test]
    fn processes_share_a_log_file() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("micromux.log");
        let mut session = open_log_file(&path)?;
        writeln!(session, "session started")?;
        let mut proxy = open_log_file(&path)?;
        writeln!(proxy, "proxy started")?;
        writeln!(session, "session stopped")?;

        assert_eq!(
            std::fs::read_to_string(&path)?,
            indoc::indoc! {"
                session started
                proxy started
                session stopped
            "}
        );
        Ok(())
    }

    /// Verbose levels raise micromux's own targets but never let `rmcp` record tool results.
    #[test]
    fn default_filter_caps_the_mcp_sdk_at_info() {
        let debug = default_log_directive(Level::DEBUG);
        assert!(debug.contains("micromux=debug"), "{debug}");
        assert!(debug.contains("rmcp=info"), "{debug}");
        assert!(!debug.contains("rmcp=debug"), "{debug}");

        let trace = default_log_directive(Level::TRACE);
        assert!(trace.contains("rmcp=info"), "{trace}");

        // A quieter level stays quiet.
        let warn = default_log_directive(Level::WARN);
        assert!(warn.contains("rmcp=warn"), "{warn}");
    }
}
