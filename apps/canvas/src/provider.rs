//! The OpenAI connector: answers the person's questions with the OpenAI Responses API,
//! using the user's own API key. See docs/phase2-canvas-design.md.
//!
//! - The key lives in the OS credential store (Windows Credential Manager, the Secret
//!   Service on Linux, the Keychain on macOS), set with `spectrum-canvas key set openai`.
//!   It is sent only to the configured API and never written to events, logs or state.
//!   Neither is any part of it: the API's error message for a wrong key repeats the key's
//!   start and end, so an error is reported by its code (see `error_detail`).
//! - A question goes out with the conversation so far and values about the screen (see
//!   `outgoing`): where the person pointed and the screen's size, no image. The model
//!   sees pixels only through `look`, and moves its pointer with `point`, in screen
//!   pixels. Text is masked when masking is on. Nothing is stored at OpenAI
//!   (`store: false`).
//! - The harness relay keeps working: any assistant message, from here or from a
//!   harness, becomes part of the conversation.
//!
//! Text only. Voice, through the Realtime API with the same key, is in `voice` and
//! `realtime`.

use std::sync::Arc;
use std::time::Duration;

use canvas_core::{Author, EventKind, Revision, Selection};
use serde_json::{Value, json};

use crate::api::Shared;
use crate::outgoing::{self, OutboxEntry};

const KEY_SERVICE: &str = "spectrum-canvas";
const OPENAI_ACCOUNT: &str = "openai";
pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
/// The default model. Configurable with `--model`.
pub const DEFAULT_MODEL: &str = "gpt-6.2-sol";
/// Earlier messages sent with a question.
const MAX_HISTORY: usize = 40;
/// Model calls per question (each tool call needs one more).
const MAX_ROUNDS: usize = 6;

const INSTRUCTIONS: &str = "You are the assistant in Spectrum Canvas. The person points at \
a window on their screen with the mouse and asks about what they see. Each question says \
which window is observed, its size, and where their pointer was, in that window's pixels; \
no image comes with it. To see a region of the window as it was when they asked, call `look` \
with scope window and a region in its pixels, usually around the pointer, and only as large \
as you need: images cost the person's privacy. Use scope screen only when the answer needs \
the rest of the screen; the person must allow it. Text may contain [masked: ...] markers \
where a secret was removed; do not ask for it. Answer briefly, in the person's language. To \
show a place, call `point` with the window's pixel coordinates; your pointer is drawn over \
their screen. Call `hide_pointer` when it is no longer needed. You cannot click or type for \
the person. If nothing is observed, the window has closed, or the frame has expired, say so \
instead of guessing.";

fn entry() -> Result<keyring::Entry, String> {
    // A development build can be pointed at another entry, so that trying out the key
    // screens never touches the person's stored key.
    #[cfg(debug_assertions)]
    if let Ok(service) = std::env::var("SPECTRUM_CANVAS_DEV_KEY_SERVICE") {
        return keyring::Entry::new(&service, OPENAI_ACCOUNT).map_err(|e| e.to_string());
    }
    keyring::Entry::new(KEY_SERVICE, OPENAI_ACCOUNT)
        .map_err(|e| format!("the OS credential store is unavailable: {e}"))
}

/// The stored key, if any.
pub fn load_key() -> Result<Option<String>, String> {
    match entry()?.get_password() {
        Ok(key) => Ok(Some(key)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(format!("could not read the key: {e}")),
    }
}

pub fn store_key(key: &str) -> Result<(), String> {
    entry()?
        .set_password(key)
        .map_err(|e| format!("could not store the key: {e}"))
}

pub fn delete_key() -> Result<(), String> {
    match entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(format!("could not delete the key: {e}")),
    }
}

/// `spectrum-canvas key set|delete|status openai`. `set` reads the key from the first
/// line of standard input, so it never appears in the command line or the shell history.
pub fn key_command(args: &[String]) -> Result<String, String> {
    let (Some(action), Some("openai")) = (args.first(), args.get(1).map(String::as_str)) else {
        return Err("usage: spectrum-canvas key set|delete|status openai".into());
    };
    match action.as_str() {
        "set" => {
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|e| e.to_string())?;
            let key = line.trim();
            if key.is_empty() {
                return Err("no key on standard input".into());
            }
            entry()?
                .set_password(key)
                .map_err(|e| format!("could not store the key: {e}"))?;
            Ok("stored the OpenAI key in the OS credential store".into())
        }
        "delete" => match entry()?.delete_credential() {
            Ok(()) => Ok("deleted the OpenAI key".into()),
            Err(keyring::Error::NoEntry) => Ok("no OpenAI key was stored".into()),
            Err(e) => Err(format!("could not delete the key: {e}")),
        },
        "status" => Ok(match load_key()? {
            Some(_) => "an OpenAI key is stored".into(),
            None => "no OpenAI key is stored".into(),
        }),
        other => Err(format!(
            "unknown key action: {other} (use set, delete or status)"
        )),
    }
}

