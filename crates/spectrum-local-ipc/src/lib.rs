//! Authenticated local HTTP channel shared by interface adapters and local services:
//! a minimal HTTP/1.1 client, the discovery file, and the server-side checks every
//! request must pass. Std only.
//!
//! The channel is loopback TCP plus a token from a discovery file that only the user
//! can read. The token itself never crosses the wire: each request carries an HMAC
//! proof over a fresh nonce, and each response carries the server's proof over the same
//! nonce, so client and server authenticate each other (see [`auth`]). The server
//! refuses non-loopback peers, non-loopback `Host` names (DNS rebinding), any `Origin`
//! header (browsers), unauthenticated or replayed requests before reading their body,
//! oversized or slow requests, and ambiguous framing, and serves a bounded number of
//! connections at once. See `docs/phase6-desktop-integration.md` for what this does and
//! does not protect.
#![deny(unsafe_code)]

pub mod auth;
pub mod crypto;
#[cfg(windows)]
mod windows_acl;

pub use auth::{AUTH_SCHEME, Nonce, SERVER_PROOF_HEADER, ServerAuth};

use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Locates an explicitly configured discovery file or one under the user's local state.
pub fn discovery_path(override_env: &str, directory: &str) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(override_env) {
        return Some(PathBuf::from(path));
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/state")))
    }?;
    Some(base.join(directory).join("api"))
}

/// What went wrong talking to a local service. `kind` is stable; `detail` is for people
/// and never contains the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcError {
    pub kind: IpcErrorKind,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcErrorKind {
    /// No discovery file, or nothing accepted the connection: the service is not running.
    Unavailable,
    /// The discovery file exists but is malformed or names an unusable endpoint.
    InvalidDiscovery,
    /// The service accepted the connection but did not answer in time.
    Timeout,
    /// The response exceeded the client's size limits.
    TooLarge,
    /// The response was not a well-formed HTTP/1.x response.
    Protocol,
    /// The service refused the request because it is at its concurrency limit.
    Busy,
    /// The response did not carry a valid server proof: whatever answered does not hold
    /// the discovery file's token (a stale file, a restarted service, or another process
    /// on the port). Its body is discarded.
    Unverified,
}

impl IpcError {
    pub(crate) fn new(kind: IpcErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }

    /// The contract error kind this maps to (`docs/contracts.md`).
    pub fn contract_kind(&self) -> &'static str {
        match self.kind {
            IpcErrorKind::Unavailable | IpcErrorKind::InvalidDiscovery => "unsupported",
            IpcErrorKind::Timeout | IpcErrorKind::Busy => "busy",
            IpcErrorKind::TooLarge => "quota_exceeded",
            IpcErrorKind::Protocol => "unsupported",
            IpcErrorKind::Unverified => "permission_denied",
        }
    }
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for IpcError {}

impl From<IpcError> for String {
    fn from(error: IpcError) -> Self {
        error.detail
    }
}

/// The longest token accepted from a discovery file.
pub const MAX_TOKEN_LEN: usize = 512;

/// A token is restricted to characters that cannot break a discovery-file line or the
/// proof's message framing.
pub fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_TOKEN_LEN
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

/// Port and token of a running app.
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
}

/// Never prints the token.
impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("port", &self.port)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl Endpoint {
    /// The discovery file's text: `port=N` and `token=T` lines.
    pub fn to_file_text(&self) -> String {
        format!("port={}\ntoken={}\n", self.port, self.token)
    }

    pub fn parse(text: &str) -> Result<Self, IpcError> {
        let mut port = None;
        let mut token = None;
        for line in text.lines() {
            match line.split_once('=') {
                Some(("port", v)) => port = v.trim().parse::<u16>().ok().filter(|p| *p != 0),
                Some(("token", v)) => token = Some(v.trim().to_owned()),
                _ => {}
            }
        }
        match (port, token) {
            (Some(port), Some(token)) if valid_token(&token) => Ok(Self { port, token }),
            _ => Err(IpcError::new(
                IpcErrorKind::InvalidDiscovery,
                "the discovery file has no valid port and token",
            )),
        }
    }

    pub fn read(path: &Path) -> Result<Self, IpcError> {
        // A discovery file is a few dozen bytes; refuse to load anything large.
        const MAX_FILE: u64 = 4096;
        let unreadable = |e: std::io::Error| {
            IpcError::new(
                IpcErrorKind::Unavailable,
                format!(
                    "cannot read local service endpoint {} ({e})",
                    path.display()
                ),
            )
        };
        let mut text = String::new();
        std::fs::File::open(path)
            .map_err(unreadable)?
            .take(MAX_FILE + 1)
            .read_to_string(&mut text)
            .map_err(unreadable)?;
        if text.len() as u64 > MAX_FILE {
            return Err(IpcError::new(
                IpcErrorKind::InvalidDiscovery,
                "the discovery file is too large",
            ));
        }
        Self::parse(&text)
    }
}

