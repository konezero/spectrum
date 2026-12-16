use super::*;
use std::sync::{Arc, Mutex};

#[test]
fn the_discovery_text_round_trips_and_rejects_garbage() {
    let e = Endpoint {
        port: 4321,
        token: "ab12".into(),
    };
    assert_eq!(Endpoint::parse(&e.to_file_text()), Ok(e));
    assert!(Endpoint::parse("port=1\n").is_err());
    assert!(Endpoint::parse("port=x\ntoken=t\n").is_err());
    assert!(Endpoint::parse("port=1\ntoken=\n").is_err());
}

#[test]
fn bytes_are_written_in_base64() {
    for (bytes, text) in [
        (&b""[..], ""),
        (b"f", "Zg=="),
        (b"fo", "Zm8="),
        (b"foo", "Zm9v"),
        (b"foobar", "Zm9vYmFy"),
        (&[0xff, 0xfe, 0xfd, 0x00], "//79AA=="),
    ] {
        assert_eq!(base64(bytes), text);
    }
}

#[test]
fn json_strings_are_escaped() {
    assert_eq!(
        json_string("a\"b\\c\n\u{1}이건"),
        r#""a\"b\\c\n\u0001이건""#
    );
}

#[test]
fn a_request_proves_the_token_without_sending_it() {
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        // Read the whole request (head and body may arrive separately) before
        // answering, as a real server must.
        let mut req = Vec::new();
        let mut buf = [0u8; 4096];
        while !String::from_utf8_lossy(&req).ends_with(r#"{"text":"hi"}"#) {
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0, "the request ended early");
            req.extend_from_slice(&buf[..n]);
        }
        // This listener does not hold the token, so it cannot sign its answer.
        s.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{}")
            .unwrap();
        String::from_utf8(req).unwrap()
    });
    let error = request(
        &Endpoint {
            port,
            token: "secret".into(),
        },
        "POST",
        "/v1/messages",
        Some(r#"{"text":"hi"}"#),
    )
    .unwrap_err();
    let req = server.join().unwrap();
    assert_eq!(error.kind, IpcErrorKind::Unverified, "{error}");
    assert_eq!(error.contract_kind(), "permission_denied");
    assert!(req.starts_with("POST /v1/messages HTTP/1.1\r\n"), "{req}");
    assert!(
        req.contains("\r\nAuthorization: Spectrum-HMAC-SHA256 nonce="),
        "{req}"
    );
    assert!(!req.contains("secret"), "the token crossed the wire: {req}");
    assert!(req.ends_with(r#"{"text":"hi"}"#), "{req}");
}

#[test]
fn a_missing_app_is_a_clear_error() {
    let err = Endpoint::read(Path::new("/nonexistent/spectrum-canvas/api")).unwrap_err();
    assert!(
        err.detail.contains("cannot read local service endpoint"),
        "{err}"
    );
    assert_eq!(err.kind, IpcErrorKind::Unavailable);
}

#[test]
fn refuses_a_response_that_exceeds_the_limit() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut bytes = [0; 1024];
        let _ = stream.read(&mut bytes).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 67108865\r\n\r\n")
            .unwrap();
    });
    let result = request(
        &Endpoint {
            port,
            token: "test".into(),
        },
        "GET",
        "/",
        None,
    );
    assert!(result.unwrap_err().detail.contains("size limit"));
    server.join().unwrap();
}

#[test]
fn refuses_oversized_response_headers() {
    for response in [
        format!("HTTP/1.1 200 OK\r\nX-Large: {}\r\n\r\n", "a".repeat(65_536)),
        format!(
            "HTTP/1.1 200 OK\r\n{}\r\n",
            "X-A: 1234567890\r\n".repeat(4_100)
        ),
    ] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0; 1024];
            let _ = stream.read(&mut bytes);
            let _ = stream.write_all(response.as_bytes());
        });
        let result = request(
            &Endpoint {
                port,
                token: "test".into(),
            },
            "GET",
            "/",
            None,
        );
        let error = result.unwrap_err();
        assert_eq!(error.kind, IpcErrorKind::TooLarge);
        assert!(error.detail.contains("headers exceed the size limit"));
        server.join().unwrap();
    }
}

