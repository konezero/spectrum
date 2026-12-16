//! A fake of Universe Desktop's stdio adapter for the Canvas tests. It speaks the MCP
//! subset Canvas uses and answers the chat tools in the shapes of Desktop's
//! `chat_sessions.rs`. It is not Desktop: it starts no provider and no Runtime.
//!
//! The first argument is a state directory, shared by the two adapter processes. Its
//! `flags` file names what goes wrong; `calls.jsonl` records every tool call.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

fn main() {
    let Some(dir) = std::env::args_os().nth(1).map(PathBuf::from) else {
        std::process::exit(2);
    };
    let mut output = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { return };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = message.get("id") else {
            continue;
        };
        let result = match message["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": message["params"]["protocolVersion"],
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake-desktop", "version": "0"},
            }),
            Some("tools/list") => json!({"tools": tools(&dir)}),
            Some("tools/call") => {
                let name = message["params"]["name"].as_str().unwrap_or("");
                let args = &message["params"]["arguments"];
                log(&dir, name, args);
                let (value, is_error) = match call(&dir, name, args) {
                    Ok(v) => (v, false),
                    Err(code) => (
                        json!({"status": "ERROR", "error_code": code, "detail": "fake"}),
                        true,
                    ),
                };
                json!({
                    "content": [{"type": "text", "text": value.to_string()}],
                    "structuredContent": value,
                    "isError": is_error,
                })
            }
            _ => continue,
        };
        let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
        if writeln!(output, "{reply}")
            .and_then(|()| output.flush())
            .is_err()
        {
            return;
        }
    }
}

fn flag(dir: &Path, name: &str) -> bool {
    std::fs::read_to_string(dir.join("flags"))
        .is_ok_and(|f| f.split_whitespace().any(|f| f == name))
}

/// True the first time only, for this directory.
fn first(dir: &Path, name: &str) -> bool {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(format!("once-{name}")))
        .is_ok()
}

fn tools(dir: &Path) -> Vec<Value> {
    let mut names = vec!["universe_fleet_snapshot", "universe_context"];
    if !flag(dir, "old") {
        names.extend([
            "universe_chat_options_read",
            "universe_chat_start",
            "universe_chat_send",
            "universe_chat_read",
            "universe_chat_close",
            "universe_chat_approval_respond",
        ]);
    }
    names.iter().map(|n| json!({"name": n})).collect()
}

fn log(dir: &Path, name: &str, args: &Value) {
    let line = format!("{}\n", json!({"name": name, "arguments": args}));
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("calls.jsonl"))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// A turn that has no result yet.
fn running(dir: &Path, args: &Value, request: &Value, approvals: Vec<Value>) -> Value {
    json!({
        "project_id": "p1", "session_id": args["session_id"], "request_id": request,
        "status": "RUNNING", "approvals": approvals,
        "approval_support": if flag(dir, "codex") { "UNSUPPORTED" } else { "AVAILABLE" },
    })
}

/// The tool call the turn waits on; `expired` gives one whose time has passed.
fn approval(dir: &Path, args: &Value, request: &Value) -> Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    json!({
        "request_ref": if flag(dir, "approval_every") {
            format!("ref-{}", request.as_str().unwrap_or(""))
        } else {
            "ref-1".to_owned()
        },
        "request_digest": "digest-1",
        "session_id": args["session_id"], "input_request_id": request,
        "provider_request_id": "pr1", "tool_use_id": "tu1", "tool_name": "Bash",
        "input": {"command": "cargo test"}, "reason": null,
        "expires_at_ms": if flag(dir, "expired") { now - 1 } else { now + 30_000 },
    })
}

/// Where an accepted input is kept.
fn input(dir: &Path, request: &Value) -> PathBuf {
    dir.join(format!("input-{}", request.as_str().unwrap_or("none")))
}

fn completed(dir: &Path, args: &Value, request: &Value) -> Result<Value, &'static str> {
    let text = std::fs::read_to_string(input(dir, request)).map_err(|_| "CHAT_INPUT_NOT_FOUND")?;
    if flag(dir, "fail_turn") {
        return Ok(json!({
            "project_id": "p1", "session_id": args["session_id"], "request_id": request,
            "status": "FAILED", "accepted_turn_id": "t1",
            "failure": {"provider_status": "failed"},
        }));
    }
    // The typed line: after the preamble, before the context line.
    let typed = text.rsplit("\n\n").nth(1).unwrap_or("");
    let reply = if flag(dir, "long_reply") {
        "가".repeat(20_000)
    } else {
        format!("echo: {typed}")
    };
    Ok(json!({
        "project_id": "p1", "session_id": args["session_id"], "request_id": request,
        "status": "COMPLETED", "accepted_turn_id": "t1", "completion_id": "c1",
        "reply": reply,
    }))
}

