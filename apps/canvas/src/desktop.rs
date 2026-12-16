//! The MCP client of Universe Desktop: its stdio adapter (`universe-mcp`) as a child
//! process. Canvas never opens Desktop's runtime record and holds no Desktop token;
//! the adapter does both. See `docs/canvas-desktop-chat-contract.md`.
//!
//! The adapter answers one request at a time, so the chat uses two of these: one for
//! `universe_chat_send`, which lasts a whole provider turn, and one for the rest.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The chat tools a Desktop must list; without them it is too old.
const CHAT_TOOLS: [&str; 5] = [
    "universe_chat_options_read",
    "universe_chat_start",
    "universe_chat_send",
    "universe_chat_read",
    "universe_chat_close",
];
/// A legacy MCP version of the adapter: no per-request metadata.
const PROTOCOL: &str = "2025-11-25";
const HANDSHAKE_WAIT: Duration = Duration::from_secs(10);
/// The adapter waits 35 s for the Runtime; a little more, then the child is stuck.
pub const CALL_WAIT: Duration = Duration::from_secs(45);
/// One response line; a longer one is not the adapter's protocol.
const MAX_LINE: u64 = 8 * 1024 * 1024;

/// The child did not give an answer to a request it may have passed on.
pub const ADAPTER_FAILED: &str = "ADAPTER_FAILED";
/// The adapter could not be started or did not complete the handshake: nothing was
/// asked of Desktop.
pub const ADAPTER_UNAVAILABLE: &str = "ADAPTER_UNAVAILABLE";
/// The adapter answered with a JSON-RPC error: it did not call the tool.
pub const ADAPTER_REFUSED: &str = "ADAPTER_REFUSED";

/// Where `universe-mcp.exe` is in Desktop's default per-user install.
pub fn default_adapter() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join(r"Programs\UniverseDesktop-MCP\bin\universe-mcp.exe"))
}

/// Where Desktop's default per-user install keeps its runtime record.
pub fn default_record() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join(r"UniverseDesktop-MCP\runtime.json"))
}

/// What the installed adapter is started with: it ends at once unless it is told where
/// the runtime record is. Canvas passes the path on and never reads the file.
pub fn record_args(record: Option<PathBuf>) -> Vec<String> {
    record.map_or_else(Vec::new, |path| {
        vec![
            "--runtime-record".to_owned(),
            path.to_string_lossy().into_owned(),
        ]
    })
}

/// How to start the adapter.
#[derive(Debug, Clone)]
pub struct Spec {
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// A tool call that did not return a result: Desktop's typed error, or one of the
/// `ADAPTER_*` codes of this client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: String,
    pub detail: String,
}

impl Failure {
    fn new(code: &str, detail: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

struct Connection {
    stdin: ChildStdin,
    lines: Receiver<Vec<u8>>,
    next: u64,
}

impl Connection {
    fn request(&mut self, method: &str, params: Value, wait: Duration) -> Result<Value, Failure> {
        self.next += 1;
        let id = self.next;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).map_err(|e| match e {
                RecvTimeoutError::Timeout => {
                    Failure::new(ADAPTER_FAILED, "no answer from the adapter in time")
                }
                RecvTimeoutError::Disconnected => Failure::new(ADAPTER_FAILED, "the adapter ended"),
            })?;
            let reply: Value = serde_json::from_slice(&line)
                .map_err(|_| Failure::new(ADAPTER_FAILED, "the adapter wrote no JSON"))?;
            // Notifications and anything else that is not this answer are passed over.
            if reply["id"].as_u64() != Some(id) {
                continue;
            }
            if let Some(error) = reply.get("error") {
                let message = error["message"].as_str().unwrap_or("refused");
                return Err(Failure::new(ADAPTER_REFUSED, message));
            }
            return Ok(reply["result"].clone());
        }
    }

    fn send(&mut self, message: &Value) -> Result<(), Failure> {
        writeln!(self.stdin, "{message}")
            .and_then(|()| self.stdin.flush())
            .map_err(|e| Failure::new(ADAPTER_FAILED, format!("writing to the adapter: {e}")))
    }
}

/// One adapter child. Started at the first use, and again after it failed.
pub struct Adapter {
    spec: Spec,
    connection: Mutex<Option<(Connection, Vec<String>)>>,
    /// Apart from the connection, so that [`Adapter::shutdown`] can end a child that a
    /// call is waiting for.
    child: Arc<Mutex<Option<Child>>>,
    shut: AtomicBool,
}