#[test]
fn discovery_tokens_cannot_inject_headers_and_ports_must_be_usable() {
    assert!(Endpoint::parse("port=0\ntoken=abc\n").is_err());
    let long = "a".repeat(MAX_TOKEN_LEN + 1);
    for token in ["a b", "a\rX-Evil: 1", "a:b", long.as_str()] {
        let error = Endpoint::parse(&format!("port=1\ntoken={token}\n")).unwrap_err();
        assert_eq!(error.kind, IpcErrorKind::InvalidDiscovery);
        assert!(!error.detail.contains("Evil"), "{error}");
    }
    assert!(Endpoint::parse(&format!("port=1\ntoken={}\n", "a".repeat(MAX_TOKEN_LEN))).is_ok());
    // An endpoint built by hand is checked again before anything is sent.
    let error = request(
        &Endpoint {
            port: 1,
            token: "x\r\nHost: evil".into(),
        },
        "GET",
        "/",
        None,
    )
    .unwrap_err();
    assert_eq!(error.kind, IpcErrorKind::InvalidDiscovery);
}

#[test]
fn the_endpoint_debug_form_hides_the_token() {
    let text = format!(
        "{:?}",
        Endpoint {
            port: 9,
            token: "very-secret".into()
        }
    );
    assert!(!text.contains("very-secret"), "{text}");
}

fn scratch_dir(name: &str) -> PathBuf {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "spectrum-local-ipc-{name}-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn discovery_is_replaced_whole_and_removed_only_by_its_owner() {
    let dir = scratch_dir("discovery");
    let path = dir.join("nested").join("api");
    let first = Endpoint {
        port: 1000,
        token: "first".into(),
    };
    let second = Endpoint {
        port: 2000,
        token: "second".into(),
    };
    write_discovery(&path, &first).unwrap();
    assert_eq!(Endpoint::read(&path).unwrap(), first);
    write_discovery(&path, &second).unwrap();
    assert_eq!(Endpoint::read(&path).unwrap(), second);
    // No temporary file is left behind.
    let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("api")]);
    // The older instance exits: it must not delete the newer instance's file.
    assert!(!remove_discovery(&path, &first));
    assert!(path.exists());
    assert!(remove_discovery(&path, &second));
    assert!(!path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        write_discovery(&path, &first).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_oversized_discovery_file_is_refused() {
    let dir = scratch_dir("large");
    let path = dir.join("api");
    std::fs::write(&path, format!("port=1\ntoken=a\n{}", "#".repeat(5000))).unwrap();
    assert_eq!(
        Endpoint::read(&path).unwrap_err().kind,
        IpcErrorKind::InvalidDiscovery
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_closed_port_is_unavailable_not_a_protocol_error() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let error = request(
        &Endpoint {
            port,
            token: "t".into(),
        },
        "GET",
        "/v1/state",
        None,
    )
    .unwrap_err();
    assert_eq!(error.kind, IpcErrorKind::Unavailable, "{error}");
    assert_eq!(error.contract_kind(), "unsupported");
}

#[test]
fn a_garbled_or_conflicting_response_is_a_protocol_error() {
    for answer in [
        "SSH-2.0-OpenSSH\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 3\r\n\r\n{}",
        "HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\n",
    ] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0; 1024];
            let _ = stream.read(&mut bytes);
            let _ = stream.write_all(answer.as_bytes());
        });
        let error = request(
            &Endpoint {
                port,
                token: "t".into(),
            },
            "GET",
            "/",
            None,
        )
        .unwrap_err();
        assert_eq!(error.kind, IpcErrorKind::Protocol, "{answer}: {error}");
        server.join().unwrap();
    }
}

#[test]
fn loopback_hosts_are_recognized() {
    for host in [
        "127.0.0.1",
        "127.0.0.1:8080",
        "localhost",
        "LOCALHOST:1",
        "[::1]",
        "[::1]:65535",
    ] {
        assert!(loopback_host(host), "{host}");
    }
    for host in [
        "",
        "evil.example",
        "evil.example:80",
        "127.0.0.1.evil.example",
        "127.0.0.1:",
        "127.0.0.1:0",
        "127.0.0.1:+80",
        "127.0.0.1:70000",
        "[::1]x",
        "[::2]",
        "::1",
        "0.0.0.0",
        "localhost.:80",
    ] {
        assert!(!loopback_host(host), "{host}");
    }
}

