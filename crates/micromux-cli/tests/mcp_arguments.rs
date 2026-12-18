//! `micromux mcp`'s argument checking, exercised over stdio through the real binary.
#![cfg(feature = "mcp")]

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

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

    // Read until the call's answer, on a thread so a silent server fails the test instead of
    // hanging it; stdin stays open meanwhile so the server does not exit first.
    let stdout = BufReader::new(child.stdout.take().ok_or_eyre("stdout is not piped")?);
    let (lines, received) = mpsc::channel();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let answer = loop {
        let Ok(line) = received.recv_timeout(Duration::from_secs(30)) else {
            break None;
        };
        let message: serde_json::Value = serde_json::from_str(&line)?;
        if message["id"] == 2 {
            break Some(message["result"].clone());
        }
    };
    // Closing stdin ends the server's input.
    // ast-grep-ignore: no-explicit-drop
    drop(stdin);
    child.kill()?;
    child.wait()?;

    let result = answer.ok_or_eyre("the server never answered the call")?;
    assert_eq!(result["isError"], true, "{result}");
    let text = result["content"][0]["text"]
        .as_str()
        .ok_or_eyre("the error has no text")?;
    assert!(text.contains("`regex`"), "{text}");
    assert!(text.contains("`grep`"), "{text}");
    Ok(())
}
