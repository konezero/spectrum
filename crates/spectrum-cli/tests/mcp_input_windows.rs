#![cfg(windows)]
use serde_json::{Value, json};
use spectrum_horizon::wgc::test_support::{Received, TestWindow, rgb};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// Each test shares the process-scoped window selector and the desktop cursor.
static DESKTOP_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn ambiguous_startup_selector_does_not_expose_window_titles() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::SetWindowTextW;
    use windows::core::w;
    let Some(first) = TestWindow::create(100, 100, 200, 100, rgb(1, 2, 3)) else {
        eprintln!("no interactive Windows desktop; fixture not run");
        return;
    };
    let second = TestWindow::create(350, 100, 200, 100, rgb(4, 5, 6)).unwrap();
    unsafe { SetWindowTextW(HWND(first.hwnd() as *mut _), w!("SPECTRUM PRIVATE ALPHA")) }.unwrap();
    unsafe { SetWindowTextW(HWND(second.hwnd() as *mut _), w!("SPECTRUM PRIVATE BETA")) }.unwrap();
    let binary = std::env::var_os("SPECTRUM_TEST_MCP_BINARY")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_BIN_EXE_spectrum")));
    let mut child = Command::new(binary)
        .args(["mcp", "--observe", &format!("pid:{}", std::process::id())])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"state","arguments":{}}})).unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("windows match"), "{text}");
    assert!(
        !text.contains("SPECTRUM PRIVATE ALPHA") && !text.contains("SPECTRUM PRIVATE BETA"),
        "{text}"
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}

