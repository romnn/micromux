//! `micromux mcp`'s argument checking, exercised over stdio through the real binary.
#![cfg(feature = "mcp")]

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::Stdio;

use color_eyre::eyre::{self, OptionExt as _};
use similar_asserts::assert_eq;

mod common;

/// A misspelled filter fails the call and names the accepted arguments, instead of running the
/// tool without the filter.
#[test]
fn an_unknown_tool_argument_fails_the_call() -> eyre::Result<()> {
    let project = tempfile::tempdir()?;
    let mut child = common::micromux(project.path())
        .arg("mcp")
        .current_dir(project.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or_eyre("stdin is not piped")?;
    let requests = [
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" },
            },
        }),
        serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "get_logs", "arguments": { "service": "api", "regex": "x" } },
        }),
    ];
    for request in requests {
        writeln!(stdin, "{request}")?;
    }

    // Read until the call's answer; stdin stays open so the server does not exit first.
    let stdout = BufReader::new(child.stdout.take().ok_or_eyre("stdout is not piped")?);
    let mut result = None;
    for line in stdout.lines() {
        let message: serde_json::Value = serde_json::from_str(&line?)?;
        if message["id"] == 2 {
            result = Some(message["result"].clone());
            break;
        }
    }
    drop(stdin);
    child.wait()?;

    let result = result.ok_or_eyre("the server never answered the call")?;
    assert_eq!(result["isError"], true, "{result}");
    let text = result["content"][0]["text"]
        .as_str()
        .ok_or_eyre("the error has no text")?;
    assert!(text.contains("`regex`"), "{text}");
    assert!(text.contains("`grep`"), "{text}");
    Ok(())
}