/// Writes the discovery file so only the user can read it, replacing any earlier file
/// in one step: a reader sees the old file or the new one, never a partial write.
///
/// On Unix the directory is 0700 and the file 0600. On Windows the file gets a protected
/// DACL with one entry granting the current user full access, applied before the token
/// is written; if that fails, nothing is written.
pub fn write_discovery(path: &Path, endpoint: &Endpoint) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "api".into());
    let temporary = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&temporary).and_then(|mut file| {
        #[cfg(windows)]
        windows_acl::restrict_to_current_user(&temporary)?;
        file.write_all(endpoint.to_file_text().as_bytes())?;
        file.sync_all()
    });
    let renamed = written.and_then(|()| std::fs::rename(&temporary, path));
    if renamed.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    renamed
}

/// Removes the discovery file only if it still names `endpoint`, so a process that exits
/// does not delete the file of a newer instance. Returns whether it removed the file.
pub fn remove_discovery(path: &Path, endpoint: &Endpoint) -> bool {
    match Endpoint::read(path) {
        Ok(current) if current == *endpoint => std::fs::remove_file(path).is_ok(),
        _ => false,
    }
}

/// Escapes text as a JSON string literal, quotes included.
pub fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Bytes in base64 (RFC 4648, padded).
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut group = [0u8; 4];
        group[1..1 + chunk.len()].copy_from_slice(chunk);
        let group = u32::from_be_bytes(group);
        for i in 0..4 {
            if i <= chunk.len() {
                let six = (group >> (18 - 6 * i)) & 0x3f;
                out.push(char::from(ALPHABET[six as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A response from the app: JSON for most requests, PNG bytes for images.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    /// Header names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }
}

fn io_error(context: &str, e: std::io::Error) -> IpcError {
    let kind = match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => IpcErrorKind::Timeout,
        std::io::ErrorKind::UnexpectedEof => IpcErrorKind::Protocol,
        _ => IpcErrorKind::Unavailable,
    };
    IpcError::new(kind, format!("{context}: {e}"))
}

/// Sends one request to the app on 127.0.0.1 and returns its response.
pub fn request(
    endpoint: &Endpoint,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<Response, IpcError> {
    const MAX_RESPONSE: usize = 64 * 1024 * 1024;
    const MAX_HEADERS: usize = 64 * 1024;
    // The token is checked again here: an `Endpoint` can be built without `parse`.
    if !valid_token(&endpoint.token) || endpoint.port == 0 {
        return Err(IpcError::new(
            IpcErrorKind::InvalidDiscovery,
            "the local service endpoint is invalid",
        ));
    }
    if !path.starts_with('/') || path.bytes().any(|b| b.is_ascii_whitespace() || b < 0x20) {
        return Err(IpcError::new(
            IpcErrorKind::Protocol,
            "the request path is invalid",
        ));
    }
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, endpoint.port);
    let stream =
        TcpStream::connect_timeout(&address.into(), Duration::from_secs(5)).map_err(|e| {
            io_error(
                &format!("cannot connect to local service on port {}", endpoint.port),
                e,
            )
        })?;
    let mut stream = stream;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(30))))
        .map_err(|e| io_error("cannot configure the connection", e))?;
    if !matches!(method, "GET" | "POST") {
        return Err(IpcError::new(
            IpcErrorKind::Protocol,
            "the request method is invalid",
        ));
    }
    let nonce = Nonce::random()?;
    let body = body.unwrap_or("");
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        endpoint.port,
        auth::authorization(&endpoint.token, method, path, &nonce, auth::unix_now()),
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body.as_bytes()))
        .map_err(|e| io_error("cannot send the request", e))?;
    // Read exactly the header and the announced body. Reading to the end of the stream
    // instead fails on Windows when the peer resets the connection after answering.
    let mut reader = BufReader::new(stream);
    let mut remaining = MAX_HEADERS;
    let mut read_header_line = |reader: &mut BufReader<TcpStream>| -> Result<String, IpcError> {
        let mut line = String::new();
        let read = reader
            .by_ref()
            .take((remaining + 1) as u64)
            .read_line(&mut line)
            .map_err(|e| io_error("cannot read the response", e))?;
        if read > remaining {
            return Err(IpcError::new(
                IpcErrorKind::TooLarge,
                "local service response headers exceed the size limit",
            ));
        }
        remaining -= read;
        if read == 0 || !line.ends_with('\n') {
            return Err(IpcError::new(
                IpcErrorKind::Protocol,
                "the response ended inside its header",
            ));
        }
        Ok(line)
    };
    let status_line = read_header_line(&mut reader)?;
    let mut status_parts = status_line.split_whitespace();
    let status = status_parts
        .next()
        .filter(|version| version.starts_with("HTTP/1."))
        .and_then(|_| status_parts.next())
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|s| (100..600).contains(s))
        .ok_or_else(|| IpcError::new(IpcErrorKind::Protocol, "the response has no status code"))?;
    let mut length = None;
    let mut headers = Vec::new();
    loop {
        let header = read_header_line(&mut reader)?;
        if header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let (name, value) = (name.trim().to_ascii_lowercase(), value.trim().to_owned());
            if name == "content-length" {
                let parsed = value.parse::<usize>().map_err(|_| {
                    IpcError::new(IpcErrorKind::Protocol, "the response length is invalid")
                })?;
                if length.is_some_and(|l| l != parsed) {
                    return Err(IpcError::new(
                        IpcErrorKind::Protocol,
                        "the response has conflicting lengths",
                    ));
                }
                length = Some(parsed);
            }
            headers.push((name, value));
        }
    }
    let mut body = Vec::new();
    match length {
        Some(n) => {
            if n > MAX_RESPONSE {
                return Err(IpcError::new(
                    IpcErrorKind::TooLarge,
                    "local service response exceeds the size limit",
                ));
            }
            body.resize(n, 0);
            reader
                .read_exact(&mut body)
                .map_err(|e| io_error("cannot read the response", e))?;
        }
        None => {
            reader
                .take((MAX_RESPONSE + 1) as u64)
                .read_to_end(&mut body)
                .map_err(|e| io_error("cannot read the response", e))?;
            if body.len() > MAX_RESPONSE {
                return Err(IpcError::new(
                    IpcErrorKind::TooLarge,
                    "local service response exceeds the size limit",
                ));
            }
        }
    }
    let response = Response {
        status,
        headers,
        body,
    };
    if !auth::response_verifies(
        &endpoint.token,
        &nonce,
        response.status,
        response.header("content-type").unwrap_or(""),
        &response.body,
        response.header(SERVER_PROOF_HEADER),
    ) {
        // Only the status is used; an unverified body could say anything.
        return Err(match response.status {
            503 => IpcError::new(
                IpcErrorKind::Busy,
                "the local service is busy (too many concurrent requests)",
            ),
            401 => IpcError::new(
                IpcErrorKind::Unverified,
                "the local service refused the request proof: the discovery file may belong to an earlier run",
            ),
            status => IpcError::new(
                IpcErrorKind::Unverified,
                format!(
                    "the response (HTTP {status}) carries no valid server proof: another process may be listening on the service's port"
                ),
            ),
        });
    }
    Ok(response)
}