/// Sends `raw` to a server running `read_request` and returns what it decided.
fn serve_raw(raw: Vec<u8>, limits: Limits) -> Result<Request, Rejection> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let client = std::thread::spawn(move || {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // The server may refuse and close before everything is written.
        let _ = stream.write_all(&raw);
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut rest = Vec::new();
        let _ = stream.read_to_end(&mut rest);
    });
    let (stream, _) = listener.accept().unwrap();
    let outcome = read_request(&stream, &ServerAuth::new("good-token"), limits);
    drop(stream);
    client.join().unwrap();
    outcome
}

fn proof(token: &str, method: &str, target: &str) -> String {
    auth::authorization(
        token,
        method,
        target,
        &Nonce::random().unwrap(),
        auth::unix_now(),
    )
}

fn head(extra: &str) -> String {
    format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1:5\r\nAuthorization: {}\r\n{extra}",
        proof("good-token", "POST", "/v1/messages")
    )
}

#[test]
fn the_server_accepts_a_well_formed_authenticated_request() {
    let request = serve_raw(
        format!("{}Content-Length: 4\r\n\r\nbody", head("")).into_bytes(),
        Limits::default(),
    )
    .unwrap();
    assert_eq!(
        (
            request.method.as_str(),
            request.target.as_str(),
            &request.body[..]
        ),
        ("POST", "/v1/messages", &b"body"[..])
    );
}

#[test]
fn the_client_and_server_agree() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let auth = ServerAuth::new("shared");
        let request = read_request(&stream, &auth, Limits::default()).unwrap();
        write_response(
            &mut stream,
            &auth,
            Some(&request.nonce),
            200,
            "text/plain",
            &[("X-Extra", "1".into())],
            b"ok",
        )
        .unwrap();
        request
    });
    let response = request(
        &Endpoint {
            port,
            token: "shared".into(),
        },
        "POST",
        "/v1/pointer",
        Some(r#"{"x":1}"#),
    )
    .unwrap();
    let seen = server.join().unwrap();
    assert_eq!(response.text(), "ok");
    assert_eq!(response.header("x-extra"), Some("1"));
    assert_eq!(seen.body, br#"{"x":1}"#);
}

#[test]
fn the_server_refuses_what_it_must() {
    let refused = |raw: String| serve_raw(raw.into_bytes(), Limits::default()).unwrap_err();
    // Proof: missing, the bare token, a wrong key, made for another request, or
    // reformatted. The body is not read.
    for authorization in [
        String::new(),
        "Authorization: Bearer good-token\r\n".into(),
        format!("Authorization: {}\r\n", proof("good-tokeN", "GET", "/")),
        format!(
            "Authorization: {}\r\n",
            proof("good-token", "GET", "/other")
        ),
        format!("Authorization: {}\r\n", proof("good-token", "POST", "/")),
        format!(
            "Authorization: {}\r\n",
            proof("good-token", "GET", "/").replace(", ", ",")
        ),
    ] {
        let raw = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n{authorization}Content-Length: 999999999\r\n\r\n"
        );
        let rejection = refused(raw);
        assert_eq!(
            (rejection.status, rejection.kind),
            (401, "unauthorized"),
            "{authorization:?}"
        );
        assert_eq!(rejection.nonce, None);
    }
    // Browsers and DNS rebinding, even with the right token.
    let origin = refused(head("Origin: http://evil.example\r\n\r\n"));
    assert_eq!((origin.status, origin.kind), (403, "permission_denied"));
    let rebinding = refused(
        "GET / HTTP/1.1\r\nHost: evil.example:5\r\nAuthorization: Bearer good-token\r\n\r\n".into(),
    );
    assert_eq!(
        (rebinding.status, rebinding.kind),
        (403, "permission_denied")
    );
    // Framing that could be read two ways, and malformed headers.
    for extra in [
        "Content-Length: 1\r\nContent-Length: 2\r\n\r\nab",
        "Content-Length: x\r\n\r\n",
        "Content-Length: -1\r\n\r\n",
        "Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        "Host: localhost\r\n\r\n",
        "Authorization: Bearer good-token\r\n\r\n",
        "No colon here\r\n\r\n",
        " Folded: header\r\n\r\n",
    ] {
        assert_eq!(refused(head(extra)).status, 400, "{extra:?}");
    }
    for line in [
        "DELETE / HTTP/1.1\r\n",
        "GET relative HTTP/1.1\r\n",
        "GET / HTTP/2\r\n",
        "GET / HTTP/1.1 extra\r\n",
    ] {
        let raw = format!("{line}Host: 127.0.0.1\r\nAuthorization: Bearer good-token\r\n\r\n");
        assert_eq!(refused(raw).status, 400, "{line:?}");
    }
    // HTTP/1.1 requires Host.
    assert_eq!(
        refused("GET / HTTP/1.1\r\nAuthorization: Bearer good-token\r\n\r\n".into()).status,
        400
    );
    // Limits.
    let too_large = refused(head("Content-Length: 65537\r\n\r\n"));
    assert_eq!((too_large.status, too_large.kind), (413, "too_large"));
    let long_header = refused(head(&format!("X-Pad: {}\r\n\r\n", "a".repeat(20_000))));
    assert_eq!(
        (long_header.status, long_header.kind),
        (431, "quota_exceeded")
    );
    let many_headers = refused(head(&format!("{}\r\n", "X-A: 1\r\n".repeat(70))));
    assert_eq!(many_headers.status, 431);
    // A body shorter than announced, then the connection closes.
    assert_eq!(refused(head("Content-Length: 10\r\n\r\nabc")).status, 400);
    // Not UTF-8 in the head.
    let mut raw = head("X-Bytes: ").into_bytes();
    raw.extend_from_slice(b"\xff\xfe\r\n\r\n");
    assert_eq!(serve_raw(raw, Limits::default()).unwrap_err().status, 400);
}