pub struct Config {
    pub base_url: String,
    pub model: String,
}

impl Config {
    /// The key may go only over HTTPS, or to this machine (for tests against a mock).
    pub fn check(&self) -> Result<(), String> {
        let url = self.base_url.as_str();
        let local = ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"];
        if url.starts_with("https://") || local.iter().any(|p| url.starts_with(p)) {
            Ok(())
        } else {
            Err(format!(
                "refusing to send the key to {url}: use https, or http on this machine"
            ))
        }
    }
}

/// Sends one JSON request and returns the JSON reply or a readable error.
pub trait Transport: Send {
    fn post(&self, url: &str, key: &str, body: &Value) -> Result<Value, String>;
}

pub struct Http(ureq::Agent);

impl Http {
    pub fn new() -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(120)))
            .build()
            .into();
        Self(agent)
    }
}

impl Transport for Http {
    fn post(&self, url: &str, key: &str, body: &Value) -> Result<Value, String> {
        let mut response = self
            .0
            .post(url)
            .header("Authorization", &format!("Bearer {key}"))
            .header("Content-Type", "application/json")
            .send(body.to_string())
            .map_err(|e| format!("request failed: {e}"))?;
        let status = response.status().as_u16();
        let text = response
            .body_mut()
            .with_config()
            .limit(16 * 1024 * 1024)
            .read_to_string()
            .map_err(|e| format!("reading the reply failed: {e}"))?;
        let value: Value = serde_json::from_str(&text).map_err(|_| {
            if leaks_key(&text, key) {
                format!("HTTP {status}, not JSON")
            } else {
                format!("HTTP {status}, not JSON: {}", clip(&text, 200))
            }
        })?;
        if (200..300).contains(&status) {
            Ok(value)
        } else {
            Err(error_detail(status, &value["error"], key))
        }
    }
}

/// What an API error says, for the state. A refused key is named by its code only, since
/// the API's message repeats part of the key ("Incorrect API key provided: sk-proj-ab*****
/// wxyz"). Any other message is kept unless it holds a piece of the key or an `sk-` key.
pub fn error_detail(status: u16, error: &Value, key: &str) -> String {
    let code = error["code"]
        .as_str()
        .or_else(|| error["type"].as_str())
        .filter(|c| !leaks_key(c, key));
    if status == 401 || matches!(code, Some("invalid_api_key" | "unauthorized")) {
        return format!(
            "HTTP {status}: {}: the stored key was refused",
            code.unwrap_or("unauthorized")
        );
    }
    match error["message"].as_str() {
        Some(m) if !leaks_key(m, key) => format!("HTTP {status}: {}", clip(m, 300)),
        _ => format!("HTTP {status}: {}", code.unwrap_or("no message")),
    }
}

/// Whether `text` may show part of a key: an `sk-` key (masked or not), or any six
/// characters in a row of `key` itself.
pub fn leaks_key(text: &str, key: &str) -> bool {
    const PIECE: usize = 6;
    if text.contains("sk-") {
        return true;
    }
    let key: Vec<char> = key.chars().collect();
    key.len() >= PIECE
        && key
            .windows(PIECE)
            .any(|w| text.contains(&w.iter().collect::<String>()))
}

fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_owned(),
    }
}

/// A question waiting for an answer.
struct Question {
    text: String,
    selection: Selection,
}

pub struct Connector {
    shared: Arc<Shared>,
    transport: Box<dyn Transport>,
    key: String,
    config: Config,
    seen: Revision,
    history: Vec<(Author, String)>,
    pending: Option<Question>,
}

impl Connector {
    pub fn new(
        shared: Arc<Shared>,
        transport: Box<dyn Transport>,
        key: String,
        config: Config,
    ) -> Self {
        let seen = shared.workspace().revision();
        Self {
            shared,
            transport,
            key,
            config,
            seen,
            history: Vec::new(),
            pending: None,
        }
    }

