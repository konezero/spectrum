#![cfg(windows)]
use serde_json::{Value, json};
use spectrum_horizon::wgc::test_support::{Received, TestWindow, rgb};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEINPUT, SendInput, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_SHIFT, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, SetCursorPos, SetForegroundWindow, WindowFromPoint,
};

// These tests share one desktop, cursor, and process ID for their fixture windows.
static DESKTOP_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
fn ready(
    input: &mut std::process::ChildStdin,
    output: &mut BufReader<std::process::ChildStdout>,
) -> Value {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let reply = call(input, output, 90, "state", json!({}));
        if reply["result"]["isError"] != true {
            let state = data(&reply);
            if state["frame"].is_u64() && state["visibility"] == "visible" {
                return state;
            }
        }
        assert!(Instant::now() < end, "fixture capture not ready: {reply}");
        std::thread::sleep(Duration::from_millis(30));
    }
}
fn saw_click(window: &TestWindow) {
    let end = Instant::now() + Duration::from_secs(2);
    while !window.received().contains(&Received::LeftDown(30, 30)) {
        assert!(Instant::now() < end, "fixture did not receive its click");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn held_modifier_refuses_mcp_text_before_delivery() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = TestWindow::create_busy_reading_ahead(
        100,
        100,
        300,
        200,
        rgb(30, 50, 70),
        Duration::from_millis(200),
    ) else {
        return;
    };
    if unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) } < 0 {
        eprintln!("shift already held; fixture not run");
        return;
    }
    let binary = std::env::var_os("SPECTRUM_TEST_MCP_BINARY")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_BIN_EXE_spectrum")));
    eprintln!("fixture MCP: {}", binary.display());
    let mut child = Command::new(binary)
        .args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-pid",
            &std::process::id().to_string(),
            "--allow-input",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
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
        .find(|w| w["pid"] == std::process::id())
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
    let state = ready(&mut input, &mut output);
    if [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .into_iter()
        .any(|vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0)
    {
        eprintln!("mouse button already held; fixture not run");
        drop(input);
        assert!(child.wait().unwrap().success());
        return;
    }
    let point = POINT { x: 150, y: 150 };
    assert_eq!(
        unsafe { WindowFromPoint(point) },
        HWND(window.hwnd() as *mut core::ffi::c_void)
    );
    assert!(unsafe { SetCursorPos(point.x, point.y) }.is_ok());
    let mouse_event = |flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let sent = unsafe {
        SendInput(
            &[
                mouse_event(MOUSEEVENTF_LEFTDOWN),
                mouse_event(MOUSEEVENTF_LEFTUP),
            ],
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if sent == 1 {
        unsafe {
            SendInput(
                &[mouse_event(MOUSEEVENTF_LEFTUP)],
                std::mem::size_of::<INPUT>() as i32,
            );
        }
    }
    assert_eq!(sent, 2);
    assert!(
        unsafe { SetForegroundWindow(HWND(window.hwnd() as *mut core::ffi::c_void)) }.as_bool()
    );
    let event = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_SHIFT,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    assert_eq!(
        unsafe {
            SendInput(
                &[event(Default::default())],
                std::mem::size_of::<INPUT>() as i32,
            )
        },
        1
    );
    struct Release(INPUT);
    impl Drop for Release {
        fn drop(&mut self) {
            unsafe {
                SendInput(&[self.0], std::mem::size_of::<INPUT>() as i32);
            }
        }
    }
    let release = Release(event(KEYEVENTF_KEYUP));
    let deadline = Instant::now() + Duration::from_secs(1);
    while unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) } >= 0 {
        assert!(Instant::now() < deadline, "test modifier was not observed");
        std::thread::sleep(Duration::from_millis(5));
    }
    let interaction = data(&call(
        &mut input,
        &mut output,
        3,
        "interaction_start",
        json!({"target_session":session,"seconds":15}),
    ))["interaction"]
        .as_u64()
        .unwrap();
    let reply = call(
        &mut input,
        &mut output,
        4,
        "type",
        json!({"target_session":session,"interaction":interaction,"generation":state["generation"],"text":"fixture"}),
    );
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let receipt: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["delivery"], "refused");
    assert_eq!(receipt["error"]["kind"], "busy");
    let finished = data(&call(
        &mut input,
        &mut output,
        5,
        "interaction_finish",
        json!({"target_session":session,"interaction":interaction}),
    ));
    assert_eq!(finished["receipts"].as_array().unwrap().len(), 1);
    assert!(
        !window
            .received()
            .iter()
            .any(|event| matches!(event, Received::Char(_)))
    );
    drop(release);
    std::thread::sleep(Duration::from_millis(100));
    let interaction = data(&call(
        &mut input,
        &mut output,
        6,
        "interaction_start",
        json!({"target_session":session,"seconds":15}),
    ))["interaction"]
        .as_u64()
        .unwrap();
    std::thread::scope(|scope| {
        let (done, release) = std::sync::mpsc::channel();
        let fixture = &window;
        let injector = scope.spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !fixture
                .received()
                .iter()
                .any(|e| matches!(e, Received::Char(_)))
            {
                assert!(Instant::now() < deadline, "first character not observed");
                std::thread::sleep(Duration::from_millis(2));
            }
            let key_event = |flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_SHIFT,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            };
            assert_eq!(
                unsafe {
                    SendInput(
                        &[key_event(Default::default())],
                        std::mem::size_of::<INPUT>() as i32,
                    )
                },
                1
            );
            let _release = Release(key_event(KEYEVENTF_KEYUP));
            release.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let reply = call(
            &mut input,
            &mut output,
            7,
            "type",
            json!({"target_session":session,"interaction":interaction,"generation":state["generation"],"text":"abcdefghij"}),
        );
        done.send(()).unwrap();
        injector.join().unwrap();
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        let receipt: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(receipt["delivery"], "partial", "{receipt}");
        assert_eq!(receipt["error"]["kind"], "cancelled_by_person", "{receipt}");
        let status = data(&call(&mut input, &mut output, 8, "scope_status", json!({})));
        assert_eq!(status["input_revoked"], true, "{status}");
        let next = call(
            &mut input,
            &mut output,
            9,
            "type",
            json!({"target_session":session,"interaction":interaction,"generation":state["generation"],"text":"not delivered"}),
        );
        assert_eq!(next["result"]["isError"], true, "{next}");
        assert!(next.to_string().contains("cancelled_by_person"), "{next}");
        let chars = window
            .received()
            .iter()
            .filter(|e| matches!(e, Received::Char(_)))
            .count();
        assert!((1..10).contains(&chars), "received {chars} characters");
    });
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn held_button_refuses_mcp_pointer_actions_without_moving_cursor() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = TestWindow::create_topmost(100, 100, 300, 200, rgb(30, 50, 70)) else {
        return;
    };
    if [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .into_iter()
        .any(|vk| unsafe { GetAsyncKeyState(i32::from(vk.0)) } < 0)
    {
        eprintln!("mouse button already held; fixture not run");
        return;
    }
    let binary = std::env::var_os("SPECTRUM_TEST_MCP_BINARY")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_BIN_EXE_spectrum")));
    eprintln!("fixture MCP: {}", binary.display());
    let mut child = Command::new(binary)
        .args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-pid",
            &std::process::id().to_string(),
            "--allow-input",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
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
        .find(|w| w["pid"] == std::process::id())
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
    let state = ready(&mut input, &mut output);
    assert!(unsafe { SetCursorPos(200, 180) }.is_ok());
    let event = |flags| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    let down = event(MOUSEEVENTF_RIGHTDOWN);
    assert_eq!(
        unsafe { SendInput(&[down], std::mem::size_of::<INPUT>() as i32) },
        1
    );
    struct Release(INPUT);
    impl Drop for Release {
        fn drop(&mut self) {
            unsafe {
                SendInput(&[self.0], std::mem::size_of::<INPUT>() as i32);
            }
        }
    }
    let release = Release(event(MOUSEEVENTF_RIGHTUP));
    let deadline = Instant::now() + Duration::from_secs(1);
    while unsafe { GetAsyncKeyState(i32::from(VK_RBUTTON.0)) } >= 0 {
        assert!(Instant::now() < deadline, "test mouse press not observed");
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut initial = POINT::default();
    unsafe { GetCursorPos(&raw mut initial) }.unwrap();
    let interaction = data(&call(
        &mut input,
        &mut output,
        3,
        "interaction_start",
        json!({"target_session":session,"seconds":15}),
    ))["interaction"]
        .as_u64()
        .unwrap();
    for (id, name, mut args) in [
        (4, "hover", json!({"x":30,"y":30})),
        (5, "scroll", json!({"x":30,"y":30,"dy":1})),
        (6, "click", json!({"x":30,"y":30,"button":"left"})),
        (
            7,
            "drag",
            json!({"x":30,"y":30,"to_x":80,"to_y":80,"button":"left"}),
        ),
    ] {
        args["target_session"] = json!(session);
        args["interaction"] = json!(interaction);
        args["generation"] = state["generation"].clone();
        let reply = call(&mut input, &mut output, id, name, args);
        assert_eq!(reply["result"]["isError"], true, "{name}: {reply}");
        let receipt: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(receipt["delivery"], "refused", "{name}: {receipt}");
        assert_eq!(receipt["error"]["kind"], "busy", "{name}: {receipt}");
        let mut after = POINT::default();
        unsafe { GetCursorPos(&raw mut after) }.unwrap();
        assert_eq!((after.x, after.y), (initial.x, initial.y));
    }
    let finished = data(&call(
        &mut input,
        &mut output,
        8,
        "interaction_finish",
        json!({"target_session":session,"interaction":interaction,"include_receipts":true}),
    ));
    assert_eq!(finished["status"], "completed");
    assert_eq!(finished["receipts"].as_array().unwrap().len(), 4);
    assert!(!window.received().contains(&Received::LeftDown(30, 30)));
    drop(release);
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn one_interaction_delivers_to_two_fixture_windows_and_keeps_receipts() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    run_cross_window_takeback(false, false);
}

#[test]
fn simulated_keyboard_takeback_blocks_cross_window_input() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    run_cross_window_takeback(true, false);
}

