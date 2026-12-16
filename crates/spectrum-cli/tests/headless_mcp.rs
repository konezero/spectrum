//! End to end: `spectrum mcp --headless` starts a private Xvfb, launches a small X client
//! into it, and an MCP client lists and attaches the headless screen, clicks and types
//! into the client through XTEST, and observes the client's response in captured pixels.
//! Linux only; skipped without Xvfb unless `SPECTRUM_REQUIRE_X11` is set.
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spectrum_horizon::x11::test_support::{
    PROBE_CLICKED, PROBE_IDLE, PROBE_TYPED_X, run_input_probe,
};

const PROBE: (i16, i16, u16, u16) = (40, 30, 120, 80);
const PROBE_TEST: &str = "headless_probe_client";

/// Runs only when launched by `spectrum mcp --headless`: the X client under test.
#[test]
#[ignore = "X client launched into the headless display by mcp_headless_click_type_observe"]
fn headless_probe_client() {
    let in_headless = std::env::var_os("XAUTHORITY")
        .is_some_and(|auth| auth.to_string_lossy().contains("spectrum-headless-"));
    if !in_headless || std::env::var_os("DISPLAY").is_none() {
        return;
    }
    let (x, y, width, height) = PROBE;
    run_input_probe(x, y, width, height, 60);
}

fn xvfb_available() -> bool {
    match Command::new("Xvfb")
        .arg("-help")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            assert!(
                std::env::var_os("SPECTRUM_REQUIRE_X11").is_none(),
                "Xvfb is not installed, but SPECTRUM_REQUIRE_X11 is set"
            );
            eprintln!("skipping headless MCP test: Xvfb is not installed");
            false
        }
        _ => true,
    }
}

struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    next_id: u64,
}

impl Mcp {
    fn start(args: &[String]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_spectrum"))
            .arg("mcp")
            .args(args)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("SPECTRUM_OBSERVE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start spectrum mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout: ChildStdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            lines,
            next_id: 1,
        }
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no reply to {method}"));
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == json!(id) {
                return reply;
            }
        }
    }

    /// The tool's first text content parsed as JSON, or `Err(text)` for a tool error.
    fn call(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        let reply = self.request("tools/call", json!({"name":name,"arguments":arguments}));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: unexpected reply {reply}"))
            .to_owned();
        if reply["result"]["isError"] == json!(true) {
            Err(text)
        } else {
            Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
        }
    }

    /// Retries `busy` results (for example before the first frame arrives).
    fn call_until_ready(&mut self, name: &str, arguments: Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match self.call(name, arguments.clone()) {
                Ok(value) => return value,
                Err(error) if error.starts_with("busy") && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(error) => panic!("{name}: {error}"),
            }
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn hex(color: u32) -> String {
    format!("#{color:06x}")
}

/// The background color of the probe window's interior, from a raw display measurement.
fn probe_color(mcp: &mut Mcp) -> String {
    let listed = mcp.call_until_ready("display_list", json!({}));
    let display_ref = listed["displays"][0]["display_ref"].clone();
    let (x, y, width, height) = PROBE;
    let region = json!([x + 10, y + 10, width - 20, height - 20]);
    let measured = mcp.call_until_ready(
        "display_measure",
        json!({"display_ref":display_ref,"region":region}),
    );
    measured["background"].as_str().unwrap().to_owned()
}

fn wait_for_color(mcp: &mut Mcp, color: u32) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut seen = String::new();
    while Instant::now() < deadline {
        seen = probe_color(mcp);
        if seen == hex(color) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the probe window stayed {seen}, expected {}", hex(color));
}

#[test]
fn mcp_headless_click_type_observe() {
    if !xvfb_available() {
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let args: Vec<String> = [
        "--headless:320x200",
        "--allow-input",
        "--launch",
        exe.to_str().unwrap(),
        "--launch-arg",
        "--exact",
        "--launch-arg",
        PROBE_TEST,
        "--launch-arg",
        "--ignored",
        "--launch-arg",
        "--test-threads=1",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mut mcp = Mcp::start(&args);
    let init = mcp.request(
        "initialize",
        json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"headless-e2e","version":"0"}}),
    );
    assert!(init["result"].is_object(), "{init}");
    mcp.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));

    let status = mcp.call("scope_status", json!({})).unwrap();
    assert_eq!(status["scope"], "desktop");
    assert_eq!(status["input_enabled"], true);
    assert_eq!(status["display_enabled"], true);

    // Only the headless screen exists for this session.
    let listed = mcp.call("display_list", json!({})).unwrap();
    let displays = listed["displays"].as_array().unwrap();
    assert_eq!(displays.len(), 1, "{listed}");
    assert_eq!(
        displays[0]["bounds"],
        json!({"x":0,"y":0,"width":320,"height":200})
    );
    // Window discovery stays unsupported on Linux: it never enumerates another display.
    let windows = mcp.call("target_list", json!({})).unwrap_err();
    assert!(windows.starts_with("unsupported"), "{windows}");

    wait_for_color(&mut mcp, PROBE_IDLE);

    let listed = mcp.call("display_list", json!({})).unwrap();
    let display_ref = listed["displays"][0]["display_ref"].clone();
    let session = status["target_session"].clone();
    let attached = mcp
        .call(
            "display_attach",
            json!({"display_ref":display_ref,"target_session":session}),
        )
        .unwrap();
    let session = attached["target_session"].clone();
    assert!(session.is_string(), "{attached}");

    let started = mcp.call_until_ready(
        "interaction_start",
        json!({"seconds":30,"target_session":session}),
    );
    let interaction = started["interaction"].clone();
    let generation = started["generation"].clone();
    assert!(interaction.is_u64() && generation.is_u64(), "{started}");

    let (x, y, width, height) = PROBE;
    let center = (
        i32::from(x) + i32::from(width) / 2,
        i32::from(y) + i32::from(height) / 2,
    );
    let clicked = mcp.call_until_ready(
        "click",
        json!({"interaction":interaction,"generation":generation,"x":center.0,"y":center.1,"target_session":session}),
    );
    assert_eq!(clicked["delivery"], "sent", "{clicked}");
    wait_for_color(&mut mcp, PROBE_CLICKED);

    let typed = mcp.call_until_ready(
        "type",
        json!({"interaction":interaction,"generation":generation,"text":"x","target_session":session}),
    );
    assert_eq!(typed["delivery"], "sent", "{typed}");
    wait_for_color(&mut mcp, PROBE_TYPED_X);

    mcp.call(
        "interaction_finish",
        json!({"interaction":interaction,"target_session":session}),
    )
    .unwrap();
    // Closing stdin ends the session; Spectrum stops Xvfb and exits.
    mcp.stdin = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    let exited = loop {
        if let Some(status) = mcp.child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(
        exited.is_some_and(|status| status.success()),
        "spectrum mcp exited cleanly after stdin closed: {exited:?}"
    );
}
