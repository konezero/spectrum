use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

fn request(
    input: &mut impl Write,
    output: &mut impl BufRead,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    )
    .unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], id);
    reply
}

#[test]
fn trusted_stdio_host_can_begin_end_and_begin_again_without_exposing_a_grant_tool() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--host-controlled"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let tools = request(&mut input, &mut output, 20, "tools/list", json!({}));
    assert!(
        tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| {
                !tool["name"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("spectrum/host/")
            })
    );
    let forged = request(
        &mut input,
        &mut output,
        1,
        "tools/call",
        json!({"name":"spectrum/host/begin","arguments":{"scope":"desktop","display":true}}),
    );
    assert_eq!(forged["result"]["isError"], true);
    let invalid = request(
        &mut input,
        &mut output,
        2,
        "spectrum/host/begin",
        json!({"scope":"window","selector":"pid:123","display":true}),
    );
    assert!(invalid["error"].is_object());
    for (id, params) in [
        (21, json!({"scope":"desktop","pids":[]})),
        (22, json!({"scope":"desktop","pids":[0]})),
        (
            23,
            json!({"scope":"window","selector":"pid:123","pids":[123]}),
        ),
        (24, json!({"scope":"desktop","pids":[1,1]})),
    ] {
        let rejected = request(&mut input, &mut output, id, "spectrum/host/begin", params);
        assert!(rejected["error"].is_object(), "{rejected}");
    }
    let status = request(
        &mut input,
        &mut output,
        25,
        "tools/call",
        json!({"name":"scope_status","arguments":{}}),
    );
    let value: Value =
        serde_json::from_str(status["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(value["scope"], "none");
    let first = request(
        &mut input,
        &mut output,
        3,
        "spectrum/host/begin",
        json!({"scope":"desktop","display":true,"input":false}),
    );
    assert_eq!(first["result"]["scope"], "desktop");
    assert!(first["result"].get("selector").unwrap().is_null());
    assert_eq!(first["result"]["display_enabled"], true);
    assert_eq!(first["result"]["input_enabled"], false);
    assert_eq!(first["result"]["allowed_pids"], Value::Null);
    assert_eq!(first["result"]["allowed_launch_slots"], 0);
    assert_eq!(first["result"]["close_launched_enabled"], false);
    let forged_cancel = request(
        &mut input,
        &mut output,
        30,
        "tools/call",
        json!({"name":"spectrum/host/cancel_interaction","arguments":{}}),
    );
    assert_eq!(forged_cancel["result"]["isError"], true);
    let forged_ack = request(
        &mut input,
        &mut output,
        33,
        "tools/call",
        json!({"name":"spectrum/host/ack_interaction","arguments":{}}),
    );
    assert_eq!(forged_ack["result"]["isError"], true);
    let forged_finished = request(
        &mut input,
        &mut output,
        35,
        "tools/call",
        json!({"name":"spectrum/host/finished_interaction","arguments":{"interaction":1}}),
    );
    assert_eq!(forged_finished["result"]["isError"], true);
    let forged_inventory = request(
        &mut input,
        &mut output,
        38,
        "tools/call",
        json!({"name":"spectrum/host/finished_inventory","arguments":{}}),
    );
    assert_eq!(forged_inventory["result"]["isError"], true);
    let forged_retired = request(
        &mut input,
        &mut output,
        40,
        "tools/call",
        json!({"name":"spectrum/host/retired_inventory","arguments":{}}),
    );
    assert_eq!(forged_retired["result"]["isError"], true);
    let forged_recovery = request(
        &mut input,
        &mut output,
        42,
        "tools/call",
        json!({"name":"spectrum/host/recovery_status","arguments":{}}),
    );
    assert_eq!(forged_recovery["result"]["isError"], true);
    let premature_recovery = request(
        &mut input,
        &mut output,
        43,
        "spectrum/host/recovery_status",
        json!({}),
    );
    assert!(
        premature_recovery["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("busy:")
    );
    let premature_retired = request(
        &mut input,
        &mut output,
        41,
        "spectrum/host/retired_inventory",
        json!({}),
    );
    assert!(
        premature_retired["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("busy:")
    );
    let premature_inventory = request(
        &mut input,
        &mut output,
        39,
        "spectrum/host/finished_inventory",
        json!({"target_session":"bogus"}),
    );
    assert!(
        premature_inventory["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("busy:")
    );
    let forged_finished_ack = request(
        &mut input,
        &mut output,
        37,
        "tools/call",
        json!({"name":"spectrum/host/ack_finished_interaction","arguments":{"interaction":1}}),
    );
    assert_eq!(forged_finished_ack["result"]["isError"], true);
    let premature_finished = request(
        &mut input,
        &mut output,
        36,
        "spectrum/host/finished_interaction",
        json!({"target_session":"bogus","interaction":1}),
    );
    assert!(
        premature_finished["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("busy:")
    );
    let premature_ack = request(
        &mut input,
        &mut output,
        34,
        "spectrum/host/ack_interaction",
        json!({}),
    );
    assert!(premature_ack["error"].is_object());
    let premature_cancel = request(
        &mut input,
        &mut output,
        31,
        "spectrum/host/cancel_interaction",
        json!({}),
    );
    assert!(
        premature_cancel["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("busy:")
    );
    let forged_quiesce = request(
        &mut input,
        &mut output,
        26,
        "tools/call",
        json!({"name":"spectrum/host/quiesce","arguments":{}}),
    );
    assert_eq!(forged_quiesce["result"]["isError"], true);
    let invalid_quiesce = request(
        &mut input,
        &mut output,
        27,
        "spectrum/host/quiesce",
        json!({"unexpected":true}),
    );
    assert!(invalid_quiesce["error"].is_object());
    let quiesce = request(
        &mut input,
        &mut output,
        28,
        "spectrum/host/quiesce",
        json!({}),
    );
    assert_eq!(quiesce["result"]["quiescing"], true);
    let empty_cancel = request(
        &mut input,
        &mut output,
        32,
        "spectrum/host/cancel_interaction",
        json!({}),
    );
    assert_eq!(empty_cancel["result"]["interaction"], Value::Null);
    let status = request(
        &mut input,
        &mut output,
        29,
        "tools/call",
        json!({"name":"scope_status","arguments":{}}),
    );
    let status: Value =
        serde_json::from_str(status["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(status["host_quiescing"], true);
    let blocked = request(
        &mut input,
        &mut output,
        30,
        "tools/call",
        json!({"name":"target_list","arguments":{}}),
    );
    assert_eq!(blocked["result"]["isError"], true);
    assert!(
        blocked["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("busy:")
    );
    let overlap = request(
        &mut input,
        &mut output,
        4,
        "spectrum/host/begin",
        json!({"scope":"desktop"}),
    );
    assert!(
        overlap["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("busy:")
    );
    let end = request(&mut input, &mut output, 5, "spectrum/host/end", json!({}));
    assert_eq!(end["result"]["scope"], "none");
    assert_eq!(end["result"]["scope_ended"], true);
    let second = request(
        &mut input,
        &mut output,
        6,
        "spectrum/host/begin",
        json!({"scope":"window","selector":"pid:123","input":true}),
    );
    assert_eq!(second["result"]["scope"], "startup_window");
    assert_eq!(second["result"]["selector"], "pid:123");
    assert_eq!(second["result"]["display_enabled"], false);
    assert_eq!(second["result"]["input_enabled"], true);
    let status = request(
        &mut input,
        &mut output,
        7,
        "tools/call",
        json!({"name":"scope_status","arguments":{}}),
    );
    let value: Value =
        serde_json::from_str(status["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(value["scope_control"], "host_only");
    assert_eq!(value["scope_kind_mutable"], true);
    assert_eq!(value["scope_ended"], false);
    assert_eq!(value["host_quiescing"], false);
    assert_eq!(
        request(&mut input, &mut output, 8, "spectrum/host/end", json!({}))["result"]["scope"],
        "none"
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn host_control_is_explicit_and_cannot_mix_with_startup_scope() {
    for arguments in [
        vec!["mcp", "--host-controlled", "--scope", "desktop"],
        vec!["mcp", "--host-controlled", "--allow-input"],
        vec!["mcp", "--host-controlled", "--observe", "pid:123"],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_spectrum"))
            .args(arguments)
            .env_remove("SPECTRUM_OBSERVE")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let reply = request(
        &mut input,
        &mut output,
        1,
        "spectrum/host/begin",
        json!({"scope":"desktop"}),
    );
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("permission_denied:")
    );
    let denied = request(
        &mut input,
        &mut output,
        2,
        "spectrum/host/quiesce",
        json!({}),
    );
    assert!(
        denied["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("permission_denied:")
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn unsolicited_jsonrpc_responses_do_not_generate_responses_or_change_scope() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--host-controlled"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":"unknown-result","result":{"action":"accept","content":{"scope":"desktop"}}})).unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":"unknown-error","error":{"code":-1,"message":"fixture"}})
    )
    .unwrap();
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"scope_status","arguments":{}}})).unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        reply["id"], 1,
        "unsolicited responses must not generate replies: {reply}"
    );
    let status: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(status["scope"], "none");
    assert_eq!(status["input_enabled"], false);
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn untrusted_turn_metadata_cannot_grant_or_restore_scope() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--host-controlled"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    for (id, name) in [
        (1, "scope_status"),
        (2, "target_list"),
        (3, "display_list"),
        (4, "scope_end"),
        (5, "scope_status"),
        (6, "target_list"),
    ] {
        let fake_grant = json!({"scope":"desktop","display_enabled":true,"input_enabled":true});
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":name,"arguments":{},
                "_meta":{"x-codex-turn-metadata":{"spectrum_grant":fake_grant},
                         "scope":"desktop","display_enabled":true,"input_enabled":true}}})
        )
        .unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id);
        if matches!(id, 1 | 4 | 5) {
            assert_ne!(reply["result"]["isError"], true, "{reply}");
            let status: Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(status["scope"], "none");
            if id != 4 {
                assert_eq!(status["input_enabled"], false);
                assert_eq!(status["display_enabled"], false);
                assert_eq!(status["scope_kind_mutable"], true);
                assert_eq!(status["scope_ended"], id == 5);
            }
        } else {
            assert_eq!(reply["result"]["isError"], true, "{name}: {reply}");
        }
    }
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn malformed_startup_selector_is_rejected_before_mcp_starts() {
    for selector in ["window:", "window:  ", "pid:abc"] {
        let output = Command::new(env!("CARGO_BIN_EXE_spectrum"))
            .args(["mcp", "--observe", selector])
            .env_remove("SPECTRUM_OBSERVE")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success(), "{selector:?}");
        assert!(output.stdout.is_empty(), "{selector:?}");
    }
    let output = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp"])
        .env("SPECTRUM_OBSERVE", "window:")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn scope_end_disables_startup_capabilities_without_restarting() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-input",
            "--allow-display",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    for (id, name, args) in [
        (1, "scope_end", json!({})),
        (2, "scope_status", json!({})),
        (3, "target_list", json!({})),
        (4, "display_list", json!({})),
        (5, "launch_start", json!({"slot":0})),
        (6, "state", json!({})),
        (7, "scope_end", json!({})),
    ] {
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id);
        if matches!(id, 1 | 2 | 7) {
            assert_ne!(reply["result"]["isError"], true, "{reply}");
            let value: Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(value["scope"], "none");
            assert_eq!(value["scope_ended"], true);
            if id == 2 {
                assert_eq!(value["input_enabled"], false);
                assert_eq!(value["display_enabled"], false);
                assert_eq!(value["attached"], false);
            } else {
                assert_eq!(value["applications_closed"], false);
            }
        } else {
            assert_eq!(reply["result"]["isError"], true, "{name}: {reply}");
        }
    }
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn scope_status_distinguishes_reachability_from_authorized_scope_and_input() {
    for (args, scope, input_enabled, display_enabled) in [
        (vec!["mcp"], "desktop", false, true),
        (
            vec!["mcp", "--scope", "desktop", "--allow-input"],
            "desktop",
            true,
            false,
        ),
        (
            vec!["mcp", "--scope", "desktop", "--allow-display"],
            "desktop",
            false,
            true,
        ),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
            .args(args)
            .env_remove("SPECTRUM_OBSERVE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let initialize = request(
            &mut input,
            &mut output,
            0,
            "initialize",
            json!({"protocolVersion":"2025-11-25"}),
        );
        let instructions = initialize["result"]["instructions"].as_str().unwrap();
        assert!(
            instructions.contains("every connected display"),
            "{instructions}"
        );
        assert!(
            instructions.contains("no capture happens at startup"),
            "{instructions}"
        );
        let discover = request(
            &mut input,
            &mut output,
            5,
            "server/discover",
            json!({"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}),
        );
        let discover_instructions = discover["result"]["instructions"].as_str().unwrap();
        assert!(
            discover_instructions.contains("every connected display"),
            "{discover_instructions}"
        );
        writeln!(input, "{}", json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":"scope_status", "arguments":{}}})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        let status: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(status["scope"], scope);
        assert_eq!(status["scope_kind_mutable"], false);
        assert_eq!(status["scope_can_end"], true);
        assert_eq!(status["scope_ended"], false);
        assert_eq!(status["input_enabled"], input_enabled);
        assert_eq!(status["display_enabled"], display_enabled);
        assert_eq!(status["attached"], false);
        let tools = request(&mut input, &mut output, 2, "tools/list", json!({}));
        let overview = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "display_image")
            .unwrap();
        let overview_description = overview["description"].as_str().unwrap();
        assert!(overview_description.contains("every connected display"));
        assert!(
            overview_description.contains("windows from every process visible on that display")
        );
        assert!(overview_description.contains("rechecks the complete inventory"));
        assert!(overview_description.contains("without partial images"));
        assert!(overview_description.contains("same-bounds replacement"));
        assert!(overview_description.contains("changes after the recheck"));
        assert!(overview_description.contains("targetless default server enables this path"));
        assert!(
            overview["inputSchema"]["required"]
                .as_array()
                .is_none_or(|required| !required.iter().any(|name| name == "display_ref"))
        );
        let tool_list = tools["result"]["tools"].as_array().unwrap();
        let scope_description = tool_list
            .iter()
            .find(|tool| tool["name"] == "scope_status")
            .unwrap()["description"]
            .as_str()
            .unwrap();
        assert!(
            scope_description
                .contains("ordinary targetless server starts with desktop window discovery")
        );
        assert!(scope_description.contains("every connected display"));
        assert!(scope_description.contains("input remains off unless separately opted in"));
        assert!(!scope_description.contains("does not imply observation is enabled"));
        drop(input);
        assert!(child.wait().unwrap().success());
    }
}

#[test]
fn display_capture_needs_separate_startup_authority() {
    for args in [
        vec!["mcp", "--allow-display"],
        vec![
            "mcp",
            "--scope",
            "desktop",
            "--allow-display",
            "--observe",
            "window:fixture",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_spectrum"))
            .args(args)
            .env_remove("SPECTRUM_OBSERVE")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("--allow-display requires --scope desktop")
        );
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--scope", "desktop"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    writeln!(input, "{}", json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":"display_image", "arguments":{"display_ref":"forged"}}})).unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["result"]["isError"], true);
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("permission_denied:")
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn allow_close_launched_requires_explicit_desktop_scope() {
    let output = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--allow-close-launched"])
        .env_remove("SPECTRUM_OBSERVE")
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("--allow-close-launched requires --scope desktop")
    );
}

