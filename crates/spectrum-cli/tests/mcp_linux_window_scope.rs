#![cfg(target_os = "linux")]

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[test]
fn unsupported_dynamic_identity_never_reports_an_absent_window() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--scope", "desktop"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    for (id, name, args) in [
        (1, "target_list", json!({})),
        (
            2,
            "wait_window",
            json!({"title":"fixture", "condition":"absent", "timeout_ms":100}),
        ),
        (
            3,
            "wait_window",
            json!({"title":"fixture", "condition":"present", "timeout_ms":100}),
        ),
    ] {
        writeln!(input, "{}", json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{"name":name, "arguments":args}})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id);
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("unsupported:"),
            "{reply}"
        );
    }
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn startup_window_reports_missing_identity_capability() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--observe", "window:fixture"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    writeln!(input, "{}", json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":"state", "arguments":{}}})).unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("unsupported:"),
        "{reply}"
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}