#[test]
#[ignore = "requires a person to move the physical mouse after HUMAN_CROSS_TAKEBACK_READY"]
fn physical_takeback_during_cross_window_interaction() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    run_cross_window_takeback(false, true);
}

#[test]
fn closed_active_target_blocks_input_and_cancellation_preserves_receipt() {
    let _desktop = DESKTOP_TEST.lock().unwrap_or_else(|e| e.into_inner());
    let Some(first) = TestWindow::create_topmost(100, 100, 300, 200, rgb(30, 50, 70)) else {
        return;
    };
    let Some(second) = TestWindow::create_topmost(500, 100, 300, 200, rgb(70, 50, 30)) else {
        return;
    };
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-pid",
            &std::process::id().to_string(),
            "--allow-input",
        ])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let listing = data(&call(
        &mut input,
        &mut output,
        1,
        "target_list",
        json!({"limit":100}),
    ));
    let windows = listing["windows"].as_array().unwrap();
    let a = windows
        .iter()
        .find(|w| w["bounds"]["x"].as_i64().is_some_and(|x| x < 400))
        .unwrap()["target_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let b = windows
        .iter()
        .find(|w| w["bounds"]["x"].as_i64().is_some_and(|x| x >= 400))
        .unwrap()["target_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let attached = data(&call(
        &mut input,
        &mut output,
        2,
        "target_attach",
        json!({"target_ref":a}),
    ));
    let session = attached["target_session"].as_str().unwrap().to_owned();
    let state = ready(&mut input, &mut output);
    let interaction = data(&call(
        &mut input,
        &mut output,
        3,
        "interaction_start",
        json!({"target_session":session,"seconds":30}),
    ))["interaction"]
        .as_u64()
        .unwrap();
    let receipt = data(&call(
        &mut input,
        &mut output,
        4,
        "click",
        json!({"target_session":session,"interaction":interaction,"generation":state["generation"],"x":30,"y":30}),
    ));
    assert_eq!(receipt["delivery"], "sent");
    saw_click(&first);
    drop(first);
    let stale = call(
        &mut input,
        &mut output,
        5,
        "type",
        json!({"target_session":session,"interaction":interaction,"generation":state["generation"],"text":"UNWANTED"}),
    );
    assert_eq!(stale["result"]["isError"], true, "{stale}");
    assert!(
        stale["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("stale_reference"),
        "{stale}"
    );
    let cancelled = data(&call(
        &mut input,
        &mut output,
        6,
        "interaction_cancel",
        json!({"target_session":session,"interaction":interaction}),
    ));
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["receipts"].as_array().unwrap().len(), 1);
    assert_eq!(cancelled["receipts"][0]["action"], receipt["action"]);
    let switched = data(&call(
        &mut input,
        &mut output,
        7,
        "target_attach",
        json!({"target_session":session,"target_ref":b}),
    ));
    let next = switched["target_session"].as_str().unwrap();
    ready(&mut input, &mut output);
    let next_interaction = data(&call(
        &mut input,
        &mut output,
        8,
        "interaction_start",
        json!({"target_session":next,"seconds":10}),
    ))["interaction"]
        .as_u64()
        .unwrap();
    data(&call(
        &mut input,
        &mut output,
        9,
        "interaction_cancel",
        json!({"target_session":next,"interaction":next_interaction}),
    ));
    assert!(
        !second
            .received()
            .iter()
            .any(|event| matches!(event, Received::Char(_)))
    );
    drop(input);
    assert!(server.wait().unwrap().success());
}