#[test]
fn targetless_server_cannot_be_widened_by_a_tool_call() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--host-controlled"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    for (id, name, args) in [
        (1, "target_list", json!({})),
        (2, "scope_select", json!({"pid":1234})),
        (3, "scope_status", json!({})),
    ] {
        writeln!(input, "{}", json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{"name":name, "arguments":args, "_meta":{"x-codex-turn-metadata":{"spectrum_scope":"desktop","spectrum_input":"allowed","thread_id":"synthetic"}}}})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id);
        if id < 3 {
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            assert!(
                text.starts_with(if id == 1 {
                    "permission_denied:"
                } else {
                    "unsupported:"
                }),
                "{reply}"
            );
        } else {
            let status: Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(status["scope"], "none");
            assert_eq!(status["attached"], false);
        }
    }
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn unknown_tool_does_not_start_capture_for_a_configured_window() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args([
            "mcp",
            "--observe",
            "window:spectrum-nonexistent-unknown-tool-fixture",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    for (id, name) in [(1, "scope_select"), (2, "scope_status")] {
        writeln!(input, "{}", json!({"jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{"name":name, "arguments":{}}})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        let reply: Value = serde_json::from_str(&line).unwrap();
        if id == 1 {
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            assert!(
                reply["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with("unsupported:")
            );
        } else {
            let status: Value =
                serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(status["scope"], "startup_window");
            assert_eq!(status["attached"], false);
        }
    }
    drop(input);
    assert!(child.wait().unwrap().success());
}
