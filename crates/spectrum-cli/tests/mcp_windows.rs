#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use spectrum_horizon::wgc::test_support::{TestWindow, rgb};

// Both selectors refer to this process, so their fixture windows must not overlap.
static DESKTOP_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn ending_startup_window_scope_releases_capture_without_closing_window() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = TestWindow::create(100, 100, 320, 240, rgb(30, 60, 90)) else {
        eprintln!("no interactive Windows desktop; fixture not run");
        return;
    };
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--observe", &format!("pid:{}", std::process::id())])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut call = |id, name| {
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":{}}})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        serde_json::from_str::<Value>(&line).unwrap()
    };
    assert_ne!(call(1, "state")["result"]["isError"], true);
    let ended = call(2, "scope_end");
    assert_ne!(ended["result"]["isError"], true, "{ended}");
    let status = call(3, "scope_status");
    let value: Value =
        serde_json::from_str(status["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(value["scope"], "none");
    assert_eq!(value["scope_ended"], true);
    assert_eq!(value["attached"], false);
    assert_eq!(call(4, "state")["result"]["isError"], true);
    assert!(spectrum_horizon::targets::bounds(window.hwnd() as usize as u64).is_some());
    drop(call);
    drop(input);
    assert!(server.wait().unwrap().success());
}

#[test]
fn standalone_mcp_observes_a_designated_fixture_and_exits_on_eof() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = TestWindow::create(100, 100, 320, 240, rgb(30, 60, 90)) else {
        eprintln!("no interactive Windows desktop; fixture not run");
        return;
    };
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--observe", &format!("pid:{}", std::process::id())])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut request = |id, method, params| -> Value {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(
            output.read_line(&mut line).unwrap(),
            0,
            "server closed unexpectedly"
        );
        serde_json::from_str(&line).unwrap()
    };
    let init = request(1, "initialize", json!({"protocolVersion":"2025-06-18"}));
    assert_eq!(init["result"]["serverInfo"]["name"], "spectrum");
    let refused = request(
        12,
        "tools/call",
        json!({"name":"interaction_start","arguments":{}}),
    );
    assert_eq!(refused["result"]["isError"], true);
    assert!(
        refused["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("permission_denied")
    );
    for (id, name) in [(3, "state"), (4, "elements"), (5, "text"), (6, "image")] {
        let answer = request(id, "tools/call", json!({"name":name,"arguments":{}}));
        assert_ne!(answer["result"]["isError"], true, "{name}: {answer}");
        assert_eq!(answer["result"]["content"][0]["type"], "text");
        if name == "image" {
            assert_eq!(answer["result"]["content"][1]["mimeType"], "image/png");
        }
    }
    let measured = request(
        7,
        "tools/call",
        json!({"name":"measure","arguments":{"region":[10,10,40,40]}}),
    );
    assert_ne!(measured["result"]["isError"], true, "{measured}");
    let facts: Value =
        serde_json::from_str(measured["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(facts["provenance"], "measured");
    assert!(facts["background"].as_str().unwrap().starts_with('#'));
    let state = request(10, "tools/call", json!({"name":"state","arguments":{}}));
    let before: Value =
        serde_json::from_str(state["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let frame = before["frame"].as_u64().unwrap();
    window.set_color(rgb(190, 70, 40));
    std::thread::sleep(std::time::Duration::from_millis(300));
    let movement = request(
        11,
        "tools/call",
        json!({"name":"motion","arguments":{"since":frame}}),
    );
    assert_ne!(movement["result"]["isError"], true, "{movement}");
    let activity: Value =
        serde_json::from_str(movement["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(activity["from_frame"], frame);
    assert_eq!(activity["surface"], before["surface"]);
    assert_eq!(activity["current_generation"], before["generation"]);
    assert_eq!(activity["coordinate_space"], "window_physical_pixels");
    assert_eq!(activity["region_precision"], "diff_tiles");
    assert!(activity["history_evicted_before_start"].is_boolean());
    assert!(activity["skipped_frame_ids"].as_u64().is_some());
    assert!(
        activity["capture_drops_since_attach"]["queue_overflow"]
            .as_u64()
            .is_some()
    );
    assert!(
        activity["capture_drops_since_attach"]["queue_expired"]
            .as_u64()
            .is_some()
    );
    assert!(
        activity["capture_drops_since_attach"]["queue_oversize"]
            .as_u64()
            .is_some()
    );
    assert!(
        activity["capture_drops_since_attach"]["cropped"]
            .as_u64()
            .is_some()
    );
    assert!(
        !activity["motions"].as_array().unwrap().is_empty(),
        "{activity}"
    );
    let baseline_at = activity["from_captured_at_ns"].as_u64().unwrap();
    let evaluated_at = activity["evaluated_at_ns"].as_u64().unwrap();
    for motion in activity["motions"].as_array().unwrap() {
        let first = motion["first_captured_at_ns"].as_u64().unwrap();
        let last = motion["last_captured_at_ns"].as_u64().unwrap();
        assert!(baseline_at <= first && first <= last && last <= evaluated_at);
    }
    let film = request(
        13,
        "tools/call",
        json!({"name":"filmstrip","arguments":{"since":frame,"frames":2}}),
    );
    assert_eq!(film["result"]["isError"], true, "{film}");
    assert!(
        film["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("historical frames lack capture-time masking evidence")
    );
    assert_eq!(film["result"]["content"].as_array().unwrap().len(), 1);
    window.resize(400, 300);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let after = loop {
        let response = request(14, "tools/call", json!({"name":"state","arguments":{}}));
        if response["result"]["isError"] != true {
            let state: Value =
                serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            if state["generation"].as_u64() > before["generation"].as_u64() {
                break state;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "resize was not observed"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // `state` reports the surface generation, which advances when the capture pool
    // restarts at the new size; the first frame of that size reaches the history a
    // poll later, and only then does `motion` see the resize.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let resized = loop {
        let resized_motion = request(
            15,
            "tools/call",
            json!({"name":"motion","arguments":{"since":frame}}),
        );
        assert_ne!(
            resized_motion["result"]["isError"], true,
            "{resized_motion}"
        );
        let resized: Value = serde_json::from_str(
            resized_motion["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        if resized["resized"] == true {
            break resized;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no frame of the new size reached motion: {resized_motion}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(
        resized["current_generation"], after["generation"],
        "{resized}"
    );
    assert_eq!(resized["surface"], after["surface"], "{resized}");
    assert_eq!(
        resized["coordinate_space"], "window_physical_pixels",
        "{resized}"
    );
    let missing = request(8, "tools/call", json!({"name":"measure","arguments":{}}));
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    drop(window);
    let stale = request(9, "tools/call", json!({"name":"state","arguments":{}}));
    assert_eq!(stale["result"]["isError"], true, "{stale}");
    assert!(
        stale["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_reference"),
        "{stale}"
    );
    drop(request);
    drop(input);
    assert!(server.wait().unwrap().success());
}

/// Phase 3 wiring: `state` reports the fixture window's DPI scale, and attached
/// `measure` with components repeats track IDs across calls of one attachment.
/// Observation only; no input is sent.
#[test]
fn state_reports_window_scale_and_measure_tracks_components() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = TestWindow::create(100, 100, 320, 240, rgb(240, 240, 240)) else {
        eprintln!("no interactive Windows desktop; fixture not run");
        return;
    };
    window.show_fixture_text();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--observe", &format!("pid:{}", std::process::id())])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut call = |id: u64, name: &str, arguments: Value| -> Value {
        // The first frame may not have arrived yet: `busy` means try again shortly.
        for _ in 0..50 {
            writeln!(
                input,
                "{}",
                json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})
            )
            .unwrap();
            input.flush().unwrap();
            let mut line = String::new();
            assert_ne!(output.read_line(&mut line).unwrap(), 0);
            let response: Value = serde_json::from_str(&line).unwrap();
            let text = response["result"]["content"][0]["text"].as_str().unwrap();
            if response["result"]["isError"] == true && text.starts_with("busy") {
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
            assert_ne!(response["result"]["isError"], true, "{name}: {response}");
            return serde_json::from_str(text).unwrap();
        }
        panic!("{name} stayed busy for 5 s");
    };
    let state = call(1, "state", json!({}));
    let scale = &state["window"]["scale"];
    assert_eq!(scale["provenance"], "native", "{state}");
    let factor = scale["physical_per_logical"].as_f64().unwrap();
    assert!(factor > 0.0 && factor == scale["dpi"].as_f64().unwrap() / 96.0);

    let measure = json!({"region":[0,0,320,240],"include_components":true});
    let ids = |facts: &Value| -> Vec<u64> {
        let components = &facts["contrast_components"];
        assert_eq!(components["tracking"]["status"], "tracked", "{facts}");
        components["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["track_id"].as_u64().unwrap())
            .collect()
    };
    let first = call(2, "measure", measure.clone());
    let first_ids = ids(&first);
    assert!(!first_ids.is_empty(), "{first}");
    let second = call(3, "measure", measure);
    // A static window keeps its components, so the same IDs come back whether the
    // same frame was pinned again or a newer identical one was captured.
    assert_eq!(ids(&second), first_ids, "{second}");
    drop(call);
    drop(input);
    drop(window);
    assert!(server.wait().unwrap().success());
}

/// Every tool `tools/list` offers, in order. A change shows here by name.
const EXPECTED_TOOLS: [&str; 52] = [
    "state",
    "scope_status",
    "scope_end",
    "launch_status",
    "launch_start",
    "launch_close_window",
    "target_list",
    "wait_window",
    "wait_element",
    "wait_text",
    "wait_stable",
    "display_list",
    "display_attach",
    "display_image",
    "display_measure",
    "display_text",
    "display_motion",
    "target_attach",
    "target_elements",
    "target_image",
    "target_detach",
    "elements",
    "text",
    "measure",
    "image",
    "motion",
    "history",
    "response",
    "trace",
    "wait_response",
    "filmstrip",
    "canvas_state",
    "canvas_changes",
    "canvas_image",
    "canvas_filmstrip",
    "canvas_point",
    "canvas_hide",
    "canvas_say",
    "canvas_wait_message",
    "canvas_scene",
    "canvas_draw",
    "interaction_start",
    "interaction_finish",
    "interaction_cancel",
    "interaction_batch",
    "focus",
    "click",
    "type",
    "key",
    "scroll",
    "hover",
    "drag",
];

/// The tool list of a window-scoped server, without a window or input: only
/// `initialize` and `tools/list` are sent.
#[test]
fn window_scoped_mcp_lists_the_expected_tools() {
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--observe", &format!("pid:{}", std::process::id())])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut request = |id, method, params| -> Value {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(
            output.read_line(&mut line).unwrap(),
            0,
            "server closed unexpectedly"
        );
        serde_json::from_str(&line).unwrap()
    };
    let init = request(1, "initialize", json!({"protocolVersion":"2025-06-18"}));
    assert_eq!(init["result"]["serverInfo"]["name"], "spectrum");
    let list = request(2, "tools/list", json!({}));
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, EXPECTED_TOOLS);
    for (name, expected) in [
        ("target_image", true),
        ("canvas_image", true),
        ("canvas_filmstrip", true),
        ("display_image", true),
        ("display_measure", true),
        ("target_attach", false),
        ("launch_start", false),
        ("launch_close_window", false),
        ("scope_end", false),
    ] {
        let tool = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        assert_eq!(tool["annotations"]["readOnlyHint"], expected, "{name}");
    }
    let display_measure = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "display_measure")
        .unwrap();
    assert_eq!(
        display_measure["inputSchema"]["required"],
        json!(["display_ref"])
    );
    assert_eq!(
        display_measure["inputSchema"]["properties"]["regions"]["minItems"],
        2
    );
    assert_eq!(
        display_measure["inputSchema"]["properties"]["regions"]["maxItems"],
        4
    );
    assert!(display_measure["inputSchema"]["properties"]["target_session"].is_null());
    for (name, destructive) in [
        ("interaction_start", false),
        ("interaction_finish", false),
        ("interaction_cancel", false),
        ("click", true),
        ("type", true),
    ] {
        let tool = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        assert_eq!(tool["annotations"]["readOnlyHint"], false, "{name}");
        assert_eq!(
            tool["annotations"]["destructiveHint"], destructive,
            "{name}"
        );
    }
    let key = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "key")
        .unwrap();
    let description = key["inputSchema"]["properties"]["key"]["description"]
        .as_str()
        .unwrap();
    assert!(description.contains("Ctrl+A") && description.contains("X11"));
    assert!(description.contains("F1 through F12") && description.contains("Alt+F4"));
    drop(request);
    drop(input);
    assert!(server.wait().unwrap().success());
}