impl Adapter {
    pub fn new(spec: Spec) -> Self {
        Self {
            spec,
            connection: Mutex::new(None),
            child: Arc::new(Mutex::new(None)),
            shut: AtomicBool::new(false),
        }
    }

    fn child(&self) -> MutexGuard<'_, Option<Child>> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn open(&self) -> Result<(Connection, Vec<String>), Failure> {
        let unavailable = |detail: String| Failure::new(ADAPTER_UNAVAILABLE, detail);
        let mut command = Command::new(&self.spec.program);
        command
            .args(&self.spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: no console window for the adapter.
            command.creation_flags(0x0800_0000);
        }
        let mut child = command
            .spawn()
            .map_err(|e| unavailable(format!("{}: {e}", self.spec.program.display())))?;
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        self.end_child();
        *self.child() = Some(child);
        // After the child is in its slot, so that a shutdown in between is seen.
        if self.shut.load(Ordering::SeqCst) {
            self.end_child();
            return Err(unavailable("Canvas is closing".into()));
        }
        let (stdin, stdout) = stdin
            .zip(stdout)
            .ok_or_else(|| unavailable("no pipes to the adapter".into()))?;
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                match (&mut reader).take(MAX_LINE).read_until(b'\n', &mut line) {
                    Ok(n) if n > 0 && line.ends_with(b"\n") => {
                        if tx.send(line).is_err() {
                            return;
                        }
                    }
                    // The end, a read error, or a line over the bound.
                    _ => return,
                }
            }
        });
        let mut connection = Connection {
            stdin,
            lines,
            next: 0,
        };
        let shake = |c: &mut Connection| -> Result<Vec<String>, Failure> {
            c.request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL,
                    "capabilities": {},
                    "clientInfo": {"name": "spectrum-canvas", "version": env!("CARGO_PKG_VERSION")},
                }),
                HANDSHAKE_WAIT,
            )?;
            c.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
            let listed = c.request("tools/list", json!({}), HANDSHAKE_WAIT)?;
            Ok(listed["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t["name"].as_str().map(str::to_owned))
                .collect())
        };
        match shake(&mut connection) {
            Ok(tools) => Ok((connection, tools)),
            Err(e) => {
                self.end_child();
                Err(unavailable(format!("handshake: {}", e.detail)))
            }
        }
    }

    /// The handshake and the tool check: `Ok(false)` for a Desktop without the chat
    /// tools. Nothing is asked of the Runtime.
    pub fn has_chat_tools(&self) -> Result<bool, Failure> {
        let mut slot = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(self.open()?);
        }
        Ok(slot
            .as_ref()
            .is_some_and(|(_, tools)| CHAT_TOOLS.iter().all(|c| tools.iter().any(|t| t == c))))
    }

    /// Calls one tool and returns its structured result.
    pub fn call(&self, tool: &str, arguments: Value) -> Result<Value, Failure> {
        let mut slot = self.connection.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(self.open()?);
        }
        let Some((connection, _)) = slot.as_mut() else {
            return Err(Failure::new(ADAPTER_UNAVAILABLE, "no adapter"));
        };
        let result = connection.request(
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
            CALL_WAIT,
        );
        let result = match result {
            Ok(r) => r,
            Err(e) => {
                if e.code == ADAPTER_FAILED {
                    *slot = None;
                    self.end_child();
                }
                return Err(e);
            }
        };
        let value = match result.get("structuredContent") {
            Some(v) => v.clone(),
            None => result["content"][0]["text"]
                .as_str()
                .and_then(|t| serde_json::from_str(t).ok())
                .unwrap_or(Value::Null),
        };
        if result["isError"] == true {
            return Err(Failure::new(
                value["error_code"].as_str().unwrap_or("UNKNOWN_ERROR"),
                value["detail"].as_str().unwrap_or(""),
            ));
        }
        Ok(value)
    }

    fn end_child(&self) {
        if let Some(mut child) = self.child().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Ends the child for good: end of input first, as the adapter exits on it, then by
    /// force. Never waits for a call in progress.
    pub fn shutdown(&self) {
        self.shut.store(true, Ordering::SeqCst);
        // Dropping the connection closes the child's input.
        if let Ok(mut slot) = self.connection.try_lock() {
            *slot = None;
            for _ in 0..50 {
                if self
                    .child()
                    .as_mut()
                    .is_none_or(|c| !matches!(c.try_wait(), Ok(None)))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.end_child();
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.shutdown();
    }
}
