use super::{
    DynamicMutationResult, GREP_PATTERN_MAX_BYTES, McpServer, MutationResult, RestartAndWaitResult,
    SessionMutationResult, SessionRef, StartDynamicAndWaitResult, StopSessionResult,
    WaitForExitResult, WaitForExitStatus, WaitResult, best_effort_mutation_cursor, compile_grep,
    matching_service, parse_since_text, session_has_service, session_selector, unknown_arguments,
};
use crate::select::ToolError;
use crate::tools::health::health_attempt_matches_snapshot;
use crate::tools::logs::{
    MergedFollowPage, follow_all_after_seq, follow_gap, merge_follow_pages, next_follow_cursor,
    truncate_wait_matches,
};
use color_eyre::eyre;
use micromux::{Execution, HealthAttempt, LogLine, ServiceCommandAck, ServiceSnapshot};
use micromux_control::{PROTOCOL_VERSION, ServiceBrief, SessionInfo};
use similar_asserts::assert_eq;
use std::collections::BTreeMap;
use std::time::Duration;

#[cfg(unix)]
mod unix;

#[test]
fn mutations_continue_without_the_optional_log_cursor() {
    assert_eq!(
        best_effort_mutation_cursor(
            "api",
            Err(ToolError::Busy("disk log reader unavailable".to_string()))
        ),
        None
    );
    assert_eq!(best_effort_mutation_cursor("api", Ok(42)), Some(42));
}

#[test]
fn grep_regex_compilation_has_an_explicit_memory_bound() {
    assert!(compile_grep("grep", Some("error|warn")).is_ok());

    let oversized_input = "a".repeat(GREP_PATTERN_MAX_BYTES + 1);
    assert!(compile_grep("grep", Some(&oversized_input)).is_err());

    let oversized = "a?".repeat(100_000);
    assert!(compile_grep("grep", Some(&oversized)).is_err());
}

/// Agents never type into a service: the control protocol carries PTY input and resizes for
/// attached TUIs, but no MCP code may send them.
#[test]
fn mcp_never_sends_terminal_requests() -> eyre::Result<()> {
    // Spelled in halves so this test does not match itself.
    let forbidden = [concat!("Send", "Input"), concat!("Resize", "Terminal")];
    let mut pending = vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
    let mut scanned = 0;
    while let Some(path) = pending.pop() {
        if path.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path)?;
        scanned += 1;
        for name in forbidden {
            assert!(
                !source.contains(name),
                "{} references the terminal request {name}",
                path.display()
            );
        }
    }
    assert!(scanned > 1, "found no MCP sources to scan");
    Ok(())
}

#[test]
fn declared_arguments_pass_and_a_tool_without_any_rejects_all() -> eyre::Result<()> {
    let server = McpServer::new();
    let get_logs = server
        .tool_router
        .get("get_logs")
        .ok_or_else(|| eyre::eyre!("missing get_logs tool"))?;
    let declared = serde_json::json!({ "service": "api", "grep": "x", "tail": 5 });
    assert_eq!(unknown_arguments(get_logs, declared.as_object()), None);
    assert_eq!(unknown_arguments(get_logs, None), None);

    let list_sessions = server
        .tool_router
        .get("list_sessions")
        .ok_or_else(|| eyre::eyre!("missing list_sessions tool"))?;
    let any = serde_json::json!({ "session": "a" });
    assert!(unknown_arguments(list_sessions, any.as_object()).is_some());
    Ok(())
}

/// The unknown-argument check compares against each schema's top-level `properties`, so a
/// tool whose schema had none would reject every argument.
#[test]
fn every_tool_schema_lists_its_arguments() {
    let server = McpServer::new();
    for tool in server.tool_router.list_all() {
        assert!(
            tool.input_schema
                .get("properties")
                .is_some_and(serde_json::Value::is_object),
            "{} has no top-level properties",
            tool.name
        );
    }
}

