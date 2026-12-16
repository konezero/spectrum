#![cfg(windows)]
use serde_json::{Value, json};
use spectrum_horizon::wgc::test_support::{Received, TestWindow, rgb};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    GW_OWNER, GWL_EXSTYLE, GWLP_HWNDPARENT, GetWindow, GetWindowLongW, HWND_TOPMOST, SW_HIDE,
    SW_SHOW, SWP_NOMOVE, SWP_NOSIZE, SetWindowLongPtrW, SetWindowLongW, SetWindowPos,
    SetWindowTextW, ShowWindow, WS_EX_TOOLWINDOW,
};
use windows::core::w;

// Fixtures in this binary share a process ID and can appear in each other's scope.
static DESKTOP_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Opt-in diagnostic: count display changes without exporting pixel content.
#[test]
#[ignore = "captures the primary display; run only after it has been explicitly selected"]
fn selected_display_change_diagnostic() {
    use spectrum_contracts::Image;
    use spectrum_horizon::{CaptureSource, wgc::WgcSource};
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let display = spectrum_horizon::displays::list()
        .unwrap()
        .displays
        .into_iter()
        .find(|display| display.primary)
        .expect("primary display");
    let mut source = WgcSource::connect_display(display).expect("selected primary capture");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut prior: Option<spectrum_contracts::Frame> = None;
    let mut frames = 0;
    let mut identical = 0;
    let mut changed_pixels = 0usize;
    while Instant::now() < deadline {
        if let Some(frame) = source.poll_frame().expect("display capture") {
            if let Some(last) = &prior {
                assert_eq!(
                    last.pixels.len(),
                    frame.pixels.len(),
                    "display size changed"
                );
                let changed = last
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(frame.pixels.as_chunks::<4>().0.iter())
                    .filter(|(a, b)| a != b)
                    .count();
                identical += usize::from(changed == 0);
                changed_pixels = changed_pixels.max(changed);
            }
            prior = Some(frame);
            frames += 1;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(frames > 0, "no display frame observed");
    eprintln!(
        "display diagnostic: frames={frames}, byte_identical={identical}, max_changed_pixels={changed_pixels}, duration_seconds=5"
    );
    let frame = prior.expect("observed display frame");
    let bounds = frame.bounds();
    let mut image = Image {
        source: frame.meta,
        region: bounds,
        format: frame.format,
        pixels: frame.pixels,
    };
    let start = Instant::now();
    let mut metadata_elapsed = None;
    let report = spectrum_observe::redact::redact_screen_at_with_barrier(
        &mut image,
        (display.bounds.x, display.bounds.y),
        || {
            metadata_elapsed = Some(start.elapsed());
            Ok(())
        },
    )
    .expect("diagnostic barrier");
    eprintln!(
        "display redaction diagnostic: metadata_ms={:?}, elapsed_ms={}, mandatory_failure_count={}",
        metadata_elapsed.map(|value| value.as_millis()),
        start.elapsed().as_millis(),
        report.mandatory_failures.len()
    );
}

fn launch() -> (
    std::process::Child,
    std::process::ChildStdin,
    BufReader<std::process::ChildStdout>,
) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--scope", "desktop", "--allow-input"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    (child, input, output)
}

fn call(
    input: &mut std::process::ChildStdin,
    output: &mut BufReader<std::process::ChildStdout>,
    id: u64,
    name: &str,
    args: Value,
) -> Value {
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})).unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    serde_json::from_str(&line).unwrap()
}