#[test]
fn a_request_that_trickles_in_hits_the_deadline() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let client_stop = Arc::clone(&stop);
    let client = std::thread::spawn(move || {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // One byte every 50 ms: each read succeeds well within a per-read timeout,
        // so only a whole-request deadline stops it.
        let slow = format!("GET / HTTP/1.1\r\nX-Slow: {}", "a".repeat(200));
        for byte in slow.bytes() {
            if client_stop.load(Ordering::SeqCst) || stream.write_all(&[byte]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let (stream, _) = listener.accept().unwrap();
    let started = Instant::now();
    let outcome = read_request(
        &stream,
        &ServerAuth::new("good-token"),
        Limits {
            deadline: Duration::from_millis(400),
            ..Limits::default()
        },
    );
    let elapsed = started.elapsed();
    stop.store(true, Ordering::SeqCst);
    drop(stream);
    client.join().unwrap();
    let rejection = outcome.unwrap_err();
    assert_eq!((rejection.status, rejection.kind), (408, "busy"));
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
}

#[test]
fn tokens_compare_only_when_equal() {
    assert!(same_token("abc", "abc"));
    assert!(!same_token("abc", "abd"));
    assert!(!same_token("abc", "abcd"));
    assert!(!same_token("", "a"));
}

#[test]
fn sha256_and_hmac_match_the_published_vectors() {
    use crypto::{hex, hmac_sha256, sha256};
    for (input, digest) in [
        (
            &b""[..],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            b"abc",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
    ] {
        assert_eq!(hex(&sha256(input)), digest);
    }
    // One million 'a'.
    assert_eq!(
        hex(&sha256(&vec![b'a'; 1_000_000])),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
    // RFC 4231 cases 1, 2 and 6 (a key longer than the block).
    for (key, parts, mac) in [
        (
            vec![0x0b; 20],
            vec![&b"Hi "[..], b"There"],
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        ),
        (
            b"Jefe".to_vec(),
            vec![&b"what do ya want for nothing?"[..]],
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
        ),
        (
            vec![0xaa; 131],
            vec![&b"Test Using Larger Than Block-Size Key - Hash Key First"[..]],
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
        ),
    ] {
        assert_eq!(hex(&hmac_sha256(&key, &parts)), mac);
    }
    assert_eq!(crypto::unhex::<2>("0aff"), Some([0x0a, 0xff]));
    assert_eq!(crypto::unhex::<2>("0AFF"), None);
    assert_eq!(crypto::unhex::<2>("0af"), None);
}

#[test]
fn the_server_refuses_stale_replayed_and_forged_proofs() {
    let auth = ServerAuth::new("good-token");
    let now = auth::unix_now();
    let nonce = Nonce::random().unwrap();
    let presented = auth::authorization("good-token", "GET", "/v1/state", &nonce, now);
    assert_eq!(
        auth.check("GET", "/v1/state", Some(&presented), now),
        Ok(nonce)
    );
    // The same proof again: a replay, even within the freshness window.
    let replay = auth
        .check("GET", "/v1/state", Some(&presented), now + 1)
        .unwrap_err();
    assert_eq!(
        (replay.status, replay.detail),
        (401, "the request was already used")
    );
    // Too old or too far ahead.
    let window = auth::FRESHNESS.as_secs();
    for time in [now - window - 1, now + window + 1] {
        let old = auth::authorization("good-token", "GET", "/", &Nonce::random().unwrap(), time);
        let rejection = auth.check("GET", "/", Some(&old), now).unwrap_err();
        assert_eq!(rejection.status, 401, "{time}");
        assert!(rejection.detail.contains("not fresh"));
    }
    // A forged proof is refused before it is remembered: the memory does not grow.
    let forged = auth::authorization("guess", "GET", "/", &Nonce::random().unwrap(), now);
    assert_eq!(
        auth.check("GET", "/", Some(&forged), now)
            .unwrap_err()
            .status,
        401
    );
    // An accepted nonce is forgotten once it could no longer be fresh.
    let later = now + 2 * window + 1;
    let again = auth::authorization("good-token", "GET", "/v1/state", &nonce, later);
    assert!(auth.check("GET", "/v1/state", Some(&again), later).is_ok());
}

#[test]
fn a_replayed_request_is_refused_over_the_wire() {
    let auth = Arc::new(ServerAuth::new("good-token"));
    let raw = format!("{}\r\n", head("Content-Length: 0\r\n"));
    let send = |auth: Arc<ServerAuth>| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let raw = raw.clone();
        let client = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let _ = stream.write_all(raw.as_bytes());
            let _ = stream.shutdown(std::net::Shutdown::Write);
        });
        let (stream, _) = listener.accept().unwrap();
        let outcome = read_request(&stream, &auth, Limits::default());
        client.join().unwrap();
        outcome
    };
    assert!(send(Arc::clone(&auth)).is_ok());
    let replay = send(auth).unwrap_err();
    assert_eq!((replay.status, replay.kind), (401, "unauthorized"));
}

/// Runs a one-shot listener that answers with whatever `answer` makes of the request
/// head, and returns the client's result.
fn against(answer: impl FnOnce(&str) -> Vec<u8> + Send + 'static) -> Result<Response, IpcError> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
            head.push(byte[0]);
        }
        let _ = stream.write_all(&answer(&String::from_utf8(head).unwrap()));
    });
    let result = request(
        &Endpoint {
            port,
            token: "real-token".into(),
        },
        "GET",
        "/v1/state",
        None,
    );
    server.join().unwrap();
    result
}

