//! The voice connector's moving parts (step 6b): the WebSocket to the Realtime API, the
//! microphone and speaker (see `audio`), and the thread that drives `voice::Voice` with
//! the push-to-talk key. See docs/phase2-canvas-design.md, "Voice design (step 6)".
//!
//! - The connection is opened on the first press and closed after 5 minutes without
//!   use, or once a session is 25 minutes old and idle, well before the API's limit. The
//!   next press opens a new session, seeded with the conversation so far.
//! - The key goes only in the handshake's `Authorization` header, over TLS or to this
//!   machine (as for text), and never into events, logs or the state.
//! - The microphone is open only between press and release. Its audio goes to the API
//!   in chunks of about 100 ms and is not kept. The speaker is open while connected.
//! - A failed device or a dropped connection ends what was in progress and shows in the
//!   state's `voice` status; the next press tries again.

use std::net::TcpStream;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::api::Shared;
use crate::audio::{Microphone, Playback, Speaker, Stream};
use crate::voice::{self, SAMPLE_RATE, State, Voice};

/// What drives the voice thread.
pub enum Input {
    /// The push-to-talk key went down.
    Press,
    /// It came up.
    Release,
    /// Microphone samples: mono, `SAMPLE_RATE`.
    Audio(Vec<i16>),
    /// Ends the thread: voice was turned off.
    Stop,
}

/// Audio goes out in chunks of about this many samples (100 ms).
const CHUNK: usize = SAMPLE_RATE as usize / 10;
const IDLE_CLOSE: Duration = Duration::from_secs(5 * 60);
const MAX_SESSION: Duration = Duration::from_secs(25 * 60);
/// How long a read waits for the server before the thread looks at its inputs again.
const READ_WAIT: Duration = Duration::from_millis(10);

/// Where the Realtime API is, and the key for it.
pub struct Link {
    url: String,
    key: String,
}

impl Link {
    /// From the text connector's base URL (already checked to be HTTPS or this machine):
    /// `https://host/v1` becomes `wss://host/v1/realtime?model=MODEL`.
    pub fn new(base_url: &str, model: &str, key: String) -> Self {
        let base = base_url.trim_end_matches('/');
        let base = match base.split_once("://") {
            Some(("https", rest)) => format!("wss://{rest}"),
            Some(("http", rest)) => format!("ws://{rest}"),
            _ => base.to_owned(),
        };
        Self {
            url: format!("{base}/realtime?model={model}"),
            key,
        }
    }

    fn connect(&self) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, String> {
        let mut request = self
            .url
            .as_str()
            .into_client_request()
            .map_err(|e| format!("bad Realtime URL: {e}"))?;
        let auth = format!("Bearer {}", self.key)
            .parse()
            .map_err(|_| "the stored key is not a valid header value".to_owned())?;
        request.headers_mut().insert("Authorization", auth);
        let (mut ws, _) = tungstenite::connect(request).map_err(|e| match e {
            tungstenite::Error::Http(response) => {
                // As with the text connector: a refused key by its code, no key pieces.
                let status = response.status().as_u16();
                let detail = response
                    .body()
                    .as_deref()
                    .and_then(|b| serde_json::from_slice::<Value>(b).ok())
                    .map(|v| crate::provider::error_detail(status, &v["error"], &self.key))
                    .unwrap_or_else(|| format!("HTTP {status}"));
                format!("the Realtime API refused the connection: {detail}")
            }
            e => format!("could not connect to the Realtime API: {e}"),
        })?;
        let tcp = match ws.get_mut() {
            MaybeTlsStream::Plain(s) => s,
            MaybeTlsStream::Rustls(s) => &mut s.sock,
            _ => return Err("unexpected stream type".into()),
        };
        tcp.set_read_timeout(Some(READ_WAIT))
            .map_err(|e| e.to_string())?;
        Ok(ws)
    }
}

/// Client events wait here until the thread sends them.
#[derive(Clone, Default)]
struct Outbox(Arc<Mutex<Vec<Value>>>);

impl voice::Socket for Outbox {
    fn send(&mut self, event: &Value) -> Result<(), String> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event.clone());
        Ok(())
    }
}