#[test]
fn server_builds_typed_tool_schemas() -> eyre::Result<()> {
    let server = McpServer::new();
    let tools = server.tool_router.list_all();
    let restart = tools
        .iter()
        .find(|tool| tool.name == "restart_service_and_wait")
        .ok_or_else(|| eyre::eyre!("missing restart_service_and_wait tool"))?;
    assert!(
        restart
            .description
            .as_deref()
            .is_some_and(|description| description.contains("hot-reload"))
    );
    let input_properties = restart
        .input_schema
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| eyre::eyre!("missing input properties"))?;
    assert!(input_properties.contains_key("service"));
    assert!(input_properties.contains_key("timeout_secs"));
    assert!(input_properties.contains_key("log_limit"));

    let output_schema = serde_json::to_string(&schemars::schema_for!(super::RestartAndWaitResult))?;
    assert!(output_schema.contains("previous_generation"));
    assert!(output_schema.contains("run_generation"));
    assert!(output_schema.contains("snapshot"));
    assert!(output_schema.contains("diagnosis"));
    assert!(output_schema.contains("session"));
    assert!(!output_schema.contains("session_ref"));
    let ensure_schema =
        serde_json::to_string(&schemars::schema_for!(super::EnsureServiceReadyResult))?;
    assert!(ensure_schema.contains("diagnosis"));
    for name in [
        "start_dynamic_service",
        "start_dynamic_service_and_wait",
        "replace_dynamic_service",
        "renew_dynamic_service",
        "stop_dynamic_service",
        "get_service_events",
        "validate_config",
        "reconcile_config",
        "ensure_service_ready",
        "wait_for_exit",
        "get_health_history",
        "get_session_env",
    ] {
        assert!(
            tools.iter().any(|tool| tool.name == name),
            "missing {name} tool"
        );
    }
    // The reservation tools act for the current project's session only.
    for name in [
        "reserve_resource",
        "renew_reservation",
        "release_resource",
        "wait_for_reservation",
    ] {
        let tool = tools
            .iter()
            .find(|tool| tool.name == name)
            .ok_or_else(|| eyre::eyre!("missing {name} tool"))?;
        let properties = tool
            .input_schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| eyre::eyre!("missing {name} input properties"))?;
        assert!(properties.contains_key("resource"), "{name}");
        assert!(!properties.contains_key("session"), "{name}");
    }
    for name in ["start_dynamic_service", "replace_dynamic_service"] {
        let description = tools
            .iter()
            .find(|tool| tool.name == name)
            .and_then(|tool| tool.description.as_deref())
            .ok_or_else(|| eyre::eyre!("missing {name} description"))?;
        assert!(description.contains("from_service equal to service"));
        assert!(description.contains("extra_args re-append"));
    }
    for surface in [
        "capabilities.dynamic_services",
        "start_dynamic_service_and_wait",
        "idempotency_key",
        "renew_dynamic_service",
        "reconcile_config",
        "validate_config",
        "get_service_events",
        "ensure_service_ready",
        "wait_for_exit",
        "get_health_history",
        "get_session_env",
        "start_dynamic_service` remains the way to run a command under the session",
        "micromux attach",
    ] {
        assert!(
            super::INSTRUCTIONS.contains(surface),
            "missing {surface} guidance"
        );
    }
    Ok(())
}

fn session_info(id: &str, services: &[&str]) -> SessionInfo {
    SessionInfo {
        session: None,
        protocol_version: PROTOCOL_VERSION,
        id: id.to_string(),
        pid: 4321,
        start_time: 0,
        name: "proj".to_string(),
        working_dir: "/w".to_string(),
        config_path: "/w/micromux.yaml".to_string(),
        services: services
            .iter()
            .map(|name| ServiceBrief {
                id: (*name).into(),
                name: (*name).to_string(),
            })
            .collect(),
        services_truncated: false,
        reservations_truncated: false,
        micromux_version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: None,
    }
}

fn test_session_ref() -> SessionRef {
    SessionRef {
        session: "proj".to_string(),
        id: "abc".to_string(),
        pid: 123,
        config_path: "/w/micromux.yaml".to_string(),
    }
}

