//! Voice through the OpenAI Realtime API: the protocol and the push-to-talk state
//! machine (step 6a). See docs/phase2-canvas-design.md, "Voice design (step 6)".
//!
//! The person holds a key and speaks. The question is pinned to the frame on screen when
//! speaking began, and it carries the pointer trail over the utterance as values, not
//! pixels (see `outgoing`); the model asks for pixels with `look`. The answer is
//! played as it streams in, and the model can point with the same tools as the text
//! connector. Both sides are posted to the workspace as transcripts, so voice and typing
//! share one conversation.
//!
//! This module only turns presses, audio and server events into client events and
//! workspace changes. The WebSocket, the microphone, the speaker and the push-to-talk
//! shortcut are connected in `realtime` and `audio` (step 6b), behind `Socket` and
//! `AudioOut`. Event names follow OpenAI's published Realtime reference and have not been
//! checked against a live session yet (step 6c).

use std::sync::Arc;

use canvas_core::{Author, EventKind, MonotonicNanos, Revision, Selection};
use serde_json::{Value, json};

use crate::api::Shared;
use crate::outgoing::{self, OutboxEntry};
use crate::provider::leaks_key;

/// The realtime model, announced by OpenAI with image input. Configurable.
pub const DEFAULT_MODEL: &str = "gpt-realtime";
pub const DEFAULT_VOICE: &str = "marin";
/// The model that transcribes the person's speech, so it can be posted as text.
const TRANSCRIPTION_MODEL: &str = "gpt-4o-mini-transcribe";
/// Earlier messages given to a new session as context.
const SEED_MESSAGES: usize = 20;
/// Audio is 16-bit PCM, mono, at this rate, both ways.
pub const SAMPLE_RATE: u32 = 24_000;

const INSTRUCTIONS: &str = "You are the assistant in Spectrum Canvas, speaking with the \
person. They hold a key, point at a window on their screen with the mouse and ask about what \
they see. With each question comes which window is observed, its size, and where their \
pointer was while they spoke, in that window's pixels; no image comes with it. To see a \
region of the window as it was when they began speaking, call `look` with scope window and a \
region in its pixels, usually around the pointer, and only as large as you need: images cost \
the person's privacy. Use scope screen only when the answer needs the rest of the screen; the \
person must allow it. Text may contain [masked: ...] markers where a secret was removed; do \
not ask for it. Answer briefly and naturally, in the person's language. To show a place, call \
`point` with the window's pixel coordinates; your pointer is drawn over their screen. You \
cannot click or type for the person. If nothing is observed, the window has closed, or the \
frame has expired, say so instead of guessing.";

/// Sends client events to the Realtime API.
pub trait Socket: Send {
    fn send(&mut self, event: &Value) -> Result<(), String>;
}

/// Plays the answer. `stop` drops whatever is queued (barge-in).
pub trait AudioOut: Send {
    fn play(&mut self, samples: &[i16]);
    fn stop(&mut self);
}

pub struct Config {
    pub model: String,
    pub voice: String,
    /// The push-to-talk shortcut, as the person gave it (for the status only).
    pub shortcut: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Recording,
    Answering,
}

/// What is known about the utterance being answered.
#[derive(Default)]
struct Turn {
    selection: Selection,
    /// The selection the question was sent with, for the tools (`selection` is moved
    /// into the person's message when it is posted).
    pinned: Selection,
    /// The item the committed audio became, so a late transcript of an earlier,
    /// interrupted utterance is not taken for this one.
    audio_item: Option<String>,
    /// The person's transcript, once posted (or given up on).
    human_posted: bool,
    /// The answer's transcript so far.
    answer: String,
    /// The answer is complete and waits for the person's transcript to be posted first.
    answer_done: bool,
    /// Tool results sent during this response: another response is needed after it.
    tool_outputs: usize,
}