/// Server-side limits for one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Largest accepted body.
    pub max_body: usize,
    /// Largest request line plus headers, in bytes.
    pub max_head: usize,
    /// Most header lines.
    pub max_headers: usize,
    /// The whole request must arrive within this time, however slowly it trickles in.
    pub deadline: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_body: 64 * 1024,
            max_head: 16 * 1024,
            max_headers: 64,
            deadline: Duration::from_secs(10),
        }
    }
}

/// One authenticated request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub body: Vec<u8>,
    /// The verified nonce; the response must be signed for it.
    pub nonce: Nonce,
}

/// Why a request was refused: an HTTP status and an error `kind` for the JSON reply.
/// The detail never repeats request data. `nonce` is set when the request had already
/// authenticated (for example a body over the limit), so the refusal can be signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rejection {
    pub status: u16,
    pub kind: &'static str,
    pub detail: &'static str,
    pub nonce: Option<Nonce>,
}

pub(crate) const fn reject(status: u16, kind: &'static str, detail: &'static str) -> Rejection {
    Rejection {
        status,
        kind,
        detail,
        nonce: None,
    }
}

/// Compares in time independent of where the strings first differ.
pub fn same_token(a: &str, b: &str) -> bool {
    crypto::constant_time_eq(a.as_bytes(), b.as_bytes())
}