fn assert_json_keys(value: &impl serde::Serialize, expected: &[&str]) -> eyre::Result<()> {
    let value = serde_json::to_value(value)?;
    let mut actual = value
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect::<Vec<_>>())
        .ok_or_else(|| eyre::eyre!("receipt did not serialize as an object"))?;
    actual.sort_unstable();
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn dynamic_capability_preflight_names_the_target_config() -> eyre::Result<()> {
    let info = session_info("h", &["svc"]);

    let error = McpServer::require_dynamic_capability(&info)
        .err()
        .ok_or_else(|| eyre::eyre!("missing capability was accepted"))?;

    assert!(error.message.contains("PolicyDenied"));
    assert!(error.message.contains("/w/micromux.yaml"));
    Ok(())
}

#[test]
fn session_selector_is_the_hash_form() {
    let info = session_info("b8b6127be329991b", &["rag-ui"]);
    assert_eq!(session_selector(&info), "hash:b8b6127be329991b");
}

#[test]
fn session_has_service_matches_by_id_or_name_only() {
    let info = session_info("h", &["rag-ui"]);
    assert!(session_has_service(&info, "rag-ui"));
    assert!(!session_has_service(&info, "api"));
    assert!(!session_has_service(&info, "rag"));
}

#[test]
fn mutation_result_serializes_flat_session_fields() -> eyre::Result<()> {
    let result = MutationResult {
        session_ref: test_session_ref(),
        accepted: vec![ServiceCommandAck {
            service: "api".to_string(),
            observed_generation: 7,
        }],
        service: "api".to_string(),
        generation: Some(7),
        log_cursor: Some(42),
    };

    let value = serde_json::to_value(result)?;
    assert_eq!(value.get("session"), Some(&serde_json::json!("proj")));
    assert_eq!(value.get("id"), Some(&serde_json::json!("abc")));
    assert_eq!(value.get("pid"), Some(&serde_json::json!(123)));
    assert_eq!(
        value.get("config_path"),
        Some(&serde_json::json!("/w/micromux.yaml"))
    );
    assert_eq!(value.get("service"), Some(&serde_json::json!("api")));
    assert_eq!(value.get("generation"), Some(&serde_json::json!(7)));
    assert_eq!(value.get("log_cursor"), Some(&serde_json::json!(42)));
    let mut keys = value
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "accepted",
            "config_path",
            "generation",
            "id",
            "log_cursor",
            "pid",
            "service",
            "session"
        ]
    );
    Ok(())
}

#[test]
fn session_mutation_receipts_have_exact_flat_key_sets() -> eyre::Result<()> {
    let restart_all = SessionMutationResult {
        session_ref: test_session_ref(),
        accepted: Vec::new(),
    };
    assert_json_keys(
        &restart_all,
        &["accepted", "config_path", "id", "pid", "session"],
    )?;

    let stop = StopSessionResult {
        stopped: true,
        session_ref: test_session_ref(),
        note: None,
    };
    assert_json_keys(
        &stop,
        &["config_path", "id", "note", "pid", "session", "stopped"],
    )?;
    Ok(())
}

#[test]
fn dynamic_and_bundle_receipts_have_exact_flat_key_sets() -> eyre::Result<()> {
    let dynamic = DynamicMutationResult {
        session_ref: test_session_ref(),
        receipt: micromux_control::DynamicServiceAck {
            service: "debug".to_string(),
            revision: 2,
            observed_generation: 1,
            expires_at_unix_ms: Some(1234),
            command: vec!["true".to_string()],
            working_dir: Some("/w".to_string()),
            ports: Vec::new(),
            env_keys: Vec::new(),
            restart: micromux::RestartPolicy::Never,
            healthcheck_configured: false,
            already_retired: false,
            idempotent_replay: false,
        },
    };
    assert_json_keys(
        &dynamic,
        &[
            "already_retired",
            "command",
            "config_path",
            "env_keys",
            "expires_at_unix_ms",
            "healthcheck_configured",
            "id",
            "idempotent_replay",
            "observed_generation",
            "pid",
            "ports",
            "restart",
            "revision",
            "service",
            "session",
            "working_dir",
        ],
    )?;

    let snapshot = ServiceSnapshot::initial(
        "svc".to_string(),
        "svc".to_string(),
        Vec::new(),
        None,
        micromux::RestartPolicy::Never,
        Vec::new(),
        None,
    );
    let bundle = RestartAndWaitResult {
        session_ref: test_session_ref(),
        service: "svc".to_string(),
        previous_generation: 1,
        run_generation: 2,
        outcome: WaitResult::healthy("svc".to_string(), 2),
        snapshot,
        logs: Vec::new(),
        logs_truncated: false,
        events: Vec::new(),
        diagnosis: None,
    };
    assert_json_keys(
        &bundle,
        &[
            "config_path",
            "events",
            "id",
            "logs",
            "logs_truncated",
            "outcome",
            "pid",
            "previous_generation",
            "run_generation",
            "service",
            "session",
            "snapshot",
        ],
    )?;

    Ok(())
}