fn data(reply: &Value) -> Value {
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn trusted_host_scope_restarts_without_reusing_window_references() {
    host_scope_restarts(false, false, false);
}

#[test]
#[ignore = "sends a real click to an unobscured fixture window on the interactive desktop"]
fn trusted_host_quiesce_preserves_delivered_receipt() {
    host_scope_restarts(true, false, false);
}

#[test]
#[ignore = "sends a real click to an unobscured fixture window on the interactive desktop"]
fn trusted_host_reads_completed_interaction_after_quiesce() {
    host_scope_restarts(true, true, false);
}

#[test]
#[ignore = "sends a real click to an unobscured fixture window on the interactive desktop"]
fn trusted_host_recovers_finished_results_after_window_switch() {
    host_scope_restarts(true, true, true);
}

fn host_scope_restarts(send_click: bool, finish_first: bool, switch_after_finish: bool) {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let window =
        TestWindow::create(100, 100, 200, 100, rgb(20, 40, 60)).expect("interactive desktop");
    unsafe {
        SetWindowTextW(
            HWND(window.hwnd() as *mut core::ffi::c_void),
            w!("Spectrum host scope fixture"),
        )
        .unwrap();
        if send_click {
            SetWindowPos(
                HWND(window.hwnd() as *mut core::ffi::c_void),
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE,
            )
            .unwrap();
        }
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--host-controlled"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    fn host(
        input: &mut std::process::ChildStdin,
        output: &mut BufReader<std::process::ChildStdout>,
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
        assert!(reply.get("error").is_none(), "{reply}");
        reply["result"].clone()
    }
    assert_eq!(
        call(&mut input, &mut output, 1, "target_list", json!({}))["result"]["isError"],
        true
    );
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":18,"method":"spectrum/host/begin","params":{"scope":"desktop","pids":[u32::MAX]}})).unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    let rejected: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(rejected["id"], 18);
    assert!(
        rejected["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("permission_denied:")
    );
    assert_eq!(
        data(&call(
            &mut input,
            &mut output,
            19,
            "scope_status",
            json!({})
        ))["scope"],
        "none"
    );
    assert_eq!(
        host(
            &mut input,
            &mut output,
            2,
            "spectrum/host/begin",
            json!({"scope":"desktop","display":true,"input":true,"pids":[std::process::id()]})
        )["scope"],
        "desktop"
    );
    let all = data(&call(&mut input, &mut output, 20, "target_list", json!({})));
    assert!(!all["windows"].as_array().unwrap().is_empty());
    assert!(
        all["windows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["pid"] == std::process::id())
    );
    let displays = data(&call(
        &mut input,
        &mut output,
        12,
        "display_list",
        json!({}),
    ));
    let old_display = displays["displays"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["primary"] == true)
        .unwrap()["display_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let first = data(&call(
        &mut input,
        &mut output,
        3,
        "target_list",
        json!({"title_contains":"Spectrum host scope fixture"}),
    ));
    assert!(
        first["windows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["pid"] == std::process::id())
    );
    let first_ref = first["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["pid"] == std::process::id())
        .unwrap()["target_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let attached = data(&call(
        &mut input,
        &mut output,
        4,
        "target_attach",
        json!({"target_ref":first_ref}),
    ));
    let old_session = attached["target_session"].as_str().unwrap().to_owned();
    let deadline = Instant::now() + Duration::from_secs(5);
    let state = loop {
        let state = data(&call(&mut input, &mut output, 14, "state", json!({})));
        if state["frame"].is_u64() && state["visibility"] == "visible" {
            break state;
        }
        assert!(Instant::now() < deadline, "capture did not become ready");
        std::thread::sleep(Duration::from_millis(30));
    };
    let interaction = data(&call(
        &mut input,
        &mut output,
        15,
        "interaction_start",
        json!({"target_session":old_session,"seconds":30}),
    ))["interaction"]
        .as_u64()
        .unwrap();
    let mut receipts = Vec::new();
    if send_click {
        let receipt = data(&call(
            &mut input,
            &mut output,
            150,
            "click",
            json!({"target_session":old_session,"interaction":interaction,"generation":state["generation"],"x":30,"y":30}),
        ));
        assert_eq!(receipt["delivery"], "sent", "{receipt}");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !window.received().contains(&Received::LeftDown(30, 30)) {
            assert!(
                Instant::now() < deadline,
                "fixture did not receive its click"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        receipts.push(receipt);
    }
    if finish_first {
        // Deliberately discard the ordinary completion response. The host must
        // recover the result using the independently retained action receipt.
        drop(call(
            &mut input,
            &mut output,
            151,
            "interaction_finish",
            json!({"target_session":old_session,"interaction":interaction}),
        ));
        let second = data(&call(
            &mut input,
            &mut output,
            171,
            "interaction_start",
            json!({"target_session":old_session,"seconds":30}),
        ))["interaction"]
            .as_u64()
            .unwrap();
        let second_result = data(&call(
            &mut input,
            &mut output,
            172,
            "interaction_finish",
            json!({"target_session":old_session,"interaction":second}),
        ));
        let switched_window = if switch_after_finish {
            let next_window = TestWindow::create(400, 100, 200, 100, rgb(40, 60, 80)).unwrap();
            unsafe {
                SetWindowTextW(
                    HWND(next_window.hwnd() as *mut core::ffi::c_void),
                    w!("Spectrum host switch fixture"),
                )
                .unwrap();
            }
            let list = data(&call(
                &mut input,
                &mut output,
                176,
                "target_list",
                json!({"title_contains":"Spectrum host switch fixture"}),
            ));
            let target = list["windows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|w| w["pid"] == std::process::id())
                .unwrap()["target_ref"]
                .as_str()
                .unwrap();
            let attached = data(&call(
                &mut input,
                &mut output,
                177,
                "target_attach",
                json!({"target_ref":target,"target_session":old_session}),
            ));
            assert_ne!(attached["target_session"], old_session);
            let next_session = attached["target_session"].as_str().unwrap().to_owned();
            let stale_read = call(
                &mut input,
                &mut output,
                184,
                "elements",
                json!({"target_session":old_session}),
            );
            assert_eq!(stale_read["result"]["isError"], true);
            assert!(
                stale_read["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with("stale_reference:")
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let state = data(&call(
                    &mut input,
                    &mut output,
                    178,
                    "state",
                    json!({"target_session":next_session}),
                ));
                if state["frame"].is_u64() && state["visibility"] == "visible" {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "second fixture capture did not become ready"
                );
                std::thread::sleep(Duration::from_millis(30));
            }
            let next_id = data(&call(
                &mut input,
                &mut output,
                179,
                "interaction_start",
                json!({"target_session":next_session,"seconds":30}),
            ))["interaction"]
                .as_u64()
                .unwrap();
            assert_eq!(
                next_id, interaction,
                "replacement worker should exercise a reused local ID"
            );
            let next_result = data(&call(
                &mut input,
                &mut output,
                180,
                "interaction_finish",
                json!({"target_session":next_session,"interaction":next_id}),
            ));
            Some((next_window, next_session, next_result))
        } else {
            None
        };
        assert_eq!(
            host(
                &mut input,
                &mut output,
                152,
                "spectrum/host/quiesce",
                json!({})
            )["quiescing"],
            true
        );
        let recovery = host(
            &mut input,
            &mut output,
            185,
            "spectrum/host/recovery_status",
            json!({}),
        );
        let expected_session = switched_window
            .as_ref()
            .map_or(&old_session, |(_, token, _)| token);
        assert_eq!(recovery["target_session"], *expected_session);
        assert_eq!(recovery["input_worker"], true);
        let inventory = if switch_after_finish {
            host(
                &mut input,
                &mut output,
                175,
                "spectrum/host/retired_inventory",
                json!({}),
            )
        } else {
            host(
                &mut input,
                &mut output,
                175,
                "spectrum/host/finished_inventory",
                json!({"target_session":old_session}),
            )
        };
        if !switch_after_finish {
            assert_eq!(inventory["worker_scoped"], true);
        }
        assert_eq!(inventory["limit"], 64);
        assert_eq!(inventory["evicted"], 0);
        let expected_inventory = if switch_after_finish {
            json!([
                {"target_session":old_session,"interaction":interaction,"status":"completed"},
                {"target_session":old_session,"interaction":second,"status":"completed"}
            ])
        } else {
            json!([
                {"interaction":interaction,"status":"completed"},
                {"interaction":second,"status":"completed"}
            ])
        };
        assert_eq!(inventory["interactions"], expected_inventory);
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":156,"method":"spectrum/host/finished_interaction","params":{"target_session":"stale","interaction":interaction}})).unwrap();
        input.flush().unwrap();
        let mut stale_line = String::new();
        assert_ne!(output.read_line(&mut stale_line).unwrap(), 0);
        let stale: Value = serde_json::from_str(&stale_line).unwrap();
        assert!(
            stale["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("stale_reference:")
        );
        let finished = host(
            &mut input,
            &mut output,
            153,
            "spectrum/host/finished_interaction",
            json!({"target_session":old_session,"interaction":interaction}),
        );
        assert_eq!(finished["interaction"]["status"], "completed");
        assert_eq!(finished["interaction"]["interaction"], interaction);
        assert_eq!(finished["interaction"]["receipts"], json!(receipts));
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":173,"method":"spectrum/host/finished_interaction","params":{"target_session":old_session,"interaction":second}})).unwrap();
        input.flush().unwrap();
        let mut blocked_replacement_line = String::new();
        assert_ne!(output.read_line(&mut blocked_replacement_line).unwrap(), 0);
        let blocked_replacement: Value = serde_json::from_str(&blocked_replacement_line).unwrap();
        assert!(
            blocked_replacement["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("busy:")
        );
        let premature_end = call(&mut input, &mut output, 157, "scope_end", json!({}));
        assert_eq!(premature_end["result"]["isError"], true);
        assert!(
            premature_end["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("busy: host must acknowledge recovered finished")
        );
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":158,"method":"spectrum/host/ack_finished_interaction","params":{"target_session":old_session,"interaction":interaction+1}})).unwrap();
        input.flush().unwrap();
        let mut wrong_ack_line = String::new();
        assert_ne!(output.read_line(&mut wrong_ack_line).unwrap(), 0);
        let wrong_ack: Value = serde_json::from_str(&wrong_ack_line).unwrap();
        assert!(wrong_ack["error"].is_object());
        if let Some((_, next_session, _)) = &switched_window {
            writeln!(input, "{}", json!({"jsonrpc":"2.0","id":182,"method":"spectrum/host/ack_finished_interaction","params":{"target_session":next_session,"interaction":interaction}})).unwrap();
            input.flush().unwrap();
            let mut wrong_session_line = String::new();
            assert_ne!(output.read_line(&mut wrong_session_line).unwrap(), 0);
            let wrong_session: Value = serde_json::from_str(&wrong_session_line).unwrap();
            assert!(wrong_session["error"].is_object());
        }
        assert_eq!(
            host(
                &mut input,
                &mut output,
                159,
                "spectrum/host/ack_finished_interaction",
                json!({"target_session":old_session,"interaction":interaction})
            )["acknowledged"],
            true
        );
        assert_eq!(
            host(
                &mut input,
                &mut output,
                174,
                "spectrum/host/finished_interaction",
                json!({"target_session":old_session,"interaction":second})
            )["interaction"],
            second_result
        );
        if let Some((_, next_session, next_result)) = &switched_window {
            let next = host(
                &mut input,
                &mut output,
                181,
                "spectrum/host/finished_interaction",
                json!({"target_session":next_session,"interaction":interaction}),
            );
            assert_eq!(next["interaction"], *next_result);
            assert_ne!(next["interaction"], finished["interaction"]);
        }
        assert_eq!(
            host(
                &mut input,
                &mut output,
                154,
                "spectrum/host/cancel_interaction",
                json!({})
            )["interaction"],
            Value::Null
        );
        assert_eq!(
            host(&mut input, &mut output, 155, "spectrum/host/end", json!({}))["scope"],
            "none"
        );
        if switch_after_finish {
            let cleared = host(
                &mut input,
                &mut output,
                183,
                "spectrum/host/retired_inventory",
                json!({}),
            );
            assert!(cleared["interactions"].as_array().unwrap().is_empty());
            assert_eq!(cleared["serialized_bytes"], 0);
        }
        drop(input);
        assert!(child.wait().unwrap().success());
        drop(switched_window);
        return;
    }
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":16,"method":"spectrum/host/end","params":{}})
    )
    .unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    let busy: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(busy["id"], 16);
    assert!(
        busy["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("busy:")
    );
    assert_eq!(
        host(
            &mut input,
            &mut output,
            160,
            "spectrum/host/quiesce",
            json!({})
        )["quiescing"],
        true
    );
    let blocked = call(
        &mut input,
        &mut output,
        161,
        "click",
        json!({"target_session":old_session,"interaction":interaction,"generation":1,"x":1,"y":1}),
    );
    assert_eq!(blocked["result"]["isError"], true);
    assert!(
        blocked["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("busy: trusted host")
    );
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":168,"method":"spectrum/host/finished_interaction","params":{"target_session":old_session,"interaction":interaction}})).unwrap();
    input.flush().unwrap();
    let mut unfinished_line = String::new();
    assert_ne!(output.read_line(&mut unfinished_line).unwrap(), 0);
    let unfinished: Value = serde_json::from_str(&unfinished_line).unwrap();
    assert!(
        unfinished["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("stale_reference:")
    );
    let recovered = host(
        &mut input,
        &mut output,
        162,
        "spectrum/host/cancel_interaction",
        json!({}),
    );
    assert_eq!(recovered["interaction"]["status"], "cancelled");
    assert_eq!(recovered["interaction"]["receipts"], json!(receipts));
    assert_eq!(
        host(
            &mut input,
            &mut output,
            163,
            "spectrum/host/cancel_interaction",
            json!({})
        ),
        recovered
    );
    let cancelled = data(&call(
        &mut input,
        &mut output,
        17,
        "interaction_cancel",
        json!({"target_session":old_session,"interaction":interaction,"include_receipts":true}),
    ));
    assert_eq!(cancelled["status"], "cancelled");
    // The tool reply summarizes receipts; the host record has no summary fields.
    assert_eq!(cancelled["receipts_complete"], true);
    let mut record = cancelled.clone();
    let fields = record.as_object_mut().unwrap();
    fields.remove("receipts_complete");
    fields.remove("receipt_counts");
    assert_eq!(record, recovered["interaction"]);
    let finished = host(
        &mut input,
        &mut output,
        169,
        "spectrum/host/finished_interaction",
        json!({"target_session":old_session,"interaction":interaction}),
    );
    assert_eq!(finished["interaction"], record);
    if send_click {
        assert_eq!(
            host(
                &mut input,
                &mut output,
                170,
                "spectrum/host/ack_finished_interaction",
                json!({"target_session":old_session,"interaction":interaction})
            )["acknowledged"],
            true
        );
    }
    if send_click {
        let blocked_end = call(&mut input, &mut output, 165, "scope_end", json!({}));
        assert_eq!(blocked_end["result"]["isError"], true);
        assert!(
            blocked_end["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("busy: host must acknowledge")
        );
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":167,"method":"spectrum/host/end","params":{}})
        )
        .unwrap();
        input.flush().unwrap();
        let mut host_line = String::new();
        assert_ne!(output.read_line(&mut host_line).unwrap(), 0);
        let host_blocked: Value = serde_json::from_str(&host_line).unwrap();
        assert!(
            host_blocked["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("busy: host must acknowledge")
        );
        assert_eq!(
            host(
                &mut input,
                &mut output,
                166,
                "spectrum/host/ack_interaction",
                json!({})
            )["acknowledged"],
            true
        );
    }
    assert_eq!(
        host(&mut input, &mut output, 5, "spectrum/host/end", json!({}))["applications_closed"],
        false
    );
    assert_eq!(
        host(
            &mut input,
            &mut output,
            164,
            "spectrum/host/cancel_interaction",
            json!({})
        )["interaction"],
        Value::Null
    );
    assert!(
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(HWND(
                window.hwnd() as *mut core::ffi::c_void
            )))
        }
        .as_bool()
    );
    assert_eq!(
        call(
            &mut input,
            &mut output,
            6,
            "state",
            json!({"target_session":old_session})
        )["result"]["isError"],
        true
    );
    assert_eq!(
        host(
            &mut input,
            &mut output,
            7,
            "spectrum/host/begin",
            json!({"scope":"desktop","display":true,"pids":[std::process::id()]})
        )["scope"],
        "desktop"
    );
    let stale_display = call(
        &mut input,
        &mut output,
        13,
        "display_image",
        json!({"display_ref":old_display}),
    );
    assert_eq!(stale_display["result"]["isError"], true);
    assert!(stale_display.to_string().contains("stale_reference"));
    let stale = call(
        &mut input,
        &mut output,
        8,
        "target_attach",
        json!({"target_ref":first_ref}),
    );
    assert_eq!(stale["result"]["isError"], true);
    assert!(stale.to_string().contains("stale_reference"));
    let next = data(&call(
        &mut input,
        &mut output,
        9,
        "target_list",
        json!({"title_contains":"Spectrum host scope fixture"}),
    ));
    let next_ref = next["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["pid"] == std::process::id())
        .unwrap()["target_ref"]
        .as_str()
        .unwrap();
    assert_ne!(next_ref, first_ref);
    let attached = data(&call(
        &mut input,
        &mut output,
        10,
        "target_attach",
        json!({"target_ref":next_ref}),
    ));
    assert_ne!(attached["target_session"], old_session);
    assert_eq!(
        host(&mut input, &mut output, 11, "spectrum/host/end", json!({}))["applications_closed"],
        false
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn trusted_host_end_refuses_active_wait_until_cancelled() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--host-controlled"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"spectrum/host/begin","params":{"scope":"desktop"}})
    )
    .unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["result"]["scope"],
        "desktop"
    );
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"wait_window","arguments":{"title":"Spectrum impossible wait fixture 83140","timeout_ms":10000}}})).unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":3,"method":"spectrum/host/end","params":{}})
    )
    .unwrap();
    input.flush().unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    let busy: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(busy["id"], 3);
    assert!(
        busy["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("busy:")
    );
    let status = data(&call(&mut input, &mut output, 4, "scope_status", json!({})));
    assert_eq!(status["scope"], "desktop");
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":66,"method":"spectrum/host/quiesce","params":{}})
    )
    .unwrap();
    input.flush().unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    let quiesced: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(quiesced["id"], 66);
    assert_eq!(quiesced["result"]["quiescing"], true);
    let blocked = call(
        &mut input,
        &mut output,
        67,
        "wait_window",
        json!({"title":"anything","timeout_ms":1000}),
    );
    assert_eq!(blocked["result"]["isError"], true);
    let mut ended = false;
    for id in 5..55 {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":"spectrum/host/end","params":{}})
        )
        .unwrap();
        input.flush().unwrap();
        line.clear();
        output.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], id, "cancelled wait must not emit a reply");
        if reply["result"]["scope"] == "none" {
            ended = true;
            break;
        }
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .starts_with("busy:")
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ended, "scope did not end after cancelling wait");
    drop(input);
    assert!(child.wait().unwrap().success());
}

/// Opt-in only: this test selects and captures the primary display. Only a
/// one-pixel crop inside a synthetic password field is returned over MCP.
#[test]
#[ignore = "captures the primary display; run only after it has been explicitly selected"]
fn selected_display_mcp_masks_a_real_password_field() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    use spectrum_contracts::{
        FrameId, FrameMeta, Generation, Image, MonotonicNanos, PixelFormat, Rect, SurfaceId,
        TimeSource,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
        TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WS_CHILD, WS_EX_TOPMOST,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    struct Fixture {
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&stop);
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::spawn(move || unsafe {
        let parent = CreateWindowExW(
            WS_EX_TOPMOST,
            w!("STATIC"),
            w!("Spectrum display privacy fixture"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            200,
            200,
            260,
            160,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let _child = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("EDIT"),
            w!("synthetic-only"),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0x20),
            20,
            20,
            120,
            30,
            Some(parent),
            None,
            None,
            None,
        )
        .unwrap();
        tx.send(parent.0 as usize as u64).unwrap();
        let mut msg = MSG::default();
        while !signal.load(Ordering::Acquire) {
            while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = DestroyWindow(parent);
    });
    let _fixture = Fixture {
        stop,
        thread: Some(thread),
    };
    let parent = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let fields = spectrum_observe::access::input_fields(parent).expect("fixture accessibility");
    let (x, y, width, height) = fields
        .iter()
        .find(|field| field.password)
        .and_then(|field| field.bounds)
        .expect("password bounds");
    assert!(width > 0 && height > 0);
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--scope", "desktop", "--allow-display"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let displays = data(&call(&mut input, &mut output, 1, "display_list", json!({})));
    let selected = displays["displays"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["primary"] == true)
        .unwrap();
    let reference = selected["display_ref"].as_str().unwrap();
    let ox = selected["bounds"]["x"].as_i64().unwrap();
    let oy = selected["bounds"]["y"].as_i64().unwrap();
    let px = i64::from(x + width / 2) - ox;
    let py = i64::from(y + height / 2) - oy;
    assert!(px >= 0 && py >= 0);
    let reply = call(
        &mut input,
        &mut output,
        2,
        "display_image",
        json!({"display_ref":reference, "region":[px, py, 1, 1]}),
    );
    assert_ne!(
        reply["result"]["isError"],
        true,
        "display_image failed: {}",
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("unknown")
    );
    let image = Image {
        source: FrameMeta {
            id: FrameId(1),
            surface: SurfaceId(1),
            generation: Generation(1),
            captured_at: MonotonicNanos(0),
            time_source: TimeSource::Capture,
        },
        region: Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        },
        format: PixelFormat::Rgba8,
        pixels: vec![0, 0, 0, 255],
    };
    let expected = spectrum_photon::encode_png(&image).unwrap();
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::new();
    for part in expected.chunks(3) {
        let mut bytes = [0u8; 4];
        bytes[1..1 + part.len()].copy_from_slice(part);
        let value = u32::from_be_bytes(bytes);
        for i in 0..4 {
            encoded.push(if i <= part.len() {
                char::from(alphabet[((value >> (18 - 6 * i)) & 63) as usize])
            } else {
                '='
            });
        }
    }
    assert_eq!(
        reply["result"]["content"][1]["data"], encoded,
        "the password pixel was not masked"
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn display_references_expire_on_snapshot_refresh_without_capture() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--scope", "desktop", "--allow-display"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let first = data(&call(&mut input, &mut output, 1, "display_list", json!({})));
    let reference = first["displays"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["primary"] == true)
        .unwrap()["display_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let second = data(&call(&mut input, &mut output, 2, "display_list", json!({})));
    let replacement = second["displays"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["primary"] == true)
        .unwrap()["display_ref"]
        .as_str()
        .unwrap();
    assert_ne!(reference, replacement);
    let result = call(
        &mut input,
        &mut output,
        3,
        "display_image",
        json!({"display_ref":reference}),
    );
    assert_eq!(result["result"]["isError"], true, "{result}");
    assert!(
        result["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("stale_reference:")
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn hidden_window_keeps_its_reference_when_shown_again() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = TestWindow::create(100, 100, 300, 200, rgb(20, 40, 60)) else {
        eprintln!("no interactive desktop; fixture not run");
        return;
    };
    let hwnd = HWND(window.hwnd() as *mut _);
    unsafe { SetWindowTextW(hwnd, w!("Spectrum hidden reference fixture")) }.unwrap();
    let (mut child, mut input, mut output) = launch();
    let list = data(&call(
        &mut input,
        &mut output,
        1,
        "target_list",
        json!({"limit":100}),
    ));
    let target = list["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["title"] == "Spectrum hidden reference fixture")
        .unwrap()["target_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    let hidden = call(
        &mut input,
        &mut output,
        2,
        "target_elements",
        json!({"target_ref":target}),
    );
    assert_eq!(hidden["result"]["isError"], true, "{hidden}");
    assert!(
        hidden["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("hidden or minimized"),
        "{hidden}"
    );
    let refreshed = data(&call(
        &mut input,
        &mut output,
        4,
        "target_list",
        json!({"limit":100}),
    ));
    let entry = refreshed["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["target_ref"] == target)
        .expect("hidden reference retained");
    assert_eq!(entry["visibility"], "hidden_or_minimized");
    assert!(entry["bounds"].is_null());
    let wait_reply = call(
        &mut input,
        &mut output,
        9,
        "wait_window",
        json!({"pid":std::process::id(),"title":"Spectrum hidden reference fixture","condition":"absent","timeout_ms":150}),
    );
    assert_eq!(wait_reply["result"]["isError"], true, "{wait_reply}");
    let wait: Value =
        serde_json::from_str(wait_reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(wait["met"], false, "{wait}");
    assert_eq!(wait["known_hidden_possible"], 1, "{wait}");
    let changed_title = call(
        &mut input,
        &mut output,
        11,
        "wait_window",
        json!({"pid":std::process::id(),"title":"a title that may have changed while hidden","condition":"absent","timeout_ms":150}),
    );
    assert_eq!(changed_title["result"]["isError"], true, "{changed_title}");
    let changed: Value = serde_json::from_str(
        changed_title["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(changed["met"], false, "{changed}");
    assert_eq!(changed["known_hidden_possible"], 1, "{changed}");
    let attach = call(
        &mut input,
        &mut output,
        5,
        "target_attach",
        json!({"target_ref":target}),
    );
    assert_eq!(attach["result"]["isError"], true, "{attach}");
    assert!(
        attach["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("busy:")
    );
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    let shown = call(
        &mut input,
        &mut output,
        3,
        "target_elements",
        json!({"target_ref":target}),
    );
    assert_ne!(shown["result"]["isError"], true, "{shown}");
    assert_eq!(data(&shown)["target_ref"], target);
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    let _ = data(&call(
        &mut input,
        &mut output,
        6,
        "target_list",
        json!({"limit":100}),
    ));
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"wait_window","arguments":{"pid":std::process::id(),"title":"Spectrum hidden reference fixture","condition":"absent","timeout_ms":3000}}})).unwrap();
    input.flush().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    drop(window);
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    let ongoing: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(ongoing["id"], 12, "{ongoing}");
    let outcome = data(&ongoing);
    assert_eq!(outcome["met"], true, "{ongoing}");
    assert!(outcome["waited_ms"].as_u64().unwrap() >= 100, "{ongoing}");
    let after_close = data(&call(
        &mut input,
        &mut output,
        7,
        "target_list",
        json!({"limit":100}),
    ));
    assert!(
        after_close["windows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["target_ref"] != target)
    );
    let absent = data(&call(
        &mut input,
        &mut output,
        10,
        "wait_window",
        json!({"pid":std::process::id(),"title":"Spectrum hidden reference fixture","condition":"absent","timeout_ms":1000}),
    ));
    assert_eq!(absent["met"], true, "{absent}");
    let stale = call(
        &mut input,
        &mut output,
        8,
        "target_elements",
        json!({"target_ref":target}),
    );
    assert_eq!(stale["result"]["isError"], true, "{stale}");
    assert!(
        stale["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("stale_reference:")
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn stalled_native_accessibility_returns_busy_and_recovers() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = TestWindow::create(100, 100, 300, 200, rgb(20, 40, 60)) else {
        eprintln!("no interactive desktop; fixture not run");
        return;
    };
    // Always release the test window even if an assertion fails.
    struct Release<'a>(&'a TestWindow);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            self.0.stall_accessibility(false);
        }
    }
    let _release = Release(&window);
    unsafe {
        SetWindowTextW(
            HWND(window.hwnd() as *mut _),
            w!("Spectrum stalled accessibility fixture"),
        )
    }
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-pid",
            &std::process::id().to_string(),
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let listing = data(&call(&mut input, &mut output, 1, "target_list", json!({})));
    let target = listing["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["title"] == "Spectrum stalled accessibility fixture")
        .unwrap()["target_ref"]
        .as_str()
        .unwrap();
    let attached = data(&call(
        &mut input,
        &mut output,
        20,
        "target_attach",
        json!({"target_ref":target}),
    ));
    let session = attached["target_session"].as_str().unwrap();
    let ready_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = call(&mut input, &mut output, 21, "state", json!({}));
        if state["result"]["isError"] != true && data(&state)["frame"].is_u64() {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "fixture capture not ready: {state}"
        );
        std::thread::sleep(Duration::from_millis(30));
    }
    window.stall_accessibility(true);
    for id in 2..=6 {
        let reply = call(
            &mut input,
            &mut output,
            id,
            "target_elements",
            json!({"target_ref":target}),
        );
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        // One background slot (d9cd73989): the first query times out and its worker,
        // still inside the stalled window, keeps the slot; later queries are refused
        // without starting another worker.
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        if id == 2 {
            assert!(text.starts_with("busy: no answer within"), "{reply}");
        } else {
            assert_eq!(
                text, "busy: a stateless target elements query is already running",
                "{reply}"
            );
        }
    }
    // The attached session's accessibility users each leave one more stalled worker,
    // until the workers' limit (4) is reached.
    for (id, name, args) in [
        (22, "elements", json!({"target_session":session})),
        (23, "text", json!({"target_session":session})),
        (
            24,
            "wait_element",
            json!({"target_session":session,"name":"fixture","timeout_ms":3000}),
        ),
        (
            25,
            "wait_text",
            json!({"target_session":session,"text":"fixture","timeout_ms":3000}),
        ),
    ] {
        let reply = call(&mut input, &mut output, id, name, args);
        assert_eq!(reply["result"]["isError"], true, "{name}: {reply}");
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        if id == 25 {
            assert_eq!(
                text, "busy: accessibility worker limit reached",
                "{name}: {reply}"
            );
        } else {
            assert!(
                text.starts_with("busy: no answer within"),
                "{name}: {reply}"
            );
        }
    }
    window.stall_accessibility(false);
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let reply = call(
            &mut input,
            &mut output,
            7,
            "target_elements",
            json!({"target_ref":target}),
        );
        if reply["result"]["isError"] != true {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "accessibility did not recover: {reply}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(input);
    assert!(child.wait().unwrap().success());

    // A timed-out accessibility worker may still be inside the fixture's
    // window procedure. Server EOF must not wait for that worker to return.
    let (mut closing, mut closing_in, mut closing_out) = launch();
    let listing = data(&call(
        &mut closing_in,
        &mut closing_out,
        30,
        "target_list",
        json!({"limit":100}),
    ));
    let target = listing["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["title"] == "Spectrum stalled accessibility fixture")
        .unwrap()["target_ref"]
        .as_str()
        .unwrap();
    window.stall_accessibility(true);
    let timed_out = call(
        &mut closing_in,
        &mut closing_out,
        31,
        "target_elements",
        json!({"target_ref":target}),
    );
    assert_eq!(timed_out["result"]["isError"], true, "{timed_out}");
    assert!(
        timed_out["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("busy: no answer within"),
        "{timed_out}"
    );
    drop(closing_in);
    let deadline = Instant::now() + Duration::from_secs(3);
    let status = loop {
        if let Some(status) = closing.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = closing.kill();
            let _ = closing.wait();
            panic!("MCP did not exit while an accessibility worker was stalled");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success());
    window.stall_accessibility(false);
}

#[test]
fn late_accessibility_observation_does_not_satisfy_wait() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = TestWindow::create(100, 100, 300, 200, rgb(40, 60, 80)) else {
        eprintln!("no interactive desktop; fixture not run");
        return;
    };
    struct Release<'a>(&'a TestWindow);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            self.0.stall_accessibility(false);
        }
    }
    let _release = Release(&window);
    unsafe {
        SetWindowTextW(
            HWND(window.hwnd() as *mut _),
            w!("Spectrum late wait fixture"),
        )
    }
    .unwrap();
    let (mut child, mut input, mut output) = launch();
    let listing = data(&call(
        &mut input,
        &mut output,
        1,
        "target_list",
        json!({"limit":100}),
    ));
    let target = listing["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["title"] == "Spectrum late wait fixture")
        .unwrap()["target_ref"]
        .as_str()
        .unwrap();
    let attached = data(&call(
        &mut input,
        &mut output,
        2,
        "target_attach",
        json!({"target_ref":target}),
    ));
    let session = attached["target_session"].as_str().unwrap();
    window.stall_accessibility(true);
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"wait_element","arguments":{"target_session":session,"name":"never-present-late-fixture","condition":"absent","timeout_ms":200}}})).unwrap();
    input.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while !window.accessibility_blocked() {
        assert!(
            Instant::now() < deadline,
            "fixture did not receive the request"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(400));
    window.stall_accessibility(false);
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], 3, "{reply}");
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let result: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(result["met"], false, "{result}");
    assert_eq!(result["matched"], 0, "{result}");
    assert_eq!(result["complete"], true, "{result}");
    assert!(result["waited_ms"].as_u64().unwrap() >= 200, "{result}");
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn cancelled_wait_does_not_block_server_or_emit_late_result() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = TestWindow::create(100, 100, 300, 200, rgb(40, 60, 80)) else {
        eprintln!("no interactive desktop; fixture not run");
        return;
    };
    struct Release<'a>(&'a TestWindow);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            self.0.stall_accessibility(false);
        }
    }
    let _release = Release(&window);
    unsafe {
        SetWindowTextW(
            HWND(window.hwnd() as *mut _),
            w!("Spectrum cancellation fixture"),
        )
    }
    .unwrap();
    let (mut child, mut input, mut output) = launch();
    let listing = data(&call(
        &mut input,
        &mut output,
        1,
        "target_list",
        json!({"limit":100}),
    ));
    let target = listing["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["title"] == "Spectrum cancellation fixture")
        .unwrap()["target_ref"]
        .as_str()
        .unwrap();
    let attached = data(&call(
        &mut input,
        &mut output,
        2,
        "target_attach",
        json!({"target_ref":target}),
    ));
    let session = attached["target_session"].as_str().unwrap();
    window.stall_accessibility(true);
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":77,"method":"tools/call","params":{"name":"wait_element","arguments":{"target_session":session,"name":"absent fixture","timeout_ms":10000}}})).unwrap();
    input.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    while !window.accessibility_blocked() {
        assert!(
            Instant::now() < deadline,
            "fixture did not receive an accessibility request"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let ending = call(&mut input, &mut output, 80, "scope_end", json!({}));
    assert_eq!(ending["result"]["isError"], true, "{ending}");
    assert!(
        ending["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("busy:")
    );
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":77}})
    )
    .unwrap();
    input.flush().unwrap();
    let started = Instant::now();
    let alive = call(&mut input, &mut output, 78, "scope_status", json!({}));
    assert_eq!(alive["id"], 78, "{alive}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cancellation blocked unrelated requests"
    );
    assert_eq!(alive["result"]["isError"], Value::Null, "{alive}");
    window.stall_accessibility(false);
    let deadline = Instant::now() + Duration::from_secs(3);
    while window.accessibility_blocked() {
        assert!(
            Instant::now() < deadline,
            "fixture did not release accessibility request"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Observe past the accessibility wrapper's five-second maximum wait.
    std::thread::sleep(Duration::from_millis(5500));
    let next = call(&mut input, &mut output, 79, "scope_status", json!({}));
    assert_eq!(
        next["id"], 79,
        "cancelled request emitted a late reply: {next}"
    );
    assert_eq!(data(&next)["scope_ended"], false);
    let ended = data(&call(&mut input, &mut output, 81, "scope_end", json!({})));
    assert_eq!(ended["scope"], "none");
    assert_eq!(ended["scope_ended"], true);
    assert_eq!(ended["applications_closed"], false);
    assert!(spectrum_horizon::targets::bounds(window.hwnd() as usize as u64).is_some());
    let refused = call(&mut input, &mut output, 82, "target_list", json!({}));
    assert_eq!(refused["result"]["isError"], true);
    for (id, name, arguments) in [
        (83, "target_elements", json!({"target_ref":target})),
        (84, "target_attach", json!({"target_ref":target})),
        (85, "state", json!({"target_session":session})),
    ] {
        let rejected = call(&mut input, &mut output, id, name, arguments);
        assert_eq!(rejected["result"]["isError"], true, "{name}: {rejected}");
    }
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn process_restricted_scope_filters_discovery_and_window_waits() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(_window) = TestWindow::create(100, 100, 300, 200, rgb(20, 40, 60)) else {
        eprintln!("no interactive desktop; fixture not run");
        return;
    };
    let pid = std::process::id();
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--scope", "desktop", "--allow-pid", &pid.to_string()])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let status = data(&call(&mut input, &mut output, 1, "scope_status", json!({})));
    assert_eq!(status["allowed_pids"], json!([pid]));
    let listing = data(&call(&mut input, &mut output, 2, "target_list", json!({})));
    let windows = listing["windows"].as_array().unwrap();
    assert!(!windows.is_empty());
    assert!(windows.iter().all(|window| window["pid"] == pid));
    let outside = call(
        &mut input,
        &mut output,
        3,
        "wait_window",
        json!({"pid":child.id(),"timeout_ms":100}),
    );
    assert_eq!(outside["result"]["isError"], true);
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn launched_window_fixture() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    if !std::env::args().any(|arg| arg == "--exact") {
        return;
    }
    let _window = TestWindow::create(100, 100, 300, 200, rgb(10, 20, 30))
        .expect("interactive desktop required");
    std::thread::sleep(Duration::from_secs(4));
}

#[test]
fn trusted_host_can_authorize_exact_launch_without_a_pid() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let executable = std::env::current_exe().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--host-controlled"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut host = |id, params| {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":"spectrum/host/begin","params":params})
        )
        .unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    let bad = host(
        1,
        json!({"scope":"desktop","input":true,"launches":[{"path":executable,"label":"valid first"},{"path":"relative.exe"}]}),
    );
    assert!(bad["error"].is_object());
    let bad_pids = host(
        11,
        json!({"scope":"desktop","input":true,"launches":[{"path":executable}],"pids":[0]}),
    );
    assert!(bad_pids["error"].is_object());
    let status = data(&call(
        &mut input,
        &mut output,
        12,
        "scope_status",
        json!({}),
    ));
    assert_eq!(status["scope"], "none");
    assert_eq!(status["input_enabled"], false);
    let slots = data(&call(
        &mut input,
        &mut output,
        13,
        "launch_status",
        json!({}),
    ));
    assert_eq!(slots["allowed_slots"], 0);
    let mut host = |id, params| {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":"spectrum/host/begin","params":params})
        )
        .unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    let grant = host(
        2,
        json!({"scope":"desktop","launches":[{"path":executable,"args":["--exact","launched_window_fixture"],"label":"Fixture"}]}),
    );
    assert_eq!(grant["result"]["scope"], "desktop");
    assert_eq!(grant["result"]["allowed_pids"], json!([]));
    assert_eq!(grant["result"]["allowed_launch_slots"], 1);
    assert_eq!(grant["result"]["close_launched_enabled"], false);
    let status = data(&call(&mut input, &mut output, 3, "scope_status", json!({})));
    assert_eq!(status["allowed_pids"], json!([]));
    let slots = data(&call(
        &mut input,
        &mut output,
        4,
        "launch_status",
        json!({}),
    ));
    assert_eq!(slots["allowed_slots"], 1);
    assert_eq!(slots["slots"][0]["label"], "Fixture");
    let denied = call(
        &mut input,
        &mut output,
        5,
        "launch_start",
        json!({"slot":0,"args":["unapproved"]}),
    );
    assert_eq!(denied["result"]["isError"], true);
    let started = data(&call(
        &mut input,
        &mut output,
        6,
        "launch_start",
        json!({"slot":0}),
    ));
    let pid = started["pid"].as_u64().unwrap();
    let waited = data(&call(
        &mut input,
        &mut output,
        7,
        "wait_window",
        json!({"pid":pid,"timeout_ms":3000}),
    ));
    assert_eq!(waited["met"], true);
    let listing = data(&call(&mut input, &mut output, 8, "target_list", json!({})));
    assert_eq!(listing["windows"].as_array().unwrap().len(), 1);
    assert_eq!(listing["windows"][0]["pid"], pid);
    assert_eq!(listing["windows"][0]["origin"], "launched_directly");
    let ended = data(&call(&mut input, &mut output, 9, "scope_end", json!({})));
    assert_eq!(ended["scope_ended"], true);
    let slots = data(&call(
        &mut input,
        &mut output,
        10,
        "launch_status",
        json!({}),
    ));
    assert_eq!(slots["allowed_slots"], 0);
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":14,"method":"spectrum/host/begin","params":{"scope":"desktop"}})
    )
    .unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let regrant: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(regrant["result"]["scope"], "desktop");
    let slots = data(&call(
        &mut input,
        &mut output,
        15,
        "launch_status",
        json!({}),
    ));
    assert_eq!(slots["allowed_slots"], 0);
    let denied = call(
        &mut input,
        &mut output,
        16,
        "launch_start",
        json!({"slot":0}),
    );
    assert_eq!(denied["result"]["isError"], true);
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn startup_launch_scopes_and_identifies_direct_window_without_closing_it() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let executable = std::env::current_exe().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--scope", "desktop", "--launch"])
        .arg(&executable)
        .args([
            "--launch-arg",
            "--exact",
            "--launch-arg",
            "launched_window_fixture",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let status = data(&call(&mut input, &mut output, 1, "scope_status", json!({})));
    let pid = status["allowed_pids"][0].as_u64().unwrap();
    assert_eq!(status["allowed_pids"].as_array().unwrap().len(), 1);
    let launched = data(&call(
        &mut input,
        &mut output,
        4,
        "launch_status",
        json!({}),
    ));
    assert_eq!(
        launched["launches"],
        json!([{"pid":pid,"origin":"launched_directly","state":"running"}])
    );
    let waited = data(&call(
        &mut input,
        &mut output,
        2,
        "wait_window",
        json!({"pid":pid,"timeout_ms":3000}),
    ));
    assert_eq!(waited["met"], true);
    let listing = data(&call(&mut input, &mut output, 3, "target_list", json!({})));
    let windows = listing["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0]["pid"], pid);
    assert_eq!(windows[0]["origin"], "launched_directly");
    let ended = data(&call(&mut input, &mut output, 5, "scope_end", json!({})));
    assert_eq!(ended["applications_closed"], false);
    assert!(
        spectrum_horizon::targets::list_task()
            .unwrap()
            .iter()
            .any(|w| w.pid == Some(pid as u32)),
        "ending scope must not close the launched fixture"
    );
    let forgotten = data(&call(
        &mut input,
        &mut output,
        6,
        "launch_status",
        json!({}),
    ));
    assert_eq!(forgotten["launches"], json!([]));
    assert_eq!(forgotten["allowed_slots"], 0);
    drop(input);
    assert!(child.wait().unwrap().success());
    assert!(
        spectrum_horizon::targets::list_task()
            .unwrap()
            .iter()
            .any(|w| w.pid == Some(pid as u32)),
        "MCP shutdown must not terminate the launched fixture"
    );
    let deadline = Instant::now() + Duration::from_secs(6);
    while spectrum_horizon::targets::list_task()
        .unwrap()
        .iter()
        .any(|w| w.pid == Some(pid as u32))
    {
        assert!(Instant::now() < deadline, "fixture did not close by itself");
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn launch_status_reports_exit_without_inventing_a_window() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let executable = std::env::current_exe().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--scope", "desktop", "--launch"])
        .arg(executable)
        .args(["--launch-arg", "--list"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let status = data(&call(
            &mut input,
            &mut output,
            1,
            "launch_status",
            json!({}),
        ));
        if status["launches"][0]["state"] == "exited" {
            break;
        }
        assert_eq!(status["launches"][0]["state"], "running");
        assert!(Instant::now() < deadline, "fixture process did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    let listing = data(&call(&mut input, &mut output, 2, "target_list", json!({})));
    assert!(listing["windows"].as_array().unwrap().is_empty());
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn only_preapproved_command_can_be_launched_during_session() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let executable = std::env::current_exe().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--scope", "desktop", "--allow-launch"])
        .arg(executable)
        .args([
            "--allow-launch-arg",
            "--exact",
            "--allow-launch-arg",
            "launched_window_fixture",
            "--allow-launch-label",
            "Editor password: hunter2",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let status = data(&call(&mut input, &mut output, 1, "scope_status", json!({})));
    assert_eq!(status["allowed_pids"], json!([]));
    let status = data(&call(
        &mut input,
        &mut output,
        2,
        "launch_status",
        json!({}),
    ));
    assert_eq!(status["allowed_slots"], 1);
    assert_eq!(status["slots"][0]["slot"], 0);
    assert!(
        !status["slots"][0]["label"]
            .as_str()
            .unwrap()
            .contains("hunter2")
    );
    assert!(
        status["slots"][0]["label"]
            .as_str()
            .unwrap()
            .contains("[masked:")
    );
    assert!(status["launches"].as_array().unwrap().is_empty());
    let denied = call(
        &mut input,
        &mut output,
        3,
        "launch_start",
        json!({"slot":1}),
    );
    assert_eq!(denied["result"]["isError"], true);
    let denied = call(
        &mut input,
        &mut output,
        4,
        "launch_start",
        json!({"slot":0,"args":["unexpected"]}),
    );
    assert_eq!(denied["result"]["isError"], true);
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":20,"method":"tools/call","params":{"name":"wait_window","arguments":{"title":"never present 1837","timeout_ms":10000}}})).unwrap();
    input.flush().unwrap();
    let busy = call(
        &mut input,
        &mut output,
        21,
        "launch_start",
        json!({"slot":0}),
    );
    assert_eq!(busy["result"]["isError"], true);
    assert!(
        busy["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("busy")
    );
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":20}})
    )
    .unwrap();
    input.flush().unwrap();
    let status = data(&call(
        &mut input,
        &mut output,
        22,
        "launch_status",
        json!({}),
    ));
    assert!(status["launches"].as_array().unwrap().is_empty());
    let deadline = Instant::now() + Duration::from_secs(3);
    let started = loop {
        let reply = call(
            &mut input,
            &mut output,
            5,
            "launch_start",
            json!({"slot":0}),
        );
        if reply["result"]["isError"] != true {
            break data(&reply);
        }
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("busy")
                && Instant::now() < deadline,
            "{reply}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let pid = started["pid"].as_u64().unwrap();
    assert_eq!(started["window"], "not_observed");
    let waited = data(&call(
        &mut input,
        &mut output,
        6,
        "wait_window",
        json!({"pid":pid,"timeout_ms":3000}),
    ));
    assert_eq!(waited["met"], true);
    let listing = data(&call(&mut input, &mut output, 7, "target_list", json!({})));
    assert_eq!(listing["windows"].as_array().unwrap().len(), 1);
    assert_eq!(listing["windows"][0]["origin"], "launched_directly");
    let refused = call(
        &mut input,
        &mut output,
        8,
        "launch_close_window",
        json!({"target_ref":listing["windows"][0]["target_ref"]}),
    );
    assert_eq!(refused["result"]["isError"], true);
    let ended = data(&call(&mut input, &mut output, 9, "scope_end", json!({})));
    assert_eq!(ended["scope_ended"], true);
    let denied = call(
        &mut input,
        &mut output,
        10,
        "launch_start",
        json!({"slot":0}),
    );
    assert_eq!(denied["result"]["isError"], true);
    let cleared = data(&call(
        &mut input,
        &mut output,
        11,
        "launch_status",
        json!({}),
    ));
    assert_eq!(cleared["allowed_slots"], 0);
    assert_eq!(cleared["launches"], json!([]));
    assert!(
        spectrum_horizon::targets::list_task()
            .unwrap()
            .iter()
            .any(|w| w.pid == Some(pid as u32)),
        "ending scope must not close the launched app"
    );
    drop(input);
    assert!(child.wait().unwrap().success());
    let deadline = Instant::now() + Duration::from_secs(6);
    while spectrum_horizon::targets::list_task()
        .unwrap()
        .iter()
        .any(|w| w.pid == Some(pid as u32))
    {
        assert!(Instant::now() < deadline, "fixture did not close by itself");
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn explicit_close_policy_only_posts_to_directly_launched_window() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(existing) = TestWindow::create(100, 100, 300, 200, rgb(20, 40, 60)) else {
        return;
    };
    let executable = std::env::current_exe().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-close-launched",
            "--allow-input",
            "--allow-pid",
            &std::process::id().to_string(),
            "--allow-launch",
        ])
        .arg(executable)
        .args([
            "--allow-launch-arg",
            "--exact",
            "--allow-launch-arg",
            "launched_window_fixture",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let started = data(&call(
        &mut input,
        &mut output,
        1,
        "launch_start",
        json!({"slot":0}),
    ));
    let pid = started["pid"].as_u64().unwrap();
    let waited = data(&call(
        &mut input,
        &mut output,
        2,
        "wait_window",
        json!({"pid":pid,"timeout_ms":3000}),
    ));
    assert_eq!(waited["met"], true);
    let listing = data(&call(&mut input, &mut output, 3, "target_list", json!({})));
    let windows = listing["windows"].as_array().unwrap();
    let own = windows
        .iter()
        .find(|w| w["pid"] == std::process::id())
        .unwrap();
    let launched = windows.iter().find(|w| w["pid"] == pid).unwrap();
    let refused = call(
        &mut input,
        &mut output,
        4,
        "launch_close_window",
        json!({"target_ref":own["target_ref"]}),
    );
    assert_eq!(refused["result"]["isError"], true);
    let attached = attach_after_waits(
        &mut input,
        &mut output,
        8,
        json!({"target_ref":launched["target_ref"]}),
    );
    let session = attached["target_session"].as_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let state = data(&call(&mut input, &mut output, 12, "state", json!({})));
        if state["frame"].is_number() {
            break;
        }
        assert!(Instant::now() < deadline, "capture frame unavailable");
        std::thread::sleep(Duration::from_millis(20));
    }
    let interaction = data(&call(
        &mut input,
        &mut output,
        9,
        "interaction_start",
        json!({"target_session":session,"seconds":10}),
    ));
    let busy = call(
        &mut input,
        &mut output,
        10,
        "launch_close_window",
        json!({"target_ref":launched["target_ref"]}),
    );
    assert_eq!(busy["result"]["isError"], true);
    assert!(
        busy["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("busy")
    );
    let finished = call(
        &mut input,
        &mut output,
        11,
        "interaction_cancel",
        json!({"target_session":session,"interaction":interaction["interaction"]}),
    );
    assert_ne!(finished["result"]["isError"], true);
    let posted = data(&call(
        &mut input,
        &mut output,
        5,
        "launch_close_window",
        json!({"target_ref":launched["target_ref"]}),
    ));
    assert_eq!(posted["request"], "posted");
    assert_eq!(posted["window_closed"], "unknown");
    let gone = data(&call(
        &mut input,
        &mut output,
        6,
        "wait_window",
        json!({"pid":pid,"condition":"absent","timeout_ms":3000}),
    ));
    assert_eq!(gone["met"], true);
    let status = data(&call(
        &mut input,
        &mut output,
        7,
        "launch_status",
        json!({}),
    ));
    assert_eq!(status["launches"][0]["state"], "running");
    assert!(
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(HWND(
                existing.hwnd() as *mut core::ffi::c_void
            )))
        }
        .as_bool()
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn title_scope_pins_a_unique_process_and_rejects_ambiguous_titles() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(first) = TestWindow::create(100, 100, 300, 200, rgb(20, 40, 60)) else {
        return;
    };
    let first_handle = HWND(first.hwnd() as *mut core::ffi::c_void);
    unsafe {
        SetWindowTextW(first_handle, w!("Spectrum title scope unique 8321")).unwrap();
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-title",
            "Spectrum title scope unique 8321",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let status = data(&call(&mut input, &mut output, 1, "scope_status", json!({})));
    assert_eq!(status["allowed_pids"], json!([std::process::id()]));
    let listing = data(&call(&mut input, &mut output, 2, "target_list", json!({})));
    assert!(
        listing["windows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["pid"] == std::process::id())
    );
    let second = TestWindow::create(500, 100, 300, 200, rgb(30, 40, 50)).unwrap();
    unsafe {
        SetWindowTextW(first_handle, w!("Spectrum renamed window 8321")).unwrap();
        SetWindowTextW(
            HWND(second.hwnd() as *mut core::ffi::c_void),
            w!("Spectrum later popup 8321"),
        )
        .unwrap();
    }
    let listing = data(&call(&mut input, &mut output, 3, "target_list", json!({})));
    let titles: Vec<_> = listing["windows"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w["title"].as_str())
        .collect();
    assert!(titles.contains(&"Spectrum renamed window 8321"));
    assert!(titles.contains(&"Spectrum later popup 8321"));
    drop(input);
    assert!(child.wait().unwrap().success());
    unsafe {
        SetWindowTextW(first_handle, w!("Spectrum title scope unique 8321")).unwrap();
        SetWindowTextW(
            HWND(second.hwnd() as *mut core::ffi::c_void),
            w!("Spectrum title scope unique 8321"),
        )
        .unwrap();
    }
    let result = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-title",
            "Spectrum title scope unique 8321",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("exactly one visible window"));
    let missing = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-title",
            "Spectrum nonexistent window 8321",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("exactly one visible window"));
    let missing_scope = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--allow-title", "Spectrum title scope unique 8321"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!missing_scope.status.success());
    assert!(String::from_utf8_lossy(&missing_scope.stderr).contains("require --scope desktop"));
}

/// Whether `reply` is Windows Graphics Capture refusing the window. Which windows it
/// accepts differs between systems (the GitHub Windows runner refuses owned tool
/// popups that a desktop PC captures), so a test that meets it skips only the steps
/// that need the capture, and says so with `step`.
fn capture_refused(reply: &Value, step: &str) -> bool {
    let refused = reply["result"]["isError"] == true
        && reply["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| {
                text.starts_with("unsupported: Windows refuses to capture this window")
            });
    if refused {
        eprintln!("capture refused on this system; skipped: {step}");
    }
    refused
}

/// As `attach_after_waits`, but `None` when Windows refuses to capture the window.
fn attach_unless_capture_refused(
    input: &mut std::process::ChildStdin,
    output: &mut BufReader<std::process::ChildStdout>,
    id: u64,
    args: Value,
) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let reply = call(input, output, id, "target_attach", args.clone());
        if reply["result"]["isError"] != true {
            return Some(data(&reply));
        }
        if capture_refused(&reply, "the steps that need the window attached") {
            return None;
        }
        let error = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            error.contains("busy") && Instant::now() < deadline,
            "{reply}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn attach_after_waits(
    input: &mut std::process::ChildStdin,
    output: &mut BufReader<std::process::ChildStdout>,
    id: u64,
    args: Value,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let reply = call(input, output, id, "target_attach", args.clone());
        if reply["result"]["isError"] != true {
            return data(&reply);
        }
        let error = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            error.contains("busy") && Instant::now() < deadline,
            "{reply}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn delayed_owned_popup_is_discovered_and_closed_target_is_stale() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(parent) = TestWindow::create(100, 100, 300, 200, rgb(20, 40, 60)) else {
        eprintln!("no interactive desktop; fixture not run");
        return;
    };
    let (mut child, mut input, mut output) = launch();
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":80,"method":"tools/call","params":{"name":"wait_window","arguments":{"title":"Spectrum delayed popup 9431","timeout_ms":5000}}})).unwrap();
    input.flush().unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let popup = TestWindow::create(500, 100, 300, 200, rgb(60, 40, 20)).expect("popup fixture");
    unsafe {
        let hwnd = HWND(popup.hwnd() as *mut core::ffi::c_void);
        SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, parent.hwnd());
        SetWindowTextW(hwnd, w!("Spectrum delayed popup 9431")).unwrap();
    }
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], 80);
    assert_eq!(data(&reply)["met"], true);
    let list = data(&call(
        &mut input,
        &mut output,
        81,
        "target_list",
        json!({"limit":100}),
    ));
    let windows = list["windows"].as_array().unwrap();
    let entry = windows
        .iter()
        .find(|w| w["title"] == "Spectrum delayed popup 9431")
        .unwrap();
    let owner = entry["owner_ref"].as_str().expect("owner reference");
    assert!(
        windows
            .iter()
            .any(|w| w["target_ref"] == owner && w["pid"] == std::process::id())
    );
    let target_ref = entry["target_ref"].as_str().unwrap().to_owned();
    // Which windows Windows Graphics Capture accepts differs between systems: the
    // GitHub Windows runner refuses this owned popup. Then the checks that need it
    // attached (`state`, switching back from it) are skipped; the stale references are
    // checked either way.
    let attached = attach_unless_capture_refused(
        &mut input,
        &mut output,
        82,
        json!({"target_ref":target_ref}),
    );
    let session = attached
        .as_ref()
        .map(|a| a["target_session"].as_str().unwrap().to_owned());
    let first_page = data(&call(
        &mut input,
        &mut output,
        88,
        "target_list",
        json!({"limit":1}),
    ));
    let cursor = first_page["next_cursor"]
        .as_str()
        .expect("second page")
        .to_owned();
    drop(popup);
    if session.is_some() {
        let stale = call(&mut input, &mut output, 83, "state", json!({}));
        assert_eq!(stale["result"]["isError"], true, "{stale}");
        assert!(
            stale["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("stale_reference"),
            "{stale}"
        );
    }
    let observed = call(
        &mut input,
        &mut output,
        86,
        "target_elements",
        json!({"target_ref":target_ref}),
    );
    assert_eq!(observed["result"]["isError"], true, "{observed}");
    assert!(
        observed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_reference"),
        "{observed}"
    );
    let old_page = call(
        &mut input,
        &mut output,
        89,
        "target_list",
        json!({"limit":1,"cursor":cursor}),
    );
    assert_eq!(old_page["result"]["isError"], true, "{old_page}");
    assert!(
        old_page["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_reference"),
        "{old_page}"
    );
    let image = call(
        &mut input,
        &mut output,
        87,
        "target_image",
        json!({"target_ref":target_ref}),
    );
    assert_eq!(image["result"]["isError"], true, "{image}");
    assert!(
        image["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_reference"),
        "{image}"
    );
    let closed = call(
        &mut input,
        &mut output,
        84,
        "target_attach",
        match &session {
            Some(session) => json!({"target_ref":target_ref,"target_session":session}),
            None => json!({"target_ref":target_ref}),
        },
    );
    assert_eq!(closed["result"]["isError"], true, "{closed}");
    assert!(
        closed["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_reference"),
        "{closed}"
    );
    if let Some(session) = session {
        let back = attach_after_waits(
            &mut input,
            &mut output,
            85,
            json!({"target_ref":owner,"target_session":session}),
        );
        assert_eq!(back["attached"], true);
    }
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn explicitly_scoped_windows_can_switch_without_reusing_old_references() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(first) = TestWindow::create(100, 100, 300, 200, rgb(20, 40, 60)) else {
        eprintln!("no interactive desktop; fixture not run");
        return;
    };
    let Some(second) = TestWindow::create(500, 100, 300, 200, rgb(60, 40, 20)) else {
        eprintln!("no interactive desktop; fixture not run");
        return;
    };
    // A plain window to switch to where Windows refuses to capture the popup (see
    // `capture_refused`), so that the switch is checked on every system.
    let Some(third) = TestWindow::create(100, 400, 300, 200, rgb(40, 60, 20)) else {
        eprintln!("no interactive desktop; fixture not run");
        return;
    };
    unsafe {
        SetWindowTextW(
            HWND(third.hwnd() as *mut _),
            w!("Spectrum switch fallback 5527"),
        )
    }
    .unwrap();
    // Turn the second fixture into an owned tool popup. Neither fixture is an
    // existing user application, and both remain owned by this test process.
    let popup = HWND(second.hwnd() as *mut core::ffi::c_void);
    unsafe {
        let style = GetWindowLongW(popup, GWL_EXSTYLE);
        SetWindowLongW(popup, GWL_EXSTYLE, style | WS_EX_TOOLWINDOW.0 as i32);
        SetWindowLongPtrW(popup, GWLP_HWNDPARENT, first.hwnd());
        assert_ne!(
            GetWindowLongW(popup, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0,
            0
        );
        assert_eq!(GetWindow(popup, GW_OWNER).unwrap().0 as isize, first.hwnd());
    }
    let (mut child, mut input, mut output) = launch();
    let present = data(&call(
        &mut input,
        &mut output,
        25,
        "wait_window",
        json!({"pid":std::process::id(),"condition":"present","timeout_ms":1000}),
    ));
    assert_eq!(present["met"], true);
    assert_eq!(present["matched"], 3);
    let timeout = call(
        &mut input,
        &mut output,
        26,
        "wait_window",
        json!({"pid":std::process::id(),"condition":"absent","timeout_ms":100}),
    );
    assert_eq!(timeout["result"]["isError"], true);
    let timed: Value =
        serde_json::from_str(timeout["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(timed["met"], false);
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":27,"method":"tools/call","params":{"name":"wait_window","arguments":{"pid":std::process::id(),"condition":"absent","timeout_ms":10000}}})).unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":27}})
    )
    .unwrap();
    input.flush().unwrap();
    let after_cancel = data(&call(
        &mut input,
        &mut output,
        28,
        "scope_status",
        json!({}),
    ));
    assert_eq!(after_cancel["scope"], "desktop");
    let displays = data(&call(
        &mut input,
        &mut output,
        29,
        "display_list",
        json!({}),
    ));
    assert_eq!(displays["coordinate_space"], "screen_physical_pixels");
    let displays = displays["displays"].as_array().unwrap();
    assert!(!displays.is_empty());
    assert!(displays.iter().any(|d| d["primary"] == true));
    assert!(displays.iter().all(|d| d["capture"] == "not_enabled"));
    assert!(displays.iter().all(|d| d["display_ref"].is_null()));
    let page = data(&call(
        &mut input,
        &mut output,
        30,
        "target_list",
        json!({"limit":1}),
    ));
    let stale_cursor = page["next_cursor"].as_str().unwrap().to_owned();
    let _ = data(&call(
        &mut input,
        &mut output,
        31,
        "target_list",
        json!({"limit":1}),
    ));
    let invalid = call(
        &mut input,
        &mut output,
        32,
        "target_list",
        json!({"cursor":stale_cursor,"limit":1}),
    );
    assert_eq!(invalid["result"]["isError"], true);
    let mut cursor: Option<String> = None;
    let mut found = Vec::new();
    loop {
        let list = data(&call(
            &mut input,
            &mut output,
            1,
            "target_list",
            json!({"cursor":cursor,"limit":100}),
        ));
        found.extend(
            list["windows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| v["pid"].as_u64() == Some(u64::from(std::process::id())))
                .cloned(),
        );
        if let Some(next) = list["next_cursor"].as_str() {
            cursor = Some(next.to_owned());
        } else {
            break;
        }
    }
    assert_eq!(found.len(), 3, "fixture windows were not listed");
    let popup_entry = found
        .iter()
        .find(|w| w["owner_ref"].is_string())
        .expect("the popup must name its eligible owner");
    let fallback_entry = found
        .iter()
        .find(|w| w["title"] == "Spectrum switch fallback 5527")
        .expect("the fallback window must be listed");
    let parent_entry = found
        .iter()
        .find(|w| w["owner_ref"].is_null() && w["title"] != "Spectrum switch fallback 5527")
        .expect("the owner must be listed");
    assert_eq!(popup_entry["owner_ref"], parent_entry["target_ref"]);
    let old_ref = parent_entry["target_ref"].as_str().unwrap();
    let new_ref = popup_entry["target_ref"].as_str().unwrap();
    let observed = data(&call(
        &mut input,
        &mut output,
        70,
        "target_elements",
        json!({"target_ref":new_ref}),
    ));
    assert_eq!(observed["target_ref"], new_ref);
    assert_eq!(observed["coordinate_space"], "window_physical_pixels");
    assert!(observed["frame"].is_null());
    let one_shot = call(
        &mut input,
        &mut output,
        75,
        "target_image",
        json!({"target_ref":old_ref,"region":[0,0,20,20]}),
    );
    assert_ne!(one_shot["result"]["isError"], true, "{one_shot}");
    let metadata: Value =
        serde_json::from_str(one_shot["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(metadata["frame_scope"], "one_shot_only");
    assert_eq!(metadata["region"], json!([0, 0, 20, 20]));
    assert_eq!(one_shot["result"]["content"][1]["mimeType"], "image/png");
    assert_eq!(
        data(&call(
            &mut input,
            &mut output,
            71,
            "scope_status",
            json!({})
        ))["attached"],
        false
    );
    let invalid = call(
        &mut input,
        &mut output,
        72,
        "target_elements",
        json!({"target_ref":"other:1"}),
    );
    assert_eq!(invalid["result"]["isError"], true);
    let first_attach =
        attach_after_waits(&mut input, &mut output, 2, json!({"target_ref":old_ref}));
    let first_session = first_attach["target_session"].as_str().unwrap();
    let absent = data(&call(
        &mut input,
        &mut output,
        45,
        "wait_element",
        json!({"target_session":first_session,"name":"spectrum-impossible-fixture-element-6f49","condition":"absent","timeout_ms":5000}),
    ));
    assert_eq!(absent["met"], true);
    assert_eq!(absent["complete"], true);
    let missing = call(
        &mut input,
        &mut output,
        46,
        "wait_element",
        json!({"target_session":first_session,"name":"spectrum-impossible-fixture-element-6f49","timeout_ms":150}),
    );
    assert_eq!(missing["result"]["isError"], true);
    let timed: Value =
        serde_json::from_str(missing["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(timed["met"], false);
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":47,"method":"tools/call","params":{"name":"wait_element","arguments":{"target_session":first_session,"name":"spectrum-impossible-fixture-element-6f49","timeout_ms":10000}}})).unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":47}})
    )
    .unwrap();
    input.flush().unwrap();
    assert_eq!(
        data(&call(
            &mut input,
            &mut output,
            48,
            "scope_status",
            json!({})
        ))["scope"],
        "desktop"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = data(&call(&mut input, &mut output, 3, "state", json!({})));
        if state["frame"].is_u64() && state["visibility"] == "visible" {
            assert!(state["since_last_poll_nanos"].is_u64(), "{state}");
            break;
        }
        assert!(Instant::now() < deadline, "no first fixture frame");
        std::thread::sleep(Duration::from_millis(30));
    }
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":53,"method":"tools/call","params":{"name":"wait_stable","arguments":{"target_session":first_session,"quiet_ms":500,"timeout_ms":5000}}})).unwrap();
    input.flush().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    first.set_color(rgb(120, 80, 40));
    let mut stable_line = String::new();
    assert_ne!(output.read_line(&mut stable_line).unwrap(), 0);
    let stable_reply: Value = serde_json::from_str(&stable_line).unwrap();
    assert_eq!(stable_reply["id"], 53);
    let stable = data(&stable_reply);
    assert_eq!(stable["met"], true);
    assert_eq!(stable["changed"], true);
    assert!(stable["waited_ms"].as_u64().unwrap() >= 500);
    std::thread::sleep(Duration::from_millis(500));
    let old_static = data(&call(
        &mut input,
        &mut output,
        531,
        "wait_stable",
        json!({"target_session":first_session,"quiet_ms":100,"timeout_ms":2000}),
    ));
    assert_eq!(old_static["met"], true);
    assert!(old_static["quiet_ms"].as_u64().unwrap() <= old_static["waited_ms"].as_u64().unwrap());
    assert!(old_static["quiet_ms"].as_u64().unwrap() >= 100);
    let timeout = call(
        &mut input,
        &mut output,
        54,
        "wait_stable",
        json!({"target_session":first_session,"quiet_ms":1000,"timeout_ms":150}),
    );
    assert_eq!(timeout["result"]["isError"], true);
    let timed: Value =
        serde_json::from_str(timeout["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(timed["met"], false);
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":56,"method":"tools/call","params":{"name":"wait_stable","arguments":{"target_session":first_session,"quiet_ms":5000,"timeout_ms":10000}}})).unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":56}})
    )
    .unwrap();
    input.flush().unwrap();
    assert_eq!(
        data(&call(
            &mut input,
            &mut output,
            57,
            "scope_status",
            json!({})
        ))["scope"],
        "desktop"
    );
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":55,"method":"tools/call","params":{"name":"wait_stable","arguments":{"target_session":first_session,"quiet_ms":3000,"timeout_ms":5000}}})).unwrap();
    input.flush().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    first.resize(320, 210);
    let mut resized_line = String::new();
    assert_ne!(output.read_line(&mut resized_line).unwrap(), 0);
    let resized: Value = serde_json::from_str(&resized_line).unwrap();
    assert_eq!(resized["id"], 55);
    assert_eq!(resized["result"]["isError"], true);
    let error = resized["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        error.starts_with("stale_reference:") || error.starts_with("busy: capture lost frames"),
        "unexpected resize result: {resized}"
    );
    let text_wait = call(
        &mut input,
        &mut output,
        49,
        "wait_text",
        json!({"target_session":first_session,"text":"spectrum impossible fixture text 7ef32","timeout_ms":300}),
    );
    assert_eq!(text_wait["result"]["isError"], true);
    let text_result: Value =
        serde_json::from_str(text_wait["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text_result["met"], false);
    assert_eq!(text_result["source"], "ocr");
    assert!(
        text_result["frames_checked"]
            .as_u64()
            .is_some_and(|count| count > 0)
    );
    assert!(
        text_result["meaning"]
            .as_str()
            .unwrap()
            .contains("absence is not proven")
    );
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":52,"method":"tools/call","params":{"name":"wait_text","arguments":{"target_session":first_session,"text":"READY 2468","timeout_ms":8000}}})).unwrap();
    input.flush().unwrap();
    std::thread::sleep(Duration::from_millis(250));
    first.show_fixture_text();
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    let found_text: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(found_text["id"], 52);
    let recognized = data(&found_text);
    assert_eq!(recognized["met"], true);
    assert_eq!(recognized["source"], "ocr");
    assert!(
        recognized["frames_checked"]
            .as_u64()
            .is_some_and(|count| count > 0)
    );
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":50,"method":"tools/call","params":{"name":"wait_text","arguments":{"target_session":first_session,"text":"spectrum impossible fixture text 7ef32","timeout_ms":10000}}})).unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":50}})
    )
    .unwrap();
    input.flush().unwrap();
    assert_eq!(
        data(&call(
            &mut input,
            &mut output,
            51,
            "scope_status",
            json!({})
        ))["scope"],
        "desktop"
    );
    let started = data(&call(
        &mut input,
        &mut output,
        20,
        "interaction_start",
        json!({"target_session":first_session,"seconds":10}),
    ));
    let interaction = started["interaction"].as_u64().unwrap();
    let observed = data(&call(
        &mut input,
        &mut output,
        73,
        "target_elements",
        json!({"target_ref":new_ref}),
    ));
    assert_eq!(observed["target_ref"], new_ref);
    let one_shot = call(
        &mut input,
        &mut output,
        76,
        "target_image",
        json!({"target_ref":new_ref,"region":[0,0,20,20]}),
    );
    let switch_ref = if capture_refused(
        &one_shot,
        "switching to the popup; the fallback window is used",
    ) {
        fallback_entry["target_ref"].as_str().unwrap()
    } else {
        assert_ne!(one_shot["result"]["isError"], true, "{one_shot}");
        new_ref
    };
    let status = data(&call(
        &mut input,
        &mut output,
        74,
        "scope_status",
        json!({}),
    ));
    assert_eq!(status["target_session"], first_session);
    let second_attach = attach_after_waits(
        &mut input,
        &mut output,
        21,
        json!({"target_ref":switch_ref,"target_session":first_session}),
    );
    let next_session = second_attach["target_session"].as_str().unwrap();
    assert_ne!(first_session, next_session);
    let busy = call(
        &mut input,
        &mut output,
        23,
        "target_detach",
        json!({"target_session":next_session}),
    );
    assert_eq!(busy["result"]["isError"], true);
    assert!(
        busy["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("busy")
    );
    let cancelled = data(&call(
        &mut input,
        &mut output,
        22,
        "interaction_cancel",
        json!({"target_session":next_session,"interaction":interaction}),
    ));
    assert_eq!(cancelled["status"], "cancelled");
    let stale = call(
        &mut input,
        &mut output,
        5,
        "elements",
        json!({"target_session":first_session}),
    );
    assert_eq!(stale["result"]["isError"], true);
    assert!(
        stale["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_reference")
    );
    let denied = call(
        &mut input,
        &mut output,
        6,
        "target_detach",
        json!({"target_session":first_session}),
    );
    assert_eq!(denied["result"]["isError"], true);
    let detached = data(&call(
        &mut input,
        &mut output,
        7,
        "target_detach",
        json!({"target_session":next_session}),
    ));
    assert_eq!(detached["attached"], false);
    let status = data(&call(&mut input, &mut output, 8, "scope_status", json!({})));
    assert_eq!(status["attached"], false);
    drop(input);
    assert!(child.wait().unwrap().success());
    let (mut again, mut input, mut output) = launch();
    let old = call(
        &mut input,
        &mut output,
        9,
        "target_attach",
        json!({"target_ref":old_ref}),
    );
    assert_eq!(old["result"]["isError"], true);
    assert!(
        old["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_reference")
    );
    assert_ne!(first.hwnd(), 0);
    assert_ne!(second.hwnd(), 0);
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":40,"method":"tools/call","params":{"name":"wait_window","arguments":{"pid":std::process::id(),"condition":"absent","timeout_ms":3000}}})).unwrap();
    input.flush().unwrap();
    std::thread::sleep(Duration::from_millis(120));
    drop(third);
    drop(second);
    drop(first);
    let mut line = String::new();
    assert_ne!(output.read_line(&mut line).unwrap(), 0);
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], 40);
    assert_eq!(data(&reply)["met"], true);
    drop(input);
    assert!(again.wait().unwrap().success());
}

#[test]
fn title_filter_limits_returned_windows_across_pages() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let first =
        TestWindow::create(100, 100, 200, 100, rgb(20, 40, 60)).expect("interactive desktop");
    let second =
        TestWindow::create(400, 100, 200, 100, rgb(60, 40, 20)).expect("interactive desktop");
    unsafe {
        SetWindowTextW(
            HWND(first.hwnd() as *mut core::ffi::c_void),
            w!("Spectrum fixture alpha"),
        )
        .unwrap();
        SetWindowTextW(
            HWND(second.hwnd() as *mut core::ffi::c_void),
            w!("Spectrum fixture beta"),
        )
        .unwrap();
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-pid",
            &std::process::id().to_string(),
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut cursor = Value::Null;
    let mut titles = Vec::new();
    let mut pages = 0;
    loop {
        let result = data(&call(
            &mut input,
            &mut output,
            1 + pages,
            "target_list",
            json!({"limit":1,"cursor":cursor,"title_contains":"FIXTURE ALPHA"}),
        ));
        titles.extend(
            result["windows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|w| w["title"].as_str().unwrap().to_owned()),
        );
        pages += 1;
        cursor = result["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
        assert!(pages < 10, "pagination did not terminate");
    }
    assert_eq!(titles, ["Spectrum fixture alpha"]);
    assert_eq!(pages, 2);
    let long_title = format!("{} HIDDEN-SUFFIX", "ordinary title ".repeat(24));
    let wide: Vec<u16> = long_title
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        SetWindowTextW(
            HWND(second.hwnd() as *mut core::ffi::c_void),
            windows::core::PCWSTR(wide.as_ptr()),
        )
        .unwrap();
    }
    let mut cursor = Value::Null;
    let mut pages = 0;
    loop {
        let result = data(&call(
            &mut input,
            &mut output,
            30 + pages,
            "target_list",
            json!({"limit":1,"cursor":cursor,"title_contains":"HIDDEN-SUFFIX"}),
        ));
        assert_eq!(result["title_filter_incomplete"], true);
        assert!(result["windows"].as_array().unwrap().is_empty());
        pages += 1;
        cursor = result["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
        assert!(pages < 10, "pagination did not terminate");
    }
    assert_eq!(pages, 2);
    let unfiltered = data(&call(&mut input, &mut output, 40, "target_list", json!({})));
    assert_eq!(unfiltered["title_filter_incomplete"], false);
    assert!(
        unfiltered["windows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|window| window["title_truncated"] == true)
    );
    let invalid = call(
        &mut input,
        &mut output,
        20,
        "target_list",
        json!({"title_contains":"  "}),
    );
    assert_eq!(invalid["result"]["isError"], true);
    assert!(invalid.to_string().contains("invalid_argument"));
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn display_opt_in_does_not_widen_process_scoped_window_list() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let _window =
        TestWindow::create(100, 100, 200, 100, rgb(20, 40, 60)).expect("interactive desktop");
    let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-pid",
            &std::process::id().to_string(),
            "--allow-display",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let status = data(&call(&mut input, &mut output, 1, "scope_status", json!({})));
    assert_eq!(status["display_enabled"], true);
    assert_eq!(status["input_enabled"], false);
    let targets = data(&call(&mut input, &mut output, 2, "target_list", json!({})));
    let windows = targets["windows"].as_array().unwrap();
    assert!(!windows.is_empty());
    assert!(
        windows
            .iter()
            .all(|window| window["pid"].as_u64() == Some(u64::from(std::process::id())))
    );
    let displays = data(&call(&mut input, &mut output, 3, "display_list", json!({})));
    assert!(
        displays["displays"]
            .as_array()
            .unwrap()
            .iter()
            .any(|display| display["display_ref"].is_string())
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}