/// Whether a `Host` header names this machine's loopback interface, with or without a
/// port. Anything else, including a DNS name that resolves to loopback, is refused.
pub fn loopback_host(host: &str) -> bool {
    let (name, port) = if let Some(rest) = host.strip_prefix('[') {
        match rest.split_once(']') {
            Some((name, "")) => (name, None),
            Some((name, port)) => match port.strip_prefix(':') {
                Some(port) => (name, Some(port)),
                None => return false,
            },
            None => return false,
        }
    } else {
        match host.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host, None),
        }
    };
    let port_ok = port.is_none_or(|port| {
        !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|p| p != 0)
    });
    port_ok && (name == "127.0.0.1" || name == "::1" || name.eq_ignore_ascii_case("localhost"))
}

/// Applies the whole-request deadline to each read.
struct DeadlineReader<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

/// Reads and checks one request on a server's accepted connection. The order matters:
/// peer, framing and origin first, then the proof (and its freshness and nonce), and
/// only then the body, so an unauthenticated caller can never make the server read or
/// buffer a body.
pub fn read_request(
    stream: &TcpStream,
    auth: &ServerAuth,
    limits: Limits,
) -> Result<Request, Rejection> {
    const MALFORMED: Rejection = reject(400, "invalid_argument", "malformed request");
    const TIMEOUT: Rejection = reject(408, "busy", "the request did not arrive in time");
    let io = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => TIMEOUT,
        _ => MALFORMED,
    };
    if !stream.peer_addr().is_ok_and(|peer| peer.ip().is_loopback()) {
        return Err(reject(
            403,
            "permission_denied",
            "only loopback peers are accepted",
        ));
    }
    let mut reader = BufReader::new(DeadlineReader {
        stream,
        deadline: Instant::now() + limits.deadline,
    });
    let mut head_left = limits.max_head;
    let mut line = |reader: &mut BufReader<DeadlineReader>| -> Result<String, Rejection> {
        let mut bytes = Vec::new();
        let read = reader
            .by_ref()
            .take((head_left + 1) as u64)
            .read_until(b'\n', &mut bytes)
            .map_err(io)?;
        if read > head_left {
            return Err(reject(
                431,
                "quota_exceeded",
                "the request header is too large",
            ));
        }
        head_left -= read;
        if !bytes.ends_with(b"\n") {
            return Err(MALFORMED);
        }
        String::from_utf8(bytes).map_err(|_| MALFORMED)
    };
    let request_line = line(&mut reader)?;
    let mut parts = request_line.split_whitespace();
    let (method, target, version) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(m), Some(t), Some(v), None) => (m.to_owned(), t.to_owned(), v),
        _ => return Err(MALFORMED),
    };
    if !matches!(method.as_str(), "GET" | "POST")
        || !target.starts_with('/')
        || !matches!(version, "HTTP/1.1" | "HTTP/1.0")
    {
        return Err(MALFORMED);
    }
    let (mut length, mut authorization, mut host, mut origin) = (None, None, None, false);
    let mut count = 0;
    loop {
        let header = line(&mut reader)?;
        if header == "\r\n" || header == "\n" {
            break;
        }
        count += 1;
        if count > limits.max_headers {
            return Err(reject(
                431,
                "quota_exceeded",
                "the request has too many headers",
            ));
        }
        let (name, value) = header.split_once(':').ok_or(MALFORMED)?;
        let (name, value) = (name.to_ascii_lowercase(), value.trim());
        if name.is_empty() || name != name.trim() {
            return Err(MALFORMED);
        }
        let once = |slot: &mut Option<String>| {
            if slot.replace(value.to_owned()).is_some() {
                Err(MALFORMED)
            } else {
                Ok(())
            }
        };
        match name.as_str() {
            "content-length" => {
                let n = value.parse::<usize>().map_err(|_| MALFORMED)?;
                if length.replace(n).is_some() {
                    return Err(MALFORMED);
                }
            }
            "authorization" => once(&mut authorization)?,
            "host" => once(&mut host)?,
            // Browsers attach Origin; no browser is a client of this channel.
            "origin" => origin = true,
            // Chunked or other transfer codings are not supported: refuse rather than
            // guess where the body ends.
            "transfer-encoding" => return Err(MALFORMED),
            _ => {}
        }
    }
    if origin {
        return Err(reject(
            403,
            "permission_denied",
            "browser origins are refused",
        ));
    }
    match &host {
        Some(host) if loopback_host(host) => {}
        Some(_) => {
            return Err(reject(
                403,
                "permission_denied",
                "the Host header must name the loopback interface",
            ));
        }
        None if version == "HTTP/1.0" => {}
        None => return Err(MALFORMED),
    }
    let nonce = auth.check(&method, &target, authorization.as_deref(), auth::unix_now())?;
    let signed = |rejection: Rejection| Rejection {
        nonce: Some(nonce),
        ..rejection
    };
    let length = length.unwrap_or(0);
    if length > limits.max_body {
        return Err(signed(reject(
            413,
            "too_large",
            "the request body is too large",
        )));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).map_err(|e| signed(io(e)))?;
    Ok(Request {
        method,
        target,
        body,
        nonce,
    })
}