// The double-flattened bundles are exactly what these key-set pins protect: a colliding
// field name in SessionRef, the ack, or the body would silently shadow on the wire.
#[test]
fn wait_bundles_have_exact_flat_key_sets() -> eyre::Result<()> {
    let start_bundle = StartDynamicAndWaitResult {
        session_ref: test_session_ref(),
        receipt: micromux_control::DynamicServiceAck {
            service: "debug".to_string(),
            revision: 1,
            observed_generation: 0,
            // None must be absent from the JSON, not null: the unbounded-lease shape.
            expires_at_unix_ms: None,
            command: vec!["true".to_string()],
            working_dir: None,
            ports: Vec::new(),
            env_keys: Vec::new(),
            restart: micromux::RestartPolicy::Never,
            healthcheck_configured: false,
            already_retired: false,
            idempotent_replay: false,
        },
        outcome: WaitResult::healthy("debug".to_string(), 1),
        snapshot: ServiceSnapshot::initial(
            "debug".to_string(),
            "debug".to_string(),
            Vec::new(),
            None,
            micromux::RestartPolicy::Never,
            Vec::new(),
            None,
        ),
        logs: Vec::new(),
        logs_truncated: false,
        events: Vec::new(),
        diagnosis: None,
    };
    assert_json_keys(
        &start_bundle,
        &[
            "already_retired",
            "command",
            "config_path",
            "env_keys",
            "events",
            "healthcheck_configured",
            "id",
            "idempotent_replay",
            "logs",
            "logs_truncated",
            "observed_generation",
            "outcome",
            "pid",
            "ports",
            "restart",
            "revision",
            "service",
            "session",
            "snapshot",
        ],
    )?;

    let exit = WaitForExitResult {
        session_ref: test_session_ref(),
        service: "job".to_string(),
        status: WaitForExitStatus::Exited,
        exit_code: Some(3),
        run_generation: 1,
        snapshot: ServiceSnapshot::initial(
            "job".to_string(),
            "job".to_string(),
            Vec::new(),
            None,
            micromux::RestartPolicy::Never,
            Vec::new(),
            None,
        ),
        logs: Vec::new(),
        logs_truncated: false,
        waited_secs: 1,
    };
    assert_json_keys(
        &exit,
        &[
            "config_path",
            "exit_code",
            "id",
            "logs",
            "logs_truncated",
            "pid",
            "run_generation",
            "service",
            "session",
            "snapshot",
            "status",
            "waited_secs",
        ],
    )?;
    Ok(())
}

#[test]
fn enrichment_resolves_by_id_not_name() {
    // A service whose human name differs from its id. UnknownService enrichment must match by
    // id only (the session resolves services by id), so a session reachable only by the *name*
    // is never suggested as a retarget — otherwise the caller loops back to the same session.
    let mut info = session_info("h", &[]);
    info.services = vec![ServiceBrief {
        id: "web".into(),
        name: "frontend".to_string(),
    }];
    // find_service discovery still matches either identifier.
    assert!(session_has_service(&info, "frontend"));
    assert!(session_has_service(&info, "web"));
    // Enrichment resolves by id only.
    let snapshot = ServiceSnapshot::initial(
        "web".to_string(),
        "frontend".to_string(),
        Vec::new(),
        None,
        micromux::RestartPolicy::Never,
        Vec::new(),
        None,
    );
    assert!(
        matching_service(vec![snapshot], "frontend")
            .is_some_and(|snapshot| snapshot.id != "frontend")
    );
}