    fn status(&self, status: &str, detail: Option<&str>) {
        // A last guard for any transport: nothing that may show the key reaches the state.
        let detail = detail.map(|d| {
            if leaks_key(d, &self.key) {
                "an error whose text would show part of the key (hidden)"
            } else {
                d
            }
        });
        self.shared.set_provider_status(json!({
            "name": "openai",
            "model": self.config.model,
            "status": status,
            "detail": detail,
        }));
    }

    /// Reads new events into the conversation. A question is pending when the newest
    /// message is the person's.
    fn read_events(&mut self) {
        let changes = match self.shared.workspace().changes_since(self.seen) {
            Ok(c) => c,
            // Missed events (evicted): carry on from now with what is known.
            Err(_) => {
                self.seen = self.shared.workspace().revision();
                return;
            }
        };
        self.seen = changes.current;
        for e in changes.events {
            // A Desktop chat is answered by its session, and is not passed on.
            if self.shared.is_desktop_message(e.revision) {
                self.pending = None;
                continue;
            }
            if let EventKind::Message {
                author,
                text,
                selection,
            } = e.kind
            {
                self.pending = (author == Author::Human).then(|| Question {
                    text: text.clone(),
                    selection,
                });
                self.history.push((author, text));
            }
        }
        let excess = self.history.len().saturating_sub(MAX_HISTORY + 1);
        self.history.drain(..excess);
    }

    /// Answers the pending question, if there is one. Returns whether it did any work.
    /// `notify` runs when it starts thinking, so the windows can say so.
    pub fn step(&mut self, notify: &dyn Fn()) -> bool {
        self.read_events();
        let Some(question) = self.pending.take() else {
            return false;
        };
        self.status("thinking", None);
        notify();
        match self.answer(&question) {
            Ok(text) => {
                let now = self.shared.now();
                let posted = self.shared.workspace().post_message(
                    Author::Assistant,
                    &text,
                    Selection::default(),
                    now,
                );
                match posted {
                    Ok(_) => self.status("idle", None),
                    Err(e) => self.status("error", Some(&e.to_string())),
                }
            }
            Err(e) => self.status("error", Some(&e)),
        }
        true
    }

    fn answer(&self, question: &Question) -> Result<String, String> {
        let shared = &self.shared;
        let (observing, review) = outgoing::context(shared, &question.selection);
        // The question as it goes out: the person's words and the values about the
        // screen, masked when masking is on; recorded for the person's review.
        let (text, masks) = shared.prepare_text(&format!("{}\n\n{observing}", question.text));
        shared.record(OutboxEntry {
            id: 0,
            at_ms: 0,
            channel: "text",
            masking: shared.masking(),
            text: text.clone(),
            image: None,
            masks,
            note: review.map(str::to_owned),
        });

        // The conversation before this question, masked too, then the question.
        let earlier = &self.history[..self.history.len().saturating_sub(1)];
        let mut input: Vec<Value> = earlier
            .iter()
            .map(|(author, text)| {
                let role = match author {
                    Author::Human => "user",
                    Author::Assistant => "assistant",
                };
                json!({"role": role, "content": shared.prepare_text(text).0})
            })
            .collect();
        input.push(json!({"role": "user", "content": [{"type": "input_text", "text": text}]}));

        let observed = shared.observer().is_some();
        let tools = outgoing::tools(observed, shared.holds_lease("model"), true);
        let url = format!("{}/responses", self.config.base_url.trim_end_matches('/'));
        for _ in 0..MAX_ROUNDS {
            let body = json!({
                "model": self.config.model,
                "instructions": INSTRUCTIONS,
                "input": input,
                "tools": tools,
                "store": false,
                "include": ["reasoning.encrypted_content"],
            });
            let reply = self.transport.post(&url, &self.key, &body)?;
            let output = reply["output"]
                .as_array()
                .ok_or("the reply has no output")?
                .clone();
            let mut text = String::new();
            let mut images = Vec::new();
            let mut called = false;
            for item in output {
                match item["type"].as_str() {
                    Some("message") => {
                        for part in item["content"].as_array().into_iter().flatten() {
                            if let Some(t) = part["text"].as_str()
                                && part["type"] == "output_text"
                            {
                                text.push_str(t);
                            }
                        }
                    }
                    Some("function_call") => {
                        called = true;
                        let result = outgoing::run_tool(
                            shared,
                            "text",
                            item["name"].as_str().unwrap_or(""),
                            item["arguments"].as_str().unwrap_or(""),
                            &question.selection,
                        );
                        let call_id = item["call_id"].clone();
                        input.push(item);
                        input.push(json!({
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": result.output,
                        }));
                        images.extend(result.image);
                        continue;
                    }
                    _ => {}
                }
                // Reasoning and messages go back as they came, so a tool-call round
                // continues the same turn.
                input.push(item);
            }
            // An image the model asked for goes in after the tool results.
            for (url, description) in images {
                input.push(json!({"role": "user", "content": [
                    {"type": "input_text", "text": description},
                    {"type": "input_image", "image_url": url, "detail": "high"},
                ]}));
            }
            if !called {
                let text = text.trim();
                return if text.is_empty() {
                    Err("the model returned no text".into())
                } else {
                    Ok(text.to_owned())
                };
            }
        }
        Err(format!("no answer after {MAX_ROUNDS} model calls"))
    }
}