fn nonce_of(head: &str) -> Nonce {
    let value = head
        .lines()
        .find_map(|line| line.strip_prefix("Authorization: "))
        .unwrap();
    auth::parse_authorization(value).unwrap().nonce
}

fn signed_answer(token: &str, nonce: &Nonce, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_response(
        &mut out,
        &ServerAuth::new(token),
        Some(nonce),
        200,
        "application/json",
        &[],
        body,
    )
    .unwrap();
    out
}

#[test]
fn a_port_squatter_cannot_answer_as_the_service() {
    // The genuine server's answer verifies.
    let ok = against(|head| signed_answer("real-token", &nonce_of(head), b"{}")).unwrap();
    assert_eq!(ok.text(), "{}");
    // No proof, a proof under another token, a proof for another nonce, and a
    // genuine proof attached to a different body are all refused.
    type Answer = Box<dyn FnOnce(&str) -> Vec<u8> + Send>;
    let cases: Vec<Answer> = vec![
        Box::new(|_| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec()),
        Box::new(|head| signed_answer("guessed-token", &nonce_of(head), b"{}")),
        Box::new(|_| signed_answer("real-token", &Nonce::random().unwrap(), b"{}")),
        Box::new(|head| {
            let mut answer = signed_answer("real-token", &nonce_of(head), b"{}");
            let end = answer.len();
            answer.splice(end - 2.., *b"[]");
            answer
        }),
    ];
    for answer in cases {
        let error = against(answer).unwrap_err();
        assert_eq!(error.kind, IpcErrorKind::Unverified, "{error}");
    }
}