#[test]
fn targeted_service_lookup_prefers_an_exact_id_over_an_earlier_name() {
    let named = ServiceSnapshot::initial(
        "api".to_string(),
        "web".to_string(),
        Vec::new(),
        None,
        micromux::RestartPolicy::Never,
        Vec::new(),
        None,
    );
    let exact = ServiceSnapshot::initial(
        "web".to_string(),
        "frontend".to_string(),
        Vec::new(),
        None,
        micromux::RestartPolicy::Never,
        Vec::new(),
        None,
    );

    let matched = matching_service(vec![named, exact], "web");

    assert_eq!(matched.map(|snapshot| snapshot.id), Some("web".to_string()));
}

#[test]
fn wait_result_keeps_present_null_fields() -> eyre::Result<()> {
    let exited = serde_json::to_value(WaitResult::exited("svc".to_string(), None, 7))?;
    assert!(
        exited
            .get("exit_code")
            .is_some_and(serde_json::Value::is_null)
    );

    let mut snapshot = ServiceSnapshot::initial(
        "svc".to_string(),
        "svc".to_string(),
        Vec::new(),
        None,
        micromux::RestartPolicy::Never,
        Vec::new(),
        None,
    );
    snapshot.execution = Execution::Running;
    snapshot.run_generation = 7;
    let timeout = serde_json::to_value(WaitResult::timeout("svc".to_string(), 1, &snapshot, None))?;
    assert!(
        timeout
            .get("health")
            .is_some_and(serde_json::Value::is_null)
    );
    assert!(
        timeout
            .get("uptime_secs")
            .is_some_and(serde_json::Value::is_null)
    );
    assert!(
        timeout
            .get("latest_healthcheck")
            .is_some_and(serde_json::Value::is_null)
    );
    Ok(())
}

#[test]
fn health_enrichment_is_current_running_generation_only() {
    let mut snapshot = ServiceSnapshot::initial(
        "svc".to_string(),
        "svc".to_string(),
        Vec::new(),
        Some(micromux::HealthcheckConfig {
            retries: 1,
            interval: Duration::from_secs(1),
            timeout: Duration::from_secs(1),
        }),
        micromux::RestartPolicy::Never,
        Vec::new(),
        None,
    );
    snapshot.execution = Execution::Running;
    snapshot.run_generation = 2;
    let mut healthcheck = HealthAttempt {
        run_generation: 2,
        attempt: 1,
        command: "curl -fsS localhost".to_string(),
        output: Vec::new(),
        result: None,
    };

    assert!(health_attempt_matches_snapshot(&snapshot, &healthcheck));

    healthcheck.run_generation = 3;
    assert!(!health_attempt_matches_snapshot(&snapshot, &healthcheck));

    healthcheck.run_generation = 2;
    snapshot.execution = Execution::Exited;
    assert!(!health_attempt_matches_snapshot(&snapshot, &healthcheck));
}

#[test]
fn follow_cursor_is_last_delivered_seq_for_strict_after_protocol() {
    let lines = vec![
        LogLine {
            seq: 10,
            run_generation: 1,
            timestamp_unix_ms: 1_700_000_000_010,
            line: "a".to_string(),
        },
        LogLine {
            seq: 11,
            run_generation: 1,
            timestamp_unix_ms: 1_700_000_000_011,
            line: "b".to_string(),
        },
    ];

    assert_eq!(next_follow_cursor(&lines, Some(9)), Some(11));
    assert_eq!(next_follow_cursor(&[], Some(11)), Some(11));
    assert_eq!(next_follow_cursor(&[], None), None);
}

#[test]
fn follow_gap_reports_evicted_lines() {
    let lines = vec![LogLine {
        seq: 15,
        run_generation: 2,
        timestamp_unix_ms: 1_700_000_000_015,
        line: "newest retained".to_string(),
    }];

    assert!(follow_gap(&lines, None, Some(10), None).is_some());
    assert!(follow_gap(&lines, None, Some(14), None).is_none());
    assert!(follow_gap(&[], None, Some(10), None).is_none());
    assert!(follow_gap(&[], Some(15), Some(10), None).is_some());
    assert!(follow_gap(&lines, None, None, None).is_none());
    assert!(follow_gap(&lines, None, Some(10), Some(2)).is_none());
}

