use super::{
    Config, ConfigError, ControlConfig, DynamicServicesPolicy, HealthCheckDefaults, Service,
    SessionConfig, UiConfig, parse, parse_duration, parse_optional,
};
use crate::diagnostics::DiagnosticExt;
use crate::{
    DiskLogRetention, LogDisplay, LogLimit, LogRetention, ServiceKind, StructuredLogLevel,
    config::InvalidCommandReason,
    service::{RestartPolicy, StartupMode},
};
use codespan_reporting::diagnostic::{Diagnostic, Label};
use indexmap::IndexMap;
use std::path::Path;
use yaml_spanned::{Mapping, Sequence, Spanned, Value, value::Kind};

/// Known top-level keys for a service definition (including accepted aliases). Used to warn
/// about typos that would otherwise silently drop an entire config block.
const KNOWN_SERVICE_KEYS: &[&str] = &[
    "name",
    "kind",
    "run",
    "disabled",
    "command",
    "working_dir",
    "cwd",
    "directory",
    "env_file",
    "environment",
    "depends_on",
    "healthcheck",
    "ports",
    "restart",
    "stop_grace_period",
    "stop_signal",
    "cleanup",
    "color",
    "logs",
    "resource",
];

const KNOWN_HEALTHCHECK_TIMING_KEYS: &[&str] = &[
    "start_delay",
    "startup_delay",
    "initial_delay",
    "interval",
    "timeout",
    "retries",
];

const KNOWN_HEALTHCHECK_KEYS: &[&str] = &[
    "test",
    "start_delay",
    "startup_delay",
    "initial_delay",
    "interval",
    "timeout",
    "retries",
];

const KNOWN_CONFIG_KEYS: &[&str] = &[
    "git",
    "version",
    "name",
    "strict",
    "ui",
    "control",
    "restart",
    "healthcheck",
    "logs",
    "session",
    "allocate_ports",
    "routes",
    "proxy",
    "env_file",
    "services",
];

/// Most `allocate_ports` names or `routes` one session may list.
///
/// Together with the length limits on names and hosts, this keeps a session's description within
/// one control-protocol frame, so the session stays discoverable.
const MAX_SESSION_ENTRIES: usize = 256;

/// Warn (or, in strict mode, error) about mapping keys that the parser does not recognize.
pub(super) fn warn_unknown_keys<F: Copy>(
    mapping: &Mapping,
    known: &[&str],
    context: &str,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) {
    for (key, _value) in mapping {
        let Some(key_name) = key.as_str() else {
            continue;
        };
        if !known.contains(&key_name) {
            diagnostics.push(
                Diagnostic::warning_or_error(strict)
                    .with_message(format!("unknown {context} field `{key_name}`"))
                    .with_labels(vec![
                        Label::primary(file_id, key.span).with_message("unknown field"),
                    ]),
            );
        }
    }
}

fn parse_string_value(
    value: &yaml_spanned::Spanned<Value>,
    message: &str,
) -> Result<String, ConfigError> {
    match &value.inner {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        Value::Bool(b) => Ok(b.to_string()),
        other => Err(ConfigError::UnexpectedType {
            message: message.to_string(),
            expected: vec![Kind::String, Kind::Number, Kind::Bool],
            found: other.kind(),
            span: value.span().into(),
        }),
    }
}

fn parse_environment(
    mapping: &yaml_spanned::Mapping,
) -> Result<IndexMap<Spanned<String>, Spanned<String>>, ConfigError> {
    let Some(value) = mapping.get("environment") else {
        return Ok(IndexMap::new());
    };
    let (_span, env_mapping) = expect_mapping(value, "environment must be a mapping".into())?;

    let mut env = IndexMap::new();
    for (k, v) in env_mapping {
        let key = parse::<String>(k)?;
        let raw = parse_string_value(v, "environment values must be scalar")?;
        env.insert(
            key,
            Spanned {
                span: v.span,
                inner: raw,
            },
        );
    }
    Ok(env)
}

fn parse_env_file(mapping: &yaml_spanned::Mapping) -> Result<Vec<super::EnvFile>, ConfigError> {
    let Some(value) = mapping.get("env_file") else {
        return Ok(vec![]);
    };
    let mut env_files = vec![];

    let mut push_item = |item: &Spanned<Value>| -> Result<(), ConfigError> {
        match item {
            Spanned {
                span,
                inner: Value::String(path),
            } => {
                env_files.push(super::EnvFile {
                    path: Spanned {
                        span: *span,
                        inner: path.clone(),
                    },
                    optional: false,
                });
            }
            Spanned {
                span: _,
                inner: Value::Mapping(m),
            } => {
                let Some(path_value) = m.get("path") else {
                    return Err(ConfigError::MissingKey {
                        key: "path".to_string(),
                        message: "env_file entries must have a 'path'".to_string(),
                        span: item.span().into(),
                    });
                };
                let (path_span, path) =
                    expect_string(path_value, "env_file.path must be a string".into())?;
                let optional = match m.get("optional") {
                    None => false,
                    Some(Spanned {
                        span: _,
                        inner: Value::Bool(optional),
                    }) => *optional,
                    Some(other) => {
                        return Err(ConfigError::UnexpectedType {
                            message: "env_file.optional must be a boolean".to_string(),
                            expected: vec![Kind::Bool],
                            found: other.kind(),
                            span: other.span().into(),
                        });
                    }
                };
                env_files.push(super::EnvFile {
                    path: Spanned {
                        span: *path_span,
                        inner: path.clone(),
                    },
                    optional,
                });
            }
            _ => {
                return Err(ConfigError::UnexpectedType {
                    message: "env_file entries must be a string or mapping".to_string(),
                    expected: vec![Kind::String, Kind::Mapping],
                    found: item.kind(),
                    span: item.span().into(),
                });
            }
        }
        Ok(())
    };

    match &value.inner {
        Value::Sequence(seq) => {
            for item in seq {
                push_item(item)?;
            }
        }
        Value::String(_) | Value::Mapping(_) => {
            push_item(value)?;
        }
        other => {
            return Err(ConfigError::UnexpectedType {
                message: "env_file must be a sequence, string, or mapping".to_string(),
                expected: vec![Kind::Sequence, Kind::String, Kind::Mapping],
                found: other.kind(),
                span: value.span().into(),
            });
        }
    }

    Ok(env_files)
}

fn parse_depends_on(
    mapping: &yaml_spanned::Mapping,
) -> Result<Vec<super::Dependency>, ConfigError> {
    let Some(value) = mapping.get("depends_on") else {
        return Ok(vec![]);
    };
    let seq = expect_sequence(value, "depends_on must be a sequence".into())?;
    let mut deps = vec![];
    for item in seq {
        match item {
            Spanned {
                span,
                inner: Value::String(name),
            } => {
                deps.push(super::Dependency {
                    name: Spanned {
                        span: *span,
                        inner: name.clone(),
                    },
                    condition: None,
                });
            }
            Spanned {
                span: _,
                inner: Value::Mapping(m),
            } => {
                let Some(name_value) = m.get("name") else {
                    return Err(ConfigError::MissingKey {
                        key: "name".to_string(),
                        message: "depends_on entries must have a 'name'".to_string(),
                        span: item.span().into(),
                    });
                };
                let name = parse::<String>(name_value)?;
                let condition = parse_optional::<super::DependencyCondition>(m.get("condition"))?;
                deps.push(super::Dependency { name, condition });
            }
            _ => {
                return Err(ConfigError::UnexpectedType {
                    message: "depends_on entries must be a string or mapping".to_string(),
                    expected: vec![Kind::String, Kind::Mapping],
                    found: item.kind(),
                    span: item.span().into(),
                });
            }
        }
    }
    Ok(deps)
}

fn parse_ports(mapping: &yaml_spanned::Mapping) -> Result<Vec<Spanned<String>>, ConfigError> {
    let Some(value) = mapping.get("ports") else {
        return Ok(vec![]);
    };
    let seq = expect_sequence(value, "ports must be a sequence".into())?;
    let mut ports = vec![];
    for item in seq {
        let raw = parse_string_value(item, "ports entries must be a scalar")?;
        ports.push(Spanned {
            span: item.span,
            inner: raw,
        });
    }
    Ok(ports)
}

fn parse_restart_value(value: &yaml_spanned::Spanned<Value>) -> Result<RestartPolicy, ConfigError> {
    let raw = parse_string_value(value, "restart must be a string")?;
    let normalized = raw.trim().to_ascii_lowercase();
    let policy = match normalized.as_str() {
        "always" => RestartPolicy::Always,
        "unless-stopped" | "unless_stopped" => RestartPolicy::UnlessStopped,
        "never" | "no" => RestartPolicy::Never,
        _ => {
            let prefix = "on-failure";
            if let Some(rest) = normalized
                .strip_prefix(prefix)
                .or_else(|| normalized.strip_prefix("on_failure"))
            {
                // Bare `on-failure` means restart indefinitely on non-zero exit (Compose
                // semantics); `on-failure:N` caps the number of automatic restarts at N.
                // The separator is one or more of `:`, `=`, or whitespace — the same
                // grammar the published schema's `[:=\s]+` states — so `on-failure3`
                // is rejected on both sides.
                let max_attempts = if rest.is_empty() {
                    None
                } else {
                    let count = rest
                        .trim_start_matches(|c: char| c == ':' || c == '=' || c.is_whitespace());
                    if count.len() == rest.len() {
                        return Err(ConfigError::InvalidValue {
                            message: format!("invalid restart policy `{raw}`"),
                            span: value.span().into(),
                        });
                    }
                    Some(
                        count
                            .parse::<usize>()
                            .map_err(|_| ConfigError::InvalidValue {
                                message: format!("invalid restart policy `{raw}`"),
                                span: value.span().into(),
                            })?,
                    )
                };
                RestartPolicy::OnFailure { max_attempts }
            } else {
                return Err(ConfigError::InvalidValue {
                    message: format!("invalid restart policy `{raw}`"),
                    span: value.span().into(),
                });
            }
        }
    };
    Ok(policy)
}

fn parse_restart(mapping: &yaml_spanned::Mapping) -> Result<Option<RestartPolicy>, ConfigError> {
    mapping.get("restart").map(parse_restart_value).transpose()
}

pub fn expect_sequence<'a>(
    value: &'a yaml_spanned::Spanned<Value>,
    message: Option<&'a str>,
) -> Result<&'a Sequence, ConfigError> {
    value
        .as_sequence()
        .ok_or_else(|| ConfigError::UnexpectedType {
            message: message.unwrap_or("expected sequence").to_string(),
            expected: vec![Kind::Sequence],
            found: value.kind(),
            span: value.span().into(),
        })
}

pub fn expect_mapping<'a>(
    value: &'a yaml_spanned::Spanned<Value>,
    message: Option<&'a str>,
) -> Result<(&'a yaml_spanned::spanned::Span, &'a Mapping), ConfigError> {
    let mapping = value
        .as_mapping()
        .ok_or_else(|| ConfigError::UnexpectedType {
            message: message.unwrap_or("expected mapping").to_string(),
            expected: vec![Kind::Mapping],
            found: value.kind(),
            span: value.span().into(),
        })?;
    Ok((value.span(), mapping))
}

pub fn expect_string<'a>(
    value: &'a yaml_spanned::Spanned<Value>,
    message: Option<&'a str>,
) -> Result<(&'a yaml_spanned::spanned::Span, &'a String), ConfigError> {
    let string = value
        .as_string()
        .ok_or_else(|| ConfigError::UnexpectedType {
            message: message.unwrap_or("expected string").to_string(),
            expected: vec![Kind::String],
            found: value.kind(),
            span: value.span().into(),
        })?;
    Ok((value.span(), string))
}

