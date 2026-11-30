//! Attach-mode startup and diagnostics.

use std::fmt::Write as _;

use micromux_control::{
    AmbiguousSelection, ControlError, ProbeReport, SelectError, SessionSelector, SocketProbeDetail,
    SocketProbeStatus,
};

use crate::options::Options;

/// Resolve a live session and run the existing TUI over its remote mirror.
pub(crate) async fn run(options: &Options, raw_session: Option<&str>) -> Result<(), crate::Error> {
    if !micromux_control::transport_supported() {
        return Err(crate::Error::Message(
            "the micromux control plane is not supported on this platform".to_string(),
        ));
    }

    let cwd = std::env::current_dir()?;
    let selector = raw_session.map(SessionSelector::parse);
    let resolved =
        micromux_control::resolve_selector(&cwd, selector, options.config_path.as_deref())
            .await
            .map_err(|error| crate::Error::Message(format_select_error(error, "attach")))?;
    let config_path = std::path::PathBuf::from(&resolved.info.config_path);
    let remote = micromux_tui::RemoteSource::connect(resolved.endpoint, cwd)
        .await
        .map_err(|error| crate::Error::Message(format_control_error(error, "attach")))?;

    // Before anything that may warn, so the warnings reach the log.
    let _log_guard = crate::setup_logging(options)?;
    let project_ui = crate::ui_settings::project_ui_config(&config_path).await;
    let printer = crate::DiagnosticsPrinter::new(
        options.color_choice.unwrap_or(termcolor::ColorChoice::Auto),
    );
    let mouse = crate::ui_settings::mouse_options(
        options.ui_setting_flags(),
        project_ui.as_ref(),
        &printer,
    )
    .await?;

    let shutdown = micromux::CancellationToken::new();
    crate::spawn_shutdown_handler(shutdown.clone());
    let terminal = remote.terminal();
    let app = micromux_tui::App::new(
        micromux_tui::SessionSource::Remote(remote),
        Some(terminal),
        shutdown,
        micromux_tui::ViewOptions {
            pretty_json: !options.no_pretty_json_logs,
            mouse,
        },
    );
    Ok(app.render().await?)
}

/// Explains why `micromux <client> --session` found no single session to use.
pub(crate) fn format_select_error(error: SelectError, client: &str) -> String {
    match error {
        SelectError::NoSession(report) => format_no_session(&report, client),
        SelectError::Ambiguous(ambiguous) => format_ambiguous(&ambiguous),
        SelectError::Busy(message) if message.contains("protocol mismatch") => indoc::formatdoc!(
            r"
                {message}
                upgrade one side so the {client} client and session use compatible control protocol versions"
        ),
        SelectError::Busy(message) => indoc::formatdoc!(
            r"
            {message}
            try again, or choose another session"
        ),
        SelectError::Unsupported => {
            "the micromux control plane is not supported on this platform".to_string()
        }
        SelectError::Control(error) => format_control_error(error, client),
    }
}

fn format_no_session(report: &ProbeReport, client: &str) -> String {
    let mut message = report.summary.clone();
    if let Some(config_path) = &report.config_path {
        let _ = indoc::writedoc!(
            message,
            r"

            config: {config_path}"
        );
    }
    if !report.runtime_dirs.is_empty() {
        message.push_str(indoc::indoc! {r"

            runtime directories:"});
        for runtime_dir in &report.runtime_dirs {
            let status = if runtime_dir.usable {
                "usable".to_string()
            } else {
                format!(
                    "unusable: {}",
                    runtime_dir.error.as_deref().unwrap_or("unknown error")
                )
            };
            let _ = write!(message, "\n  {} ({status})", runtime_dir.path);
        }
    }
    if !report.socket_probes.is_empty() {
        message.push_str(indoc::indoc! {r"

            socket probes:"});
        for probe in &report.socket_probes {
            let _ = write!(message, "\n  {}", format_probe(probe));
        }
    }
    let listed_absent = report
        .socket_probes
        .iter()
        .filter(|probe| matches!(probe.status, SocketProbeStatus::Absent))
        .count();
    let unlisted_absent = report.absent_probe_count.saturating_sub(listed_absent);
    if unlisted_absent > 0 {
        let _ = write!(
            message,
            "\n  … and {unlisted_absent} more endpoint(s) with nothing listening"
        );
    }
    let _ = indoc::writedoc!(
        message,
        r"

            start the session with `micromux serve` or the MCP `start_session` tool, then run `micromux {client}` again"
    );
    message
}

fn format_probe(probe: &SocketProbeDetail) -> String {
    let status = match probe.status {
        SocketProbeStatus::Session => "session",
        SocketProbeStatus::Absent => "absent",
        SocketProbeStatus::ProtocolMismatch => "protocol mismatch",
        SocketProbeStatus::Unreachable => "unreachable",
    };
    match &probe.message {
        Some(detail) => format!("{} -> {status} ({detail})", probe.endpoint),
        None => format!("{} -> {status}", probe.endpoint),
    }
}

fn format_ambiguous(ambiguous: &AmbiguousSelection) -> String {
    let mut message = ambiguous.message.clone();
    message.push_str(indoc::indoc! {r"

        matching sessions:"});
    for session in &ambiguous.candidates {
        let _ = write!(
            message,
            "\n  {} (pid {}, config {})",
            session.name, session.pid, session.config_path,
        );
        let _ = write!(
            message,
            "\n    selectors: --session pid:{} | --session name:{} | --session hash:{}",
            session.pid, session.name, session.id,
        );
    }
    message
}

/// Explains why the `micromux <client>` client could not talk to the session it selected.
pub(crate) fn format_control_error(error: ControlError, client: &str) -> String {
    match error {
        ControlError::ProtocolMismatch { peer, ours } => format!(
            "control protocol version mismatch: session={peer}, {client}_client={ours}; upgrade one side"
        ),
        other => format!("failed to connect the {client} client: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use micromux_control::{PROTOCOL_VERSION, SessionInfo};

    #[test]
    fn ambiguous_diagnostic_lists_concrete_selectors() {
        let message = format_ambiguous(&AmbiguousSelection {
            message: "matched two".to_string(),
            candidates: vec![SessionInfo {
                session: None,
                protocol_version: PROTOCOL_VERSION,
                id: "abc123".to_string(),
                pid: 42,
                start_time: 1,
                name: "api".to_string(),
                working_dir: "/project".to_string(),
                config_path: "/project/micromux.yaml".to_string(),
                services: Vec::new(),
                services_truncated: false,
                reservations_truncated: false,
                micromux_version: "test".to_string(),
                capabilities: None,
            }],
        });

        assert!(message.contains("--session pid:42"));
        assert!(message.contains("--session name:api"));
        assert!(message.contains("--session hash:abc123"));
    }
}