#[test]
fn wait_log_limit_advances_only_to_last_returned_match() {
    let mut entries = vec![
        entry("api", 11, 100),
        entry("api", 12, 101),
        entry("api", 13, 102),
    ];

    let (next_seq, truncated) = truncate_wait_matches(&mut entries, 20, false, 2);

    assert!(truncated);
    assert_eq!(next_seq, 12);
    assert_eq!(entries.len(), 2);
}

#[test]
fn wait_log_limit_preserves_split_record_boundary() {
    let mut entries = vec![
        entry("api", 11, 100),
        entry("api", 11, 101),
        entry("api", 12, 102),
    ];

    let (next_seq, truncated) = truncate_wait_matches(&mut entries, 20, false, 1);

    assert!(truncated);
    assert_eq!(next_seq, 11);
    assert_eq!(
        entries.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
        vec![11, 11]
    );
}

#[test]
fn wait_log_split_record_without_dropped_matches_advances_to_raw_cursor() {
    let mut entries = vec![entry("api", 11, 100), entry("api", 11, 101)];

    let (next_seq, truncated) = truncate_wait_matches(&mut entries, 20, false, 1);

    assert!(!truncated);
    assert_eq!(next_seq, 20);
    assert_eq!(
        entries.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
        vec![11, 11]
    );
}

#[test]
fn wait_log_complete_page_advances_past_filtered_records() {
    let mut entries = vec![entry("api", 11, 100)];

    let (next_seq, truncated) = truncate_wait_matches(&mut entries, 20, false, 2);

    assert!(!truncated);
    assert_eq!(next_seq, 20);
    assert_eq!(entries.len(), 1);
}

#[test]
fn since_numeric_accepts_epoch_seconds() {
    assert_eq!(parse_since_text("0").unwrap(), 0);
    assert_eq!(parse_since_text("42").unwrap(), 42_000);
    assert_eq!(
        parse_since_text("1782911696789").unwrap(),
        1_782_911_696_789
    );
}

#[test]
fn follow_all_cursor_map_reserves_zero_for_before_first_entry() {
    let mut cursors = BTreeMap::new();
    assert_eq!(follow_all_after_seq(&cursors, "api"), None);

    cursors.insert("api".to_string(), 12);
    assert_eq!(follow_all_after_seq(&cursors, "api"), Some(12));
    assert_eq!(follow_all_after_seq(&cursors, "worker"), Some(0));
}

fn entry(service: &str, seq: u64, timestamp_unix_ms: u64) -> crate::logproc::ProcessedEntry {
    crate::logproc::ProcessedEntry {
        service: Some(service.to_string()),
        seq,
        run_generation: 1,
        timestamp_unix_ms,
        source_timestamp_unix_ms: None,
        line: format!("{service}-{seq}"),
        level: None,
        message: None,
        fields: BTreeMap::new(),
    }
}

fn source_entry(
    service: &str,
    seq: u64,
    timestamp_unix_ms: u64,
    source_timestamp_unix_ms: u64,
) -> crate::logproc::ProcessedEntry {
    crate::logproc::ProcessedEntry {
        source_timestamp_unix_ms: Some(source_timestamp_unix_ms),
        ..entry(service, seq, timestamp_unix_ms)
    }
}

fn page(
    service: &str,
    after_seq: Option<u64>,
    raw_next_seq: Option<u64>,
    entries: Vec<crate::logproc::ProcessedEntry>,
) -> MergedFollowPage {
    MergedFollowPage {
        service: service.to_string(),
        after_seq,
        raw_next_seq,
        gap: None,
        entries,
        truncated: false,
    }
}