#[test]
fn a_recorded_response_does_not_verify_for_a_new_request() {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let keep = Arc::clone(&recorded);
    against(move |head| {
        let answer = signed_answer("real-token", &nonce_of(head), br#"{"real":true}"#);
        *keep.lock().unwrap() = answer.clone();
        answer
    })
    .unwrap();
    let replayed = recorded.lock().unwrap().clone();
    let error = against(move |_| replayed).unwrap_err();
    assert_eq!(error.kind, IpcErrorKind::Unverified, "{error}");
}

fn start_server(max: usize, deadline: Duration) -> Endpoint {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let auth = Arc::new(ServerAuth::new("pool-token"));
    std::thread::spawn(move || {
        serve_connections(listener, max, move |mut stream| {
            let limits = Limits {
                deadline,
                ..Limits::default()
            };
            let (status, nonce, body) = match read_request(&stream, &auth, limits) {
                Ok(request) => (200, Some(request.nonce), request.target.into_bytes()),
                Err(rejection) => (rejection.status, rejection.nonce, Vec::new()),
            };
            let _ = write_response(
                &mut stream,
                &auth,
                nonce.as_ref(),
                status,
                "text/plain",
                &[],
                &body,
            );
        });
    });
    Endpoint {
        port,
        token: "pool-token".into(),
    }
}

/// A connection that sends half a request head and then waits.
fn stalled(port: u16) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.").unwrap();
    stream
}

#[test]
fn a_slow_client_does_not_block_another() {
    let endpoint = start_server(4, Duration::from_secs(5));
    let slow = stalled(endpoint.port);
    let started = Instant::now();
    let response = request(&endpoint, "GET", "/v1/state", None).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(response.text(), "/v1/state");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    drop(slow);
}

#[test]
fn past_the_connection_cap_a_client_is_told_busy() {
    let endpoint = start_server(1, Duration::from_secs(3));
    let slow = stalled(endpoint.port);
    // Let the accept loop hand the stalled connection its slot.
    std::thread::sleep(Duration::from_millis(200));
    let error = request(&endpoint, "GET", "/v1/state", None).unwrap_err();
    assert_eq!(error.kind, IpcErrorKind::Busy, "{error}");
    assert_eq!(error.contract_kind(), "busy");
    drop(slow);
    // Once the slot frees, requests succeed again.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match request(&endpoint, "GET", "/again", None) {
            Ok(response) => {
                assert_eq!(response.text(), "/again");
                break;
            }
            Err(error) if error.kind == IpcErrorKind::Busy && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => panic!("{error}"),
        }
    }
}

#[cfg(windows)]
#[test]
fn the_discovery_file_is_readable_only_by_the_current_user_on_windows() {
    let dir = scratch_dir("acl");
    let path = dir.join("api");
    write_discovery(
        &path,
        &Endpoint {
            port: 1,
            token: "acl".into(),
        },
    )
    .unwrap();
    let sid = windows_acl::current_user_sid().unwrap();
    assert!(sid.starts_with("S-1-"), "{sid}");
    // Read the DACL itself, not its SDDL: SDDL prints well-known accounts as
    // aliases (the built-in Administrator as `LA`), not as their SIDs.
    let (protected, aces) = windows_acl::dacl_entries(&path).unwrap();
    // Protected, so nothing is inherited from the directory, and one ACE: the user,
    // full file access, allowed, not inherited.
    assert!(protected, "{aces:?}");
    assert_eq!(aces.len(), 1, "{aces:?}");
    let ace = &aces[0];
    assert_eq!(ace.kind, 0, "ACCESS_ALLOWED_ACE_TYPE: {ace:?}");
    assert_eq!(ace.flags, 0, "no inheritance flags: {ace:?}");
    assert_eq!(ace.mask, 0x001F_01FF, "FILE_ALL_ACCESS: {ace:?}");
    assert!(ace.is_current_user, "{ace:?}");
    assert_eq!(ace.sid, sid, "{ace:?}");
    assert_eq!(Endpoint::read(&path).unwrap().token, "acl");
    let _ = std::fs::remove_dir_all(dir);
}