/// Run only with an available person and the test's readiness signal. The test
/// does not itself move the cursor or inject input before the takeover.
#[test]
#[ignore = "requires a person to move the physical mouse after HUMAN_TAKEBACK_READY"]
fn physical_mouse_takeback_refuses_further_input() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let window = TestWindow::create_topmost(200, 150, 320, 240, rgb(10, 20, 30))
        .expect("interactive Windows desktop required");
    let binary = std::env::var_os("SPECTRUM_TEST_MCP_BINARY")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_BIN_EXE_spectrum")));
    let mut server = Command::new(binary)
        .args([
            "mcp",
            "--observe",
            &format!("pid:{}", std::process::id()),
            "--allow-input",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut call = |id, name, args| -> Value {
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    };
    let decode = |reply: &Value| -> Value {
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let generation = loop {
        let state = decode(&call(1, "state", json!({})));
        if state["frame"].is_u64() && state["visibility"] == "visible" {
            break state["generation"].as_u64().unwrap();
        }
        assert!(Instant::now() < deadline, "fixture capture did not start");
        std::thread::sleep(Duration::from_millis(30));
    };
    let started = decode(&call(2, "interaction_start", json!({"seconds":30})));
    let interaction = started["interaction"].as_u64().unwrap();
    eprintln!("HUMAN_TAKEBACK_READY: move the physical mouse now; do not click or type");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = decode(&call(3, "scope_status", json!({})));
        assert_eq!(status["input_monitor_failed"], false, "{status}");
        if status["input_revoked"] == true {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no takeover observed before deadline"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let refused = call(
        4,
        "click",
        json!({"interaction":interaction,"generation":generation,"x":10,"y":20}),
    );
    assert!(
        refused.to_string().contains("cancelled_by_person"),
        "{refused}"
    );
    let finished = decode(&call(
        5,
        "interaction_cancel",
        json!({"interaction":interaction}),
    ));
    assert_eq!(finished["status"], "cancelled");
    assert!(
        !window
            .received()
            .iter()
            .any(|event| matches!(event, Received::LeftDown(..) | Received::LeftUp(..)))
    );
    drop(call);
    drop(input);
    assert!(server.wait().unwrap().success());
}

#[test]
fn eof_during_active_interaction_stops_server_without_extra_actions() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = TestWindow::create_topmost(200, 150, 320, 240, rgb(10, 20, 30)) else {
        eprintln!("no interactive Windows desktop; fixture not run");
        return;
    };
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args([
            "mcp",
            "--observe",
            &format!("pid:{}", std::process::id()),
            "--allow-input",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut call = |id, name, args| -> Value {
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        let reply: Value = serde_json::from_str(&line).unwrap();
        if name == "scope_end" {
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            return reply["result"]["content"][0]["text"].clone();
        }
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let generation = loop {
        let state = call(1, "state", json!({}));
        if state["frame"].is_u64() && state["visibility"] == "visible" {
            break state["generation"].as_u64().unwrap();
        }
        assert!(Instant::now() < deadline, "fixture capture not ready");
        std::thread::sleep(Duration::from_millis(30));
    };
    let id = call(2, "interaction_start", json!({"seconds":30}))["interaction"]
        .as_u64()
        .unwrap();
    let receipt = call(
        3,
        "click",
        json!({"interaction":id,"generation":generation,"x":10,"y":20}),
    );
    assert_eq!(receipt["delivery"], "sent");
    let refused = call(4, "scope_end", json!({}));
    assert!(refused.as_str().unwrap().starts_with("busy:"));
    let status = call(5, "scope_status", json!({}));
    assert_eq!(status["scope_ended"], false);
    assert_eq!(status["attached"], true);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !window.received().contains(&Received::LeftUp(10, 20)) {
        assert!(
            Instant::now() < deadline,
            "fixture did not receive the complete click"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let action_events = |events: Vec<Received>| {
        events
            .into_iter()
            .filter(|event| !matches!(event, Received::Moved(..)))
            .collect::<Vec<_>>()
    };
    let observed = action_events(window.received());
    drop(call);
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(status) = server.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        if Instant::now() >= deadline {
            server.kill().unwrap();
            let _ = server.wait();
            panic!("server did not exit after EOF");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        action_events(window.received()),
        observed,
        "extra click, key, text, or wheel event arrived after disconnect"
    );
}

#[test]
fn explicitly_enabled_input_reaches_only_the_designated_fixture() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = TestWindow::create_topmost(200, 150, 320, 240, rgb(10, 20, 30)) else {
        eprintln!("no interactive Windows desktop; fixture not run");
        return;
    };
    let binary = std::env::var_os("SPECTRUM_TEST_MCP_BINARY")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_BIN_EXE_spectrum")));
    eprintln!("fixture MCP: {}", binary.display());
    let mut server = Command::new(binary)
        .args([
            "mcp",
            "--observe",
            &format!("pid:{}", std::process::id()),
            "--scope",
            "desktop",
            "--allow-input",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut call = |id, name, args| -> Value {
        writeln!(input,"{}",json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let (generation, target_session) = loop {
        let state = call(1, "state", json!({}));
        if let Some(text) = state["result"]["content"][0]["text"].as_str()
            && let Ok(value) = serde_json::from_str::<Value>(text)
            && value["frame"].is_u64()
            && value["visibility"] == "visible"
        {
            break (
                value["generation"].as_u64().unwrap(),
                value["target_session"].as_str().unwrap().to_owned(),
            );
        }
        assert!(
            Instant::now() < deadline,
            "fixture did not become visible: {state}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let begin = call(
        2,
        "interaction_start",
        json!({"seconds":20,"target_session":target_session}),
    );
    assert_ne!(begin["result"]["isError"], true, "{begin}");
    let start: Value =
        serde_json::from_str(begin["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let id = start["interaction"].as_u64().unwrap();
    let click = call(
        3,
        "click",
        json!({"interaction":id,"generation":generation,"x":10,"y":20,"target_session":target_session}),
    );
    assert_ne!(click["result"]["isError"], true, "{click}");
    let receipt: Value =
        serde_json::from_str(click["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["delivery"], "sent");
    let action_id = receipt["action"].as_u64().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !window.received().contains(&Received::LeftDown(10, 20)) {
        assert!(Instant::now() < deadline, "fixture did not receive click");
        std::thread::sleep(Duration::from_millis(20));
    }
    window.set_color(rgb(100, 80, 20));
    std::thread::sleep(Duration::from_millis(300));
    let response = call(
        5,
        "response",
        json!({"action":action_id,"quiet_ms":100,"target_session":target_session}),
    );
    assert_ne!(response["result"]["isError"], true, "{response}");
    let observed: Value =
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(observed["changed"], true);
    let dispatch = observed["input_dispatch_started_at_ns"].as_u64().unwrap();
    let changed_at = observed["first_change_timestamp_ns"].as_u64().unwrap();
    let compared_at = observed["comparison_timestamp_ns"].as_u64().unwrap();
    assert!(dispatch <= changed_at && compared_at <= changed_at);
    assert!(
        observed["comparison_frame"].as_u64().unwrap()
            < observed["first_change_frame"].as_u64().unwrap()
    );
    assert_eq!(observed["first_change_time_source"], "capture");
    assert_eq!(observed["comparison_time_source"], "capture");
    let waited = call(
        6,
        "wait_response",
        json!({"action":action_id,"quiet_ms":100,"timeout_ms":2000,"target_session":target_session}),
    );
    assert_ne!(waited["result"]["isError"], true, "{waited}");
    let observation: Value =
        serde_json::from_str(waited["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(observation["met"], true);
    assert_eq!(observation["input_dispatch_started_at_ns"], dispatch);
    assert_eq!(observation["first_change_timestamp_ns"], changed_at);
    let timeout = call(
        7,
        "wait_response",
        json!({"action":action_id,"quiet_ms":10000,"timeout_ms":100,"target_session":target_session}),
    );
    assert_eq!(timeout["result"]["isError"], true);
    let unmet: Value =
        serde_json::from_str(timeout["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(unmet["met"], false);
    let done = call(
        4,
        "interaction_finish",
        json!({"interaction":id,"target_session":target_session}),
    );
    assert_ne!(done["result"]["isError"], true, "{done}");
    let result: Value =
        serde_json::from_str(done["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(result["receipts"].as_array().unwrap().len(), 1);
    drop(call);
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":77,"method":"tools/call","params":{"name":"wait_response","arguments":{"action":action_id,"quiet_ms":10000,"timeout_ms":10000,"target_session":target_session}}})).unwrap();
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":76,"method":"tools/call","params":{"name":"target_detach","arguments":{"target_session":target_session}}})).unwrap();
    input.flush().unwrap();
    let mut busy = String::new();
    assert_ne!(output.read_line(&mut busy).unwrap(), 0);
    let busy: Value = serde_json::from_str(&busy).unwrap();
    assert_eq!(busy["id"], 76);
    assert!(
        busy["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("busy")
    );
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":77}})
    )
    .unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":78,"method":"ping"})
    )
    .unwrap();
    input.flush().unwrap();
    let mut reply = String::new();
    assert_ne!(output.read_line(&mut reply).unwrap(), 0);
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["id"], 78, "cancelled wait must not reply");
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":79,"method":"tools/call","params":{"name":"wait_response","arguments":{"action":action_id,"quiet_ms":10000,"timeout_ms":10000,"target_session":target_session}}})).unwrap();
    input.flush().unwrap();
    let shutdown = Instant::now();
    drop(input);
    assert!(server.wait().unwrap().success());
    assert!(
        shutdown.elapsed() < Duration::from_secs(3),
        "EOF did not cancel the pending wait promptly"
    );
}