fn run_cross_window_takeback(keyboard: bool, human: bool) {
    let Some(first) = TestWindow::create_topmost(100, 100, 300, 200, rgb(30, 50, 70)) else {
        eprintln!("no desktop; fixture not run");
        return;
    };
    let Some(second) = TestWindow::create_topmost(500, 100, 300, 200, rgb(70, 50, 30)) else {
        eprintln!("no desktop; fixture not run");
        return;
    };
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .args(["mcp", "--scope", "desktop", "--allow-input"])
        .env_remove("SPECTRUM_OBSERVE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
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
                .filter(|w| w["pid"].as_u64() == Some(u64::from(std::process::id())))
                .cloned(),
        );
        if let Some(next) = list["next_cursor"].as_str() {
            cursor = Some(next.into());
        } else {
            break;
        }
    }
    assert_eq!(found.len(), 2);
    let a = found
        .iter()
        .find(|w| w["bounds"]["x"].as_i64().unwrap_or_default() < 400)
        .unwrap()["target_ref"]
        .as_str()
        .unwrap();
    let b = found
        .iter()
        .find(|w| w["bounds"]["x"].as_i64().unwrap_or_default() >= 400)
        .unwrap()["target_ref"]
        .as_str()
        .unwrap();
    let attached = data(&call(
        &mut input,
        &mut output,
        2,
        "target_attach",
        json!({"target_ref":a}),
    ));
    let first_session = attached["target_session"].as_str().unwrap();
    let state = ready(&mut input, &mut output);
    let interaction = data(&call(
        &mut input,
        &mut output,
        3,
        "interaction_start",
        json!({"target_session":first_session,"seconds":if human { 60 } else { 30 }}),
    ))["interaction"]
        .as_u64()
        .unwrap();
    let first_receipt = data(&call(
        &mut input,
        &mut output,
        4,
        "click",
        json!({"target_session":first_session,"interaction":interaction,"generation":state["generation"],"x":30,"y":30}),
    ));
    assert_eq!(first_receipt["delivery"], "sent");
    saw_click(&first);
    let focused = data(&call(
        &mut input,
        &mut output,
        40,
        "focus",
        json!({"target_session":first_session,"interaction":interaction,"generation":state["generation"]}),
    ));
    assert_eq!(focused["delivery"], "sent");
    let switched = data(&call(
        &mut input,
        &mut output,
        5,
        "target_attach",
        json!({"target_session":first_session,"target_ref":b}),
    ));
    let second_session = switched["target_session"].as_str().unwrap();
    let state = ready(&mut input, &mut output);
    let stale = call(
        &mut input,
        &mut output,
        6,
        "click",
        json!({"target_session":first_session,"interaction":interaction,"generation":state["generation"],"x":30,"y":30}),
    );
    assert_eq!(stale["result"]["isError"], true);
    let second_receipt = data(&call(
        &mut input,
        &mut output,
        7,
        "click",
        json!({"target_session":second_session,"interaction":interaction,"generation":state["generation"],"x":30,"y":30}),
    ));
    assert_eq!(second_receipt["delivery"], "sent");
    saw_click(&second);
    // A failed condition wait must not end the interaction or discard input.
    let timed_out = call(
        &mut input,
        &mut output,
        70,
        "wait_window",
        json!({"title":format!("Spectrum absent fixture {}", std::process::id()),"condition":"present","timeout_ms":200}),
    );
    assert_eq!(timed_out["result"]["isError"], true, "{timed_out}");
    let timeout: Value =
        serde_json::from_str(timed_out["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(timeout["met"], false);
    if human {
        eprintln!("HUMAN_CROSS_TAKEBACK_READY: move the physical mouse now; do not click or type");
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            let status = data(&call(
                &mut input,
                &mut output,
                71,
                "scope_status",
                json!({}),
            ));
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
            &mut input,
            &mut output,
            72,
            "click",
            json!({"target_session":second_session,"interaction":interaction,"generation":state["generation"],"x":50,"y":50}),
        );
        assert_eq!(refused["result"]["isError"], true, "{refused}");
        assert!(
            refused.to_string().contains("cancelled_by_person"),
            "{refused}"
        );
        assert!(!second.received().contains(&Received::LeftDown(50, 50)));
        let cancelled = data(&call(
            &mut input,
            &mut output,
            73,
            "interaction_cancel",
            json!({"target_session":second_session,"interaction":interaction,"include_receipts":true}),
        ));
        assert_eq!(cancelled["status"], "cancelled");
        let receipts = cancelled["receipts"].as_array().unwrap();
        assert!(
            receipts
                .iter()
                .any(|r| r["action"] == first_receipt["action"])
        );
        assert!(
            receipts
                .iter()
                .any(|r| r["action"] == second_receipt["action"])
        );
        drop(input);
        assert!(server.wait().unwrap().success());
        return;
    }
    let finished = data(&call(
        &mut input,
        &mut output,
        8,
        "interaction_finish",
        json!({"target_session":second_session,"interaction":interaction,"include_receipts":true}),
    ));
    assert_eq!(finished["status"], "completed");
    let receipts = finished["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 3);
    assert_eq!(receipts[0]["action"], first_receipt["action"]);
    assert_eq!(receipts[2]["action"], second_receipt["action"]);
    assert_ne!(receipts[0]["surface"], receipts[2]["surface"]);
    // Programmatically move the actual shared cursor to exercise the Windows
    // take-back path; this simulates, but does not prove, a real person's input.
    let second_interaction = data(&call(
        &mut input,
        &mut output,
        60,
        "interaction_start",
        json!({"target_session":second_session,"seconds":20}),
    ))["interaction"]
        .as_u64()
        .unwrap();
    if keyboard {
        // A synthetic Shift pair exercises the OS input tick; it is not human input.
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) } >= 0,
            "Shift is already held"
        );
        let event = |flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_SHIFT,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let events = [event(Default::default()), event(KEYEVENTF_KEYUP)];
        let sent = unsafe { SendInput(&events, std::mem::size_of::<INPUT>() as i32) };
        if sent == 1 {
            let released = unsafe { SendInput(&events[1..], std::mem::size_of::<INPUT>() as i32) };
            assert_eq!(released, 1, "simulated Shift release failed");
        }
        assert_eq!(sent, 2);
    } else {
        assert!(unsafe { SetCursorPos(570, 170) }.is_ok());
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let status = data(&call(
            &mut input,
            &mut output,
            61,
            "scope_status",
            json!({}),
        ));
        if status["input_revoked"] == true {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "simulated input did not revoke input"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let refused = call(
        &mut input,
        &mut output,
        62,
        "click",
        json!({"target_session":second_session,"interaction":second_interaction,"generation":state["generation"],"x":50,"y":50}),
    );
    assert_eq!(refused["result"]["isError"], true);
    assert!(
        refused["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("cancelled_by_person")
    );
    assert!(!second.received().contains(&Received::LeftDown(50, 50)));
    let refused_switch = call(
        &mut input,
        &mut output,
        63,
        "target_attach",
        json!({"target_session":second_session,"target_ref":a}),
    );
    assert_eq!(refused_switch["result"]["isError"], true);
    assert!(
        refused_switch["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("cancelled_by_person")
    );
    let cancelled = data(&call(
        &mut input,
        &mut output,
        64,
        "interaction_cancel",
        json!({"target_session":second_session,"interaction":second_interaction}),
    ));
    assert_eq!(cancelled["status"], "cancelled");
    let switched_back = data(&call(
        &mut input,
        &mut output,
        65,
        "target_attach",
        json!({"target_session":second_session,"target_ref":a}),
    ));
    let final_session = switched_back["target_session"].as_str().unwrap();
    assert_eq!(
        data(&call(
            &mut input,
            &mut output,
            66,
            "scope_status",
            json!({})
        ))["input_revoked"],
        true
    );
    let denied = call(
        &mut input,
        &mut output,
        67,
        "interaction_start",
        json!({"target_session":final_session,"seconds":5}),
    );
    assert_eq!(denied["result"]["isError"], true);
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("cancelled_by_person")
    );
    drop(input);
    assert!(server.wait().unwrap().success());
    // A fresh process needs an explicit input opt-in. References from the old
    // process remain invalid even when the same fixture window still exists.
    for allow_input in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_spectrum"));
        command.args([
            "mcp",
            "--scope",
            "desktop",
            "--allow-pid",
            &std::process::id().to_string(),
        ]);
        if allow_input {
            command.arg("--allow-input");
        }
        let mut fresh = command
            .env_remove("SPECTRUM_OBSERVE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut fresh_in = fresh.stdin.take().unwrap();
        let mut fresh_out = BufReader::new(fresh.stdout.take().unwrap());
        let old_ref = call(
            &mut fresh_in,
            &mut fresh_out,
            70,
            "target_attach",
            json!({"target_ref":a}),
        );
        assert_eq!(old_ref["result"]["isError"], true, "{old_ref}");
        assert!(
            old_ref["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("stale_reference")
        );
        let listing = data(&call(
            &mut fresh_in,
            &mut fresh_out,
            71,
            "target_list",
            json!({"limit":100}),
        ));
        let first_ref = listing["windows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| {
                w["pid"] == std::process::id() && w["bounds"]["x"].as_i64().is_some_and(|x| x < 400)
            })
            .unwrap()["target_ref"]
            .as_str()
            .unwrap();
        let attach = data(&call(
            &mut fresh_in,
            &mut fresh_out,
            72,
            "target_attach",
            json!({"target_ref":first_ref}),
        ));
        let fresh_session = attach["target_session"].as_str().unwrap();
        assert_eq!(
            data(&call(
                &mut fresh_in,
                &mut fresh_out,
                73,
                "scope_status",
                json!({})
            ))["input_revoked"],
            false
        );
        let state = ready(&mut fresh_in, &mut fresh_out);
        let started = call(
            &mut fresh_in,
            &mut fresh_out,
            74,
            "interaction_start",
            json!({"target_session":fresh_session,"seconds":5}),
        );
        if allow_input {
            let interaction = data(&started)["interaction"].as_u64().unwrap();
            let sent = data(&call(
                &mut fresh_in,
                &mut fresh_out,
                75,
                "click",
                json!({"target_session":fresh_session,"interaction":interaction,"generation":state["generation"],"x":75,"y":80}),
            ));
            assert_eq!(sent["delivery"], "sent");
            let end = Instant::now() + Duration::from_secs(2);
            while !first.received().contains(&Received::LeftDown(75, 80)) {
                assert!(Instant::now() < end, "fresh session click not observed");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                data(&call(
                    &mut fresh_in,
                    &mut fresh_out,
                    76,
                    "interaction_finish",
                    json!({"target_session":fresh_session,"interaction":interaction})
                ))["status"],
                "completed"
            );
        } else {
            assert_eq!(started["result"]["isError"], true, "{started}");
            assert!(
                started["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("permission_denied")
            );
        }
        drop(fresh_in);
        assert!(fresh.wait().unwrap().success());
    }
    assert_ne!(first.hwnd(), 0);
    assert_ne!(second.hwnd(), 0);
}