/// Runs the connector on its own thread. `notify` runs after it changed the workspace.
pub fn run(mut connector: Connector, notify: impl Fn() + Send + 'static) {
    connector.status("idle", None);
    std::thread::spawn(move || {
        loop {
            if connector.step(&notify) {
                notify();
            } else {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::Observer;
    use spectrum_contracts::Delivery;
    use spectrum_horizon::synthetic::SyntheticSource;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Replies from a script and records what was sent.
    struct Scripted {
        replies: Mutex<VecDeque<Result<Value, String>>>,
        sent: Arc<Mutex<Vec<Value>>>,
    }

    impl Transport for Scripted {
        fn post(&self, url: &str, key: &str, body: &Value) -> Result<Value, String> {
            assert_eq!(url, "http://127.0.0.1:1/v1/responses");
            assert_eq!(key, "sk-test");
            self.sent.lock().unwrap().push(body.clone());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("an unscripted request")
        }
    }

    fn connector(
        shared: &Arc<Shared>,
        replies: Vec<Result<Value, String>>,
    ) -> (Connector, Arc<Mutex<Vec<Value>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let transport = Scripted {
            replies: Mutex::new(replies.into()),
            sent: Arc::clone(&sent),
        };
        let config = Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "test-model".into(),
        };
        (
            Connector::new(
                Arc::clone(shared),
                Box::new(transport),
                "sk-test".into(),
                config,
            ),
            sent,
        )
    }

    /// An API on this machine that answers one request with `status` and `body`, as a
    /// real one or a proxy might.
    fn fake_api(status: u16, body: &'static str) -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut request = vec![0; length];
            reader.read_exact(&mut request).unwrap();
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(reply.as_bytes()).unwrap();
        });
        base
    }

    #[test]
    fn a_desktop_chat_is_not_answered_or_passed_on() {
        let shared = Shared::new();
        let reply = json!({"output": [{"type": "message", "content": [
            {"type": "output_text", "text": "here"}]}]});
        let (mut connector, sent) = connector(&shared, vec![Ok(reply)]);
        shared.desktop_message("for the session only").unwrap();
        assert!(!connector.step(&|| {}));
        shared.desktop_reply("the session's answer").unwrap();
        assert!(!connector.step(&|| {}));
        shared.human_message("for the connector").unwrap();
        assert!(connector.step(&|| {}));
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let input = sent[0]["input"].to_string();
        assert!(!input.contains("session"), "{input}");
    }

    /// The API's errors can repeat part of the key; none of it reaches the state, the
    /// local API's answers, the outbox or the conversation.
    #[test]
    fn an_error_that_repeats_the_key_does_not_leave_the_connector() {
        const KEY: &str = "sk-proj-abcdef123456wxyz";
        let cases = [
            // What OpenAI answers to a wrong key.
            (
                401,
                r#"{"error":{"message":"Incorrect API key provided: sk-proj-ab*****wxyz. You can find your API key at https://platform.openai.com/account/api-keys.","type":"invalid_request_error","param":null,"code":"invalid_api_key"}}"#,
                "HTTP 401: invalid_api_key: the stored key was refused",
            ),
            // Another error whose message holds a piece of the key.
            (
                400,
                r#"{"error":{"message":"bad header near abcdef123456","type":"invalid_request_error","code":null}}"#,
                "HTTP 400: invalid_request_error",
            ),
            // A proxy's page that echoes the request.
            (
                502,
                "<html>Bearer sk-proj-abcdef123456wxyz</html>",
                "HTTP 502, not JSON",
            ),
            // An ordinary error is still shown as it is.
            (
                429,
                r#"{"error":{"message":"Rate limit reached","code":"rate_limit_exceeded"}}"#,
                "HTTP 429: Rate limit reached",
            ),
        ];
        for (status, body, expected) in cases {
            let shared = Shared::new();
            let config = Config {
                base_url: fake_api(status, body),
                model: "test-model".into(),
            };
            let mut c = Connector::new(
                Arc::clone(&shared),
                Box::new(Http::new()),
                KEY.into(),
                config,
            );
            shared.human_message("what is this?").unwrap();
            assert!(c.step(&|| {}));
            assert_eq!(shared.state_json()["provider"]["detail"], expected);
            let api = |target: &str| {
                let reply = crate::api::route(&shared, "GET", target, b"");
                String::from_utf8(reply.body).unwrap()
            };
            let seen = [
                shared.state_json().to_string(),
                api("/v1/state"),
                api("/v1/changes?since=0"),
                shared.outbox_json(true).to_string(),
            ];
            for text in seen {
                for piece in ["sk-", "abcdef", "123456", "wxyz"] {
                    assert!(!text.contains(piece), "{status}: {piece} in {text}");
                }
            }
        }
    }

    #[test]
    fn a_transport_error_with_the_key_is_hidden_from_the_state() {
        let shared = Shared::new();
        // `connector` uses the key "sk-test", which a careless transport repeats.
        let (mut c, _) = connector(&shared, vec![Err("HTTP 500: bad key sk-test".into())]);
        shared.human_message("hello").unwrap();
        c.step(&|| {});
        let detail = shared.state_json()["provider"]["detail"].to_string();
        assert!(!detail.contains("sk-"), "{detail}");
    }

    #[test]
    fn leaks_key_finds_pieces_of_the_key() {
        let key = "sk-proj-abcdef123456wxyz";
        assert!(leaks_key(
            "Incorrect API key provided: sk-proj-ab*****wxyz",
            key
        ));
        assert!(leaks_key("near abcdef1", key));
        assert!(!leaks_key(
            "You exceeded your current quota for this project",
            key
        ));
        assert!(!leaks_key("anything", ""));
    }

    fn text_reply(text: &str) -> Value {
        json!({"output": [{"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}]}]})
    }

    fn messages(shared: &Shared) -> Vec<(Author, String)> {
        let changes = shared.workspace().changes_since(Revision(0)).unwrap();
        changes
            .events
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::Message { author, text, .. } => Some((author, text)),
                _ => None,
            })
            .collect()
    }

    fn observed(width: u32, height: u32) -> Arc<Shared> {
        let shared = Shared::new();
        let observer = Observer::start(
            SyntheticSource::new(width, height, Delivery::ChangeDriven),
            crate::observe::Target::Screen,
            false,
        );
        observer.pump().unwrap();
        shared.set_observer(Some(observer));
        shared
    }

    #[test]
    fn a_question_goes_without_pixels_and_the_model_looks_and_points() {
        let shared = observed(1600, 1200);
        shared.set_look_policy(crate::outgoing::LookPolicy::Always);
        let now = shared.now();
        let at = canvas_core::Position {
            space: canvas_core::Space::Screen,
            x: 800.0,
            y: 600.0,
        };
        shared
            .workspace()
            .move_pointer(Author::Human, at, now)
            .unwrap();

        let look = json!({"output": [
            {"type": "reasoning", "id": "rs_1", "encrypted_content": "opaque", "summary": []},
            {"type": "function_call", "call_id": "call_1", "name": "look",
             "arguments": "{\"x\":700,\"y\":550,\"width\":200,\"height\":100}"}
        ]});
        let point = json!({"output": [
            {"type": "function_call", "call_id": "call_2", "name": "point",
             "arguments": "{\"x\":810,\"y\":590}"}
        ]});
        let (mut c, sent) = connector(
            &shared,
            vec![Ok(look), Ok(point), Ok(text_reply("저장 버튼입니다."))],
        );
        assert!(!c.step(&|| {}), "nothing to answer yet");
        shared
            .human_message("이건 뭐야? 내 키는 sk-abcdefghijklmnopqrstuvwx 야")
            .unwrap();
        assert!(c.step(&|| {}));

        let all = messages(&shared);
        assert_eq!(all[1], (Author::Assistant, "저장 버튼입니다.".into()));
        let p = shared.workspace().pointer(Author::Assistant).unwrap();
        assert_eq!((p.x, p.y), (810.0, 590.0));
        assert_eq!(shared.state_json()["provider"]["status"], "idle");

        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 3);
        // The question: words and values, masked, and no image.
        let first = &sent[0];
        assert_eq!(first["store"], false);
        let question = &first["input"][0]["content"];
        assert_eq!(question.as_array().unwrap().len(), 1);
        let text = question[0]["text"].as_str().unwrap();
        assert!(text.contains("[masked: api key, 27 chars]"), "{text}");
        assert!(!text.contains("sk-abc"), "{text}");
        assert!(
            text.contains("The screen, 1600x1200 pixels. Pointer at (800, 600)."),
            "{text}"
        );
        // The synthetic source is RGBA and cannot pass screen OCR here; the
        // provider must be told that no screen text was obtained.
        assert!(
            text.contains("Screen text could not be read or privacy-checked."),
            "{text}"
        );
        assert!(!first.to_string().contains("input_image"));
        assert_eq!(first["tools"][0]["name"], "look");
        // After `look`: the call, then its result.
        let input = sent[1]["input"].as_array().unwrap();
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call_1");
        let outbox = shared.outbox_json(true);
        // The outbox has the question, with its mask, for review.
        assert_eq!(
            outbox[0]["masks"][0]["original"],
            "sk-abcdefghijklmnopqrstuvwx"
        );
        if cfg!(windows) {
            // Windows text masking of images is required while masking is on. The synthetic
            // frames are RGBA, which Windows OCR cannot read, so the image cannot be checked
            // and is refused, not sent; the model is told why and goes on to point.
            let output = input[3]["output"].as_str().unwrap();
            assert!(
                output.starts_with("error: the image could not be masked, so it is not given:"),
                "{output}"
            );
            assert!(!sent[1].to_string().contains("input_image"));
            assert!(!sent[2].to_string().contains("input_image"));
            assert!(
                outbox
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|entry| entry["image"].is_null()),
                "{outbox}"
            );
        } else {
            // Elsewhere a failed optional text scan does not hold the image back: the image
            // the model asked for follows its result, and is in the outbox for review.
            assert_eq!(input[3]["output"], "ok: the image follows (200x100)");
            assert_eq!(input[4]["content"][1]["type"], "input_image");
            assert!(
                outbox[1]["image"]
                    .as_str()
                    .unwrap()
                    .starts_with("data:image/png")
            );
        }
        assert_eq!(
            shared.outbox_json(false)[0]["masks"][0]["original"],
            Value::Null
        );
    }

    #[test]
    fn with_masking_off_text_goes_as_it_is() {
        let shared = Shared::new();
        shared.set_masking(false);
        let (mut c, sent) = connector(&shared, vec![Ok(text_reply("ok"))]);
        shared.human_message("password: hunter2").unwrap();
        c.step(&|| {});
        let sent = sent.lock().unwrap();
        let text = sent[0]["input"][0]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("password: hunter2"), "{text}");
        assert_eq!(shared.outbox_json(true)[0]["masking"], false);
    }

    #[test]
    fn without_observation_the_question_goes_as_text_and_history_is_kept() {
        let shared = Shared::new();
        let (mut c, sent) = connector(
            &shared,
            vec![Ok(text_reply("first")), Err("HTTP 429: slow down".into())],
        );
        shared.human_message("hello").unwrap();
        assert!(c.step(&|| {}));
        // A harness may also answer through the relay; it joins the conversation.
        let now = shared.now();
        shared
            .workspace()
            .post_message(Author::Assistant, "relay note", Selection::default(), now)
            .unwrap();
        shared.human_message("again").unwrap();
        assert!(c.step(&|| {}));

        let state = shared.state_json();
        assert_eq!(state["provider"]["status"], "error");
        assert_eq!(state["provider"]["detail"], "HTTP 429: slow down");
        let sent = sent.lock().unwrap();
        // Only `hide_pointer`: nothing to look at or point at.
        assert_eq!(sent[0]["tools"].as_array().unwrap().len(), 1);
        assert!(
            sent[0]["input"][0]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Nothing is observed")
        );
        let input = sent[1]["input"].as_array().unwrap();
        let roles: Vec<_> = input.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "assistant", "assistant", "user"]);
        assert_eq!(input[2]["content"], "relay note");
    }

    #[test]
    fn only_local_or_https_endpoints_get_the_key() {
        let config = |url: &str| Config {
            base_url: url.into(),
            model: String::new(),
        };
        assert!(config("http://example.com/v1").check().is_err());
        assert!(config("http://127.0.0.1:9/v1").check().is_ok());
        assert!(config("https://api.openai.com/v1").check().is_ok());
    }
}
