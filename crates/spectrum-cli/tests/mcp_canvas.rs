use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

/// The `X-Spectrum-Server-Proof` header line a real Canvas would send for this request
/// head, so these stand-in backends verify as Canvas.
fn proof(head: &str, token: &str, status: u16, content_type: &str, body: &[u8]) -> String {
    use spectrum_local_ipc::auth;
    let value = head
        .lines()
        .find_map(|line| line.strip_prefix("Authorization: "))
        .expect("the request has an Authorization header");
    assert!(!head.contains(token), "the token crossed the wire: {head}");
    let nonce = auth::parse_authorization(value)
        .expect("a well-formed request proof")
        .nonce;
    format!(
        "{}: {}\r\n",
        auth::SERVER_PROOF_HEADER,
        auth::response_proof(token, &nonce, status, content_type, body)
    )
}

#[test]
fn canvas_image_preserves_refusal_and_unverified_metadata() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let discovery = std::env::temp_dir().join(format!(
        "spectrum-canvas-image-{}-{suffix}",
        std::process::id()
    ));
    std::fs::write(&discovery, format!("port={port}\ntoken=test-token\n")).unwrap();
    let backend = std::thread::spawn(move || {
        for expected in [
            "GET /v1/image?frame=3 HTTP/1.1",
            "GET /v1/image?frame=3&region=1,2,3,4&scale=50 HTTP/1.1",
            "GET /v1/filmstrip?since=3&frames=2 HTTP/1.1",
            "GET /v1/filmstrip?since=3&region=1,2,3,4&frames=2 HTTP/1.1",
            "GET /v1/filmstrip?since=3&frames=12 HTTP/1.1",
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            assert!(head.starts_with(expected));
            assert!(head.contains("Authorization: Spectrum-HMAC-SHA256 "));
            if expected.contains("frames=12") {
                let body = r#"{"error":{"kind":"quota_exceeded","detail":"too many full-frame filmstrip pixels"}}"#;
                let proof = proof(
                    &head,
                    "test-token",
                    413,
                    "application/json",
                    body.as_bytes(),
                );
                write!(stream, "HTTP/1.1 413 Payload Too Large\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{proof}Connection: close\r\n\r\n{body}", body.len()).unwrap();
            } else if expected.contains("region") {
                let body = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x02\x00\x00\x00\x03\x08\x06\x00\x00\x00\x00\x00\x00\x00";
                let proof = proof(&head, "test-token", 200, "image/png", body);
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\n{proof}X-Unverified-Past: true\r\nX-Frame-Id: 3\r\nX-Scale: 50\r\nX-Window-Region: 1,2,3,4\r\nX-Filmstrip: {{\"frames\":[{{\"frame\":3,\"at_ms\":42}}]}}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                stream.write_all(body).unwrap();
            } else {
                let body = r#"{"error":{"kind":"past_not_masked","detail":"older frame refused"}}"#;
                let proof = proof(
                    &head,
                    "test-token",
                    409,
                    "application/json",
                    body.as_bytes(),
                );
                write!(stream, "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{proof}Connection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        }
    });
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .arg("mcp")
        .env_remove("SPECTRUM_OBSERVE")
        .env("SPECTRUM_CANVAS_API", &discovery)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut call = |id, name, arguments| -> Value {
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    let invalid = call(10, "canvas_image", json!({"region":[1, 2, 0, 4]}));
    assert_eq!(invalid["result"]["isError"], true);
    let unknown = call(
        11,
        "canvas_image",
        json!({"frame":3,"unverified_past":false}),
    );
    assert_eq!(unknown["result"]["isError"], true);
    let denied = call(1, "canvas_image", json!({"frame":3}));
    assert_eq!(denied["result"]["isError"], true);
    assert!(denied.to_string().contains("past_not_masked"));
    assert!(
        denied["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|part| part["type"] != "image")
    );
    let image = call(
        2,
        "canvas_image",
        json!({"frame":3,"region":[1,2,3,4],"scale":50}),
    );
    assert_ne!(image["result"]["isError"], true, "{image}");
    let content = image["result"]["content"].as_array().unwrap();
    let metadata: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(metadata["unverified_past"], true);
    assert_eq!(metadata["frame"], 3);
    assert_eq!(metadata["scale"], 50);
    assert_eq!(metadata["window_region"], json!([1, 2, 3, 4]));
    assert_eq!(metadata["width"], 2);
    assert_eq!(metadata["height"], 3);
    assert_eq!(content[1]["type"], "image");
    let invalid = call(12, "canvas_filmstrip", json!({"frames":1}));
    assert_eq!(invalid["result"]["isError"], true);
    let denied = call(3, "canvas_filmstrip", json!({"since":3,"frames":2}));
    assert_eq!(denied["result"]["isError"], true);
    assert!(denied.to_string().contains("past_not_masked"));
    let sheet = call(
        4,
        "canvas_filmstrip",
        json!({"since":3,"region":[1,2,3,4],"frames":2}),
    );
    let parts = sheet["result"]["content"].as_array().unwrap();
    let metadata: Value = serde_json::from_str(parts[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(metadata["unverified_past"], true);
    assert_eq!(
        metadata["filmstrip"],
        json!({"frames":[{"frame":3,"at_ms":42}]})
    );
    assert_eq!(parts[1]["type"], "image");
    let quota = call(5, "canvas_filmstrip", json!({"since":3,"frames":12}));
    assert_eq!(quota["result"]["isError"], true);
    assert!(
        quota["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("quota_exceeded:")
    );
    assert!(
        quota["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .all(|part| part["type"] != "image")
    );
    drop(call);
    drop(input);
    assert!(server.wait().unwrap().success());
    backend.join().unwrap();
    std::fs::remove_file(discovery).unwrap();
}

#[test]
fn one_server_offers_optional_canvas_without_an_observation_target() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let discovery = std::env::temp_dir().join(format!(
        "spectrum-canvas-test-{}-{suffix}",
        std::process::id()
    ));
    std::fs::write(&discovery, format!("port={port}\ntoken=test-token\n")).unwrap();
    let backend = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            request.push_str(&line);
        }
        assert!(request.starts_with("GET /v1/state HTTP/1.1"));
        let body = r#"{"revision":42}"#;
        let proof = proof(&request, "test-token", 200, "", body.as_bytes());
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{proof}Connection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .arg("mcp")
        .env_remove("SPECTRUM_OBSERVE")
        .env("SPECTRUM_CANVAS_API", &discovery)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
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
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    };
    let list = request(1, "tools/list", json!({}));
    assert!(
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "canvas_state")
    );
    let discover = request(
        5,
        "server/discover",
        json!({"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}),
    );
    assert_eq!(discover["result"]["resultType"], "complete");
    assert_eq!(discover["result"]["supportedVersions"][0], "2026-07-28");
    let answer = request(
        2,
        "tools/call",
        json!({"name":"canvas_state","arguments":{}}),
    );
    let state: Value =
        serde_json::from_str(answer["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(state["revision"], 42);
    let no_target = request(3, "tools/call", json!({"name":"state","arguments":{}}));
    assert_eq!(no_target["result"]["isError"], true);
    let targets = request(
        9,
        "tools/call",
        json!({"name":"target_list","arguments":{}}),
    );
    if cfg!(windows) {
        assert_ne!(targets["result"]["isError"], true);
    }
    let denied_display = request(
        11,
        "tools/call",
        json!({"name":"display_list","arguments":{}}),
    );
    if cfg!(windows) {
        assert_ne!(denied_display["result"]["isError"], true);
    }
    let scope = request(
        10,
        "tools/call",
        json!({"name":"scope_status","arguments":{}}),
    );
    let status: Value =
        serde_json::from_str(scope["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(status["scope"], "desktop");
    std::fs::remove_file(&discovery).unwrap();
    let unavailable = request(
        4,
        "tools/call",
        json!({"name":"canvas_state","arguments":{}}),
    );
    assert_eq!(unavailable["result"]["isError"], true);
    assert!(
        unavailable["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Canvas is not available")
    );
    drop(request);
    drop(input);
    assert!(server.wait().unwrap().success());
    backend.join().unwrap();
}

/// Canvas restarts with a new port and token while one Spectrum MCP process keeps
/// running: the stale file gives typed errors, and the next call after the new file
/// appears succeeds without restarting Spectrum.
#[test]
fn canvas_restart_is_reported_and_recovered_without_restarting_spectrum() {
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let discovery = std::env::temp_dir().join(format!(
        "spectrum-canvas-restart-{}-{suffix}",
        std::process::id()
    ));
    // A listener that answers every request with an unsigned 401, as Canvas does for a
    // proof made with an old token.
    let refusing = TcpListener::bind("127.0.0.1:0").unwrap();
    let refusing_port = refusing.local_addr().unwrap().port();
    let refusing_backend = std::thread::spawn(move || {
        let (mut stream, _) = refusing.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
        }
        let body = r#"{"error":{"kind":"unauthorized","detail":"missing or wrong token"}}"#;
        write!(
            stream,
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    std::fs::write(
        &discovery,
        format!("port={refusing_port}\ntoken=old-token\n"),
    )
    .unwrap();
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .arg("mcp")
        .env_remove("SPECTRUM_OBSERVE")
        .env("SPECTRUM_CANVAS_API", &discovery)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut state = |id: u64| -> String {
        writeln!(input, "{}", json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"canvas_state","arguments":{}}})).unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        let reply: Value = serde_json::from_str(&line).unwrap();
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        if reply["result"]["isError"] == true {
            format!("error {text}")
        } else {
            text
        }
    };
    let stale_token = state(1);
    assert!(
        stale_token.starts_with("error permission_denied:"),
        "{stale_token}"
    );
    assert!(!stale_token.contains("old-token"), "{stale_token}");
    refusing_backend.join().unwrap();
    // The old process is gone: nothing listens on the old port any more.
    let stale_port = state(2);
    assert!(
        stale_port.starts_with("error unsupported: Canvas is not running"),
        "{stale_port}"
    );
    // A malformed file is distinguished from a missing one.
    std::fs::write(&discovery, "port=1\ntoken=bad token\n").unwrap();
    let invalid = state(3);
    assert!(invalid.contains("discovery file is invalid"), "{invalid}");
    // Canvas came back with a new port and token.
    let fresh = TcpListener::bind("127.0.0.1:0").unwrap();
    let fresh_port = fresh.local_addr().unwrap().port();
    let fresh_backend = std::thread::spawn(move || {
        let (mut stream, _) = fresh.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let body = r#"{"revision":7}"#;
        let proof = proof(&head, "new-token", 200, "", body.as_bytes());
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{proof}Connection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    std::fs::write(&discovery, format!("port={fresh_port}\ntoken=new-token\n")).unwrap();
    let recovered: Value = serde_json::from_str(&state(4)).unwrap();
    assert_eq!(recovered["revision"], 7);
    drop(state);
    drop(input);
    assert!(server.wait().unwrap().success());
    fresh_backend.join().unwrap();
    std::fs::remove_file(discovery).unwrap();
}

type Events = std::sync::Arc<std::sync::Mutex<Vec<(&'static str, &'static str)>>>;

/// A Canvas stand-in that serves `/v1/state` and `/v1/changes` from a shared event list
/// (author, text) until `stop` is set. Event `n` has revision `n`.
fn serve_changes(
    listener: TcpListener,
    events: Events,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    use std::sync::atomic::Ordering;
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let target = head.split_whitespace().nth(1).unwrap_or("").to_owned();
            let all = events.lock().unwrap().clone();
            let body = if target == "/v1/state" {
                json!({"revision": all.len()}).to_string()
            } else {
                let since: usize = target
                    .strip_prefix("/v1/changes?since=")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let list: Vec<Value> = all
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i + 1 > since)
                    .map(|(i, (author, text))| json!({"type":"message","author":author,"text":text,"revision":i + 1,"at_ns":i,"selection":{"positions":[],"observation":null}}))
                    .collect();
                json!({"current": all.len(), "events": list}).to_string()
            };
            let proof = proof(
                &head,
                "wait-token",
                200,
                "application/json",
                body.as_bytes(),
            );
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{proof}Connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    })
}

#[test]
fn canvas_wait_message_wakes_on_the_person_only_and_stops_when_cancelled() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let discovery = std::env::temp_dir().join(format!(
        "spectrum-canvas-wait-{}-{suffix}",
        std::process::id()
    ));
    std::fs::write(&discovery, format!("port={port}\ntoken=wait-token\n")).unwrap();
    let events: Events = Arc::new(Mutex::new(vec![("human", "an older question")]));
    let stop = Arc::new(AtomicBool::new(false));
    let backend = serve_changes(listener, Arc::clone(&events), Arc::clone(&stop));
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .arg("mcp")
        .env_remove("SPECTRUM_OBSERVE")
        .env("SPECTRUM_CANVAS_API", &discovery)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    let mut send = |message: Value| {
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
    };
    let mut read = || -> Value {
        let mut line = String::new();
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
        serde_json::from_str(&line).unwrap()
    };
    let call = |id: u64, arguments: Value| json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"canvas_wait_message","arguments":arguments}});
    let text = |reply: &Value| -> Value {
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    send(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
    let tools = read();
    assert!(
        tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "canvas_wait_message"
                && tool["annotations"]["readOnlyHint"] == true)
    );

    // A wait starts at the current revision: the older message is not replayed. A second
    // concurrent wait is refused rather than receiving the same message twice.
    send(call(10, json!({"timeout_ms":20000})));
    std::thread::sleep(std::time::Duration::from_millis(300));
    send(call(11, json!({"timeout_ms":20000})));
    let busy = read();
    assert_eq!(busy["id"], 11, "{busy}");
    assert_eq!(busy["result"]["isError"], true);
    assert!(
        busy["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("busy:"),
        "{busy}"
    );
    // The model's own message does not wake it; the person's does.
    events
        .lock()
        .unwrap()
        .push(("assistant", "the model's answer"));
    std::thread::sleep(std::time::Duration::from_millis(800));
    events
        .lock()
        .unwrap()
        .push(("human", "what is this button?"));
    let woken = read();
    assert_eq!(woken["id"], 10, "{woken}");
    assert_ne!(woken["result"]["isError"], true, "{woken}");
    let body = text(&woken);
    assert_eq!(body["status"], "message");
    assert_eq!(body["messages"].as_array().unwrap().len(), 1, "{body}");
    assert_eq!(body["messages"][0]["text"], "what is this button?");
    assert_eq!(body["messages"][0]["revision"], 3);
    assert_eq!(body["revision"], 3);

    // A short wait from the returned revision times out explicitly.
    send(call(12, json!({"after_revision":3,"timeout_ms":600})));
    let timed_out = read();
    assert_eq!(timed_out["id"], 12);
    let body = text(&timed_out);
    assert_eq!(body["status"], "timeout");
    assert_eq!(body["revision"], 3);
    assert_eq!(body["messages"], json!([]));

    // Cancellation ends the wait with no reply, and the server keeps answering.
    send(call(13, json!({"timeout_ms":50000})));
    std::thread::sleep(std::time::Duration::from_millis(300));
    let started = std::time::Instant::now();
    send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":13}}));
    send(
        json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"canvas_wait_message","arguments":{"after_revision":3,"timeout_ms":300}}}),
    );
    let next = read();
    assert_eq!(next["id"], 14, "a cancelled wait sends no reply: {next}");
    assert_eq!(text(&next)["status"], "timeout");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));

    // Invalid arguments are refused before any request.
    send(call(15, json!({"timeout_ms":60000})));
    let invalid = read();
    assert_eq!(invalid["result"]["isError"], true);

    // Canvas going away is reported plainly.
    stop.store(true, Ordering::Release);
    backend.join().unwrap();
    send(call(16, json!({"timeout_ms":1000})));
    let gone = read();
    assert_eq!(gone["result"]["isError"], true);
    assert!(
        gone["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Canvas is not running"),
        "{gone}"
    );
    drop(send);
    drop(input);
    assert!(server.wait().unwrap().success());
    std::fs::remove_file(discovery).unwrap();
}

#[test]
fn canvas_wait_message_reports_a_missing_canvas() {
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let discovery = std::env::temp_dir().join(format!(
        "spectrum-canvas-wait-missing-{}-{suffix}",
        std::process::id()
    ));
    let mut server = Command::new(env!("CARGO_BIN_EXE_spectrum"))
        .arg("mcp")
        .env_remove("SPECTRUM_OBSERVE")
        .env("SPECTRUM_CANVAS_API", &discovery)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = server.stdin.take().unwrap();
    let mut output = BufReader::new(server.stdout.take().unwrap());
    writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"canvas_wait_message","arguments":{}}})).unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["result"]["isError"], true);
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Canvas is not available"),
        "{reply}"
    );
    drop(input);
    assert!(server.wait().unwrap().success());
}
