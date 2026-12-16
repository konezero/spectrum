use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::*;

/// The input of a server under test: what is sent, until the sender is dropped.
struct Fed(Receiver<Vec<u8>>, Vec<u8>);

impl Read for Fed {
    fn read(&mut self, to: &mut [u8]) -> std::io::Result<usize> {
        if self.1.is_empty() {
            self.1 = self.0.recv().unwrap_or_default();
        }
        let n = to.len().min(self.1.len());
        to[..n].copy_from_slice(&self.1[..n]);
        self.1.drain(..n);
        Ok(n)
    }
}

#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);

impl Write for Written {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        lock(&self.0).extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Client {
    to: Sender<Vec<u8>>,
    out: Written,
    server: JoinHandle<()>,
}

/// A writer may be in the middle of a JSON line (or a UTF-8 character).
fn complete_messages(bytes: &[u8]) -> Vec<Value> {
    let Some(end) = bytes.iter().rposition(|b| *b == b'\n') else {
        return Vec::new();
    };
    std::str::from_utf8(&bytes[..=end])
        .expect("complete messages are UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("one message a line"))
        .collect()
}

impl Client {
    fn start(app: App) -> Self {
        let (to, from) = channel();
        let out = Written::default();
        let written = out.clone();
        let server = std::thread::spawn(move || {
            serve(BufReader::new(Fed(from, Vec::new())), written, app);
        });
        Self { to, out, server }
    }

    fn send(&self, line: impl ToString) {
        let line = format!("{}\n", line.to_string());
        self.to.send(line.into_bytes()).unwrap();
    }

    fn request(&self, id: u64, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
    }

    fn call(&self, id: u64, name: &str, arguments: Value) {
        self.request(
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        );
    }

    fn answers(&self) -> Vec<Value> {
        complete_messages(&lock(&self.out.0))
    }

    /// The answer to request `id`.
    fn answer(&self, id: u64) -> Value {
        let started = Instant::now();
        loop {
            if let Some(a) = self.answers().into_iter().find(|a| a["id"] == id) {
                return a;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "no answer {id}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Ends the input and returns everything answered.
    fn end(self) -> Vec<Value> {
        let Self { to, out, server } = self;
        drop(to);
        server.join().unwrap();
        let written = lock(&out.0).clone();
        String::from_utf8(written)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

#[test]
fn a_reader_waits_for_a_complete_line_and_utf8_character() {
    let mut bytes = b"{\"id\":1}\n{\"text\":\"".to_vec();
    bytes.extend_from_slice(&"한".as_bytes()[..1]);
    assert_eq!(complete_messages(&bytes), vec![json!({"id":1})]);
    bytes.extend_from_slice(&"한".as_bytes()[1..]);
    bytes.extend_from_slice(b"\"}\n");
    assert_eq!(
        complete_messages(&bytes),
        vec![json!({"id":1}), json!({"text":"한"})]
    );
}

fn no_app() -> App {
    Arc::new(|| Err("is the Canvas app running?".into()))
}

#[test]
fn input_can_wait_for_its_response_without_losing_the_receipt() {
    fn reply(first: &str, _: &str) -> (u16, &'static str, Vec<u8>) {
        let body = match first {
            "POST /v1/input/click" => r#"{"action":7,"delivery":"sent"}"#,
            "GET /v1/response?action=7&quiet=500" => {
                r#"{"settled":true,"capture":"alive","visibility":"visible"}"#
            }
            "POST /v1/input/key" => r#"{"action":8,"delivery":"sent"}"#,
            "GET /v1/response?action=8&quiet=500" => {
                return (410, "", br#"{"error":"expired_frame"}"#.to_vec());
            }
            _ => r#"{"action":9,"delivery":"refused"}"#,
        };
        (200, "", body.as_bytes().to_vec())
    }
    let (app, received) = fake_app(reply);
    let client = Client::start(app);
    client.call(1, "click", json!({"x":1,"y":2,"wait_response":true}));
    let a = client.answer(1);
    let result: Value =
        serde_json::from_str(a["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(a["result"]["isError"], false);
    assert_eq!(result["receipt"]["action"], 7);
    assert_eq!(result["response"]["met"], true);
    client.call(2, "key", json!({"key":"enter","wait_response":true}));
    let a = client.answer(2);
    let result: Value =
        serde_json::from_str(a["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(a["result"]["isError"], true);
    assert_eq!(result["receipt"]["delivery"], "sent");
    assert!(
        result["response_error"]
            .as_str()
            .unwrap()
            .contains("expired_frame")
    );
    client.call(3, "hover", json!({"x":1,"y":2,"wait_response":true}));
    assert_eq!(client.answer(3)["result"]["isError"], true);
    client.end();
    assert_eq!(lock(&received).len(), 5);
}

#[test]
fn response_timeout_is_unmet_even_for_a_hidden_window() {
    let (app, _) = fake_app(answers);
    let endpoint = app().unwrap();
    let first = r#"{"settled":true,"capture":"alive","visibility":"hidden"}"#;
    let (answer, met) =
        crate::wait_for_response(&endpoint, "/unused", first, 0, &AtomicBool::new(false)).unwrap();
    assert!(!met);
    assert_eq!(
        serde_json::from_str::<Value>(&answer).unwrap()["met"],
        false
    );
}

/// An app that answers every request with `reply(first line, body)`: status, further
/// header lines and body. Returns it with the requests it received.
fn fake_app(
    reply: fn(&str, &str) -> (u16, &'static str, Vec<u8>),
) -> (App, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&received);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut reader = BufReader::new(stream.unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            let mut length = 0;
            let mut nonce = None;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" {
                    break;
                }
                if let Some(n) = header.strip_prefix("Content-Length: ") {
                    length = n.trim().parse().unwrap();
                }
                if let Some(value) = header.strip_prefix("Authorization: ") {
                    nonce = spectrum_local_ipc::auth::parse_authorization(value.trim_end())
                        .map(|presented| presented.nonce);
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            let first = first.trim_end().trim_end_matches(" HTTP/1.1").to_owned();
            lock(&log).push(format!("{first} {body}").trim_end().to_owned());
            let (status, headers, answer) = reply(&first, &body);
            // Sign as the real app does, so the client accepts the answer.
            let content_type = headers
                .split("\r\n")
                .find_map(|line| line.strip_prefix("Content-Type: "))
                .unwrap_or("");
            let proof = spectrum_local_ipc::auth::response_proof(
                "t",
                &nonce.expect("a request proof"),
                status,
                content_type,
                &answer,
            );
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n{}: {proof}\r\n{headers}\r\n",
                answer.len(),
                spectrum_local_ipc::SERVER_PROOF_HEADER
            );
            let mut stream = reader.into_inner();
            let _ = stream
                .write_all(head.as_bytes())
                .and_then(|()| stream.write_all(&answer));
        }
    });
    let app: App = Arc::new(move || {
        Ok(Endpoint {
            port,
            token: "t".into(),
        })
    });
    (app, received)
}

fn modern(params: Value) -> Value {
    let mut params = params;
    params["_meta"] = json!({
        VERSION_KEY: MODERN,
        CAPABILITIES_KEY: {},
    });
    params
}

#[test]
fn a_client_that_begins_with_initialize_is_served() {
    let client = Client::start(no_app());
    let hello = |v: &str| json!({"protocolVersion": v, "capabilities": {}});
    client.request(1, "initialize", hello("2025-06-18"));
    let result = client.answer(1)["result"].clone();
    assert_eq!(result["protocolVersion"], "2025-06-18");
    assert_eq!(result["capabilities"], json!({"tools": {}}));
    assert_eq!(result["serverInfo"]["name"], "spectrum-canvas");
    assert!(result.get("resultType").is_none());
    // A version not served is answered with one that is.
    client.request(2, "initialize", hello("2024-11-05"));
    assert_eq!(client.answer(2)["result"]["protocolVersion"], "2025-11-25");
    client.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    client.request(3, "ping", json!({}));
    assert_eq!(client.answer(3)["result"], json!({}));

    client.request(4, "tools/list", json!({}));
    let list = client.answer(4)["result"].clone();
    assert!(list.get("ttlMs").is_none());
    let tools = list["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "state",
            "elements",
            "text",
            "wait",
            "image",
            "measure",
            "motion",
            "filmstrip",
            "interaction_start",
            "interaction_finish",
            "interaction_cancel",
            "lease",
            "release",
            "click",
            "type",
            "key",
            "scroll",
            "hover",
            "drag",
            "receipt",
            "response"
        ]
    );
    for t in tools {
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
        let acts = ["click", "type", "key", "scroll", "hover", "drag"]
            .contains(&t["name"].as_str().unwrap());
        assert_eq!(t["annotations"]["destructiveHint"], acts, "{t}");
    }
    // The notification was not answered.
    assert_eq!(client.end().len(), 4);
}

#[test]
fn interaction_arguments_are_attached_to_input_without_changing_its_text() {
    for (name, args) in [
        ("click", json!({"x":1,"y":2,"interaction":42})),
        ("type", json!({"text":"private","interaction":42})),
    ] {
        let tool = TOOLS.iter().find(|t| t.name == name).unwrap();
        let cmd = command(tool, args.as_object().unwrap()).unwrap();
        let body: Value = serde_json::from_str(cmd.2.as_deref().unwrap()).unwrap();
        assert_eq!(body["interaction"], 42);
        if name == "type" {
            assert_eq!(body["text"], "private");
        }
    }
}

#[test]
fn a_request_of_the_stateless_version_stands_alone() {
    let client = Client::start(no_app());
    client.request(1, "server/discover", modern(json!({})));
    let result = client.answer(1)["result"].clone();
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["supportedVersions"], json!([MODERN]));
    assert_eq!(result["cacheScope"], "private");
    assert!(result["ttlMs"].is_u64());
    assert_eq!(result["_meta"][SERVER_KEY]["name"], "spectrum-canvas");

    client.request(2, "tools/list", modern(json!({})));
    let result = client.answer(2)["result"].clone();
    assert_eq!(result["resultType"], "complete");
    assert!(result["ttlMs"].is_u64() && result["cacheScope"].is_string());

    client.request(3, "tools/call", modern(json!({"name": "state"})));
    let result = client.answer(3)["result"].clone();
    assert_eq!(result["resultType"], "complete");
    assert_eq!(result["isError"], true);

    // Its older methods are gone.
    for (id, method) in [(4, "initialize"), (5, "ping")] {
        client.request(id, method, modern(json!({})));
        assert_eq!(client.answer(id)["error"]["code"], NO_METHOD, "{method}");
    }
    let mut other = modern(json!({}));
    other["_meta"][VERSION_KEY] = json!("1900-01-01");
    client.request(6, "server/discover", other);
    let error = client.answer(6)["error"].clone();
    assert_eq!(error["code"], UNSUPPORTED_VERSION);
    assert_eq!(
        error["data"],
        json!({"supported": [MODERN], "requested": "1900-01-01"})
    );
    client.request(7, "tools/list", json!({"_meta": {VERSION_KEY: MODERN}}));
    assert_eq!(client.answer(7)["error"]["code"], INVALID_PARAMS);
    client.request(8, "server/discover", json!({}));
    assert_eq!(client.answer(8)["error"]["code"], INVALID_PARAMS);
    client.end();
}

#[test]
fn what_is_not_a_request_is_refused() {
    let client = Client::start(no_app());
    client.send("not json");
    client.send("");
    client.send("[]");
    client.send(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#);
    client.send(r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#);
    client.send(r#"{"jsonrpc":"2.0","id":2,"result":{}}"#);
    client.send(" ".repeat(MOST_MESSAGE_BYTES + 1));
    client.request(3, "resources/list", json!({}));
    client.call(4, "fly", json!({}));
    client.request(5, "tools/call", json!({"name": "state", "arguments": [1]}));
    client.request(6, "ping", json!({}));
    client.answer(6);
    let codes: Vec<Value> = client
        .end()
        .iter()
        .map(|a| a["error"]["code"].clone())
        .collect();
    assert_eq!(
        codes,
        [
            json!(PARSE_ERROR),
            json!(INVALID_REQUEST),
            json!(INVALID_REQUEST),
            json!(INVALID_REQUEST),
            json!(INVALID_REQUEST),
            json!(NO_METHOD),
            json!(INVALID_PARAMS),
            json!(INVALID_PARAMS),
            Value::Null,
        ]
    );
}

fn built(name: &str, arguments: Value) -> Result<(&'static str, String, Option<String>), String> {
    let tool = TOOLS.iter().find(|t| t.name == name).unwrap();
    command(tool, arguments.as_object().unwrap()).map(|c| (c.0, c.1, c.2))
}

fn typed(line: &[&str]) -> (&'static str, String, Option<String>) {
    let words: Vec<String> = line.iter().map(|w| (*w).to_owned()).collect();
    let c = parse(&words).unwrap();
    (c.0, c.1, c.2)
}

#[test]
fn a_call_makes_the_request_of_the_command() {
    for (name, arguments, line) in [
        ("state", json!({}), &["state"][..]),
        (
            "elements",
            json!({"name": "--gone", "at": [3, 4.5], "offscreen": true, "limit": 2}),
            &[
                "elements",
                "--at",
                "3,4.5",
                "--name",
                "--gone",
                "--limit",
                "2",
                "--offscreen",
            ],
        ),
        (
            "text",
            json!({"region": [1, 2, 3, 4], "contains": "a b"}),
            &["text", "--region", "1,2,3,4", "--contains", "a b"],
        ),
        (
            "wait",
            json!({"since": 4, "region": [1, 2, 3, 4], "quiet_ms": 0, "still": true}),
            &[
                "wait", "--since", "4", "--region", "1,2,3,4", "--still", "--quiet", "0",
            ],
        ),
        (
            "wait",
            json!({"name": "Done", "gone": true, "still": false, "since": null}),
            &["wait", "--name", "Done", "--gone"],
        ),
        ("wait", json!({"text": "-"}), &["wait", "--text", "-"]),
        ("image", json!({}), &["image", "--out", "-"]),
        (
            "image",
            json!({"frame": 3, "region": [0, 0, 8, 8]}),
            &["image", "--frame", "3", "--region", "0,0,8,8", "--out", "-"],
        ),
        (
            "measure",
            json!({"region": [1, 2, 3, 4], "tolerance": 0, "inset": 1}),
            &[
                "measure",
                "--region",
                "1,2,3,4",
                "--tolerance",
                "0",
                "--inset",
                "1",
            ],
        ),
        (
            "motion",
            json!({"since": 7, "gap_ms": 50}),
            &["motion", "--since", "7", "--gap", "50"],
        ),
        (
            "filmstrip",
            json!({"frames": 8}),
            &["filmstrip", "--frames", "8", "--out", "-"],
        ),
        (
            "lease",
            json!({"seconds": 30}),
            &["lease", "--seconds", "30"],
        ),
        ("release", json!({}), &["release"]),
        (
            "click",
            json!({"x": 10, "y": 20.5, "button": "right", "double": true, "generation": 3}),
            &[
                "click",
                "10",
                "20.5",
                "--right",
                "--double",
                "--generation",
                "3",
            ],
        ),
        (
            "click",
            json!({"x": 1, "y": 2, "button": "left", "double": false}),
            &["click", "1", "2"],
        ),
        ("key", json!({"key": "enter"}), &["key", "enter"]),
        (
            "scroll",
            json!({"x": 5, "y": 6, "dy": -2}),
            &["scroll", "5", "6", "-2"],
        ),
        (
            "scroll",
            json!({"x": 5, "y": 6, "dy": 1, "dx": -3}),
            &["scroll", "5", "6", "1", "-3"],
        ),
        (
            "hover",
            json!({"x": 3, "y": 4, "generation": 2}),
            &["hover", "3", "4", "--generation", "2"],
        ),
        (
            "drag",
            json!({"x": 1, "y": 2, "to_x": 30, "to_y": 40, "button": "middle"}),
            &["drag", "1", "2", "30", "40", "--middle"],
        ),
        ("receipt", json!({"id": 4}), &["receipt", "4"]),
        (
            "response",
            json!({"id": 4, "region": [1, 2, 3, 4], "quiet_ms": 200, "timeout_ms": 900}),
            &[
                "response",
                "4",
                "--region",
                "1,2,3,4",
                "--quiet",
                "200",
                "--timeout",
                "900",
            ],
        ),
    ] {
        assert_eq!(
            built(name, arguments.clone()),
            Ok(typed(line)),
            "{name} {arguments}"
        );
    }
    // Text goes as it is, `-` included, which the command reads as standard input.
    assert_eq!(
        built("type", json!({"text": "-"})).unwrap().2.as_deref(),
        Some(r#"{"text":"-"}"#)
    );
    for (name, arguments) in [
        ("click", json!({"x": 1})),
        ("click", json!({"x": 1, "y": "2"})),
        ("click", json!({"x": 1, "y": 2, "button": "fourth"})),
        ("click", json!({"x": 1, "y": 2, "force": true})),
        ("type", json!({})),
        ("type", json!({"text": 1})),
        ("key", json!({"key": "f13"})),
        ("hover", json!({"x": 1})),
        ("hover", json!({"x": 1, "y": 2, "button": "right"})),
        ("drag", json!({"x": 1, "y": 2, "to_x": 3})),
        ("scroll", json!({"x": 1, "y": 2, "dy": 1.5})),
        ("image", json!({"region": [1, 2, 3]})),
        ("measure", json!({})),
        ("image", json!({"frame": -1})),
        ("image", json!({"out": "file.png"})),
        ("elements", json!({"at": [1]})),
        ("wait", json!({"text": "a", "name": "b"})),
    ] {
        assert!(
            built(name, arguments.clone()).is_err(),
            "{name} {arguments}"
        );
    }
}

fn answers(first: &str, _body: &str) -> (u16, &'static str, Vec<u8>) {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend(640u32.to_be_bytes());
    png.extend(480u32.to_be_bytes());
    match first {
        "POST /v1/elements" => (200, "", br#"{"elements":[]}"#.to_vec()),
        "POST /v1/input/click" => (200, "", br#"{"action":1,"delivery":"refused"}"#.to_vec()),
        "GET /v1/image" => (
            200,
            "X-Frame-Id: 7\r\nX-Masking: on\r\nX-Painted: 1\r\n",
            png,
        ),
        "GET /v1/image?region=8,9,1280,960&scale=50" => (
            200,
            "X-Frame-Id: 8
X-Scale: 50
X-Window-Region: 8,9,1280,960
",
            png,
        ),
        _ => (410, "", br#"{"error":{"kind":"expired_frame"}}"#.to_vec()),
    }
}

#[test]
fn the_app_s_answers_come_back_as_results() {
    let (app, received) = fake_app(answers);
    let client = Client::start(app);
    let text = |a: &Value| {
        a["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    client.call(1, "elements", json!({"name": "저장"}));
    let a = client.answer(1);
    assert_eq!(a["result"]["isError"], false);
    assert_eq!(text(&a), r#"{"elements":[]}"#);

    // A receipt that does not say `sent` is a failure.
    client.call(2, "click", json!({"x": 1, "y": 2}));
    let a = client.answer(2);
    assert_eq!(a["result"]["isError"], true);
    assert!(text(&a).contains(r#""delivery":"refused""#));

    client.call(3, "image", json!({}));
    let content = client.answer(3)["result"]["content"].clone();
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[0]["mimeType"], "image/png");
    assert!(
        content[0]["data"]
            .as_str()
            .unwrap()
            .starts_with("iVBORw0KGgo")
    );
    let facts: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        (&facts["width"], &facts["height"], &facts["frame"]),
        (&json!(640), &json!(480), &json!(7))
    );
    assert_eq!(
        (&facts["masking"], &facts["painted"]),
        (&json!("on"), &json!(1))
    );

    client.call(4, "image", json!({"frame": 2}));
    let a = client.answer(4);
    assert_eq!(a["result"]["isError"], true);
    assert!(text(&a).contains("answered 410") && text(&a).contains("expired_frame"));

    // A bad argument asks nothing of the app.
    client.call(5, "click", json!({"x": 1}));
    assert_eq!(text(&client.answer(5)), "click needs y");

    // A smaller image says what it shows; a full one has no such fields.
    assert_eq!(facts.get("scale"), None);
    client.call(
        6,
        "image",
        json!({"region": [8, 9, 1280, 960], "scale": 50}),
    );
    let content = client.answer(6)["result"]["content"].clone();
    let small: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        (&small["width"], &small["scale"], &small["window_region"]),
        (&json!(640), &json!(50), &json!([8, 9, 1280, 960]))
    );
    client.end();
    assert_eq!(
        *lock(&received),
        [
            r#"POST /v1/elements {"name":"저장"}"#,
            r#"POST /v1/input/click {"x":1,"y":2,"button":"left","count":1}"#,
            "GET /v1/image",
            "GET /v1/image?frame=2",
            "GET /v1/image?region=8,9,1280,960&scale=50",
        ]
    );
}

fn answered_and_settled(_first: &str, _body: &str) -> (u16, &'static str, Vec<u8>) {
    let answer = br#"{"action":4,"capture":"alive","changed":true,"first_change_ms":40,"last_change_ms":300,"settled":true,"visibility":"visible"}"#;
    (200, "", answer.to_vec())
}

#[test]
fn a_response_is_reported_once_it_has_settled() {
    let (app, received) = fake_app(answered_and_settled);
    let client = Client::start(app);
    client.call(1, "response", json!({"id": 4}));
    let a = client.answer(1);
    assert_eq!(a["result"]["isError"], false, "{a}");
    let report: Value =
        serde_json::from_str(a["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        (&report["met"], &report["first_change_ms"]),
        (&json!(true), &json!(40))
    );
    client.end();
    assert_eq!(*lock(&received), ["GET /v1/response?action=4&quiet=500"]);
}

#[test]
fn a_response_that_does_not_come_is_an_error() {
    let (app, _) = fake_app(still);
    let client = Client::start(app);
    client.call(1, "response", json!({"id": 4, "timeout_ms": 150}));
    let a = client.answer(1);
    assert_eq!(a["result"]["isError"], true);
    assert!(
        a["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with(r#"{"met":false,"#),
        "{a}"
    );
    client.end();
}

fn still(_first: &str, _body: &str) -> (u16, &'static str, Vec<u8>) {
    let answer = br#"{"area":null,"capture":"alive","changed":false,"frame":1,"quiet_ms":0,"resized":false,"since":1,"visibility":"visible"}"#;
    (200, "", answer.to_vec())
}

#[test]
fn a_cancelled_wait_stops_and_gets_no_answer() {
    let (app, received) = fake_app(still);
    let client = Client::start(app);
    client.call(1, "wait", json!({"timeout_ms": 600_000}));
    while lock(&received).len() < 2 {
        std::thread::sleep(Duration::from_millis(5));
    }
    // The same id cannot be used twice at once.
    client.call(1, "state", json!({}));
    assert_eq!(client.answer(1)["error"]["code"], INVALID_REQUEST);
    client.send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#);
    std::thread::sleep(Duration::from_millis(500));
    let asked = lock(&received).len();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(lock(&received).len(), asked, "still asking");
    client.request(2, "ping", json!({}));
    client.answer(2);
    assert_eq!(client.end().len(), 2);
}

#[test]
fn only_so_many_calls_run_at_once_and_all_stop_with_the_input() {
    let (app, _) = fake_app(still);
    let client = Client::start(app);
    for id in 0..=MOST_CALLS as u64 {
        client.call(id, "wait", json!({"timeout_ms": 600_000}));
    }
    let busy = client.answer(MOST_CALLS as u64);
    assert_eq!(busy["result"]["isError"], true);
    let started = Instant::now();
    assert_eq!(client.end().len(), 1);
    assert!(started.elapsed() < FINISH_GRACE * 3);
}

fn granting(first: &str, _body: &str) -> (u16, &'static str, Vec<u8>) {
    let state = match first {
        "POST /v1/input/lease" => {
            r#"{"lease":{"holder":"harness","id":1},"policy":"always","request":null}"#
        }
        _ => r#"{"lease":null,"request":null}"#,
    };
    (200, "", state.as_bytes().to_vec())
}

#[test]
fn a_lease_is_given_back_when_the_input_ends() {
    let (app, received) = fake_app(granting);
    let client = Client::start(Arc::clone(&app));
    client.call(1, "lease", json!({}));
    assert_eq!(client.answer(1)["result"]["isError"], false);
    client.end();
    assert_eq!(
        lock(&received).last().map(String::as_str),
        Some("POST /v1/input/release")
    );

    // One given back already is not released again, nor one never taken.
    lock(&received).clear();
    let client = Client::start(app);
    client.call(1, "lease", json!({}));
    client.answer(1);
    client.call(2, "release", json!({}));
    client.answer(2);
    client.end();
    assert_eq!(lock(&received).len(), 2);
}

/// Pending at first; granted from the second time it is asked about.
fn granting_late(first: &str, _body: &str) -> (u16, &'static str, Vec<u8>) {
    static ASKED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let late = first == "GET /v1/input/lease" && ASKED.fetch_add(1, Ordering::Relaxed) > 0;
    let state = if late {
        r#"{"lease":{"holder":"harness","id":1},"policy":"ask","request":null}"#
    } else {
        r#"{"lease":null,"policy":"ask","request":{"id":1,"refused":false}}"#
    };
    (200, "", state.as_bytes().to_vec())
}

#[test]
fn a_lease_allowed_after_its_call_was_cancelled_is_given_back() {
    let (app, received) = fake_app(granting_late);
    let client = Client::start(app);
    client.call(1, "lease", json!({}));
    while lock(&received).is_empty() {
        std::thread::sleep(Duration::from_millis(5));
    }
    client.send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#);
    let started = Instant::now();
    while lock(&received).last().map(String::as_str) != Some("POST /v1/input/release") {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "not given back"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(client.end().is_empty());
}