impl Outbox {
    fn take(&self) -> Vec<Value> {
        std::mem::take(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

struct Conn {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    _speaker: Stream,
    opened: Instant,
}

struct Session {
    voice: Voice,
    outbox: Outbox,
    playback: Arc<Playback>,
    link: Link,
    mic: Box<dyn Microphone>,
    speaker: Box<dyn Speaker>,
    sink: Sender<Input>,
    conn: Option<Conn>,
    recording: Option<Stream>,
    pending: Vec<i16>,
    last_use: Instant,
}

impl Session {
    /// Ends what is in progress: the devices, the queued events and, with `closed`, the
    /// connection.
    fn stop(&mut self, error: Option<&str>, closed: bool) {
        self.recording = None;
        self.pending.clear();
        if closed {
            // A new session is configured from the start.
            self.outbox.take();
            if let Some(mut conn) = self.conn.take() {
                let _ = conn.ws.close(None);
                let _ = conn.ws.flush();
            }
        }
        self.voice.stopped(error, closed);
    }

    fn input(&mut self, input: Input) {
        match input {
            Input::Press => {
                self.last_use = Instant::now();
                self.voice.press();
                if self.voice.state() == State::Recording && self.recording.is_none() {
                    match self.mic.open(self.sink.clone()) {
                        Ok(stream) => self.recording = Some(stream),
                        Err(e) => self.stop(Some(&e), false),
                    }
                }
            }
            Input::Audio(samples) => {
                if self.recording.is_some() {
                    self.pending.extend(samples);
                    while self.pending.len() >= CHUNK {
                        let chunk: Vec<i16> = self.pending.drain(..CHUNK).collect();
                        self.voice.audio(&chunk);
                    }
                }
            }
            Input::Release => {
                self.last_use = Instant::now();
                self.recording = None;
                let rest = std::mem::take(&mut self.pending);
                self.voice.audio(&rest);
                self.voice.release();
            }
            Input::Stop => {}
        }
    }

    /// Sends the queued events, connecting first if needed.
    fn flush(&mut self) {
        let events = self.outbox.take();
        if events.is_empty() {
            return;
        }
        if self.conn.is_none() {
            let speaker = self.speaker.open(Arc::clone(&self.playback));
            let opened = speaker.and_then(|s| self.link.connect().map(|ws| (ws, s)));
            match opened {
                Ok((ws, speaker)) => {
                    self.conn = Some(Conn {
                        ws,
                        _speaker: speaker,
                        opened: Instant::now(),
                    });
                }
                Err(e) => return self.stop(Some(&e), true),
            }
        }
        let Some(conn) = &mut self.conn else { return };
        for event in events {
            if let Err(e) = conn.ws.send(Message::text(event.to_string())) {
                return self.stop(Some(&format!("the connection failed: {e}")), true);
            }
        }
    }

    /// Reads what the server sent; waits up to `READ_WAIT` when nothing has.
    fn read(&mut self) {
        while let Some(conn) = &mut self.conn {
            match conn.ws.read() {
                Ok(Message::Text(text)) => {
                    self.last_use = Instant::now();
                    if let Ok(event) = serde_json::from_str::<Value>(text.as_str()) {
                        self.voice.on_event(&event);
                    }
                    self.flush();
                }
                Ok(Message::Close(frame)) => {
                    let why = frame.map(|f| f.reason.to_string()).unwrap_or_default();
                    let detail = format!("the Realtime API closed the session {why}");
                    return self.stop(Some(detail.trim_end()), true);
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return;
                }
                Err(e) => return self.stop(Some(&format!("the connection failed: {e}")), true),
            }
        }
    }

    /// Closes an idle session after a while, before the API would.
    fn close_if_idle(&mut self) {
        let idle = self.voice.state() == State::Idle;
        if let Some(conn) = &self.conn
            && idle
            && (self.last_use.elapsed() > IDLE_CLOSE || conn.opened.elapsed() > MAX_SESSION)
        {
            self.stop(None, true);
        }
    }
}

/// Starts the voice thread. Send it the push-to-talk key's presses and releases.
pub fn run(
    shared: Arc<Shared>,
    config: voice::Config,
    link: Link,
    mic: Box<dyn Microphone>,
    speaker: Box<dyn Speaker>,
    notify: impl Fn() + Send + 'static,
) -> Sender<Input> {
    let (tx, rx) = mpsc::channel();
    let sink = tx.clone();
    std::thread::spawn(move || {
        let outbox = Outbox::default();
        let playback = Playback::new();
        let voice = Voice::new(
            Arc::clone(&shared),
            Box::new(outbox.clone()),
            Box::new(Arc::clone(&playback)),
            config,
            link.key.clone(),
        );
        let mut s = Session {
            voice,
            outbox,
            playback,
            link,
            mic,
            speaker,
            sink,
            conn: None,
            recording: None,
            pending: Vec::new(),
            last_use: Instant::now(),
        };
        s.voice.stopped(None, true);
        let mut seen = shared.workspace().revision();
        loop {
            // With a connection, the read below is the wait.
            let wait = if s.conn.is_some() {
                Duration::ZERO
            } else {
                Duration::from_secs(1)
            };
            let first = match rx.recv_timeout(wait) {
                Ok(input) => Some(input),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let mut stop = false;
            for input in first
                .into_iter()
                .chain(std::iter::from_fn(|| rx.try_recv().ok()))
            {
                stop |= matches!(input, Input::Stop);
                s.input(input);
            }
            if stop {
                s.stop(None, true);
                break;
            }
            s.flush();
            s.read();
            s.close_if_idle();
            let now = shared.workspace().revision();
            if now != seen {
                seen = now;
                notify();
            }
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Capture;
    use crate::observe::Observer;
    use crate::outgoing;
    use canvas_core::{Author, EventKind, Position, Revision, Space};
    use serde_json::json;
    use spectrum_contracts::Delivery;
    use spectrum_horizon::synthetic::SyntheticSource;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A WAV file instead of a microphone: on open, its samples go through the same
    /// conversion as a device's.
    struct WavMic {
        path: std::path::PathBuf,
        delivered: Arc<AtomicBool>,
    }

    fn read_wav(path: &std::path::Path) -> (u16, u32, Vec<f32>) {
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        let (mut channels, mut rate, mut data) = (0, 0, Vec::new());
        let mut at = 12;
        while at + 8 <= bytes.len() {
            let id = &bytes[at..at + 4];
            let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
            let body = &bytes[at + 8..at + 8 + len];
            match id {
                b"fmt " => {
                    assert_eq!(u16::from_le_bytes([body[0], body[1]]), 1, "PCM");
                    channels = u16::from_le_bytes([body[2], body[3]]);
                    rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
                    assert_eq!(u16::from_le_bytes([body[14], body[15]]), 16, "16-bit");
                }
                b"data" => {
                    data = body
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| f32::from(i16::from_le_bytes(*b)) / 32768.0)
                        .collect();
                }
                _ => {}
            }
            at += 8 + len + len % 2;
        }
        (channels, rate, data)
    }

    impl Microphone for WavMic {
        fn open(&mut self, sink: Sender<Input>) -> Result<Stream, String> {
            let (channels, rate, samples) = read_wav(&self.path);
            let mut capture = Capture::new(channels, rate, sink);
            // In pieces of 10 ms, as a device delivers them.
            for piece in samples.chunks(rate as usize / 100 * usize::from(channels)) {
                capture.push(piece);
            }
            self.delivered.store(true, Ordering::Release);
            Ok(Box::new(()))
        }
    }

    /// A speaker at 48 kHz stereo that records what it plays.
    #[derive(Clone, Default)]
    struct FakeSpeaker(Arc<Mutex<Vec<f32>>>);

    impl Speaker for FakeSpeaker {
        fn open(&mut self, queue: Arc<Playback>) -> Result<Stream, String> {
            queue.set_rate(48_000);
            let running = Arc::new(AtomicBool::new(true));
            let (played, flag) = (Arc::clone(&self.0), Arc::clone(&running));
            std::thread::spawn(move || {
                let mut buf = [0.0f32; 960];
                while flag.load(Ordering::Acquire) {
                    queue.fill(&mut buf, 2);
                    played.lock().unwrap().extend_from_slice(&buf);
                    std::thread::sleep(Duration::from_millis(2));
                }
            });
            struct Guard(Arc<AtomicBool>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            Ok(Box::new(Guard(running)))
        }
    }

    fn write_wav(path: &std::path::Path, rate: u32, channels: u16, seconds: f32) {
        let frames = (rate as f32 * seconds) as usize;
        let mut data = Vec::new();
        for i in 0..frames {
            let v =
                ((i as f32 / rate as f32 * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16;
            for _ in 0..channels {
                data.extend_from_slice(&v.to_le_bytes());
            }
        }
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
        wav.extend_from_slice(&(channels * 2).to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        std::fs::write(path, wav).unwrap();
    }

    fn pcm(samples: usize, value: i16) -> String {
        let bytes: Vec<u8> = (0..samples).flat_map(|_| value.to_le_bytes()).collect();
        outgoing::base64(&bytes)
    }

    /// A Realtime server for one session: checks the handshake, records what it is sent,
    /// and answers the first `response.create` with audio, `look` and `point`, and the
    /// second with the rest of the answer and the person's transcript.
    // tungstenite's handshake callback has this error type.
    #[allow(clippy::result_large_err)]
    fn fake_server() -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut request = None;
            let mut ws = tungstenite::accept_hdr(
                stream,
                |req: &tungstenite::handshake::server::Request, resp| {
                    request = Some((
                        req.uri().to_string(),
                        req.headers()["Authorization"].to_str().unwrap().to_owned(),
                    ));
                    Ok(resp)
                },
            )
            .unwrap();
            let (uri, auth) = request.unwrap();
            assert_eq!(uri, "/v1/realtime?model=gpt-realtime");
            assert_eq!(auth, "Bearer test-key");
            let mut responses = 0;
            loop {
                let Ok(message) = ws.read() else { return };
                let Message::Text(text) = message else {
                    continue;
                };
                let event: Value = serde_json::from_str(text.as_str()).unwrap();
                let kind = event["type"].as_str().unwrap().to_owned();
                log.lock().unwrap().push(event);
                if kind != "response.create" {
                    continue;
                }
                responses += 1;
                let reply = if responses == 1 {
                    vec![
                        json!({"type": "input_audio_buffer.committed", "item_id": "item_1"}),
                        json!({"type": "response.output_audio.delta", "delta": pcm(2400, 8192)}),
                        json!({"type": "response.output_audio_transcript.delta", "delta": "저건 "}),
                        json!({"type": "response.function_call_arguments.done", "call_id": "c0",
                            "name": "look",
                            "arguments": "{\"x\":900,\"y\":550,\"width\":200,\"height\":100}"}),
                        json!({"type": "response.function_call_arguments.done", "call_id": "c1",
                            "name": "point", "arguments": "{\"x\":1000,\"y\":600}"}),
                        json!({"type": "response.done", "response": {"status": "completed"}}),
                    ]
                } else {
                    vec![
                        json!({"type": "response.output_audio.delta", "delta": pcm(2400, 8192)}),
                        json!({"type": "response.output_audio_transcript.delta",
                            "delta": "저장 버튼입니다."}),
                        json!({"type": "response.done", "response": {"status": "completed"}}),
                        json!({"type": "conversation.item.input_audio_transcription.completed",
                            "item_id": "item_1", "transcript": "이건 뭐야?"}),
                    ]
                };
                for e in reply {
                    ws.send(Message::text(e.to_string())).unwrap();
                }
            }
        });
        (base, received)
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "timed out: {what}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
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

    /// The reference scenario end to end, without hardware: a press, a spoken question
    /// (a WAV file at 48 kHz stereo), `look` and `point`, and the spoken answer played.
    #[test]
    fn a_spoken_question_end_to_end_against_a_fake_realtime_server() {
        let shared = Shared::new();
        let observer = Observer::start(
            SyntheticSource::new(1600, 1200, Delivery::ChangeDriven),
            crate::observe::Target::Screen,
            false,
        );
        observer.pump().unwrap();
        shared.set_observer(Some(observer));
        shared.set_look_policy(outgoing::LookPolicy::Always);
        // Synthetic RGBA frames cannot be read by Windows OCR; see `voice` tests.
        shared.set_masking(false);
        let now = shared.now();
        let at = Position {
            space: Space::Screen,
            x: 800.0,
            y: 600.0,
        };
        shared
            .workspace()
            .move_pointer(Author::Human, at, now)
            .unwrap();

        let (base, received) = fake_server();
        let wav = std::env::temp_dir().join(format!(
            "canvas-voice-{}-{:?}.wav",
            std::process::id(),
            std::thread::current().id()
        ));
        write_wav(&wav, 48_000, 2, 0.5);
        let delivered = Arc::new(AtomicBool::new(false));
        let speaker = FakeSpeaker::default();
        let config = voice::Config {
            model: voice::DEFAULT_MODEL.into(),
            voice: voice::DEFAULT_VOICE.into(),
            shortcut: "ctrl+alt+space".into(),
        };
        let tx = run(
            Arc::clone(&shared),
            config,
            Link::new(&base, voice::DEFAULT_MODEL, "test-key".into()),
            Box::new(WavMic {
                path: wav.clone(),
                delivered: Arc::clone(&delivered),
            }),
            Box::new(speaker.clone()),
            || {},
        );

        tx.send(Input::Press).unwrap();
        wait_for("the WAV file is read", || delivered.load(Ordering::Acquire));
        tx.send(Input::Release).unwrap();
        wait_for("both transcripts", || messages(&shared).len() == 2);
        assert_eq!(
            messages(&shared),
            [
                (Author::Human, "이건 뭐야?".to_owned()),
                (Author::Assistant, "저건 저장 버튼입니다.".to_owned())
            ]
        );
        let p = shared.workspace().pointer(Author::Assistant).unwrap();
        assert_eq!((p.x, p.y), (1000.0, 600.0));
        wait_for("the answer played", || {
            let played = speaker.0.lock().unwrap();
            played.iter().filter(|&&v| v != 0.0).count() >= 2 * 9600 - 8
        });
        assert_eq!(shared.state_json()["voice"]["status"], "idle");
        tx.send(Input::Stop).unwrap();
        std::fs::remove_file(&wav).ok();

        let sent = received.lock().unwrap().clone();
        let types: Vec<&str> = sent.iter().map(|e| e["type"].as_str().unwrap()).collect();
        let appends = types
            .iter()
            .filter(|&&t| t == "input_audio_buffer.append")
            .count();
        let mut expected = vec!["session.update", "input_audio_buffer.clear"];
        expected.extend(std::iter::repeat_n("input_audio_buffer.append", appends));
        expected.extend([
            "input_audio_buffer.commit",
            "conversation.item.create", // the question's values
            "response.create",
            "conversation.item.create", // look's result
            "conversation.item.create", // the image it asked for
            "conversation.item.create", // point's result
            "response.create",
        ]);
        assert_eq!(types, expected);
        // Half a second at 24 kHz, in chunks of 100 ms.
        let audio: usize = sent
            .iter()
            .filter(|e| e["type"] == "input_audio_buffer.append")
            .map(|e| e["audio"].as_str().unwrap().trim_end_matches('=').len() * 3 / 4 / 2)
            .sum();
        assert!(audio.abs_diff(12_000) <= 2, "{audio} samples");
        assert_eq!(appends, 5);
        // The question carries values, not pixels; the image is only look's.
        let question = &sent[2 + appends + 1]["item"]["content"];
        assert_eq!(question.as_array().unwrap().len(), 1);
        assert!(question[0]["text"].as_str().unwrap().contains("(800, 600)"));
        assert_eq!(
            sent[2 + appends + 4]["item"]["content"][1]["type"],
            "input_image"
        );
        // The key went only in the handshake header.
        assert!(sent.iter().all(|e| !e.to_string().contains("test-key")));
    }

    /// As the API does with a wrong key (seen 2026-12-08): the upgrade is accepted, then
    /// an `error` event whose message repeats part of the key, then a close.
    #[test]
    fn a_refused_key_is_reported_by_its_code_when_the_server_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let error = json!({"type": "error", "error": {"type": "invalid_request_error",
                "code": "invalid_api_key",
                "message": "Incorrect API key provided: sk-not-a*****-key."}});
            ws.send(Message::text(error.to_string())).unwrap();
            ws.close(Some(tungstenite::protocol::CloseFrame {
                code: tungstenite::protocol::frame::coding::CloseCode::Library(3000),
                reason: "invalid_request_error.invalid_api_key".into(),
            }))
            .unwrap();
            while ws.read().is_ok() {}
        });
        let shared = Shared::new();
        let wav = std::env::temp_dir().join(format!("canvas-voice-key-{}.wav", std::process::id()));
        write_wav(&wav, 24_000, 1, 0.2);
        let config = voice::Config {
            model: "m".into(),
            voice: "v".into(),
            shortcut: "k".into(),
        };
        let tx = run(
            Arc::clone(&shared),
            config,
            Link::new(&base, "m", "sk-not-a-real-key".into()),
            Box::new(WavMic {
                path: wav.clone(),
                delivered: Arc::new(AtomicBool::new(false)),
            }),
            Box::new(FakeSpeaker::default()),
            || {},
        );
        tx.send(Input::Press).unwrap();
        wait_for("the session to end", || {
            shared.state_json()["voice"]["status"] == "error" && {
                let s = shared.state_json();
                s["voice"]["detail"].as_str().unwrap().contains("refused")
            }
        });
        let detail = shared.state_json()["voice"]["detail"].to_string();
        assert!(detail.contains("invalid_api_key"), "{detail}");
        assert!(!detail.contains("sk-"), "{detail}");
        tx.send(Input::Release).unwrap();
        tx.send(Input::Stop).unwrap();
        std::fs::remove_file(&wav).ok();
    }

    /// A proxy or API that refuses the upgrade itself, with an error body that repeats
    /// the key: the state names the code, and no piece of the key.
    #[test]
    fn a_refused_upgrade_is_reported_without_the_key() {
        use std::io::{BufRead, BufReader, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let body = json!({"error": {"code": "invalid_api_key",
                "message": "Incorrect API key provided: abc-wrong-key-987654"}})
            .to_string();
            let reply = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(reply.as_bytes()).unwrap();
        });
        let shared = Shared::new();
        let wav = std::env::temp_dir().join(format!("canvas-voice-401-{}.wav", std::process::id()));
        write_wav(&wav, 24_000, 1, 0.2);
        let config = voice::Config {
            model: "m".into(),
            voice: "v".into(),
            shortcut: "k".into(),
        };
        let tx = run(
            Arc::clone(&shared),
            config,
            Link::new(&base, "m", "abc-wrong-key-987654".into()),
            Box::new(WavMic {
                path: wav.clone(),
                delivered: Arc::new(AtomicBool::new(false)),
            }),
            Box::new(FakeSpeaker::default()),
            || {},
        );
        tx.send(Input::Press).unwrap();
        wait_for("the error", || {
            shared.state_json()["voice"]["status"] == "error"
        });
        let detail = shared.state_json()["voice"]["detail"].to_string();
        assert!(detail.contains("HTTP 401"), "{detail}");
        assert!(detail.contains("invalid_api_key"), "{detail}");
        assert!(!detail.contains("987654"), "{detail}");
        tx.send(Input::Release).unwrap();
        tx.send(Input::Stop).unwrap();
        std::fs::remove_file(&wav).ok();
    }

    #[test]
    fn the_realtime_url_follows_the_base_url() {
        let link = Link::new("https://api.openai.com/v1/", "gpt-realtime", String::new());
        assert_eq!(
            link.url,
            "wss://api.openai.com/v1/realtime?model=gpt-realtime"
        );
        let link = Link::new("http://127.0.0.1:8080/v1", "m", String::new());
        assert_eq!(link.url, "ws://127.0.0.1:8080/v1/realtime?model=m");
    }

    #[test]
    fn a_refused_connection_shows_in_the_state() {
        let shared = Shared::new();
        // Nothing listens on this port once the listener is dropped.
        let base = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/v1", l.local_addr().unwrap())
        };
        let delivered = Arc::new(AtomicBool::new(false));
        let wav =
            std::env::temp_dir().join(format!("canvas-voice-refused-{}.wav", std::process::id()));
        write_wav(&wav, 16_000, 1, 0.2);
        let config = voice::Config {
            model: "m".into(),
            voice: "v".into(),
            shortcut: "k".into(),
        };
        let tx = run(
            Arc::clone(&shared),
            config,
            Link::new(&base, "m", "test-key".into()),
            Box::new(WavMic {
                path: wav.clone(),
                delivered: Arc::clone(&delivered),
            }),
            Box::new(FakeSpeaker::default()),
            || {},
        );
        tx.send(Input::Press).unwrap();
        wait_for("the error", || {
            shared.state_json()["voice"]["status"] == "error"
        });
        let detail = shared.state_json()["voice"]["detail"].to_string();
        assert!(detail.contains("could not connect"), "{detail}");
        assert!(!detail.contains("test-key"));
        tx.send(Input::Release).unwrap();
        tx.send(Input::Stop).unwrap();
        std::fs::remove_file(&wav).ok();
    }
}