/// Writes a complete response, signed for `nonce` when the request authenticated.
/// Header values must not contain line breaks.
pub fn write_response(
    stream: &mut impl Write,
    auth: &ServerAuth,
    nonce: Option<&Nonce>,
    status: u16,
    content_type: &str,
    headers: &[(&str, String)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reason(status),
        body.len()
    );
    if let Some(nonce) = nonce {
        head.push_str(&format!(
            "{SERVER_PROOF_HEADER}: {}\r\n",
            auth.sign(nonce, status, content_type, body)
        ));
    }
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)
}

/// Accepts connections on `listener` forever, handling each on its own thread, at most
/// `max_connections` at once. Past the cap a connection gets an unsigned `503 busy`
/// (from a short-lived thread, itself capped at the same number) or, beyond that, is
/// closed; it never waits behind a slow client. Each handler should apply the
/// per-request limits of [`read_request`].
pub fn serve_connections(
    listener: TcpListener,
    max_connections: usize,
    handler: impl Fn(TcpStream) + Send + Sync + 'static,
) {
    struct Slot(Arc<AtomicUsize>);
    impl Drop for Slot {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    // Only this loop increments, so a count read below the cap stays below it.
    let take = |count: &Arc<AtomicUsize>| {
        (count.load(Ordering::SeqCst) < max_connections).then(|| {
            count.fetch_add(1, Ordering::SeqCst);
            Slot(Arc::clone(count))
        })
    };
    let handler = Arc::new(handler);
    let (active, refusing) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    for stream in listener.incoming().flatten() {
        if let Some(slot) = take(&active) {
            let handler = Arc::clone(&handler);
            // A thread that cannot start drops the connection and frees the slot.
            let _ = std::thread::Builder::new()
                .name("local-ipc-request".into())
                .spawn(move || {
                    let _slot = slot;
                    handler(stream);
                });
        } else if let Some(slot) = take(&refusing) {
            let _ = std::thread::Builder::new()
                .name("local-ipc-busy".into())
                .spawn(move || {
                    let _slot = slot;
                    refuse_busy(stream);
                });
        }
    }
}

/// Answers `503 busy` without reading the request, then drains briefly so the client
/// reads the answer instead of a reset.
fn refuse_busy(mut stream: TcpStream) {
    let body = br#"{"error":{"kind":"busy","detail":"too many concurrent requests"}}"#;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let head = format!(
        "HTTP/1.1 503 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason(503),
        body.len()
    );
    if stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body))
        .is_err()
    {
        return;
    }
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut reader = DeadlineReader {
        stream: &stream,
        deadline: Instant::now() + Duration::from_secs(1),
    };
    let mut sink = [0u8; 1024];
    while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
}

/// The standard reason phrase for the statuses local services send.
pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests;