pub struct Voice {
    shared: Arc<Shared>,
    socket: Box<dyn Socket>,
    out: Box<dyn AudioOut>,
    config: Config,
    state: State,
    configured: bool,
    started: MonotonicNanos,
    turn: Option<Turn>,
    /// Audio chunks sent for the current utterance.
    chunks: usize,
    /// The last `error` event's text, kept for when the server then closes.
    last_error: Option<String>,
    /// The stored key, only to keep any piece of it out of the status.
    key: String,
}

impl Voice {
    pub fn new(
        shared: Arc<Shared>,
        socket: Box<dyn Socket>,
        out: Box<dyn AudioOut>,
        config: Config,
        key: String,
    ) -> Self {
        Self {
            shared,
            socket,
            out,
            config,
            state: State::Idle,
            configured: false,
            started: MonotonicNanos(0),
            turn: None,
            chunks: 0,
            last_error: None,
            key,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    fn status(&self, status: &str, detail: Option<&str>) {
        // A last guard for any source: nothing that may show the key reaches the state.
        let detail = detail.map(|d| {
            if leaks_key(d, &self.key) {
                "an error whose text would show part of the key (hidden)"
            } else {
                d
            }
        });
        self.shared.set_voice_status(json!({
            "name": "openai-realtime",
            "model": self.config.model,
            "voice": self.config.voice,
            "shortcut": self.config.shortcut,
            "status": status,
            "detail": detail,
        }));
    }

    fn send(&mut self, event: Value) -> Result<(), String> {
        let sent = self.socket.send(&event);
        if let Err(e) = &sent {
            self.status("error", Some(e));
        }
        sent
    }

    /// The session's configuration, and the conversation so far as context. Sent once,
    /// before the first utterance.
    fn configure(&mut self) -> Result<(), String> {
        let observing = self.shared.observer().is_some();
        let tools = outgoing::tools(observing, self.shared.holds_lease("model"), false);
        self.send(json!({
            "type": "session.update",
            "session": {
                "type": "realtime",
                "instructions": INSTRUCTIONS,
                "output_modalities": ["audio"],
                "audio": {
                    "input": {
                        "format": {"type": "audio/pcm", "rate": SAMPLE_RATE},
                        "transcription": {"model": TRANSCRIPTION_MODEL},
                        // The key decides the turn, not the server.
                        "turn_detection": null,
                    },
                    "output": {
                        "format": {"type": "audio/pcm", "rate": SAMPLE_RATE},
                        "voice": self.config.voice,
                    },
                },
                "tools": tools,
            },
        }))?;
        if let Some(text) = self.earlier_conversation() {
            let text = self.prepared(&text, None);
            self.send(json!({
                "type": "conversation.item.create",
                "item": {"type": "message", "role": "user",
                         "content": [{"type": "input_text", "text": text}]},
            }))?;
        }
        self.configured = true;
        Ok(())
    }

    /// Text as it may be sent (masked when masking is on), recorded for the person's
    /// review, with what the review should say about it.
    fn prepared(&self, text: &str, review: Option<&str>) -> String {
        let (text, masks) = self.shared.prepare_text(text);
        self.shared.record(OutboxEntry {
            id: 0,
            at_ms: 0,
            channel: "voice",
            masking: self.shared.masking(),
            text: text.clone(),
            image: None,
            masks,
            note: review.map(str::to_owned),
        });
        text
    }

    /// The recent typed and spoken messages, as one note.
    fn earlier_conversation(&self) -> Option<String> {
        let changes = self.shared.workspace().changes_since(Revision(0)).ok()?;
        let lines: Vec<String> = changes
            .events
            .iter()
            .filter(|e| !self.shared.is_desktop_message(e.revision))
            .filter_map(|e| match &e.kind {
                EventKind::Message { author, text, .. } => Some(format!(
                    "{}: {text}",
                    match author {
                        Author::Human => "person",
                        Author::Assistant => "assistant",
                    }
                )),
                _ => None,
            })
            .collect();
        let recent = &lines[lines.len().saturating_sub(SEED_MESSAGES)..];
        (!recent.is_empty()).then(|| {
            format!(
                "[The conversation so far, for context; do not answer it.]\n{}",
                recent.join("\n")
            )
        })
    }

    /// The key went down: pin the moment and start listening. Interrupts an answer.
    pub fn press(&mut self) {
        if self.state == State::Recording {
            return;
        }
        self.last_error = None;
        if !self.configured && self.configure().is_err() {
            return;
        }
        if self.state == State::Answering {
            self.out.stop();
            let _ = self.send(json!({"type": "response.cancel"}));
            self.finish_turn(true);
        }
        // Anything said before is dropped, so the buffer holds this utterance only.
        if self
            .send(json!({"type": "input_audio_buffer.clear"}))
            .is_err()
        {
            return;
        }
        self.started = self.shared.now();
        let observation = self.shared.observer().and_then(|o| o.newest());
        self.turn = Some(Turn {
            selection: Selection {
                positions: Vec::new(),
                observation,
            },
            ..Turn::default()
        });
        self.chunks = 0;
        self.state = State::Recording;
        self.status("recording", None);
    }

    /// Microphone samples (mono, `SAMPLE_RATE`) while the key is held.
    pub fn audio(&mut self, samples: &[i16]) {
        if self.state != State::Recording || samples.is_empty() {
            return;
        }
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let event = json!({"type": "input_audio_buffer.append", "audio": outgoing::base64(&bytes)});
        if self.send(event).is_ok() {
            self.chunks += 1;
        }
    }

    /// The key came up: send the utterance with its values and ask for the answer.
    pub fn release(&mut self) {
        if self.state != State::Recording {
            return;
        }
        let Some(mut turn) = self.turn.take() else {
            return;
        };
        if self.chunks == 0 {
            // Nothing was said: no question.
            self.state = State::Idle;
            self.status("idle", None);
            return;
        }
        let now = self.shared.now();
        let trail = {
            let ws = self.shared.workspace();
            let mut trail = ws.pointer_trail(Author::Human, self.started, now);
            if trail.is_empty()
                && let Some(p) = ws.pointer(Author::Human)
            {
                trail.push((now, p));
            }
            trail
        };
        turn.selection.positions = trail;
        let (note, review) = outgoing::context(&self.shared, &turn.selection);
        let context = self.prepared(&note, review);
        let content = vec![json!({"type": "input_text", "text": context})];
        turn.pinned = turn.selection.clone();
        self.turn = Some(turn);
        let sent = self
            .send(json!({"type": "input_audio_buffer.commit"}))
            .and_then(|()| {
                self.send(json!({
                    "type": "conversation.item.create",
                    "item": {"type": "message", "role": "user", "content": content},
                }))
            })
            .and_then(|()| self.send(json!({"type": "response.create"})));
        if sent.is_err() {
            self.turn = None;
            self.state = State::Idle;
            return;
        }
        self.state = State::Answering;
        self.status("answering", None);
    }

    /// One server event. Returns whether the workspace changed.
    pub fn on_event(&mut self, event: &Value) -> bool {
        let before = self.shared.workspace().revision();
        match event["type"].as_str().unwrap_or("") {
            "response.output_audio.delta" => {
                if self.state == State::Answering
                    && let Some(samples) = event["delta"].as_str().and_then(decode_pcm)
                {
                    self.out.play(&samples);
                }
            }
            "response.output_audio_transcript.delta" => {
                if self.state == State::Answering
                    && let (Some(turn), Some(d)) = (&mut self.turn, event["delta"].as_str())
                {
                    turn.answer.push_str(d);
                }
            }
            "input_audio_buffer.committed" => {
                if self.state == State::Answering
                    && let Some(turn) = &mut self.turn
                    && turn.audio_item.is_none()
                {
                    turn.audio_item = event["item_id"].as_str().map(str::to_owned);
                }
            }
            "conversation.item.input_audio_transcription.completed" => {
                if self.is_this_utterance(event) {
                    let text = event["transcript"].as_str().unwrap_or("").to_owned();
                    self.post_human(&text);
                }
            }
            "conversation.item.input_audio_transcription.failed" => {
                if self.is_this_utterance(event) {
                    self.post_human("");
                }
            }
            "response.function_call_arguments.done" => {
                let pinned = self
                    .turn
                    .as_ref()
                    .map(|t| t.pinned.clone())
                    .unwrap_or_default();
                let result = outgoing::run_tool(
                    &self.shared,
                    "voice",
                    event["name"].as_str().unwrap_or(""),
                    event["arguments"].as_str().unwrap_or(""),
                    &pinned,
                );
                let call_id = event["call_id"].clone();
                if let Some(turn) = &mut self.turn {
                    turn.tool_outputs += 1;
                }
                let _ = self.send(json!({
                    "type": "conversation.item.create",
                    "item": {"type": "function_call_output", "call_id": call_id, "output": result.output},
                }));
                // An image the model asked for goes in after the tool result.
                if let Some((url, description)) = result.image {
                    let _ = self.send(json!({
                        "type": "conversation.item.create",
                        "item": {"type": "message", "role": "user", "content": [
                            {"type": "input_text", "text": description},
                            {"type": "input_image", "image_url": url},
                        ]},
                    }));
                }
            }
            "response.done" => self.response_done(event),
            "error" => {
                let detail = error_detail(&event["error"], &self.key);
                self.status("error", Some(&detail));
                self.last_error = Some(detail);
            }
            _ => {}
        }
        self.shared.workspace().revision() != before
    }

    /// The microphone or the connection failed (`error`), or the session was closed
    /// while idle. What is in progress ends: an answer is posted as far as it got, a
    /// recording is dropped. After `closed`, the next press configures a new session.
    pub fn stopped(&mut self, error: Option<&str>, closed: bool) {
        // A server that reports an error and then closes: the error is the reason.
        let kept = self.last_error.take();
        let error = if closed {
            kept.as_deref().or(error)
        } else {
            error
        };
        self.out.stop();
        if self.state == State::Answering {
            self.finish_turn(true);
        }
        self.turn = None;
        self.state = State::Idle;
        if closed {
            self.configured = false;
        }
        match error {
            Some(e) => self.status("error", Some(e)),
            None => self.status("idle", None),
        }
    }

    /// Whether a transcript event is about the utterance being answered.
    fn is_this_utterance(&self, event: &Value) -> bool {
        match (&self.turn, event["item_id"].as_str()) {
            (Some(turn), Some(id)) => turn.audio_item.as_deref().is_none_or(|own| own == id),
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    fn response_done(&mut self, event: &Value) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        if event["response"]["status"] == "cancelled" {
            return;
        }
        if turn.tool_outputs > 0 {
            // The model called tools; it answers once it has their results.
            turn.tool_outputs = 0;
            let _ = self.send(json!({"type": "response.create"}));
            return;
        }
        turn.answer_done = true;
        self.finish_turn(false);
    }

    /// Posts the person's transcript, with the selection of the utterance. An empty or
    /// failed transcript is posted as a marker, so the answer still has a question.
    fn post_human(&mut self, transcript: &str) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        if turn.human_posted {
            return;
        }
        turn.human_posted = true;
        let text = match transcript.trim() {
            "" => "(spoken; no transcript)",
            t => t,
        };
        let selection = std::mem::take(&mut turn.selection);
        let now = self.shared.now();
        let _ = self
            .shared
            .workspace()
            .post_message(Author::Human, text, selection, now);
        if turn.answer_done {
            self.finish_turn(false);
        }
    }

    /// Posts the answer's transcript once the person's is posted, and ends the turn.
    /// `interrupted`: the person spoke over it; what was said so far is posted.
    fn finish_turn(&mut self, interrupted: bool) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        if !turn.human_posted && !interrupted {
            return; // posted when the person's transcript arrives
        }
        if !turn.human_posted {
            self.post_human("");
        }
        let Some(turn) = self.turn.take() else {
            return;
        };
        let mut answer = turn.answer.trim().to_owned();
        if interrupted && !answer.is_empty() {
            answer.push_str(" …");
        }
        if !answer.is_empty() {
            let now = self.shared.now();
            let _ = self.shared.workspace().post_message(
                Author::Assistant,
                &answer,
                Selection::default(),
                now,
            );
        }
        self.state = State::Idle;
        self.status("idle", None);
    }
}

/// What an `error` event says, for the state. A refused key is named by its code only:
/// the API's message repeats part of the key. Any other text is kept unless it may show
/// part of the key (see `provider::leaks_key`).
fn error_detail(error: &Value, key: &str) -> String {
    let code = error["code"].as_str().filter(|c| !leaks_key(c, key));
    match (code, error["message"].as_str()) {
        (Some(c @ ("invalid_api_key" | "unauthorized")), _) => {
            format!("{c}: the stored key was refused")
        }
        (_, Some(m)) if !leaks_key(m, key) => m.to_owned(),
        _ => code.unwrap_or("unknown error").to_owned(),
    }
}

/// Little-endian 16-bit PCM from base64. None when it is not valid.
fn decode_pcm(text: &str) -> Option<Vec<i16>> {
    let bytes = decode_base64(text)?;
    if bytes.len() % 2 != 0 {
        return None;
    }
    Some(
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect(),
    )
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let text = text.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    for chunk in text.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= value(c)? << (18 - 6 * i);
        }
        for i in 0..chunk.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::Observer;
    use canvas_core::{Position, Space};
    use spectrum_contracts::Delivery;
    use spectrum_horizon::synthetic::SyntheticSource;
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<Value>>>);

    impl Socket for Log {
        fn send(&mut self, event: &Value) -> Result<(), String> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    impl Log {
        fn types(&self) -> Vec<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|e| e["type"].as_str().unwrap().to_owned())
                .collect()
        }
        fn take(&self) -> Vec<Value> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    #[derive(Clone, Default)]
    struct Speaker(Arc<Mutex<(Vec<i16>, usize)>>);

    impl AudioOut for Speaker {
        fn play(&mut self, samples: &[i16]) {
            self.0.lock().unwrap().0.extend_from_slice(samples);
        }
        fn stop(&mut self) {
            self.0.lock().unwrap().1 += 1;
        }
    }

    fn voice(shared: &Arc<Shared>) -> (Voice, Log, Speaker) {
        let (log, speaker) = (Log::default(), Speaker::default());
        let config = Config {
            model: DEFAULT_MODEL.into(),
            voice: DEFAULT_VOICE.into(),
            shortcut: "ctrl+alt+space".into(),
        };
        let v = Voice::new(
            Arc::clone(shared),
            Box::new(log.clone()),
            Box::new(speaker.clone()),
            config,
            "test-key-123456".into(),
        );
        (v, log, speaker)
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

    fn point_human(shared: &Shared, x: f64, y: f64) {
        let now = shared.now();
        shared
            .workspace()
            .move_pointer(
                Author::Human,
                Position {
                    space: Space::Screen,
                    x,
                    y,
                },
                now,
            )
            .unwrap();
    }

    fn messages(shared: &Shared) -> Vec<(Author, String)> {
        shared
            .workspace()
            .changes_since(Revision(0))
            .unwrap()
            .events
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::Message { author, text, .. } => Some((author, text)),
                _ => None,
            })
            .collect()
    }

    fn pcm_event(kind: &str, samples: &[i16]) -> Value {
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        json!({"type": kind, "delta": outgoing::base64(&bytes)})
    }

    #[test]
    fn a_spoken_question_goes_without_pixels_and_is_answered() {
        let shared = observed(1600, 1200);
        shared.set_look_policy(outgoing::LookPolicy::Always);
        // The synthetic frames are RGBA, which Windows OCR cannot read, so with masking on
        // `look` is refused there (correctly: the image cannot be checked). This test is
        // about the voice protocol; masking of `look` images is tested in `outgoing`.
        shared.set_masking(false);
        let (mut v, log, speaker) = voice(&shared);
        point_human(&shared, 800.0, 600.0);

        v.press();
        assert_eq!(v.state(), State::Recording);
        point_human(&shared, 1000.0, 600.0);
        v.audio(&[1, -2, 3]);
        v.audio(&[]);
        v.release();
        assert_eq!(v.state(), State::Answering);

        let sent = log.take();
        let types: Vec<_> = sent.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(
            types,
            [
                "session.update",
                "input_audio_buffer.clear",
                "input_audio_buffer.append",
                "input_audio_buffer.commit",
                "conversation.item.create",
                "response.create"
            ]
        );
        let session = &sent[0]["session"];
        assert_eq!(session["audio"]["input"]["turn_detection"], Value::Null);
        assert_eq!(session["audio"]["output"]["voice"], "marin");
        assert_eq!(session["tools"][0]["name"], "look");
        assert_eq!(session["tools"][1]["name"], "point");
        assert!(session["tools"][0].get("strict").is_none());
        // 1, -2, 3 as little-endian 16-bit PCM.
        assert_eq!(
            sent[2]["audio"],
            outgoing::base64(&[1, 0, 0xfe, 0xff, 3, 0])
        );
        // Values only: the trail over the utterance in screen pixels, no image.
        let content = &sent[4]["item"]["content"];
        assert_eq!(content.as_array().unwrap().len(), 1);
        let text = content[0]["text"].as_str().unwrap();
        assert!(text.contains("The screen, 1600x1200"), "{text}");
        assert!(text.contains("(1000, 600)"), "{text}");
        assert_eq!(shared.outbox_json(false)[0]["channel"], "voice");

        // The answer: audio is played, the model points, and both transcripts are
        // posted, the person's first even when it arrives last.
        v.on_event(&pcm_event("response.output_audio.delta", &[7, 8]));
        v.on_event(&json!({"type": "response.output_audio_transcript.delta", "delta": "저건 "}));
        v.on_event(&json!({"type": "response.function_call_arguments.done",
            "call_id": "c0", "name": "look",
            "arguments": "{\"x\":900,\"y\":550,\"width\":200,\"height\":100}"}));
        let changed = v.on_event(&json!({"type": "response.function_call_arguments.done",
            "call_id": "c1", "name": "point", "arguments": "{\"x\":1000,\"y\":600}"}));
        assert!(changed);
        let p = shared.workspace().pointer(Author::Assistant).unwrap();
        assert_eq!((p.x, p.y), (1000.0, 600.0));
        v.on_event(&json!({"type": "response.done", "response": {"status": "completed"}}));
        // The look result, the image after it, the point result, then another response.
        let sent = log.take();
        assert_eq!(sent[0]["item"]["output"], "ok: the image follows (200x100)");
        assert_eq!(sent[1]["item"]["content"][1]["type"], "input_image");
        assert_eq!(
            sent[2]["item"],
            json!({"type": "function_call_output", "call_id": "c1", "output": "ok"})
        );
        assert_eq!(sent[3]["type"], "response.create");
        v.on_event(
            &json!({"type": "response.output_audio_transcript.delta", "delta": "저장 버튼입니다."}),
        );
        v.on_event(&json!({"type": "response.done", "response": {"status": "completed"}}));
        assert_eq!(
            v.state(),
            State::Answering,
            "waits for the person's transcript"
        );
        assert!(messages(&shared).is_empty());
        v.on_event(
            &json!({"type": "conversation.item.input_audio_transcription.completed",
            "transcript": "이건 뭐야?"}),
        );
        assert_eq!(v.state(), State::Idle);
        assert_eq!(
            messages(&shared),
            [
                (Author::Human, "이건 뭐야?".to_owned()),
                (Author::Assistant, "저건 저장 버튼입니다.".to_owned())
            ]
        );
        assert_eq!(speaker.0.lock().unwrap().0, [7, 8]);
        // The person's message carries the frame from when they began and the trail.
        let changes = shared.workspace().changes_since(Revision(0)).unwrap();
        let selection = changes
            .events
            .iter()
            .find_map(|e| match &e.kind {
                EventKind::Message {
                    author: Author::Human,
                    selection,
                    ..
                } => Some(selection.clone()),
                _ => None,
            })
            .unwrap();
        assert!(selection.observation.is_some());
        assert_eq!(selection.positions.last().unwrap().1.x, 1000.0);
        assert_eq!(shared.state_json()["voice"]["status"], "idle");
    }

    #[test]
    fn a_look_at_an_expired_moment_is_told_so_not_replaced() {
        // The reference scenario's other branch: the frame pinned when the person began
        // speaking is gone by the time the model asks to see it.
        let shared = Shared::new();
        let observer = Observer::start(
            SyntheticSource::new(640, 480, Delivery::Polled),
            crate::observe::Target::Screen,
            false,
        );
        observer.pump().unwrap();
        shared.set_observer(Some(Arc::clone(&observer)));
        shared.set_look_policy(outgoing::LookPolicy::Always);
        shared.set_masking(false); // RGBA synthetic frames; see the test above
        let (mut v, log, _) = voice(&shared);
        point_human(&shared, 320.0, 240.0);
        v.press();
        let pinned = observer.newest().unwrap().frame;
        v.audio(&[1]);
        v.release();
        while observer.newest().unwrap().frame == pinned {
            observer.pump().unwrap();
        }
        shared.forget_past();
        log.take();

        v.on_event(&json!({"type": "response.function_call_arguments.done",
            "call_id": "c0", "name": "look",
            "arguments": "{\"x\":300,\"y\":200,\"width\":64,\"height\":64}"}));
        let sent = log.take();
        assert_eq!(sent.len(), 1, "no image follows: {sent:?}");
        let output = sent[0]["item"]["output"].as_str().unwrap();
        assert!(output.contains("has expired"), "{output}");
        v.on_event(&json!({"type": "response.done", "response": {"status": "completed"}}));
        assert_eq!(log.types(), ["response.create"]);
        v.on_event(
            &json!({"type": "conversation.item.input_audio_transcription.completed",
            "transcript": "이건 뭐야?"}),
        );
        v.on_event(&json!({"type": "response.output_audio_transcript.delta",
            "delta": "그 순간의 화면은 이미 지워졌어요."}));
        v.on_event(&json!({"type": "response.done", "response": {"status": "completed"}}));
        assert_eq!(v.state(), State::Idle);
        let all = messages(&shared);
        assert_eq!(all[0], (Author::Human, "이건 뭐야?".to_owned()));
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn pressing_during_an_answer_interrupts_it() {
        let shared = observed(64, 48);
        let (mut v, log, speaker) = voice(&shared);
        v.press();
        v.audio(&[1]);
        v.release();
        v.on_event(
            &json!({"type": "conversation.item.input_audio_transcription.completed",
            "transcript": "first"}),
        );
        v.on_event(&json!({"type": "response.output_audio_transcript.delta", "delta": "a long"}));
        log.take();

        v.press();
        assert_eq!(v.state(), State::Recording);
        assert_eq!(speaker.0.lock().unwrap().1, 1, "playback stopped");
        assert_eq!(log.types(), ["response.cancel", "input_audio_buffer.clear"]);
        assert_eq!(
            messages(&shared),
            [
                (Author::Human, "first".to_owned()),
                (Author::Assistant, "a long …".to_owned())
            ]
        );
        // Audio of the cancelled answer that still arrives is not played.
        v.on_event(&pcm_event("response.output_audio.delta", &[9]));
        v.on_event(&json!({"type": "response.output_audio_transcript.delta", "delta": " tail"}));
        v.on_event(&json!({"type": "response.done", "response": {"status": "cancelled"}}));
        assert!(speaker.0.lock().unwrap().0.is_empty());
        assert_eq!(v.state(), State::Recording);

        // The second utterance: a late transcript of the first is not taken for it.
        v.audio(&[2]);
        v.release();
        v.on_event(&json!({"type": "input_audio_buffer.committed", "item_id": "item_2"}));
        v.on_event(
            &json!({"type": "conversation.item.input_audio_transcription.completed",
            "item_id": "item_1", "transcript": "first"}),
        );
        v.on_event(
            &json!({"type": "conversation.item.input_audio_transcription.completed",
            "item_id": "item_2", "transcript": "second"}),
        );
        v.on_event(&json!({"type": "response.output_audio_transcript.delta", "delta": "ok"}));
        v.on_event(&json!({"type": "response.done", "response": {"status": "completed"}}));
        let all = messages(&shared);
        assert_eq!(
            &all[2..],
            [
                (Author::Human, "second".to_owned()),
                (Author::Assistant, "ok".to_owned())
            ]
        );
    }

    #[test]
    fn silence_is_not_a_question_and_errors_are_reported() {
        let shared = Shared::new();
        let (mut v, log, _) = voice(&shared);
        let now = shared.now();
        shared
            .workspace()
            .post_message(Author::Human, "typed earlier", Selection::default(), now)
            .unwrap();
        v.press();
        v.release();
        assert_eq!(v.state(), State::Idle);
        let sent = log.take();
        // The new session is told the conversation so far.
        assert_eq!(sent[1]["type"], "conversation.item.create");
        assert!(
            sent[1]["item"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with("person: typed earlier")
        );
        assert_eq!(sent.last().unwrap()["type"], "input_audio_buffer.clear");

        // Without an observed screen the question goes without an image or tools to use.
        v.press();
        v.audio(&[1]);
        v.release();
        let sent = log.take();
        let item = sent
            .iter()
            .find(|e| e["type"] == "conversation.item.create")
            .unwrap();
        assert_eq!(item["item"]["content"].as_array().unwrap().len(), 1);
        assert!(
            item["item"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Nothing is observed")
        );

        v.on_event(&json!({"type": "error", "error": {"message": "invalid_api_key"}}));
        assert_eq!(shared.state_json()["voice"]["detail"], "invalid_api_key");
        // The API's message for a wrong key repeats part of it; only the code is kept.
        v.on_event(
            &json!({"type": "error", "error": {"code": "invalid_api_key",
            "message": "Incorrect API key provided: sk-not-a*****-key."}}),
        );
        let detail = shared.state_json()["voice"]["detail"].to_string();
        assert!(!detail.contains("sk-"), "{detail}");
        assert!(detail.contains("invalid_api_key"), "{detail}");
        // A failed transcript still posts the question, so the answer has one.
        v.on_event(&json!({"type": "conversation.item.input_audio_transcription.failed"}));
        v.on_event(&json!({"type": "response.output_audio_transcript.delta", "delta": "Sorry?"}));
        v.on_event(&json!({"type": "response.done", "response": {"status": "completed"}}));
        let all = messages(&shared);
        assert_eq!(
            all[1],
            (Author::Human, "(spoken; no transcript)".to_owned())
        );
        assert_eq!(all[2], (Author::Assistant, "Sorry?".to_owned()));
        // Other errors keep their text unless it holds a piece of the stored key.
        v.on_event(&json!({"type": "error", "error": {"code": "bad_request",
            "message": "the header was Bearer key-123456"}}));
        let detail = shared.state_json()["voice"]["detail"].to_string();
        assert!(!detail.contains("123456"), "{detail}");
        assert!(detail.contains("bad_request"), "{detail}");
        // And whatever the source, the status itself refuses such text.
        v.stopped(Some("closed: test-key-123456"), false);
        let detail = shared.state_json()["voice"]["detail"].to_string();
        assert!(!detail.contains("123456"), "{detail}");
        assert!(detail.contains("hidden"), "{detail}");
    }

    #[test]
    fn base64_round_trip() {
        for bytes in [&b""[..], b"f", b"fo", b"foo", b"foobar", &[0, 255, 128, 7]] {
            assert_eq!(decode_base64(&outgoing::base64(bytes)).unwrap(), bytes);
        }
        assert!(decode_base64("@@@@").is_none());
        assert!(decode_pcm("AQ==").is_none(), "an odd byte count is not PCM");
    }
}