pub fn parse_ui_config<F: Copy>(
    value: &yaml_spanned::Spanned<Value>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<UiConfig, ConfigError> {
    let Some(value) = value.get("ui") else {
        return Ok(UiConfig::default());
    };
    let (_span, mapping) = expect_mapping(value, "ui config must be a mapping".into())?;
    warn_unknown_keys(
        mapping,
        &["width", "pretty_json_logs", "mouse", "copy_on_select"],
        "ui",
        file_id,
        strict,
        diagnostics,
    );
    let width = parse_optional::<usize>(mapping.get("width"))?;
    let pretty_json_logs = parse_optional::<bool>(mapping.get("pretty_json_logs"))?
        .map(Spanned::into_inner)
        .unwrap_or(true);
    let mouse = parse_mouse_config(mapping.get("mouse"), file_id, strict, diagnostics)?;
    let copy_on_select =
        parse_optional::<bool>(mapping.get("copy_on_select"))?.map(Spanned::into_inner);
    Ok(UiConfig {
        width,
        pretty_json_logs,
        mouse,
        copy_on_select,
    })
}

/// Parses `ui.mouse`, which is either a bool for every part or a mapping of the parts it sets.
pub(super) fn parse_mouse_config<F: Copy>(
    value: Option<&yaml_spanned::Spanned<Value>>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<super::MouseConfig, ConfigError> {
    let Some(value) = value else {
        return Ok(super::MouseConfig::default());
    };
    match &value.inner {
        Value::Bool(enabled) => Ok(super::MouseConfig::all(*enabled)),
        Value::Mapping(mapping) => {
            warn_unknown_keys(
                mapping,
                &["select", "navigate", "scroll"],
                "ui.mouse",
                file_id,
                strict,
                diagnostics,
            );
            let part = |name| {
                parse_optional::<bool>(mapping.get(name)).map(|part| part.map(Spanned::into_inner))
            };
            Ok(super::MouseConfig {
                select: part("select")?,
                navigate: part("navigate")?,
                scroll: part("scroll")?,
            })
        }
        _ => Err(ConfigError::UnexpectedType {
            message: "ui.mouse must be a boolean or a mapping of select, navigate and scroll"
                .to_string(),
            expected: vec![Kind::Bool, Kind::Mapping],
            found: value.kind(),
            span: value.span().into(),
        }),
    }
}

/// Parse the optional top-level control policy.
pub fn parse_control<F: Copy>(
    value: &yaml_spanned::Spanned<Value>,
    config_dir: &Path,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<ControlConfig, ConfigError> {
    let control = value.get("control");
    let mapping = control
        .map(|control| expect_mapping(control, "control config must be a mapping".into()))
        .transpose()?
        .map(|(_, mapping)| mapping);
    if let Some(mapping) = mapping {
        warn_unknown_keys(
            mapping,
            &["enabled", "dynamic_services"],
            "control",
            file_id,
            strict,
            diagnostics,
        );
    }
    let enabled = mapping
        .map(|mapping| parse_optional::<bool>(mapping.get("enabled")))
        .transpose()?
        .flatten()
        .map(Spanned::into_inner)
        .unwrap_or(true);
    let dynamic = mapping.and_then(|mapping| mapping.get("dynamic_services"));
    let dynamic_services = parse_dynamic_services(
        dynamic,
        value.span(),
        config_dir,
        file_id,
        strict,
        diagnostics,
    )?;

    Ok(ControlConfig {
        enabled,
        dynamic_services,
    })
}

fn parse_dynamic_services<F: Copy>(
    dynamic: Option<&yaml_spanned::Spanned<Value>>,
    default_span: &yaml_spanned::spanned::Span,
    config_dir: &Path,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<DynamicServicesPolicy, ConfigError> {
    let dynamic_mapping = dynamic
        .map(|dynamic| expect_mapping(dynamic, "control.dynamic_services must be a mapping".into()))
        .transpose()?
        .map(|(_, mapping)| mapping);
    if let Some(dynamic_mapping) = dynamic_mapping {
        warn_unknown_keys(
            dynamic_mapping,
            &[
                "enabled",
                "allowed_working_roots",
                "max_services",
                "max_lifetime",
            ],
            "control.dynamic_services",
            file_id,
            strict,
            diagnostics,
        );
    }
    // Fall back to `DynamicServicesPolicy::default()` per field so the parser and the
    // programmatic default cannot drift apart.
    let defaults = DynamicServicesPolicy::default();
    let dynamic_enabled = dynamic_mapping
        .map(|mapping| parse_optional::<bool>(mapping.get("enabled")))
        .transpose()?
        .flatten()
        .map(Spanned::into_inner)
        .unwrap_or(defaults.enabled);
    let max_services = dynamic_mapping
        .and_then(|mapping| mapping.get("max_services"))
        .map(|value| parse_positive_usize(value, "control.dynamic_services.max_services"))
        .transpose()?
        .unwrap_or(defaults.max_services);
    let max_lifetime = parse_lease(
        dynamic_mapping.and_then(|mapping| mapping.get("max_lifetime")),
        defaults.max_lifetime,
    )?;
    // Roots are canonicalized eagerly so policy checks compare canonical paths; with the
    // feature disabled the roots are never consulted, so a stale path must not fail the load.
    let allowed_working_roots = parse_dynamic_roots(
        dynamic,
        dynamic_mapping,
        default_span,
        config_dir,
        dynamic_enabled,
    )?;
    if dynamic_enabled && allowed_working_roots.is_empty() {
        let span = dynamic.map(|value| value.span).unwrap_or(*default_span);
        diagnostics.push(
            Diagnostic::warning_or_error(strict)
                .with_message(
                    "control.dynamic_services.allowed_working_roots is empty; every dynamic \
                     service will be denied",
                )
                .with_labels(vec![
                    Label::primary(file_id, span).with_message("empty allowed_working_roots"),
                ]),
        );
    }

    Ok(DynamicServicesPolicy {
        enabled: dynamic_enabled,
        allowed_working_roots,
        max_services,
        max_lifetime,
    })
}

fn parse_lease(
    value: Option<&yaml_spanned::Spanned<Value>>,
    default: Option<std::time::Duration>,
) -> Result<Option<std::time::Duration>, ConfigError> {
    let Some(value) = value else {
        return Ok(default);
    };
    if value.as_str() == Some("none") {
        return Ok(None);
    }
    parse_duration(Some(value)).map(|duration| duration.map(Spanned::into_inner))
}

fn parse_dynamic_roots(
    dynamic: Option<&yaml_spanned::Spanned<Value>>,
    dynamic_mapping: Option<&Mapping>,
    default_span: &yaml_spanned::spanned::Span,
    config_dir: &Path,
    enabled: bool,
) -> Result<Vec<std::path::PathBuf>, ConfigError> {
    let root_values = dynamic_mapping
        .and_then(|mapping| mapping.get("allowed_working_roots"))
        .map(|value| {
            expect_sequence(
                value,
                "control.dynamic_services.allowed_working_roots must be a sequence".into(),
            )
        })
        .transpose()?;
    let roots = match root_values {
        Some(values) => values
            .iter()
            .map(|value| Ok((parse::<String>(value)?.into_inner(), value.span)))
            .collect::<Result<Vec<_>, ConfigError>>()?,
        None => vec![(
            ".".to_string(),
            dynamic.map_or(*default_span, |value| value.span),
        )],
    };
    // Roots are paths, so like every other configured path they only see the supervisor's own
    // environment.
    let environment: std::collections::HashMap<String, String> = std::env::vars().collect();
    roots
        .into_iter()
        .map(|(root, span)| {
            let path =
                crate::env::resolve_path(config_dir, &root, &environment).map_err(|err| {
                    ConfigError::InvalidValue {
                        message: format!("cannot resolve allowed working root `{root}`: {err}"),
                        span: span.into(),
                    }
                })?;
            // With dynamic services disabled the roots are never consulted, so a root that no
            // longer exists on disk must not fail an otherwise valid config.
            if !enabled {
                return Ok(path);
            }
            std::fs::canonicalize(&path).map_err(|err| ConfigError::InvalidValue {
                message: format!(
                    "failed to canonicalize allowed working root `{}`: {err}",
                    path.display()
                ),
                span: span.into(),
            })
        })
        .collect()
}

fn parse_positive_usize(
    value: &yaml_spanned::Spanned<Value>,
    field: &str,
) -> Result<usize, ConfigError> {
    let parsed = parse::<usize>(value)?;
    let parsed = parsed.into_inner();
    if parsed == 0 {
        return Err(ConfigError::InvalidValue {
            message: format!("{field} must be greater than zero"),
            span: value.span().into(),
        });
    }
    Ok(parsed)
}

fn parse_log_limit(
    value: &yaml_spanned::Spanned<Value>,
    field: &str,
) -> Result<LogLimit, ConfigError> {
    if let Some(raw) = value.as_str() {
        let normalized = raw.trim().to_ascii_lowercase();
        if matches!(normalized.as_str(), "unbounded" | "unlimited" | "none") {
            return Ok(LogLimit::Unbounded);
        }
    }
    Ok(LogLimit::bounded(parse_positive_usize(value, field)?))
}

fn warn_overridden_log_alias<F: Copy>(
    mapping: &Mapping,
    memory: &Mapping,
    key: &str,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) {
    let Some(alias_value) = mapping.get(key) else {
        return;
    };
    let Some(memory_value) = memory.get(key) else {
        return;
    };

    diagnostics.push(
        Diagnostic::warning_or_error(strict)
            .with_message(format!("logs.{key} is overridden by logs.memory.{key}"))
            .with_labels(vec![
                Label::primary(file_id, memory_value.span)
                    .with_message("this nested value is used"),
                Label::secondary(file_id, alias_value.span).with_message("this alias is ignored"),
            ]),
    );
}

/// Parse a `logs` config block and apply any specified values to `base`.
fn parse_log_retention<F: Copy>(
    value: Option<&yaml_spanned::Spanned<Value>>,
    base: LogRetention,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<LogRetention, ConfigError> {
    let Some(value) = value else {
        return Ok(base);
    };
    let (_span, mapping) = expect_mapping(value, "logs config must be a mapping".into())?;
    warn_unknown_keys(
        mapping,
        &[
            "retained_runs",
            "runs",
            "history",
            "max_lines",
            "max_bytes",
            "memory",
            "level",
            "timestamps",
            "filter_fields",
            "fields",
        ],
        "logs",
        file_id,
        strict,
        diagnostics,
    );

    let mut retention = base;
    if let Some(value) = mapping
        .get("retained_runs")
        .or_else(|| mapping.get("runs"))
        .or_else(|| mapping.get("history"))
    {
        retention.disk = DiskLogRetention {
            retained_runs: parse_positive_usize(value, "retained_runs")?,
        };
    }

    let memory = mapping
        .get("memory")
        .map(|memory| {
            expect_mapping(memory, "logs.memory must be a mapping".into())
                .map(|(_span, memory)| memory)
        })
        .transpose()?;

    if let Some(value) = mapping.get("max_lines") {
        retention.memory.max_lines = parse_log_limit(value, "max_lines")?;
    }
    if let Some(value) = mapping.get("max_bytes") {
        retention.memory.max_bytes = parse_log_limit(value, "max_bytes")?;
    }

    if let Some(memory) = memory {
        warn_unknown_keys(
            memory,
            &["max_lines", "max_bytes"],
            "logs.memory",
            file_id,
            strict,
            diagnostics,
        );
        warn_overridden_log_alias(mapping, memory, "max_lines", file_id, strict, diagnostics);
        warn_overridden_log_alias(mapping, memory, "max_bytes", file_id, strict, diagnostics);
        if let Some(value) = memory.get("max_lines") {
            retention.memory.max_lines = parse_log_limit(value, "memory.max_lines")?;
        }
        if let Some(value) = memory.get("max_bytes") {
            retention.memory.max_bytes = parse_log_limit(value, "memory.max_bytes")?;
        }
    }

    Ok(retention)
}

/// Parse the viewer settings of a `logs` config block over the inherited `base`.
///
/// `level`, `timestamps`, and `filter_fields` replace the inherited value.
/// `fields` merges into it key by key, so a service lists only the fields it treats differently.
fn parse_log_display(
    value: Option<&yaml_spanned::Spanned<Value>>,
    base: &LogDisplay,
) -> Result<LogDisplay, ConfigError> {
    let Some(value) = value else {
        return Ok(base.clone());
    };
    let (_span, mapping) = expect_mapping(value, "logs config must be a mapping".into())?;
    let level = match mapping.get("level") {
        Some(value) => parse_log_level_threshold(value)?,
        None => base.level,
    };
    let timestamps = parse_optional::<bool>(mapping.get("timestamps"))?
        .map_or(base.timestamps, Spanned::into_inner);
    let filter_fields = parse_optional::<bool>(mapping.get("filter_fields"))?
        .map_or(base.filter_fields, Spanned::into_inner);
    let mut hide_fields = base.hide_fields.clone();
    if let Some(fields) = mapping.get("fields") {
        let (_span, fields) = expect_mapping(fields, "logs.fields must be a mapping".into())?;
        for (key, mode) in fields {
            let key = parse::<String>(key)?.into_inner();
            let hide = parse_field_mode(mode)?;
            hide_fields.retain(|hidden| *hidden != key);
            if hide {
                hide_fields.push(key);
            }
        }
    }
    Ok(LogDisplay {
        level,
        timestamps,
        filter_fields,
        hide_fields,
    })
}

/// Parse a `logs.fields` value, returning whether the field is hidden.
fn parse_field_mode(value: &yaml_spanned::Spanned<Value>) -> Result<bool, ConfigError> {
    let (span, raw) = expect_string(value, Some("logs.fields values must be hide or show"))?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "hide" => Ok(true),
        "show" => Ok(false),
        _ => Err(ConfigError::InvalidValue {
            message: format!("unknown field mode `{raw}`; expected hide or show"),
            span: span.into(),
        }),
    }
}

/// Parse a viewer level threshold; `all` and `trace` both mean every level.
fn parse_log_level_threshold(
    value: &yaml_spanned::Spanned<Value>,
) -> Result<Option<StructuredLogLevel>, ConfigError> {
    let (span, raw) = expect_string(value, Some("logs.level must be a string"))?;
    if raw.trim().eq_ignore_ascii_case("all") {
        return Ok(None);
    }
    match StructuredLogLevel::parse(raw) {
        // Lines without a level always show, so a trace threshold hides nothing.
        Some(StructuredLogLevel::Trace) => Ok(None),
        Some(level) => Ok(Some(level)),
        None => Err(ConfigError::InvalidValue {
            message: format!(
                "unknown log level `{raw}`; expected all, trace, debug, info, warn, error, or fatal"
            ),
            span: span.into(),
        }),
    }
}

fn invalid_empty_command(raw_command: &str, span: yaml_spanned::spanned::Span) -> ConfigError {
    ConfigError::InvalidCommand {
        command: raw_command.to_string(),
        reason: InvalidCommandReason::EmptyCommand,
        span: span.into(),
    }
}

pub fn normalize_command(
    command: &[Spanned<String>],
    raw_command: &str,
    span: yaml_spanned::spanned::Span,
) -> Result<(Spanned<String>, Vec<Spanned<String>>), ConfigError> {
    let Some(first) = command.first() else {
        return Err(invalid_empty_command(raw_command, span));
    };

    match first.as_str() {
        "CMD" => {
            let Some(program) = command.get(1).cloned() else {
                return Err(invalid_empty_command(raw_command, span));
            };
            Ok((
                program,
                command.get(2..).map(<[_]>::to_vec).unwrap_or_default(),
            ))
        }
        "CMD-SHELL" => {
            let Some(rest) = command.get(1..).filter(|rest| !rest.is_empty()) else {
                return Err(invalid_empty_command(raw_command, span));
            };
            // Only the CMD-SHELL arm needs the span-free lowering; the other arms pass the
            // spanned parts through untouched.
            let plain = command
                .iter()
                .map(|part| part.as_ref().clone())
                .collect::<Vec<_>>();
            let normalized = crate::spec::normalize_command(&plain)
                .map_err(|_| invalid_empty_command(raw_command, span))?;
            let command_span = yaml_spanned::spanned::Span {
                start: rest.first().map_or(span.start, |part| part.span.start),
                end: rest.last().map_or(span.end, |part| part.span.end),
            };
            let prefix_span = first.span;
            let Some(program) = normalized.first() else {
                return Err(invalid_empty_command(raw_command, span));
            };
            let args = normalized
                .iter()
                .enumerate()
                .skip(1)
                .map(|(index, part)| Spanned {
                    span: if index + 1 == normalized.len() {
                        command_span
                    } else {
                        prefix_span
                    },
                    inner: part.clone(),
                })
                .collect();
            Ok((
                Spanned {
                    span: prefix_span,
                    inner: program.clone(),
                },
                args,
            ))
        }
        _ => Ok((
            first.clone(),
            command.get(1..).map(<[_]>::to_vec).unwrap_or_default(),
        )),
    }
}

pub fn parse_command(
    value: &yaml_spanned::Spanned<Value>,
) -> Result<(Spanned<String>, Vec<Spanned<String>>), ConfigError> {
    match value {
        Spanned {
            span,
            inner: Value::String(raw_command),
        } => {
            let trimmed = raw_command.trim_start();
            if let Some(rest) = trimmed
                .strip_prefix("CMD-SHELL")
                .and_then(|s| s.strip_prefix(char::is_whitespace))
            {
                let rest = rest.trim_start();
                if rest.is_empty() {
                    return Err(ConfigError::InvalidCommand {
                        command: raw_command.clone(),
                        reason: InvalidCommandReason::EmptyCommand,
                        span: span.into(),
                    });
                }
                let cmd_shell = Spanned {
                    span: *span,
                    inner: "CMD-SHELL".to_string(),
                };
                let payload = Spanned {
                    span: *span,
                    inner: rest.to_string(),
                };
                return normalize_command(&[cmd_shell, payload], raw_command.as_str(), *span);
            }

            let command = shlex::split(raw_command).ok_or_else(|| ConfigError::InvalidCommand {
                command: raw_command.clone(),
                reason: InvalidCommandReason::FailedToSplit,
                span: span.into(),
            })?;

            // TODO: compute the actual spans by writing our own shlex that tracks positions
            let command = command
                .into_iter()
                .map(|value| Spanned {
                    span: *span,
                    inner: value,
                })
                .collect::<Vec<_>>();

            normalize_command(&command, raw_command.as_str(), *span)
        }
        Spanned {
            span,
            inner: Value::Sequence(command),
        } => {
            let command = command
                .iter()
                .map(|item| {
                    let raw = parse_string_value(item, "command entries must be a scalar")?;
                    Ok::<_, ConfigError>(Spanned {
                        span: item.span,
                        inner: raw,
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let raw_command = crate::shell_join(command.iter().map(|part| part.as_str()));
            normalize_command(&command, raw_command.as_str(), *span)
        }
        other => Err(ConfigError::UnexpectedType {
            message: "command must be a string or sequence".to_string(),
            expected: vec![Kind::String, Kind::Sequence],
            found: other.kind(),
            span: other.span().into(),
        }),
    }
}

fn parse_health_check<F: Copy>(
    mapping: &yaml_spanned::Mapping,
    defaults: &HealthCheckDefaults,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<Option<super::HealthCheck>, ConfigError> {
    mapping
        .get("healthcheck")
        .map(|value| {
            let healthcheck = value
                .as_mapping()
                .ok_or_else(|| ConfigError::UnexpectedType {
                    message: "healthcheck configuration must be a mapping".to_string(),
                    found: value.kind(),
                    expected: vec![Kind::Mapping],
                    span: value.span().into(),
                })?;
            warn_unknown_keys(
                healthcheck,
                KNOWN_HEALTHCHECK_KEYS,
                "healthcheck",
                file_id,
                strict,
                diagnostics,
            );
            let test = match healthcheck.get("test") {
                None => Err(ConfigError::MissingKey {
                    key: "test".to_string(),
                    message: "missing healthcheck test command".to_string(),
                    span: value.span().into(),
                }),
                Some(value) => parse_command(value),
            }?;
            let start_delay = parse_duration(
                healthcheck
                    .get("start_delay")
                    .or_else(|| healthcheck.get("startup_delay"))
                    .or_else(|| healthcheck.get("initial_delay")),
            )?
            .or_else(|| defaults.start_delay.clone());
            let interval = parse_positive_duration(
                parse_duration(healthcheck.get("interval"))?.or_else(|| defaults.interval.clone()),
                "healthcheck interval",
            )?;
            let retries = parse_optional::<usize>(healthcheck.get("retries"))?
                .or_else(|| defaults.retries.clone());
            let timeout = parse_positive_duration(
                parse_duration(healthcheck.get("timeout"))?.or_else(|| defaults.timeout.clone()),
                "healthcheck timeout",
            )?;
            Ok(super::HealthCheck {
                test,
                start_delay,
                interval,
                timeout,
                retries,
            })
        })
        .transpose()
}

fn parse_positive_duration(
    duration: Option<Spanned<std::time::Duration>>,
    name: &str,
) -> Result<Option<Spanned<std::time::Duration>>, ConfigError> {
    if let Some(duration) = &duration
        && duration.is_zero()
    {
        return Err(ConfigError::InvalidValue {
            message: format!("{name} must be greater than zero"),
            span: duration.span.into(),
        });
    }
    Ok(duration)
}

fn parse_stop_grace_period(
    duration: Option<Spanned<std::time::Duration>>,
) -> Result<Option<Spanned<std::time::Duration>>, ConfigError> {
    let duration = parse_positive_duration(duration, "stop grace period")?;
    if let Some(duration) = &duration
        && **duration > crate::spec::MAX_STOP_GRACE_PERIOD
    {
        return Err(ConfigError::InvalidValue {
            message: "stop grace period must not exceed 5m".to_string(),
            span: duration.span.into(),
        });
    }
    Ok(duration)
}

fn parse_stop_signal_value(
    value: &yaml_spanned::Spanned<Value>,
) -> Result<Spanned<crate::spec::StopSignal>, ConfigError> {
    use crate::spec::StopSignal;

    let raw = parse_string_value(value, "stop signal must be a string")?;
    let normalized = raw.trim().to_ascii_uppercase();
    // Accept both the canonical `SIGTERM` spelling and the short `TERM` form.
    let signal = match normalized.strip_prefix("SIG").unwrap_or(&normalized) {
        "TERM" => StopSignal::Term,
        "INT" => StopSignal::Int,
        "HUP" => StopSignal::Hup,
        "QUIT" => StopSignal::Quit,
        "USR1" => StopSignal::Usr1,
        "USR2" => StopSignal::Usr2,
        _ => {
            return Err(ConfigError::InvalidValue {
                message: format!(
                    "invalid stop signal `{raw}`; expected SIGTERM, SIGINT, SIGHUP, SIGQUIT, \
                     SIGUSR1, or SIGUSR2"
                ),
                span: value.span().into(),
            });
        }
    };
    Ok(Spanned {
        inner: signal,
        span: *value.span(),
    })
}

fn parse_stop_signal(
    mapping: &yaml_spanned::Mapping,
) -> Result<Option<Spanned<crate::spec::StopSignal>>, ConfigError> {
    mapping
        .get("stop_signal")
        .map(parse_stop_signal_value)
        .transpose()
}

fn parse_healthcheck_defaults<F: Copy>(
    value: &yaml_spanned::Spanned<Value>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<HealthCheckDefaults, ConfigError> {
    let Some(value) = value.get("healthcheck") else {
        return Ok(HealthCheckDefaults::default());
    };
    let (_span, mapping) = expect_mapping(value, "healthcheck defaults must be a mapping".into())?;
    warn_unknown_keys(
        mapping,
        KNOWN_HEALTHCHECK_TIMING_KEYS,
        "healthcheck defaults",
        file_id,
        strict,
        diagnostics,
    );
    Ok(HealthCheckDefaults {
        start_delay: parse_duration(
            mapping
                .get("start_delay")
                .or_else(|| mapping.get("startup_delay"))
                .or_else(|| mapping.get("initial_delay")),
        )?,
        interval: parse_positive_duration(
            parse_duration(mapping.get("interval"))?,
            "healthcheck interval",
        )?,
        timeout: parse_positive_duration(
            parse_duration(mapping.get("timeout"))?,
            "healthcheck timeout",
        )?,
        retries: parse_optional::<usize>(mapping.get("retries"))?,
    })
}

#[derive(Clone, Copy)]
struct ServiceDefaults<'a> {
    log_retention: LogRetention,
    log_display: &'a LogDisplay,
    restart_policy: &'a RestartPolicy,
    healthcheck: &'a HealthCheckDefaults,
}

fn parse_service<F: Copy>(
    value: &yaml_spanned::Spanned<Value>,
    name: &yaml_spanned::Spanned<String>,
    defaults: ServiceDefaults<'_>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<Service, ConfigError> {
    let (span, mapping) = expect_mapping(value, "service config must be a mapping".into())?;
    warn_unknown_keys(
        mapping,
        KNOWN_SERVICE_KEYS,
        "service",
        file_id,
        strict,
        diagnostics,
    );
    let name = parse_optional::<String>(mapping.get("name"))?.unwrap_or_else(|| name.clone());
    let kind = parse_kind(mapping)?;
    let startup_mode = parse_startup_mode(mapping, kind)?;
    let color = parse_optional::<bool>(mapping.get("color"))?;
    let working_dir = mapping
        .get("working_dir")
        .or_else(|| mapping.get("cwd"))
        .or_else(|| mapping.get("directory"));
    let working_dir = parse_optional::<String>(working_dir)?;
    let command = match mapping.get("command") {
        None => Err(ConfigError::MissingKey {
            key: "command".to_string(),
            message: "missing command".to_string(),
            span: span.into(),
        }),
        Some(value) => parse_command(value),
    }?;
    let healthcheck =
        parse_health_check(mapping, defaults.healthcheck, file_id, strict, diagnostics)?;

    let env_file = parse_env_file(mapping)?;
    let environment = parse_environment(mapping)?;
    let depends_on = parse_depends_on(mapping)?;
    let ports = parse_ports(mapping)?;
    let restart = parse_restart(mapping)?;
    if kind == ServiceKind::Job {
        validate_job(mapping, restart.as_ref())?;
    }
    // The top-level default targets services; a job that sets nothing never restarts.
    let restart_policy = restart.clone().unwrap_or_else(|| match kind {
        ServiceKind::Service => defaults.restart_policy.clone(),
        ServiceKind::Job => RestartPolicy::Never,
    });
    let stop_grace_period = parse_stop_grace_period(parse_duration(
        mapping.get("stop_grace_period"),
    )?)?
    .unwrap_or(Spanned {
        inner: crate::spec::DEFAULT_STOP_GRACE_PERIOD,
        span: *span,
    });
    let stop_signal = parse_stop_signal(mapping)?.unwrap_or(Spanned {
        inner: crate::spec::StopSignal::default(),
        span: *span,
    });
    let cleanup = parse_cleanup(mapping.get("cleanup"), file_id, strict, diagnostics)?;
    let log_retention = parse_log_retention(
        mapping.get("logs"),
        defaults.log_retention,
        file_id,
        strict,
        diagnostics,
    )?;
    let log_display = parse_log_display(mapping.get("logs"), defaults.log_display)?;
    let resource = parse_resource(mapping)?;

    Ok(Service {
        name,
        kind,
        startup_mode,
        command,
        working_dir,
        env_file,
        environment,
        depends_on,
        healthcheck,
        ports,
        restart,
        restart_policy,
        stop_grace_period,
        stop_signal,
        cleanup,
        color,
        log_retention,
        log_display,
        resource,
    })
}

/// Parse whether a service starts with the session, stays disabled, or is a manual job.
fn parse_startup_mode(
    mapping: &yaml_spanned::Mapping,
    kind: ServiceKind,
) -> Result<StartupMode, ConfigError> {
    let manual = parse_job_run(mapping, kind)?;
    let disabled = parse_optional::<bool>(mapping.get("disabled"))?
        .map(Spanned::into_inner)
        .unwrap_or(false);
    if disabled
        && manual
        && let Some(value) = mapping.get("disabled")
    {
        return Err(ConfigError::InvalidValue {
            message: "a manual job runs only when restarted already; drop `disabled: true`"
                .to_string(),
            span: value.span().into(),
        });
    }
    Ok(if disabled {
        StartupMode::Disabled
    } else if manual {
        StartupMode::Manual
    } else {
        StartupMode::Enabled
    })
}

/// Parse a service's `resource`, a lowercase hostname label.
fn parse_resource(mapping: &yaml_spanned::Mapping) -> Result<Option<Spanned<String>>, ConfigError> {
    let resource = parse_optional::<String>(mapping.get("resource"))?;
    // Only containment keeps a dead holder's processes from outliving its grant.
    if let Some(resource) = &resource
        && !cfg!(unix)
    {
        return Err(ConfigError::InvalidValue {
            message: "resource is not supported on this platform, which has no process \
                      containment to stop a dead holder's services"
                .to_string(),
            span: resource.span.into(),
        });
    }
    if let Some(resource) = &resource
        && !crate::session::is_hostname_label(resource)
    {
        return Err(ConfigError::InvalidValue {
            message: format!(
                "resource `{}` must be a lowercase name (a-z, 0-9, inner hyphens, at most 63 \
                 characters)",
                resource.inner
            ),
            span: resource.span.into(),
        });
    }
    Ok(resource)
}

/// Parse a service's `kind`: `service` (the default) or `job`.
fn parse_kind(mapping: &yaml_spanned::Mapping) -> Result<ServiceKind, ConfigError> {
    let Some(value) = mapping.get("kind") else {
        return Ok(ServiceKind::Service);
    };
    let raw = parse_string_value(value, "kind must be a string")?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "service" => Ok(ServiceKind::Service),
        "job" => Ok(ServiceKind::Job),
        _ => Err(ConfigError::InvalidValue {
            message: format!("invalid kind `{raw}`; expected `service` or `job`"),
            span: value.span().into(),
        }),
    }
}

/// Parse a job's `run`: `on-start` (the default) or `manual`; returns whether it is manual.
fn parse_job_run(mapping: &yaml_spanned::Mapping, kind: ServiceKind) -> Result<bool, ConfigError> {
    let Some(value) = mapping.get("run") else {
        return Ok(false);
    };
    if kind != ServiceKind::Job {
        return Err(ConfigError::InvalidValue {
            message: "`run` applies only to jobs; set `kind: job` to make this one".to_string(),
            span: value.span().into(),
        });
    }
    let raw = parse_string_value(value, "run must be a string")?;
    match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "on-start" => Ok(false),
        "manual" => Ok(true),
        _ => Err(ConfigError::InvalidValue {
            message: format!("invalid run `{raw}`; expected `on-start` or `manual`"),
            span: value.span().into(),
        }),
    }
}

/// Reject the settings a job cannot have: a healthcheck, and a restart after success.
fn validate_job(
    mapping: &yaml_spanned::Mapping,
    restart: Option<&RestartPolicy>,
) -> Result<(), ConfigError> {
    if let Some(value) = mapping.get("healthcheck") {
        return Err(ConfigError::InvalidValue {
            message: crate::spec::SpecError::JobHealthcheck.to_string(),
            span: value.span().into(),
        });
    }
    if let (Some(RestartPolicy::Always | RestartPolicy::UnlessStopped), Some(value)) =
        (restart, mapping.get("restart"))
    {
        return Err(ConfigError::InvalidValue {
            message: crate::spec::SpecError::JobRestartPolicy.to_string(),
            span: value.span().into(),
        });
    }
    Ok(())
}

/// Parse a service's `cleanup` mapping: `{ command, timeout }`.
fn parse_cleanup<F: Copy>(
    value: Option<&yaml_spanned::Spanned<Value>>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<Option<super::Cleanup>, ConfigError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let (span, mapping) = expect_mapping(
        value,
        "cleanup must be a mapping such as { command: ..., timeout: 2m }".into(),
    )?;
    warn_unknown_keys(
        mapping,
        &["command", "timeout"],
        "cleanup",
        file_id,
        strict,
        diagnostics,
    );
    let command =
        parse_command(
            mapping
                .get("command")
                .ok_or_else(|| ConfigError::MissingKey {
                    key: "command".to_string(),
                    message: "cleanup is missing `command`".to_string(),
                    span: (*span).into(),
                })?,
        )?;
    let timeout =
        parse_positive_duration(parse_duration(mapping.get("timeout"))?, "cleanup timeout")?;
    if let Some(timeout) = &timeout
        && **timeout > crate::spec::MAX_CLEANUP_TIMEOUT
    {
        return Err(ConfigError::InvalidValue {
            message: "cleanup timeout must not exceed 1h".to_string(),
            span: timeout.span.into(),
        });
    }
    Ok(Some(super::Cleanup {
        command,
        timeout: timeout.map_or(crate::spec::DEFAULT_CLEANUP_TIMEOUT, Spanned::into_inner),
    }))
}

fn parse_services<F: Copy>(
    value: &yaml_spanned::Spanned<Value>,
    defaults: ServiceDefaults<'_>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<IndexMap<Spanned<String>, Service>, ConfigError> {
    match value.get("services") {
        None => {
            diagnostics.push(
                Diagnostic::warning_or_error(strict)
                    .with_message("no services defined")
                    .with_labels(vec![
                        Label::primary(file_id, value.span)
                            .with_message("config defines zero services to supervise"),
                    ]),
            );
            Ok(IndexMap::default())
        }
        Some(value) => {
            let services = value
                .as_mapping()
                .ok_or_else(|| ConfigError::UnexpectedType {
                    message: "services must be a mapping".to_string(),
                    found: value.kind(),
                    expected: vec![Kind::Mapping],
                    span: value.span().into(),
                })?;
            let entries = services
                .iter()
                .map(|(name, service)| Ok((parse::<String>(name)?, service)))
                .collect::<Result<Vec<_>, ConfigError>>()?;
            let mut parsed = IndexMap::new();
            let mut invalid = IndexMap::new();
            for (name, service) in entries {
                if !crate::spec::service_id_is_valid(&name) {
                    diagnostics.push(
                        Diagnostic::warning_or_error(strict)
                            .with_message(format!(
                                "service id `{name}` must match [A-Za-z0-9._-]{{1,64}}; the service \
                                 will not start"
                            ))
                            .with_labels(vec![
                                Label::primary(file_id, name.span)
                                    .with_message("invalid service id"),
                            ]),
                    );
                    invalid.insert(name.to_string(), name.span);
                    continue;
                }
                let service =
                    parse_service(service, &name, defaults, file_id, strict, diagnostics)?;
                parsed.insert(name, service);
            }
            for (service_id, service) in &parsed {
                for dependency in &service.depends_on {
                    let Some(invalid_span) = invalid.get(dependency.name.as_str()) else {
                        continue;
                    };
                    diagnostics.push(
                        Diagnostic::error()
                            .with_message(format!(
                                "service `{service_id}` depends on invalid service id `{}`",
                                dependency.name
                            ))
                            .with_labels(vec![
                                Label::primary(file_id, dependency.name.span)
                                    .with_message("dependency cannot be started"),
                                Label::secondary(file_id, *invalid_span)
                                    .with_message("invalid service is defined here"),
                            ]),
                    );
                }
            }
            Ok(parsed)
        }
    }
}

pub fn parse_config<F: Copy + PartialEq>(
    value: &yaml_spanned::Spanned<Value>,
    config_dir: &Path,
    file_id: F,
    strict_override: Option<bool>,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<Config, ConfigError> {
    let strict_config = super::parse_strict(value)?;
    let strict = strict_override.or(strict_config).unwrap_or(false);
    if let Some(mapping) = value.as_mapping() {
        warn_unknown_keys(
            mapping,
            KNOWN_CONFIG_KEYS,
            "top-level config",
            file_id,
            strict,
            diagnostics,
        );
    }
    let name = parse_optional::<String>(value.get("name"))?.map(Spanned::into_inner);
    let ui_config = parse_ui_config(value, file_id, strict, diagnostics)?;
    let control = parse_control(value, config_dir, file_id, strict, diagnostics)?;
    let restart_policy = value
        .get("restart")
        .map(parse_restart_value)
        .transpose()?
        .unwrap_or_default();
    let healthcheck_defaults = parse_healthcheck_defaults(value, file_id, strict, diagnostics)?;
    let log_retention = parse_log_retention(
        value.get("logs"),
        LogRetention::default(),
        file_id,
        strict,
        diagnostics,
    )?;
    let log_display = parse_log_display(value.get("logs"), &LogDisplay::default())?;
    let session = parse_session(value, file_id, strict, diagnostics)?;
    let env_file = value
        .as_mapping()
        .map(parse_env_file)
        .transpose()?
        .unwrap_or_default();
    let services = parse_services(
        value,
        ServiceDefaults {
            log_retention,
            log_display: &log_display,
            restart_policy: &restart_policy,
            healthcheck: &healthcheck_defaults,
        },
        file_id,
        strict,
        diagnostics,
    )?;
    Ok(Config {
        git_metadata: parse_git_metadata(value, file_id, strict, diagnostics)?,
        name,
        ui_config,
        control,
        log_retention,
        log_display,
        restart_policy,
        healthcheck_defaults,
        session,
        env_file,
        services,
    })
}

pub(super) fn parse_git_metadata<F: Copy>(
    value: &Spanned<Value>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<Option<bool>, ConfigError> {
    let Some(git) = value.get("git") else {
        return Ok(None);
    };
    let (_, mapping) = expect_mapping(git, Some("git config must be a mapping"))?;
    warn_unknown_keys(mapping, &["metadata"], "git", file_id, strict, diagnostics);
    Ok(parse_optional::<bool>(mapping.get("metadata"))?.map(Spanned::into_inner))
}

/// Parse the top-level `session` mapping and `allocate_ports` list.
fn parse_session<F: Copy>(
    value: &yaml_spanned::Spanned<Value>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<SessionConfig, ConfigError> {
    let mut session = SessionConfig::default();
    if let Some(mapping) = value.get("session") {
        let (_span, mapping) = expect_mapping(mapping, "session must be a mapping".into())?;
        warn_unknown_keys(
            mapping,
            &["name", "domain", "port_range"],
            "session",
            file_id,
            strict,
            diagnostics,
        );
        session.name = parse_optional::<String>(mapping.get("name"))?;
        if let Some(name) = &session.name
            && !crate::session::is_hostname_label(name)
        {
            return Err(ConfigError::InvalidValue {
                message: format!(
                    "session.name `{}` must be a lowercase hostname label (a-z, 0-9, inner \
                     hyphens, at most 63 characters)",
                    name.inner
                ),
                span: name.span.into(),
            });
        }
        session.domain = parse_optional::<String>(mapping.get("domain"))?;
        if let Some(domain) = &session.domain
            && !crate::session::is_hostname(domain)
        {
            return Err(ConfigError::InvalidValue {
                message: format!(
                    "session.domain `{}` must be a lowercase hostname such as `localhost`",
                    domain.inner
                ),
                span: domain.span.into(),
            });
        }
        session.port_range =
            parse_port_range(mapping.get("port_range"), file_id, strict, diagnostics)?;
    }
    session.allocate_ports = parse_allocate_ports(value, file_id, strict, diagnostics)?;
    session.routes = parse_routes(value, file_id, strict, diagnostics)?;
    session.proxy = parse_proxy(value, file_id, strict, diagnostics)?;
    // A proxy port is never allocated, so no entry may prefer one.
    if let Some((allocation, prefer)) = session.allocate_ports.iter().find_map(|allocation| {
        allocation
            .prefer
            .as_ref()
            .filter(|prefer| {
                prefer.inner == session.proxy.port()
                    || Some(prefer.inner) == session.proxy.fallback_port()
            })
            .map(|prefer| (allocation, prefer))
    }) {
        return Err(ConfigError::InvalidValue {
            message: format!(
                "allocate_ports entry `{}` prefers port {}, which the proxy listens on",
                allocation.name.inner, prefer.inner
            ),
            span: prefer.span.into(),
        });
    }
    if let Some(range) = &session.port_range {
        // The proxy's ports are never allocated, so they take no room.
        let proxy_ports = [Some(session.proxy.port()), session.proxy.fallback_port()]
            .into_iter()
            .flatten()
            .collect::<std::collections::HashSet<_>>();
        let room = (range.start.inner..=range.end.inner).len().saturating_sub(
            proxy_ports
                .iter()
                .filter(|port| (range.start.inner..=range.end.inner).contains(port))
                .count(),
        );
        if room < session.allocate_ports.len() {
            return Err(ConfigError::InvalidValue {
                message: format!(
                    "session.port_range {}-{} has room for {room} ports, but allocate_ports lists \
                     {}",
                    range.start.inner,
                    range.end.inner,
                    session.allocate_ports.len()
                ),
                span: range.start.span.into(),
            });
        }
    }
    Ok(session)
}

/// Parse the top-level `allocate_ports` list of variable names or `{name, prefer}` mappings.
fn parse_allocate_ports<F: Copy>(
    value: &yaml_spanned::Spanned<Value>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<Vec<super::AllocatedPortConfig>, ConfigError> {
    let Some(entries_value) = value.get("allocate_ports") else {
        return Ok(Vec::new());
    };
    let entries = expect_sequence(
        entries_value,
        Some("allocate_ports must be a list of environment variable names or {name, prefer}"),
    )?;
    if entries.len() > MAX_SESSION_ENTRIES {
        return Err(ConfigError::InvalidValue {
            message: format!("allocate_ports lists more than {MAX_SESSION_ENTRIES} names"),
            span: value.span().into(),
        });
    }
    let mut allocations: Vec<super::AllocatedPortConfig> = Vec::new();
    for entry in entries {
        let allocation = match &entry.inner {
            Value::String(_) => super::AllocatedPortConfig {
                name: parse::<String>(entry)?,
                prefer: None,
            },
            Value::Mapping(mapping) => {
                warn_unknown_keys(
                    mapping,
                    &["name", "prefer"],
                    "allocate_ports entry",
                    file_id,
                    strict,
                    diagnostics,
                );
                let name = parse::<String>(mapping.get("name").ok_or_else(|| {
                    ConfigError::MissingKey {
                        key: "name".to_string(),
                        message: "allocate_ports entry is missing `name`".to_string(),
                        span: entry.span().into(),
                    }
                })?)?;
                let prefer = parse_optional::<u16>(mapping.get("prefer"))?;
                super::AllocatedPortConfig { name, prefer }
            }
            _ => {
                return Err(ConfigError::UnexpectedType {
                    message: "allocate_ports entries must be a variable name or {name, prefer}"
                        .to_string(),
                    expected: vec![Kind::String, Kind::Mapping],
                    found: entry.kind(),
                    span: entry.span().into(),
                });
            }
        };
        let name = &allocation.name;
        if let Some(problem) = crate::session::allocation_name_problem(name) {
            return Err(ConfigError::InvalidValue {
                message: format!("allocate_ports entry `{}` {problem}", name.inner),
                span: name.span.into(),
            });
        }
        if allocations
            .iter()
            .any(|existing| existing.name.inner.eq_ignore_ascii_case(&name.inner))
        {
            return Err(ConfigError::InvalidValue {
                message: format!("allocate_ports lists `{}` more than once", name.inner),
                span: name.span.into(),
            });
        }
        if let Some(prefer) = &allocation.prefer {
            if prefer.inner < MIN_ALLOCATED_PORT {
                return Err(ConfigError::InvalidValue {
                    message: format!(
                        "allocate_ports entry `{}` must prefer a port of at least \
                         {MIN_ALLOCATED_PORT}, below which ports need privileges",
                        name.inner
                    ),
                    span: prefer.span.into(),
                });
            }
            // Only one name can ever have the port, so a shared preference is a mistake.
            if let Some(other) = allocations.iter().find(|existing| {
                existing
                    .prefer
                    .as_ref()
                    .is_some_and(|other| other.inner == prefer.inner)
            }) {
                return Err(ConfigError::InvalidValue {
                    message: format!(
                        "allocate_ports entries `{}` and `{}` both prefer port {}",
                        other.name.inner, name.inner, prefer.inner
                    ),
                    span: prefer.span.into(),
                });
            }
        }
        allocations.push(allocation);
    }
    Ok(allocations)
}

/// Lowest port `session.port_range` or a preferred port may be: lower ports need privileges on
/// most systems.
const MIN_ALLOCATED_PORT: u16 = 1024;

/// Parse `session.port_range`, an inclusive `{start, end}` mapping.
fn parse_port_range<F: Copy>(
    value: Option<&yaml_spanned::Spanned<Value>>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<Option<super::PortRangeConfig>, ConfigError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let (span, mapping) = expect_mapping(
        value,
        "session.port_range must be a mapping such as { start: 30000, end: 32767 }".into(),
    )?;
    warn_unknown_keys(
        mapping,
        &["start", "end"],
        "session.port_range",
        file_id,
        strict,
        diagnostics,
    );
    let bound = |key: &str| -> Result<Spanned<u16>, ConfigError> {
        let port = parse::<u16>(mapping.get(key).ok_or_else(|| ConfigError::MissingKey {
            key: key.to_string(),
            message: format!("session.port_range is missing `{key}`"),
            span: (*span).into(),
        })?)?;
        if port.inner < MIN_ALLOCATED_PORT {
            return Err(ConfigError::InvalidValue {
                message: format!(
                    "session.port_range.{key} must be at least {MIN_ALLOCATED_PORT}, below which \
                     ports need privileges"
                ),
                span: port.span.into(),
            });
        }
        Ok(port)
    };
    let start = bound("start")?;
    let end = bound("end")?;
    if start.inner > end.inner {
        return Err(ConfigError::InvalidValue {
            message: format!(
                "session.port_range.start {} is above its end {}",
                start.inner, end.inner
            ),
            span: start.span.into(),
        });
    }
    Ok(Some(super::PortRangeConfig { start, end }))
}

/// Parse the top-level `routes` list.
fn parse_routes<F: Copy>(
    value: &yaml_spanned::Spanned<Value>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<Vec<super::RouteConfig>, ConfigError> {
    let Some(routes_value) = value.get("routes") else {
        return Ok(Vec::new());
    };
    let entries = expect_sequence(
        routes_value,
        Some("routes must be a list of {host, path, strip_prefix, port}"),
    )?;
    if entries.len() > MAX_SESSION_ENTRIES {
        return Err(ConfigError::InvalidValue {
            message: format!("routes lists more than {MAX_SESSION_ENTRIES} entries"),
            span: routes_value.span().into(),
        });
    }
    if cfg!(windows) && !entries.is_empty() {
        return Err(ConfigError::InvalidValue {
            message: "routes are not supported on Windows, which has no micromux proxy".to_string(),
            span: routes_value.span().into(),
        });
    }
    let mut routes: Vec<super::RouteConfig> = Vec::new();
    for entry in entries {
        let (span, mapping) = expect_mapping(entry, "each route must be a mapping".into())?;
        warn_unknown_keys(
            mapping,
            &["host", "path", "strip_prefix", "port"],
            "route",
            file_id,
            strict,
            diagnostics,
        );
        let missing = |key: &str| ConfigError::MissingKey {
            key: key.to_string(),
            message: format!("route is missing `{key}`"),
            span: (*span).into(),
        };
        let host = parse::<String>(mapping.get("host").ok_or_else(|| missing("host"))?)?;
        if host.inner != "*" && !crate::session::is_hostname(&host.inner) {
            return Err(ConfigError::InvalidValue {
                message: format!(
                    "route host `{}` must be `*` or lowercase hostname labels such as `app` or \
                     `email.internal`",
                    host.inner
                ),
                span: host.span.into(),
            });
        }
        let path = parse_optional::<String>(mapping.get("path"))?;
        if let Some(path) = &path
            && let Some(problem) = crate::session::route_path_problem(&path.inner)
        {
            return Err(ConfigError::InvalidValue {
                message: format!("route path `{}` {problem}", path.inner),
                span: path.span.into(),
            });
        }
        let strip_prefix = parse_optional::<bool>(mapping.get("strip_prefix"))?;
        if let Some(strip) = &strip_prefix
            && strip.inner
            && path.is_none()
        {
            return Err(ConfigError::InvalidValue {
                message: "route `strip_prefix` needs a `path` to strip".to_string(),
                span: strip.span.into(),
            });
        }
        let path_value = path.as_ref().map(|path| path.inner.as_str());
        if routes.iter().any(|route| {
            route.host.inner == host.inner
                && route.path.as_ref().map(|path| path.inner.as_str()) == path_value
        }) {
            let message = match &path {
                Some(path) => format!(
                    "route host `{}` with path `{}` is listed more than once",
                    host.inner, path.inner
                ),
                None => format!(
                    "route host `{}` without a path is listed more than once",
                    host.inner
                ),
            };
            return Err(ConfigError::InvalidValue {
                message,
                span: path.as_ref().map_or(host.span, |path| path.span).into(),
            });
        }
        let port_value = mapping.get("port").ok_or_else(|| missing("port"))?;
        let port = Spanned {
            span: port_value.span,
            inner: parse_string_value(port_value, "route port must be a number or a ${VAR}")?,
        };
        routes.push(super::RouteConfig {
            host,
            path,
            strip_prefix: strip_prefix.is_some_and(|strip| strip.inner),
            port,
        });
    }
    Ok(routes)
}

/// Parse the top-level `proxy` mapping.
fn parse_proxy<F: Copy>(
    value: &yaml_spanned::Spanned<Value>,
    file_id: F,
    strict: bool,
    diagnostics: &mut Vec<Diagnostic<F>>,
) -> Result<super::ProxyConfig, ConfigError> {
    let Some(proxy) = value.get("proxy") else {
        return Ok(super::ProxyConfig::default());
    };
    let (_span, mapping) = expect_mapping(proxy, "proxy must be a mapping".into())?;
    warn_unknown_keys(
        mapping,
        &["port", "fallback_port"],
        "proxy",
        file_id,
        strict,
        diagnostics,
    );
    let nonzero = |key: &str| -> Result<Option<Spanned<u16>>, ConfigError> {
        let port = parse_optional::<u16>(mapping.get(key))?;
        if let Some(port) = &port
            && port.inner == 0
        {
            return Err(ConfigError::InvalidValue {
                message: format!("proxy.{key} must not be 0"),
                span: port.span.into(),
            });
        }
        Ok(port)
    };
    Ok(super::ProxyConfig {
        port: nonzero("port")?,
        fallback_port: nonzero("fallback_port")?,
    })
}

#[cfg(test)]
mod tests {

    use crate::service::StartupMode;
    use crate::{LogDisplay, LogLimit, LogRetention, StructuredLogLevel, config};
    use codespan_reporting::diagnostic::Diagnostic;
    use color_eyre::eyre;
    use googletest::prelude::*;
    use indoc::indoc;
    use similar_asserts::assert_eq;
    use std::path::Path;

    fn get_service<'a>(cfg: &'a config::Config, name: &str) -> eyre::Result<&'a config::Service> {
        cfg.services
            .iter()
            .find(|(k, _)| k.as_ref() == name)
            .map(|(_, v)| v)
            .ok_or_else(|| eyre::eyre!("missing service {name}"))
    }

    #[test]
    fn service_disabled_flag_maps_to_startup_mode() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            services:
              app:
                command: ["sh", "-c", "true"]
                disabled: true
              worker:
                command: ["sh", "-c", "true"]
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;

        assert_eq!(
            get_service(&parsed.config, "app")?.startup_mode,
            StartupMode::Disabled
        );
        assert_eq!(
            get_service(&parsed.config, "worker")?.startup_mode,
            StartupMode::Enabled
        );
        assert_eq!(diagnostics, Vec::new());
        Ok(())
    }

    #[test]
    fn jobs_parse_their_kind_and_run_and_default_to_never_restarting() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            restart: unless-stopped
            services:
              seed:
                kind: job
                command: ["sh", "-c", "true"]
              reset:
                kind: Job
                run: manual
                command: ["sh", "-c", "true"]
              retry:
                kind: job
                run: on-start
                restart: on-failure:3
                command: ["sh", "-c", "true"]
              api:
                command: ["sh", "-c", "true"]
        "#};
        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;

        let shape = |name| -> eyre::Result<_> {
            let service = get_service(&parsed.config, name)?;
            Ok((
                service.kind,
                service.startup_mode,
                service.restart_policy.clone(),
            ))
        };
        assert_eq!(
            shape("seed")?,
            (
                crate::ServiceKind::Job,
                StartupMode::Enabled,
                crate::RestartPolicy::Never
            )
        );
        assert_eq!(
            shape("reset")?,
            (
                crate::ServiceKind::Job,
                StartupMode::Manual,
                crate::RestartPolicy::Never
            )
        );
        assert_eq!(
            shape("retry")?,
            (
                crate::ServiceKind::Job,
                StartupMode::Enabled,
                crate::RestartPolicy::OnFailure {
                    max_attempts: Some(3)
                }
            )
        );
        assert_eq!(
            shape("api")?,
            (
                crate::ServiceKind::Service,
                StartupMode::Enabled,
                crate::RestartPolicy::UnlessStopped
            )
        );
        assert_eq!(diagnostics, Vec::new());
        Ok(())
    }

    #[test]
    fn jobs_reject_what_only_services_can_have() {
        // Each case is a set of the service's keys, which the template indents below `app`.
        let cases = [
            (
                indoc::indoc! {r#"
                    kind: job
                    healthcheck:
                      test: "true"
                "#},
                "cannot have a healthcheck",
            ),
            (
                indoc::indoc! {"
                    kind: job
                    restart: always
                "},
                "must be `no` or `on-failure`",
            ),
            (
                indoc::indoc! {"
                    kind: job
                    restart: unless-stopped
                "},
                "must be `no` or `on-failure`",
            ),
            ("run: manual", "applies only to jobs"),
            ("kind: cron", "invalid kind"),
            (
                indoc::indoc! {"
                    kind: job
                    run: later
                "},
                "invalid run",
            ),
            (
                indoc::indoc! {"
                    kind: job
                    run: manual
                    disabled: true
                "},
                "drop `disabled: true`",
            ),
        ];
        for (extra, expected) in cases {
            let keys = extra
                .lines()
                .flat_map(|line| ["    ", line, "\n"])
                .collect::<String>();
            let yaml = indoc::formatdoc! {r#"
                version: 1
                services:
                  app:
                    command: "true"
                {keys}"#};
            let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
            let error = config::from_str(&yaml, Path::new("."), 0, None, &mut diagnostics)
                .expect_err("a job setting that cannot apply should be rejected");
            assert!(
                matches!(&error, config::ConfigError::InvalidValue { message, .. } if message.contains(expected)),
                "{extra}: {error}"
            );
        }
    }

    #[test]
    fn service_keys_match_schema() -> eyre::Result<()> {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../micromux.schema.json"))?;
        let properties = schema
            .pointer("/definitions/service/properties")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| eyre::eyre!("schema is missing service properties"))?;
        let schema_keys = properties
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        let parser_keys = super::KNOWN_SERVICE_KEYS
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();

        assert_eq!(schema_keys, parser_keys);
        Ok(())
    }

    #[test]
    fn recurring_healthcheck_durations_must_be_positive() {
        for (field, yaml) in [
            (
                "healthcheck interval",
                indoc::indoc! {r#"
                    version: 1
                    services:
                      app:
                        command: "true"
                        healthcheck:
                          test: "true"
                          interval: 0s
                "#},
            ),
            (
                "healthcheck timeout",
                indoc::indoc! {r#"
                    version: 1
                    healthcheck:
                      timeout: 0s
                    services:
                      app:
                        command: "true"
                        healthcheck:
                          test: "true"
                "#},
            ),
        ] {
            let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
            let error = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)
                .expect_err("zero duration should be rejected");
            assert!(
                matches!(error, config::ConfigError::InvalidValue { message, .. } if message.contains(field))
            );
        }
    }

    #[test]
    fn stop_grace_period_must_be_positive() {
        let yaml = indoc::indoc! {r#"
                version: 1
                services:
                  app:
                    command: "true"
                    stop_grace_period: 0s
            "#};
        let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
        let error = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)
            .expect_err("zero stop grace should be rejected");

        assert!(
            matches!(error, config::ConfigError::InvalidValue { message, .. } if message.contains("stop grace period"))
        );
    }

    #[test]
    fn stop_grace_period_must_not_exceed_five_minutes() {
        let yaml = indoc::indoc! {r#"
                version: 1
                services:
                  app:
                    command: "true"
                    stop_grace_period: 301s
            "#};
        let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
        let error = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)
            .expect_err("excessive stop grace should be rejected");

        assert!(
            matches!(error, config::ConfigError::InvalidValue { message, .. } if message.contains("must not exceed 5m"))
        );
    }

    /// Both the canonical `SIGINT` spelling and case-insensitive short forms map onto
    /// the same stop signal, and an omitted key falls back to `SIGTERM`.
    #[test]
    fn stop_signal_accepts_canonical_and_short_names() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            services:
              app:
                command: "true"
                stop_signal: SIGINT
              worker:
                command: "true"
                stop_signal: usr2
              plain:
                command: "true"
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;

        assert_eq!(
            get_service(&parsed.config, "app")?.stop_signal.inner,
            crate::spec::StopSignal::Int
        );
        assert_eq!(
            get_service(&parsed.config, "worker")?.stop_signal.inner,
            crate::spec::StopSignal::Usr2
        );
        assert_eq!(
            get_service(&parsed.config, "plain")?.stop_signal.inner,
            crate::spec::StopSignal::Term
        );
        assert_eq!(diagnostics, Vec::new());
        Ok(())
    }

    /// Every spelling the parser accepts must also validate against the published
    /// schema, and every spelling it rejects must fail schema validation too.
    ///
    /// `service_keys_match_schema` compares only key names, so nothing else would catch
    /// the parser and the schema disagreeing about a value domain.
    #[test]
    fn stop_signal_spellings_match_the_published_schema() -> eyre::Result<()> {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../micromux.schema.json"))?;
        let schema = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .build(&schema)?;
        // The quoted entry carries the surrounding whitespace into the value: the
        // parser trims it, so the schema pattern must permit the padding too.
        for accepted in [
            "SIGTERM",
            "SIGINT",
            "INT",
            "int",
            "Int",
            "USR2",
            "usr2",
            "sighup",
            r#"" SIGTERM ""#,
        ] {
            let yaml = indoc::formatdoc!(
                r#"
                    version: 1
                    services:
                      app:
                        command: "true"
                        stop_signal: {accepted}
                "#
            );
            let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
            config::from_str(&yaml, Path::new("."), 0, None, &mut diagnostics)
                .map_err(|err| eyre::eyre!("parser rejected `{accepted}`: {err}"))?;

            let document: serde_json::Value = serde_yaml::from_str(&yaml)?;
            assert_that!(
                schema.validate(&document),
                ok(anything()),
                "parser accepts `{accepted}` but the schema rejects it"
            );
        }

        // Interior whitespace is not trimmed, so both validators must refuse it.
        for rejected in ["SIGSTOP", "SIGKILL", "KILL", "nonsense", r#""SIG TERM""#] {
            let yaml = indoc::formatdoc!(
                r#"
                    version: 1
                    services:
                      app:
                        command: "true"
                        stop_signal: {rejected}
                "#
            );
            let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
            assert_that!(
                config::from_str(&yaml, Path::new("."), 0, None, &mut diagnostics),
                err(anything()),
                "schema rejects `{rejected}` but the parser accepts it"
            );

            let document: serde_json::Value = serde_yaml::from_str(&yaml)?;
            assert_that!(
                schema.validate(&document),
                err(anything()),
                "parser rejects `{rejected}` but the schema accepts it"
            );
        }
        Ok(())
    }

    /// Every restart spelling the parser accepts must also validate against the
    /// published schema, and every spelling it rejects must fail schema validation
    /// too — the same bidirectional contract as `stop_signal`, covering the
    /// `on-failure` count separator grammar (`[:=\s]+`) in particular.
    #[test]
    fn restart_spellings_match_the_published_schema() -> eyre::Result<()> {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../micromux.schema.json"))?;
        let schema = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .build(&schema)?;
        for accepted in [
            "always",
            "Always",
            "never",
            "no",
            "unless-stopped",
            "unless_stopped",
            "on-failure",
            "ON-FAILURE",
            "on_failure:5",
            "on-failure:3",
            "on-failure=3",
            r#""on-failure: 3""#,
            r#""on-failure : 3""#,
            r#"" always ""#,
        ] {
            let yaml = indoc::formatdoc!(
                r#"
                    version: 1
                    services:
                      app:
                        command: "true"
                        restart: {accepted}
                "#
            );
            let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
            config::from_str(&yaml, Path::new("."), 0, None, &mut diagnostics)
                .map_err(|err| eyre::eyre!("parser rejected `{accepted}`: {err}"))?;

            let document: serde_json::Value = serde_yaml::from_str(&yaml)?;
            assert_that!(
                schema.validate(&document),
                ok(anything()),
                "parser accepts `{accepted}` but the schema rejects it"
            );
        }

        // A count needs a separator, a separator needs a count, and unknown policies
        // fail — on both sides.
        for rejected in [
            "on-failure3",
            r#""on-failure:""#,
            "on-failure:x",
            "sometimes",
        ] {
            let yaml = indoc::formatdoc!(
                r#"
                    version: 1
                    services:
                      app:
                        command: "true"
                        restart: {rejected}
                "#
            );
            let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
            assert_that!(
                config::from_str(&yaml, Path::new("."), 0, None, &mut diagnostics),
                err(anything()),
                "schema rejects `{rejected}` but the parser accepts it"
            );

            let document: serde_json::Value = serde_yaml::from_str(&yaml)?;
            assert_that!(
                schema.validate(&document),
                err(anything()),
                "parser rejects `{rejected}` but the schema accepts it"
            );
        }
        Ok(())
    }

    /// Signals outside the supported graceful-stop set are rejected with a spanned
    /// config error instead of being silently coerced.
    #[test]
    fn stop_signal_rejects_unsupported_names() {
        let yaml = indoc::indoc! {r#"
                version: 1
                services:
                  app:
                    command: "true"
                    stop_signal: SIGSTOP
            "#};
        let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
        let error = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)
            .expect_err("unsupported stop signal should be rejected");

        assert!(
            matches!(error, config::ConfigError::InvalidValue { message, .. } if message.contains("invalid stop signal"))
        );
    }

    #[test]
    fn env_file_accepts_string_mapping_and_sequence_forms() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            services:
              app_string:
                command: ["sh", "-c", "true"]
                env_file: ".env"
              app_mapping:
                command: ["sh", "-c", "true"]
                env_file:
                  path: ".env"
              app_sequence:
                command: ["sh", "-c", "true"]
                env_file:
                  - ".env"
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;

        let s1 = get_service(&parsed.config, "app_string")?;
        assert_eq!(s1.env_file.len(), 1);
        assert_eq!(
            s1.env_file.first().map(|v| v.path.as_ref().as_str()),
            Some(".env")
        );

        let s2 = get_service(&parsed.config, "app_mapping")?;
        assert_eq!(s2.env_file.len(), 1);
        assert_eq!(
            s2.env_file.first().map(|v| v.path.as_ref().as_str()),
            Some(".env")
        );

        let s3 = get_service(&parsed.config, "app_sequence")?;
        assert_eq!(s3.env_file.len(), 1);
        assert_eq!(
            s3.env_file.first().map(|v| v.path.as_ref().as_str()),
            Some(".env")
        );

        Ok(())
    }

    /// The session-wide `env_file` takes a service's entry forms, and the published schema
    /// agrees with the parser about which shapes are valid.
    #[test]
    fn top_level_env_file_takes_the_service_entry_forms() -> eyre::Result<()> {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../micromux.schema.json"))?;
        let schema = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .build(&schema)?;
        let parse = |env_file: &str| -> eyre::Result<Option<Vec<(String, bool)>>> {
            let yaml = indoc::formatdoc!(
                r#"
                    version: 1
                    env_file: {env_file}
                    services:
                      app:
                        command: "true"
                "#
            );
            let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
            let parsed = config::from_str(&yaml, Path::new("."), 0, None, &mut diagnostics);
            let document: serde_json::Value = serde_yaml::from_str(&yaml)?;
            assert_that!(
                parsed.is_ok(),
                eq(schema.validate(&document).is_ok()),
                "the schema disagrees with the parser about `{env_file}`"
            );
            let Ok(parsed) = parsed else {
                return Ok(None);
            };
            // A known key draws no unknown-field warning.
            assert_that!(
                diagnostics,
                is_empty(),
                "unexpected diagnostics for `{env_file}`"
            );
            Ok(Some(
                parsed
                    .config
                    .env_file
                    .iter()
                    .map(|entry| (entry.path.as_ref().clone(), entry.optional))
                    .collect(),
            ))
        };
        let entry = |path: &str, optional: bool| (path.to_string(), optional);

        assert_eq!(parse(".env")?, Some(vec![entry(".env", false)]));
        assert_eq!(
            parse("{ path: .env, optional: true }")?,
            Some(vec![entry(".env", true)])
        );
        assert_eq!(
            parse(r#"[.env, { path: "${ENV_DIR:-.}/.env.local", optional: true }]"#)?,
            Some(vec![
                entry(".env", false),
                entry("${ENV_DIR:-.}/.env.local", true)
            ])
        );
        assert_eq!(parse("[{ optional: true }]")?, None);
        assert_eq!(parse(r#"{ path: .env, optional: "yes" }"#)?, None);
        assert_eq!(parse("42")?, None);

        // Without the key, nothing is loaded.
        let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
        let parsed = config::from_str(
            indoc::indoc! {r#"
                version: 1
                services:
                  app:
                    command: "true"
            "#},
            Path::new("."),
            0,
            None,
            &mut diagnostics,
        )?;
        assert_eq!(parsed.config.env_file, Vec::new());
        Ok(())
    }

    #[test]
    fn depends_on_condition_parses_and_invalid_condition_is_error() -> eyre::Result<()> {
        let yaml_ok = indoc! {r#"
            version: 1
            services:
              app:
                command: ["sh", "-c", "true"]
                depends_on:
                  - name: db
                    condition: healthy
              db:
                command: ["sh", "-c", "true"]
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml_ok, Path::new("."), 0, None, &mut diagnostics)?;
        let app = get_service(&parsed.config, "app")?;
        assert_eq!(app.depends_on.len(), 1);
        let Some(dep) = app.depends_on.first() else {
            return Err(eyre::eyre!("missing depends_on entry"));
        };
        assert_eq!(dep.name.as_ref(), "db");
        assert_eq!(
            dep.condition.as_ref().map(|c| *c.as_ref()),
            Some(config::DependencyCondition::Healthy)
        );

        let yaml_bad = indoc! {r#"
            version: 1
            services:
              app:
                command: ["sh", "-c", "true"]
                depends_on:
                  - name: db
                    condition: totally_not_a_condition
              db:
                command: ["sh", "-c", "true"]
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        match config::from_str(yaml_bad, Path::new("."), 0, None, &mut diagnostics) {
            Ok(_) => return Err(eyre::eyre!("expected error")),
            Err(config::ConfigError::Serde { .. }) => {}
            Err(other) => return Err(eyre::eyre!("expected serde error, got {other}")),
        }

        Ok(())
    }

    #[test]
    fn cmd_shell_string_preserves_quoting_in_payload() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            services:
              app:
                command: ["sh", "-c", "true"]
                healthcheck:
                  test: "CMD-SHELL echo \"a b\""
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;
        let svc = get_service(&parsed.config, "app")?;
        let Some(hc) = svc.healthcheck.as_ref() else {
            return Err(eyre::eyre!("missing healthcheck"));
        };
        let (program, arguments) = &hc.test;
        let argv = std::iter::once(program)
            .chain(arguments)
            .map(|value| value.as_ref().as_str())
            .collect::<Vec<_>>();
        let expected = if cfg!(windows) {
            vec!["cmd.exe", "/S", "/C", r#"echo "a b""#]
        } else {
            vec!["sh", "-c", r#"echo "a b""#]
        };
        assert_eq!(argv, expected);
        Ok(())
    }

    /// A `cleanup` takes a command in either form and an optional timeout, defaulting to 60s.
    #[test]
    fn cleanup_parses_both_command_forms_and_defaults_its_timeout() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            services:
              infra:
                command: docker compose up
                cleanup:
                  command: docker compose down --remove-orphans
                  timeout: 2m
              db:
                command: ["sh", "-c", "true"]
                cleanup:
                  command: ["sh", "-c", "rm -rf data"]
              plain:
                command: "true"
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;

        let command = |cleanup: &config::Cleanup| {
            std::iter::once(&cleanup.command.0)
                .chain(&cleanup.command.1)
                .map(|word| word.as_ref().clone())
                .collect::<Vec<_>>()
        };
        let infra = get_service(&parsed.config, "infra")?
            .cleanup
            .as_ref()
            .ok_or_else(|| eyre::eyre!("infra lost its cleanup"))?;
        assert_eq!(
            command(infra),
            ["docker", "compose", "down", "--remove-orphans"]
        );
        assert_eq!(infra.timeout, std::time::Duration::from_secs(120));
        let db = get_service(&parsed.config, "db")?
            .cleanup
            .as_ref()
            .ok_or_else(|| eyre::eyre!("db lost its cleanup"))?;
        assert_eq!(command(db), ["sh", "-c", "rm -rf data"]);
        assert_eq!(db.timeout, crate::spec::DEFAULT_CLEANUP_TIMEOUT);
        assert_eq!(get_service(&parsed.config, "plain")?.cleanup, None);
        assert_eq!(diagnostics, Vec::new());
        Ok(())
    }

    /// A malformed `cleanup` fails the config with an error that names the problem.
    #[test]
    fn malformed_cleanups_are_rejected() {
        let parse = |cleanup: &str| {
            let yaml = indoc::formatdoc!(
                r#"
                    version: 1
                    services:
                      app:
                        command: "true"
                        cleanup: {cleanup}
                "#
            );
            let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
            config::from_str(&yaml, Path::new("."), 0, None, &mut diagnostics).map(|_| ())
        };

        // Not a mapping
        assert!(matches!(
            parse("docker compose down"),
            Err(config::ConfigError::UnexpectedType { message, .. }) if message.contains("cleanup must be a mapping")
        ));
        // No command
        assert!(matches!(
            parse("{ timeout: 2m }"),
            Err(config::ConfigError::MissingKey { key, .. }) if key == "command"
        ));
        // An empty command
        assert!(parse("{ command: [] }").is_err());
        // A zero or an excessive timeout
        assert!(matches!(
            parse(r#"{ command: "true", timeout: 0s }"#),
            Err(config::ConfigError::InvalidValue { message, .. }) if message.contains("cleanup timeout must be greater than zero")
        ));
        assert!(matches!(
            parse(r#"{ command: "true", timeout: 61m }"#),
            Err(config::ConfigError::InvalidValue { message, .. }) if message.contains("must not exceed 1h")
        ));
        assert!(parse(r#"{ command: "true", timeout: 1h }"#).is_ok());
        // A timeout that is not a duration
        assert!(parse(r#"{ command: "true", timeout: soon }"#).is_err());
    }

    /// An unknown `cleanup` key is a warning, or an error in strict mode.
    #[test]
    fn unknown_cleanup_keys_are_diagnosed() -> eyre::Result<()> {
        let yaml = indoc::indoc! {r#"
            version: 1
            services:
              app:
                command: "true"
                cleanup:
                  command: "true"
                  retries: 3
        "#};
        for strict in [false, true] {
            let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
            let _ = config::from_str(yaml, Path::new("."), 0, Some(strict), &mut diagnostics)?;
            let diagnostic = diagnostics
                .iter()
                .find(|diagnostic| {
                    diagnostic
                        .message
                        .contains("unknown cleanup field `retries`")
                })
                .ok_or_else(|| eyre::eyre!("no diagnostic for the unknown key: {diagnostics:?}"))?;
            assert_eq!(
                diagnostic.severity,
                if strict {
                    codespan_reporting::diagnostic::Severity::Error
                } else {
                    codespan_reporting::diagnostic::Severity::Warning
                }
            );
        }
        Ok(())
    }

    /// The published schema accepts the `allocate_ports` shapes the parser accepts and rejects
    /// the ones it rejects.
    #[test]
    fn allocate_ports_shapes_match_the_published_schema() -> eyre::Result<()> {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../micromux.schema.json"))?;
        let schema = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .build(&schema)?;
        let check = |allocate_ports: &str, accepted: bool| -> eyre::Result<()> {
            let yaml = indoc::formatdoc!(
                r#"
                    version: 1
                    allocate_ports: {allocate_ports}
                    services:
                      app:
                        command: "true"
                "#
            );
            let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
            let parsed = config::from_str(&yaml, Path::new("."), 0, None, &mut diagnostics);
            let document: serde_json::Value = serde_yaml::from_str(&yaml)?;
            assert_that!(
                parsed.is_ok(),
                eq(accepted),
                "the parser disagrees about `{allocate_ports}`"
            );
            assert_that!(
                schema.validate(&document).is_ok(),
                eq(accepted),
                "the schema disagrees about `{allocate_ports}`"
            );
            Ok(())
        };
        check("[API_PORT, WEB_PORT]", true)?;
        check("[API_PORT, { name: WEB_PORT, prefer: 3000 }]", true)?;
        check("[{ name: WEB_PORT }]", true)?;
        check("[{ prefer: 3000 }]", false)?;
        check("[{ name: WEB_PORT, prefer: 80 }]", false)?;
        check(r#"[{ name: WEB_PORT, prefer: "3000" }]"#, false)?;
        check("[{ name: MICROMUX_PORT, prefer: 3000 }]", false)?;
        check("[3000]", false)?;
        Ok(())
    }

    /// The published schema accepts the `cleanup` shapes the parser accepts and rejects the ones
    /// it rejects.
    #[test]
    fn cleanup_shapes_match_the_published_schema() -> eyre::Result<()> {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../../micromux.schema.json"))?;
        let schema = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft7)
            .build(&schema)?;
        let check = |cleanup: &str, accepted: bool| -> eyre::Result<()> {
            let yaml = indoc::formatdoc!(
                r#"
                    version: 1
                    services:
                      app:
                        command: "true"
                        cleanup: {cleanup}
                "#
            );
            let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
            let parsed = config::from_str(&yaml, Path::new("."), 0, None, &mut diagnostics);
            let document: serde_json::Value = serde_yaml::from_str(&yaml)?;
            assert_that!(
                parsed.is_ok(),
                eq(accepted),
                "the parser disagrees about `{cleanup}`"
            );
            assert_that!(
                schema.validate(&document).is_ok(),
                eq(accepted),
                "the schema disagrees about `{cleanup}`"
            );
            Ok(())
        };
        check(r#"{ command: "docker compose down" }"#, true)?;
        check("{ command: [docker, compose, down], timeout: 2m }", true)?;
        check("docker compose down", false)?;
        check("{ timeout: 2m }", false)?;
        check("{ command: [] }", false)?;
        Ok(())
    }

    cfg_select! {
        unix => {
            /// The parser and the published schema agree on which `resource` names are valid, and
            /// the parser keeps the name.
            ///
            /// Only Unix supports resources (see ADR 6).
            #[test]
            fn resource_names_match_the_published_schema() -> eyre::Result<()> {
                let schema: serde_json::Value =
                    serde_json::from_str(include_str!("../../../../micromux.schema.json"))?;
                let schema = jsonschema::options()
                    .with_draft(jsonschema::Draft::Draft7)
                    .build(&schema)?;
                let check = |resource: &str, accepted: bool| -> eyre::Result<()> {
                    let yaml = indoc::formatdoc!(
                        r#"
                            version: 1
                            services:
                              app:
                                command: "true"
                                resource: {resource}
                        "#
                    );
                    let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
                    let parsed = config::from_str(&yaml, Path::new("."), 0, None, &mut diagnostics);
                    let document: serde_json::Value = serde_yaml::from_str(&yaml)?;
                    assert_that!(
                        parsed.is_ok(),
                        eq(accepted),
                        "the parser disagrees about `{resource}`"
                    );
                    assert_that!(
                        schema.validate(&document).is_ok(),
                        eq(accepted),
                        "the schema disagrees about `{resource}`"
                    );
                    if let Ok(parsed) = parsed {
                        let parsed = parsed
                            .config
                            .services
                            .values()
                            .next()
                            .and_then(|service| service.resource.as_ref())
                            .map(|resource| resource.inner.clone());
                        assert_that!(parsed.as_deref(), eq(Some(resource)), "lost `{resource}`");
                    }
                    Ok(())
                };
                check("desktop-app", true)?;
                check("gpu0", true)?;
                check("Desktop", false)?;
                check("-desktop", false)?;
                check("desk_app", false)?;
                check(&"a".repeat(64), false)?;
                Ok(())
            }
        }
        _ => {
            /// Without process containment a dead holder's services would outlive its grant, so
            /// platforms other than Unix reject `resource` (see ADR 6).
            #[test]
            fn resources_are_rejected_without_containment() {
                let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
                let parsed = config::from_str(
                    indoc::indoc! {r#"
                        version: 1
                        services:
                          app:
                            command: "true"
                            resource: desktop-app
                    "#},
                    Path::new("."),
                    0,
                    None,
                    &mut diagnostics,
                );
                assert_that!(
                    parsed.err().map(|err| err.to_string()),
                    some(contains_substring("not supported on this platform")),
                    "resource must be rejected"
                );
            }
        }
    }

    #[test]
    fn unknown_service_key_warns() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            services:
              app:
                command: ["sh", "-c", "true"]
                dependson:
                  - db
              db:
                command: ["sh", "-c", "true"]
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let _ = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("unknown service field `dependson`")),
            "expected an unknown-field diagnostic, got: {:?}",
            diagnostics.iter().map(|d| &d.message).collect::<Vec<_>>()
        );
        Ok(())
    }

    #[test]
    fn duplicate_service_keys_are_rejected_by_yaml_parser() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            services:
              app:
                command: ["sh", "-c", "old"]
              app:
                command: ["sh", "-c", "new"]
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        match config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics) {
            Ok(_) => Err(eyre::eyre!(
                "expected duplicate service keys to be rejected before service parsing"
            )),
            Err(err) => {
                let message = err.to_string();
                assert!(
                    message.contains("DuplicateKey") && message.contains("app"),
                    "unexpected error: {message}"
                );
                Ok(())
            }
        }
    }

    #[test]
    fn bare_on_failure_is_unlimited() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            services:
              app:
                command: ["sh", "-c", "true"]
                restart: on-failure
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;
        let app = get_service(&parsed.config, "app")?;
        assert!(
            matches!(
                app.restart,
                Some(crate::service::RestartPolicy::OnFailure { max_attempts: None })
            ),
            "expected unlimited on-failure, got {:?}",
            app.restart
        );
        Ok(())
    }

    #[test]
    fn global_restart_and_healthcheck_defaults_are_inherited() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            restart: unless-stopped
            healthcheck:
              start_delay: "1s"
              interval: "30s"
              timeout: "5s"
              retries: 3
            services:
              app:
                command: ["sh", "-c", "true"]
                healthcheck:
                  test: ["CMD", "true"]
                  timeout: "1s"
              worker:
                command: ["sh", "-c", "true"]
                restart: never
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;
        assert_eq!(
            parsed.config.restart_policy,
            crate::service::RestartPolicy::UnlessStopped
        );
        assert_eq!(
            parsed
                .config
                .healthcheck_defaults
                .interval
                .as_ref()
                .map(|value| value.as_ref().as_secs()),
            Some(30)
        );

        let app = get_service(&parsed.config, "app")?;
        assert_eq!(app.restart, None);
        assert_eq!(
            app.restart_policy,
            crate::service::RestartPolicy::UnlessStopped
        );
        let Some(healthcheck) = app.healthcheck.as_ref() else {
            return Err(eyre::eyre!("missing healthcheck"));
        };
        assert_eq!(
            healthcheck
                .start_delay
                .as_ref()
                .map(|value| value.as_ref().as_secs()),
            Some(1)
        );
        assert_eq!(
            healthcheck
                .interval
                .as_ref()
                .map(|value| value.as_ref().as_secs()),
            Some(30)
        );
        assert_eq!(
            healthcheck
                .timeout
                .as_ref()
                .map(|value| value.as_ref().as_secs()),
            Some(1)
        );
        assert_eq!(
            healthcheck
                .retries
                .as_ref()
                .map(std::convert::AsRef::as_ref),
            Some(&3)
        );

        let worker = get_service(&parsed.config, "worker")?;
        assert_eq!(worker.restart, Some(crate::service::RestartPolicy::Never));
        assert_eq!(worker.restart_policy, crate::service::RestartPolicy::Never);
        assert_eq!(worker.healthcheck, None);
        Ok(())
    }

    #[test]
    fn log_display_defaults_are_inherited_and_merged_per_service() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            logs:
              level: debug
              timestamps: false
              fields: {filename: hide, line_number: hide, span: hide}
            services:
              inherits:
                command: ["sh", "-c", "true"]
              overrides:
                command: ["sh", "-c", "true"]
                logs:
                  level: WARNING
                  timestamps: true
                  filter_fields: false
                  fields:
                    span: Show
                    latency: hide
              shows_everything:
                command: ["sh", "-c", "true"]
                logs:
                  level: trace
                  timestamps: true
                  fields: {filename: show, line_number: show, span: show}
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, Some(true), &mut diagnostics)?;

        // The keys are known, so even strict mode reports nothing.
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let top_level = LogDisplay {
            level: Some(StructuredLogLevel::Debug),
            timestamps: false,
            filter_fields: true,
            hide_fields: vec![
                "filename".to_string(),
                "line_number".to_string(),
                "span".to_string(),
            ],
        };
        assert_eq!(parsed.config.log_display, top_level);
        // A service without its own settings inherits the top-level defaults.
        assert_eq!(
            get_service(&parsed.config, "inherits")?.log_display,
            top_level
        );
        // Scalars replace the defaults, while fields merge key by key: the service un-hides one
        // inherited field and hides one more.
        // Level names and field modes accept any case.
        assert_eq!(
            get_service(&parsed.config, "overrides")?.log_display,
            LogDisplay {
                level: Some(StructuredLogLevel::Warn),
                timestamps: true,
                filter_fields: false,
                hide_fields: vec![
                    "filename".to_string(),
                    "line_number".to_string(),
                    "latency".to_string(),
                ],
            }
        );
        // Showing every inherited field and a trace threshold, which hides nothing, restore the
        // plain defaults.
        assert_eq!(
            get_service(&parsed.config, "shows_everything")?.log_display,
            LogDisplay::default()
        );
        Ok(())
    }

    #[test]
    fn unknown_field_mode_is_an_error() {
        let yaml = indoc! {r#"
            version: 1
            logs:
              fields: {span: prefix}
            services:
              app:
                command: ["sh", "-c", "true"]
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let result = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics);

        assert!(
            matches!(result, Err(config::ConfigError::InvalidValue { ref message, .. }) if message.contains("prefix")),
            "{result:?}"
        );
    }

    #[test]
    fn unknown_log_level_is_an_error() {
        let yaml = indoc! {r#"
            version: 1
            services:
              app:
                command: ["sh", "-c", "true"]
                logs:
                  level: loud
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let result = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics);

        assert!(
            matches!(result, Err(config::ConfigError::InvalidValue { ref message, .. }) if message.contains("loud")),
            "{result:?}"
        );
    }

    #[test]
    fn parses_top_level_name_and_control() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            name: my-project
            ui:
              pretty_json_logs: false
            control:
              enabled: false
            logs:
              retained_runs: 5
              memory:
                max_lines: 2000
                max_bytes: 1048576
            services:
              app:
                command: ["sh", "-c", "true"]
              worker:
                command: ["sh", "-c", "true"]
                logs:
                  retained_runs: 9
                  memory:
                    max_lines: unbounded
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;
        assert_eq!(parsed.config.name.as_deref(), Some("my-project"));
        assert!(!parsed.config.ui_config.pretty_json_logs);
        assert!(!parsed.config.control.enabled);
        assert_eq!(parsed.config.log_retention.disk.retained_runs, 5);
        assert_eq!(
            parsed.config.log_retention.memory.max_lines,
            LogLimit::Bounded(2000)
        );
        assert_eq!(
            parsed.config.log_retention.memory.max_bytes,
            LogLimit::Bounded(1_048_576)
        );
        let app = get_service(&parsed.config, "app")?;
        assert_eq!(app.log_retention, parsed.config.log_retention);
        let worker = get_service(&parsed.config, "worker")?;
        assert_eq!(worker.log_retention.disk.retained_runs, 9);
        assert_eq!(worker.log_retention.memory.max_lines, LogLimit::Unbounded);
        assert_eq!(
            worker.log_retention.memory.max_bytes,
            LogLimit::Bounded(1_048_576)
        );

        // Defaults: no name, control enabled.
        let yaml = indoc! {r#"
            version: 1
            services:
              app:
                command: ["sh", "-c", "true"]
        "#};
        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;
        assert_eq!(parsed.config.name, None);
        assert!(parsed.config.ui_config.pretty_json_logs);
        assert!(parsed.config.control.enabled);
        assert_eq!(parsed.config.log_retention, LogRetention::default());
        assert_eq!(
            parsed.config.restart_policy,
            crate::service::RestartPolicy::Never
        );
        assert_eq!(
            parsed.config.healthcheck_defaults,
            config::HealthCheckDefaults::default()
        );
        Ok(())
    }

    #[test]
    fn warns_when_logs_memory_overrides_aliases() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            logs:
              max_lines: 100
              max_bytes: 1000
              memory:
                max_lines: 200
                max_bytes: 2000
            services:
              app:
                command: ["sh", "-c", "true"]
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;

        assert_eq!(
            parsed.config.log_retention.memory.max_lines,
            LogLimit::Bounded(200)
        );
        assert_eq!(
            parsed.config.log_retention.memory.max_bytes,
            LogLimit::Bounded(2000)
        );
        assert!(diagnostics.iter().any(|diagnostic| {
            diagnostic
                .message
                .contains("logs.max_lines is overridden by logs.memory.max_lines")
        }));
        assert!(diagnostics.iter().any(|diagnostic| {
            diagnostic
                .message
                .contains("logs.max_bytes is overridden by logs.memory.max_bytes")
        }));
        Ok(())
    }

    #[test]
    fn cmd_shell_sequence_joins_items_with_spaces() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            services:
              app:
                command: ["sh", "-c", "true"]
                healthcheck:
                  test: ["CMD-SHELL", "echo", "a b"]
        "#};

        let mut diagnostics: Vec<Diagnostic<usize>> = vec![];
        let parsed = config::from_str(yaml, Path::new("."), 0, None, &mut diagnostics)?;
        let svc = get_service(&parsed.config, "app")?;
        let Some(hc) = svc.healthcheck.as_ref() else {
            return Err(eyre::eyre!("missing healthcheck"));
        };
        let (program, arguments) = &hc.test;
        let argv = std::iter::once(program)
            .chain(arguments)
            .map(|value| value.as_ref().as_str())
            .collect::<Vec<_>>();
        let expected = if cfg!(windows) {
            vec!["cmd.exe", "/S", "/C", "echo a b"]
        } else {
            vec!["sh", "-c", "echo a b"]
        };
        assert_eq!(argv, expected);
        Ok(())
    }

    #[test]
    fn dynamic_services_policy_parses_defaults_and_canonical_roots() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("sandbox"))?;
        let yaml = indoc! {r#"
            version: 1
            control:
              dynamic_services:
                enabled: true
                allowed_working_roots: [sandbox]
                max_services: 7
                max_lifetime: 90m
                future_limit: true
            services:
              app:
                command: ["true"]
        "#};
        let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
        let parsed = config::from_str(yaml, dir.path(), 0, None, &mut diagnostics)?;
        let policy = parsed.config.control.dynamic_services;

        assert!(policy.enabled);
        assert_eq!(policy.max_services, 7);
        assert_eq!(
            policy.max_lifetime,
            Some(std::time::Duration::from_mins(90))
        );
        assert_eq!(
            policy.allowed_working_roots,
            vec![dir.path().join("sandbox").canonicalize()?]
        );
        assert!(diagnostics.iter().any(|diagnostic| {
            diagnostic
                .message
                .contains("unknown control.dynamic_services field `future_limit`")
        }));

        let mut diagnostics = Vec::new();
        let defaults = config::from_str(
            indoc::indoc! {r"
                version: 1
                services:
                  app:
                    command: [true]
            "},
            dir.path(),
            0,
            None,
            &mut diagnostics,
        )?;
        assert!(!defaults.config.control.dynamic_services.enabled);
        assert_eq!(defaults.config.control.dynamic_services.max_services, 4);
        assert_eq!(
            defaults.config.control.dynamic_services.max_lifetime,
            Some(std::time::Duration::from_hours(12))
        );
        // Dynamic services are disabled here, so the default root is resolved but deliberately not
        // canonicalized (see `parse_dynamic_roots`); it is the config dir itself. Asserting the
        // canonicalized form would wrongly fail where the temp dir sits behind a symlink (macOS
        // `/var` -> `/private/var`, Windows short 8.3 names / `\\?\` verbatim prefix).
        assert_eq!(
            defaults
                .config
                .control
                .dynamic_services
                .allowed_working_roots,
            vec![dir.path().to_path_buf()]
        );
        Ok(())
    }

    #[test]
    fn dynamic_working_roots_are_lazy_when_disabled_and_canonicalized_when_enabled()
    -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let yaml_disabled = indoc! {r#"
            version: 1
            control:
              dynamic_services:
                allowed_working_roots: [gone]
            services:
              app:
                command: ["true"]
        "#};
        // With the feature disabled (the default) a root that does not exist on disk must not fail
        // the load; the root is resolved against the config dir but deliberately not canonicalized.
        let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
        let parsed = config::from_str(yaml_disabled, dir.path(), 0, None, &mut diagnostics)?;
        assert!(!parsed.config.control.dynamic_services.enabled);
        assert_eq!(
            parsed.config.control.dynamic_services.allowed_working_roots,
            vec![dir.path().join("gone")]
        );

        let yaml_enabled = indoc! {r#"
            version: 1
            control:
              dynamic_services:
                enabled: true
                allowed_working_roots: [gone]
            services:
              app:
                command: ["true"]
        "#};
        // With the feature enabled the roots are consulted for policy checks, so a missing root is
        // a hard config error surfaced through canonicalization.
        let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
        match config::from_str(yaml_enabled, dir.path(), 0, None, &mut diagnostics) {
            Ok(_) => Err(eyre::eyre!(
                "expected a missing allowed working root to fail an enabled policy"
            )),
            Err(err) => {
                let message = err.to_string();
                assert!(
                    message.contains("failed to canonicalize allowed working root"),
                    "unexpected error: {message}"
                );
                Ok(())
            }
        }
    }

    #[test]
    fn dynamic_services_policy_accepts_an_unbounded_max_lifetime() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let yaml = indoc! {r#"
            version: 1
            control:
              dynamic_services:
                max_lifetime: none
            services:
              app:
                command: ["true"]
        "#};
        let mut diagnostics: Vec<Diagnostic<usize>> = Vec::new();
        let parsed = config::from_str(yaml, dir.path(), 0, None, &mut diagnostics)?;

        assert_eq!(parsed.config.control.dynamic_services.max_lifetime, None);
        Ok(())
    }

    #[test]
    fn configured_service_ids_use_collected_strict_aware_diagnostics() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            services:
              "bad/name":
                command: ["true"]
              "also bad":
                command: ["true"]
              valid:
                command: ["true"]
                depends_on: ["bad/name"]
        "#};
        let mut diagnostics = Vec::new();

        let parsed = config::from_str(yaml, Path::new("."), 0usize, None, &mut diagnostics)?;

        assert_eq!(
            parsed
                .config
                .services
                .keys()
                .map(|name| name.as_str())
                .collect::<Vec<_>>(),
            vec!["valid"]
        );
        let invalid = diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.message.contains("must match"))
            .collect::<Vec<_>>();
        assert_eq!(invalid.len(), 2);
        assert!(invalid.iter().all(|diagnostic| {
            diagnostic.severity == codespan_reporting::diagnostic::Severity::Warning
        }));
        let invalid_dependency = diagnostics
            .iter()
            .find(|diagnostic| diagnostic.message.contains("depends on invalid service id"))
            .ok_or_else(|| eyre::eyre!("missing cross-linked dependency diagnostic"))?;
        assert_eq!(
            invalid_dependency.severity,
            codespan_reporting::diagnostic::Severity::Error
        );
        assert_eq!(invalid_dependency.labels.len(), 2);
        assert!(
            invalid_dependency
                .labels
                .iter()
                .any(|label| label.message == "dependency cannot be started")
        );
        assert!(
            invalid_dependency
                .labels
                .iter()
                .any(|label| label.message == "invalid service is defined here")
        );

        let mut strict_diagnostics = Vec::new();
        let _ = config::from_str(
            yaml,
            Path::new("."),
            0usize,
            Some(true),
            &mut strict_diagnostics,
        )?;
        assert_eq!(
            strict_diagnostics
                .iter()
                .filter(|diagnostic| {
                    diagnostic.message.contains("must match")
                        && diagnostic.severity == codespan_reporting::diagnostic::Severity::Error
                })
                .count(),
            2
        );
        Ok(())
    }

    #[test]
    fn dynamic_working_roots_reject_unset_variables() {
        let variable = format!("MICROMUX_UNSET_DYNAMIC_ROOT_{}", std::process::id());
        let yaml = indoc::formatdoc!(
            r#"
                version: 1
                control:
                  dynamic_services:
                    enabled: true
                    allowed_working_roots: ["${{{variable}}}/sandbox"]
                services: {{}}
            "#
        );
        let mut diagnostics = Vec::new();

        let result = config::from_str(&yaml, Path::new("/project"), 0usize, None, &mut diagnostics);

        assert!(result.is_err_and(|err| {
            let message = err.to_string();
            message.contains("cannot resolve allowed working root")
                && message.contains(&format!("variable `{variable}` is not set"))
        }));
    }

    #[test]
    fn parses_session_settings_and_allocated_ports() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            session:
              name: luup2
              domain: dev.localhost
              port_range: { start: 30000, end: 32767 }
            allocate_ports: [API_PORT, db_port, { name: WEB_PORT, prefer: 3000 }]
            services:
              app:
                command: ["true"]
        "#};
        let mut diagnostics = Vec::new();

        let config = config::from_str(yaml, Path::new("."), 0usize, None, &mut diagnostics)?;

        let session = &config.config.session;
        assert_eq!(
            session.name.as_ref().map(|name| name.inner.as_str()),
            Some("luup2")
        );
        assert_eq!(
            session.domain.as_ref().map(|domain| domain.inner.as_str()),
            Some("dev.localhost")
        );
        let names = session
            .allocate_ports
            .iter()
            .map(|allocation| {
                (
                    allocation.name.inner.as_str(),
                    allocation.prefer.as_ref().map(|prefer| prefer.inner),
                )
            })
            .collect::<Vec<_>>();
        // A preferred port may lie outside the port range.
        assert_eq!(
            names,
            vec![
                ("API_PORT", None),
                ("db_port", None),
                ("WEB_PORT", Some(3000))
            ]
        );
        assert_eq!(session.port_range(), 30000..=32767);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn parses_routes_and_proxy_settings() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            proxy: { port: 8081, fallback_port: 8080 }
            routes:
              - host: app
                port: ${APP_PORT}
              - host: email.internal
                port: 8025
              - host: "*"
                port: 9000
              - host: app
                path: /rest/
                port: 9001
              - host: app
                path: /auth/v1/
                strip_prefix: true
                port: 9002
            services:
              app:
                command: ["true"]
        "#};
        let config = config::from_str(yaml, Path::new("."), 0usize, None, &mut Vec::new())?;

        let session = &config.config.session;
        let routes = session
            .routes
            .iter()
            .map(|route| {
                (
                    route.host.inner.as_str(),
                    route.path.as_ref().map(|path| path.inner.as_str()),
                    route.strip_prefix,
                    route.port.inner.as_str(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            routes,
            vec![
                ("app", None, false, "${APP_PORT}"),
                ("email.internal", None, false, "8025"),
                ("*", None, false, "9000"),
                ("app", Some("/rest/"), false, "9001"),
                ("app", Some("/auth/v1/"), true, "9002"),
            ]
        );
        assert_eq!(session.proxy.port(), 8081);
        assert_eq!(session.proxy.fallback_port(), Some(8080));
        Ok(())
    }

    /// Invalid routes are config errors, and Windows, which has no proxy, rejects routes at all.
    #[test]
    fn rejects_invalid_routes() {
        let mut cases = vec![("proxy: {port: 0}", "must not be 0")];
        if cfg!(unix) {
            cases.extend([
                (
                    "routes: [{host: App, port: 1}]",
                    "must be `*` or lowercase hostname labels",
                ),
                (
                    "routes: [{host: a, port: 1}, {host: a, port: 2}]",
                    "without a path is listed more than once",
                ),
                (
                    "routes: [{host: a, path: /x/, port: 1}, {host: a, path: /x/, port: 2}]",
                    "with path `/x/` is listed more than once",
                ),
                ("routes: [{port: 1}]", "missing `host`"),
                (
                    "routes: [{host: a, path: x/, port: 1}]",
                    "must start with `/`",
                ),
                ("routes: [{host: a, path: /, port: 1}]", "omit `path`"),
                (
                    "routes: [{host: a, path: '/a?b', port: 1}]",
                    "without spaces",
                ),
                (
                    "routes: [{host: a, path: '/a b', port: 1}]",
                    "without spaces",
                ),
                (
                    "routes: [{host: a, strip_prefix: true, port: 1}]",
                    "needs a `path`",
                ),
            ]);
        } else {
            cases.push(("routes: [{host: app, port: 1}]", "not supported on Windows"));
        }
        for (yaml, expected) in cases {
            let yaml = indoc::formatdoc!(
                r#"
                version: 1
                {yaml}
                services:
                  app:
                    command: ["true"]
            "#
            );
            let result = config::from_str(&yaml, Path::new("."), 0usize, None, &mut Vec::new());
            let message = result.err().map(|err| err.to_string()).unwrap_or_default();
            assert!(message.contains(expected), "{yaml}: {message}");
        }
    }

    /// Invalid session names and allocation names are errors that point at the offending value
    /// instead of being rewritten silently.
    #[test]
    fn rejects_invalid_session_settings() {
        let long_name = format!("allocate_ports: [{}]", "P".repeat(129));
        for (yaml, expected) in [
            (
                "session: { name: Luup_2 }",
                "must be a lowercase hostname label",
            ),
            (
                "session: { domain: 'a..b' }",
                "must be a lowercase hostname",
            ),
            (
                "allocate_ports: [2PORT]",
                "must be an environment variable name",
            ),
            (
                "allocate_ports: [MICROMUX_X]",
                "MICROMUX_ prefix is reserved",
            ),
            (
                "allocate_ports: [TERM]",
                "sets this variable on every service",
            ),
            ("allocate_ports: [PORT, port]", "more than once"),
            (
                "allocate_ports: [A, { name: a, prefer: 3000 }]",
                "more than once",
            ),
            ("allocate_ports: [{ prefer: 3000 }]", "missing `name`"),
            (
                "allocate_ports: [[A]]",
                "must be a variable name or {name, prefer}",
            ),
            (
                "allocate_ports: [{ name: TERM, prefer: 3000 }]",
                "sets this variable on every service",
            ),
            (
                "allocate_ports: [{ name: A, prefer: 80 }]",
                "must prefer a port of at least 1024",
            ),
            ("allocate_ports: [{ name: A, prefer: 70000 }]", ""),
            (
                "allocate_ports: [{ name: A, prefer: 3000 }, { name: B, prefer: 3000 }]",
                "`A` and `B` both prefer port 3000",
            ),
            (
                indoc::indoc! {r"
                    proxy: { port: 8081, fallback_port: 8080 }
                    allocate_ports: [{ name: A, prefer: 8080 }]"},
                "prefers port 8080, which the proxy listens on",
            ),
            (&long_name, "longer than 128 characters"),
            (
                "session: { port_range: { start: 1000, end: 2000 } }",
                "must be at least 1024",
            ),
            (
                "session: { port_range: { start: 31000, end: 30000 } }",
                "is above its end",
            ),
            ("session: { port_range: { start: 30000 } }", "missing `end`"),
            ("session: { port_range: 30000 }", "must be a mapping"),
            ("session: { port_range: { start: 30000, end: 70000 } }", ""),
            (
                indoc::indoc! {r"
                    session: { port_range: { start: 30000, end: 30001 } }
                    allocate_ports: [A, B, C]"},
                "has room for 2 ports, but allocate_ports lists 3",
            ),
            (
                indoc::indoc! {r"
                    session: { port_range: { start: 30000, end: 30001 } }
                    proxy: { port: 30000 }
                    allocate_ports: [A, B]"},
                "has room for 1 ports",
            ),
        ] {
            let yaml = indoc::formatdoc!(
                r#"
                version: 1
                {yaml}
                services:
                  app:
                    command: ["true"]
            "#
            );
            let mut diagnostics = Vec::new();
            let result = config::from_str(&yaml, Path::new("."), 0usize, None, &mut diagnostics);
            let message = result.map(|_| String::new()).map_err(|err| err.to_string());
            assert!(
                message
                    .as_ref()
                    .is_err_and(|message| message.contains(expected)),
                "{yaml}: {message:?}"
            );
        }
    }

    #[test]
    fn unknown_top_level_keys_are_diagnosed() -> eyre::Result<()> {
        let yaml = indoc! {r#"
            version: 1
            workloads:
              app:
                command: ["true"]
        "#};
        let mut diagnostics = Vec::new();

        let _ = config::from_str(yaml, Path::new("."), 0usize, None, &mut diagnostics)?;

        assert!(diagnostics.iter().any(|diagnostic| {
            diagnostic
                .message
                .contains("unknown top-level config field `workloads`")
        }));
        Ok(())
    }
}