#[test]
fn merged_follow_initial_tail_advances_every_service_cursor() {
    let merged = merge_follow_pages(
        vec![
            page("api", None, Some(10), vec![entry("api", 8, 300)]),
            page("worker", None, Some(7), vec![entry("worker", 7, 100)]),
            page("empty", None, None, Vec::new()),
        ],
        1,
        true,
    );

    assert!(merged.truncated);
    assert_eq!(merged.entries.len(), 1);
    assert_eq!(
        merged
            .entries
            .first()
            .and_then(|entry| entry.service.as_deref()),
        Some("api")
    );
    assert_eq!(merged.next.get("api"), Some(&10));
    assert_eq!(merged.next.get("worker"), Some(&7));
    assert_eq!(merged.next.get("empty"), Some(&0));
}

#[test]
fn merged_follow_truncated_page_only_advances_returned_entries() {
    let merged = merge_follow_pages(
        vec![
            page(
                "api",
                Some(4),
                Some(20),
                vec![entry("api", 5, 100), entry("api", 6, 400)],
            ),
            page("worker", Some(9), Some(30), vec![entry("worker", 10, 200)]),
        ],
        2,
        false,
    );

    assert!(merged.truncated);
    let returned = merged
        .entries
        .iter()
        .map(|entry| (entry.service.as_deref(), entry.seq))
        .collect::<Vec<_>>();
    assert_eq!(returned, vec![(Some("api"), 5), (Some("worker"), 10)]);
    assert_eq!(merged.next.get("api"), Some(&5));
    assert_eq!(merged.next.get("worker"), Some(&10));
}

#[test]
fn merged_follow_limit_preserves_split_record_boundary() {
    let merged = merge_follow_pages(
        vec![page(
            "api",
            Some(4),
            Some(6),
            vec![
                entry("api", 5, 100),
                entry("api", 5, 101),
                entry("api", 6, 102),
            ],
        )],
        1,
        false,
    );

    assert!(merged.truncated);
    assert_eq!(
        merged
            .entries
            .iter()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>(),
        vec![5, 5]
    );
    assert_eq!(merged.next.get("api"), Some(&5));
}

#[test]
fn merged_follow_tail_limit_preserves_split_record_boundary() {
    let merged = merge_follow_pages(
        vec![page(
            "api",
            None,
            Some(6),
            vec![
                entry("api", 5, 100),
                entry("api", 6, 101),
                entry("api", 6, 102),
            ],
        )],
        1,
        true,
    );

    assert!(merged.truncated);
    assert_eq!(
        merged
            .entries
            .iter()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>(),
        vec![6, 6]
    );
    assert_eq!(merged.next.get("api"), Some(&6));
}

#[test]
fn merged_follow_preserves_service_sequence_order_over_source_timestamps() {
    let merged = merge_follow_pages(
        vec![page(
            "api",
            Some(4),
            Some(6),
            vec![
                source_entry("api", 5, 200, 300),
                source_entry("api", 6, 250, 100),
            ],
        )],
        1,
        false,
    );

    assert!(merged.truncated);
    assert_eq!(merged.entries.first().map(|entry| entry.seq), Some(5));
    assert_eq!(merged.next.get("api"), Some(&5));
}

#[test]
fn merged_follow_truncated_page_advances_services_with_no_matches() {
    let mut noisy = page("noisy", Some(40), Some(50), Vec::new());
    noisy.truncated = true;
    let merged = merge_follow_pages(
        vec![
            noisy,
            page("api", Some(4), Some(5), vec![entry("api", 5, 100)]),
        ],
        1,
        false,
    );

    assert!(merged.truncated);
    assert_eq!(merged.next.get("api"), Some(&5));
    assert_eq!(merged.next.get("noisy"), Some(&50));
}

#[test]
fn server_truncated_page_advances_past_filtered_records_when_merged_page_is_complete() {
    let mut filtered = page("api", Some(4), Some(50), vec![entry("api", 5, 100)]);
    filtered.truncated = true;
    let merged = merge_follow_pages(vec![filtered], 10, false);

    assert!(merged.truncated);
    assert_eq!(merged.entries.len(), 1);
    assert_eq!(merged.next.get("api"), Some(&50));
}

#[tokio::test]
async fn session_start_is_disabled_by_default() {
    let result = McpServer::new()
        .start_for_target(std::path::PathBuf::from("."))
        .await;

    assert!(result.is_err());
}
