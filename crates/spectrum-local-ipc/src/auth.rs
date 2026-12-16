//! Mutual challenge-response over the shared token. The token never crosses the wire:
//!
//! - The client sends `Authorization: Spectrum-HMAC-SHA256 nonce=N, time=T, proof=P`
//!   with a fresh random 256-bit nonce `N`, its clock `T` in Unix seconds, and
//!   `P = HMAC-SHA256(token, "spectrum-local-ipc/1 request\n" method "\n" target "\n"
//!   N "\n" T)`. The server accepts `P` only if it matches, `T` is within
//!   [`FRESHNESS`] of its clock, and `N` was not used before (it remembers nonces for
//!   as long as they would be fresh), so a captured request cannot be replayed.
//! - The server answers with `X-Spectrum-Server-Proof: HMAC-SHA256(token,
//!   "spectrum-local-ipc/1 response\n" N "\n" status "\n" content-type "\n"
//!   hex(SHA-256(body)))`. The client refuses any response without it, so a process
//!   that merely holds the port cannot answer as the service, and a recorded response
//!   does not verify against a new nonce.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::crypto::{constant_time_eq, hex, hmac_sha256, sha256, unhex};
use crate::{IpcError, IpcErrorKind, Rejection};

/// The `Authorization` scheme of a request proof.
pub const AUTH_SCHEME: &str = "Spectrum-HMAC-SHA256";
/// The response header that carries the server's proof.
pub const SERVER_PROOF_HEADER: &str = "X-Spectrum-Server-Proof";
/// How far a request's time may differ from the server's clock.
pub const FRESHNESS: Duration = Duration::from_secs(60);
/// The most nonces a server remembers; past it, fresh requests are refused as busy
/// until older nonces expire. Only requests with a valid proof are remembered.
pub const MAX_REMEMBERED: usize = 4096;

const REQUEST_LABEL: &[u8] = b"spectrum-local-ipc/1 request\n";
const RESPONSE_LABEL: &[u8] = b"spectrum-local-ipc/1 response\n";

/// A request's random challenge. Not secret.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Nonce(pub [u8; 32]);

impl fmt::Debug for Nonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Nonce({})", hex(&self.0))
    }
}

impl Nonce {
    pub fn random() -> Result<Self, IpcError> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| {
            IpcError::new(
                IpcErrorKind::Unavailable,
                format!("no randomness for a request nonce: {e}"),
            )
        })?;
        Ok(Self(bytes))
    }

    pub fn hex(&self) -> String {
        hex(&self.0)
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn request_proof(token: &str, method: &str, target: &str, nonce: &Nonce, time: u64) -> [u8; 32] {
    hmac_sha256(
        token.as_bytes(),
        &[
            REQUEST_LABEL,
            method.as_bytes(),
            b"\n",
            target.as_bytes(),
            b"\n",
            nonce.hex().as_bytes(),
            b"\n",
            time.to_string().as_bytes(),
        ],
    )
}

/// The `Authorization` header value a client sends.
pub fn authorization(token: &str, method: &str, target: &str, nonce: &Nonce, time: u64) -> String {
    format!(
        "{AUTH_SCHEME} nonce={}, time={time}, proof={}",
        nonce.hex(),
        hex(&request_proof(token, method, target, nonce, time))
    )
}

/// What a request presented; only the exact form `authorization` writes is accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Presented {
    pub nonce: Nonce,
    pub time: u64,
    proof: [u8; 32],
}

pub fn parse_authorization(value: &str) -> Option<Presented> {
    let rest = value.strip_prefix(AUTH_SCHEME)?.strip_prefix(' ')?;
    let mut fields = rest.split(", ");
    let nonce = fields.next()?.strip_prefix("nonce=")?;
    let time = fields.next()?.strip_prefix("time=")?;
    let proof = fields.next()?.strip_prefix("proof=")?;
    if fields.next().is_some()
        || time.is_empty()
        || time.len() > 20
        || !time.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(Presented {
        nonce: Nonce(unhex(nonce)?),
        time: time.parse().ok()?,
        proof: unhex(proof)?,
    })
}

/// The server proof for a response to `nonce`.
pub fn response_proof(
    token: &str,
    nonce: &Nonce,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> String {
    hex(&hmac_sha256(
        token.as_bytes(),
        &[
            RESPONSE_LABEL,
            nonce.hex().as_bytes(),
            b"\n",
            status.to_string().as_bytes(),
            b"\n",
            content_type.as_bytes(),
            b"\n",
            hex(&sha256(body)).as_bytes(),
        ],
    ))
}

/// Whether `presented` is the server's proof for this response.
pub(crate) fn response_verifies(
    token: &str,
    nonce: &Nonce,
    status: u16,
    content_type: &str,
    body: &[u8],
    presented: Option<&str>,
) -> bool {
    let expected = response_proof(token, nonce, status, content_type, body);
    presented.is_some_and(|p| constant_time_eq(p.as_bytes(), expected.as_bytes()))
}

/// The server's side: the token and the nonces it has already accepted.
pub struct ServerAuth {
    token: String,
    seen: Mutex<HashMap<Nonce, u64>>,
}

/// Never prints the token.
impl fmt::Debug for ServerAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerAuth")
            .field("token", &"<redacted>")
            .finish_non_exhaustive()
    }
}

const UNAUTHORIZED: Rejection = crate::reject(401, "unauthorized", "missing or wrong proof");

impl ServerAuth {
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            seen: Mutex::new(HashMap::new()),
        }
    }

    /// Checks a request's `Authorization` value at the server time `now`. The proof is
    /// checked first, so an unauthenticated caller cannot fill the nonce memory.
    pub fn check(
        &self,
        method: &str,
        target: &str,
        authorization: Option<&str>,
        now: u64,
    ) -> Result<Nonce, Rejection> {
        let presented = authorization
            .and_then(parse_authorization)
            .ok_or(UNAUTHORIZED)?;
        let expected = request_proof(
            &self.token,
            method,
            target,
            &presented.nonce,
            presented.time,
        );
        if !constant_time_eq(&expected, &presented.proof) {
            return Err(UNAUTHORIZED);
        }
        let window = FRESHNESS.as_secs();
        if presented.time.abs_diff(now) > window {
            return Err(crate::reject(
                401,
                "unauthorized",
                "the request is not fresh (check the clock)",
            ));
        }
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        seen.retain(|_, time| time.saturating_add(window) >= now);
        if seen.contains_key(&presented.nonce) {
            return Err(crate::reject(
                401,
                "unauthorized",
                "the request was already used",
            ));
        }
        if seen.len() >= MAX_REMEMBERED {
            return Err(crate::reject(503, "busy", "too many recent requests"));
        }
        seen.insert(presented.nonce, presented.time);
        Ok(presented.nonce)
    }

    /// The proof header value for a response to `nonce`.
    pub fn sign(&self, nonce: &Nonce, status: u16, content_type: &str, body: &[u8]) -> String {
        response_proof(&self.token, nonce, status, content_type, body)
    }
}