fn call(dir: &Path, name: &str, args: &Value) -> Result<Value, &'static str> {
    match name {
        // Two pages, as compact paging gives them.
        "universe_fleet_snapshot" => {
            let second = args["cursor"] == "next";
            let (id, pwd) = if second {
                ("p2", "C:\\two")
            } else {
                ("p1", "C:\\one")
            };
            Ok(json!({
                "schema": "universe.fleet-compact.v1", "view": "compact", "project_count": 2,
                "projects": [{"project": {"project_id": id, "pwd": pwd, "name": id}, "counts": {}}],
                "next_cursor": if second { Value::Null } else { json!("next") },
                "has_more": !second,
            }))
        }
        "universe_chat_options_read" => Ok(json!({
            "project": {"project_id": "p1", "pwd": args["pwd"], "name": "p1"},
            "providers": if flag(dir, "no_providers") { Value::Null } else { json!([{
                "catalog_id": "cat", "provider": "claude",
                "models": ["model-a"], "efforts": ["low", "high"],
            }]) },
            "personas": [{"persona_id": "per", "revision": 2, "name": "Reviewer", "available": true}],
            "provider_availability": "NOT_VERIFIED",
        })),
        "universe_chat_start" => {
            if flag(dir, "start_unconfirmed") && first(dir, "start") {
                return Err("RUNTIME_TRANSPORT_UNCONFIRMED");
            }
            if flag(dir, "slow_start") {
                wait_for(&dir.join("release"));
            }
            Ok(json!({
                "project_id": "p1", "pwd": args["pwd"], "session_id": "s1", "state": "OPEN",
                "provider_selection": args["provider_selection"], "persona": null,
                "provider_admission": "PENDING_FIRST_INPUT",
            }))
        }
        "universe_chat_send" => {
            let request = &args["request_id"];
            if flag(dir, "lost_session") {
                return Err("CHAT_SESSION_NOT_CONNECTED");
            }
            if flag(dir, "down") && first(dir, "down") {
                return Err("RUNTIME_UNAVAILABLE");
            }
            // The request never reached the Runtime.
            if flag(dir, "never_arrived") && first(dir, "never_arrived") {
                return Err("RUNTIME_TRANSPORT_UNCONFIRMED");
            }
            if flag(dir, "refused") {
                return Err("PROJECT_NOT_REGISTERED");
            }
            let text = args["text"].as_str().unwrap_or("");
            std::fs::write(input(dir, request), text).map_err(|_| "IO_ERROR")?;
            if flag(dir, "timeout") {
                return Err("RUNTIME_TRANSPORT_UNCONFIRMED");
            }
            if flag(dir, "die") && first(dir, "die") {
                std::process::exit(3);
            }
            if flag(dir, "slow") {
                wait_for(&dir.join("release"));
            }
            if flag(dir, "running")
                || flag(dir, "approval")
                || flag(dir, "approval_every")
                || flag(dir, "old_cli")
            {
                return Ok(running(dir, args, request, Vec::new()));
            }
            completed(dir, args, request)
        }
        "universe_chat_read" => {
            let request = &args["input_request_id"];
            if !input(dir, request).is_file() {
                return Err("CHAT_INPUT_NOT_FOUND");
            }
            // A turn still running reads as unconfirmed.
            if flag(dir, "timeout") && first(dir, "read") {
                return Err("SESSION_INPUT_UNCONFIRMED");
            }
            if flag(dir, "old_cli") {
                return Err("CHAT_APPROVAL_UNSUPPORTED");
            }
            if flag(dir, "approval") || flag(dir, "approval_every") {
                return Ok(match std::fs::read_to_string(dir.join("decision")) {
                    // The turn ends once the decision is in.
                    Ok(decision) => {
                        let mut done = completed(dir, args, request)?;
                        done["reply"] = json!(format!("decided: {decision}"));
                        if flag(dir, "approval_every") {
                            // The next turn asks again.
                            std::fs::remove_file(dir.join("decision")).map_err(|_| "IO_ERROR")?;
                        } else {
                            // Only the first turn asks.
                            std::fs::write(dir.join("flags"), "").map_err(|_| "IO_ERROR")?;
                        }
                        done
                    }
                    Err(_) => running(dir, args, request, vec![approval(dir, args, request)]),
                });
            }
            completed(dir, args, request)
        }
        "universe_chat_approval_respond" => {
            if flag(dir, "respond_lost") && first(dir, "respond") {
                return Err("RUNTIME_TRANSPORT_UNCONFIRMED");
            }
            std::fs::write(
                dir.join("decision"),
                args["decision"].as_str().unwrap_or(""),
            )
            .map_err(|_| "IO_ERROR")?;
            Ok(json!({"status": "RESPONSE_ATTEMPTED", "delivery": "QUEUED"}))
        }
        "universe_chat_close" => {
            if flag(dir, "close_unconfirmed") {
                return Err("SESSION_HOST_CLOSE_UNCONFIRMED");
            }
            Ok(json!({
                "session_id": args["session_id"], "state": "CLOSED",
                "host_termination": "CONFIRMED",
            }))
        }
        _ => Err("UNKNOWN"),
    }
}

/// Waits, a bounded time, for the test to let the answer go.
fn wait_for(path: &Path) {
    for _ in 0..3000 {
        if path.is_file() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
