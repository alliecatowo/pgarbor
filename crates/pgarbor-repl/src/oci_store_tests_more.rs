use super::*;

#[test]
fn strict_status_200_head_digest_and_bare_cr_rejected() {
    // Spawn a tiny one-shot HTTP server returning scripted raw responses.
    let spawn_once = |raw: &'static [u8]| -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || serve_one(&listener, raw));
        format!("http://{addr}")
    };
    let hex = "b".repeat(64);
    let mut cfg = OciConfig::new(spawn_once(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n"), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().head_blob(&hex).is_err());

    let mut cfg = OciConfig::new(spawn_once(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\n\r\nhi"), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().get_blob(&hex).is_err());

    // B-P1-3: 302 redirect fails closed (never followed).
    let mut cfg = OciConfig::new(spawn_once(b"HTTP/1.1 302 Found\r\nLocation: http://evil.example/x\r\nContent-Length: 0\r\n\r\n"), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().get_manifest().is_err());

    // B-P1-3: HEAD 200 with mismatched docker-content-digest -> DATA_CORRUPTED.
    let mut cfg = OciConfig::new(
        spawn_once(b"HTTP/1.1 200 OK\r\nDocker-Content-Digest: sha256:0000000000000000000000000000000000000000000000000000000000000000\r\nContent-Length: 0\r\n\r\n"),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    let err = OciObjectStore::new(cfg).unwrap().head_blob(&hex).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);

    // B-P2-6: bare embedded CR in HTTP header rejected; OCI error message uses "OCI", not "S3".
    let mut cfg = OciConfig::new(
        spawn_once(b"HTTP/1.1 200 OK\r\nX-Evil: a\rb\r\nContent-Length: 0\r\n\r\n"),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    let err = OciObjectStore::new(cfg).unwrap().head_blob(&hex).unwrap_err();
    assert!(err.message.contains("OCI") && !err.message.contains("S3"), "unexpected msg: {}", err.message);
}

#[test]
fn manifest_json_parser_hardening() {
    let hex = "c".repeat(64);
    let hex2 = "d".repeat(64);
    // Duplicate key rejected.
    let dup = format!(
        "{{\"schemaVersion\":2,\"schemaVersion\":2,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{hex}\",\"size\":10}}]}}"
    );
    assert_eq!(parse_manifest_layer_descriptor(&dup, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // Leading zero in number rejected.
    let lz = format!(
        "{{\"schemaVersion\":02,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{hex}\",\"size\":10}}]}}"
    );
    assert_eq!(parse_manifest_layer_descriptor(&lz, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // Multiple matching layers rejected as ambiguous.
    let multi = format!(
        "{{\"schemaVersion\":2,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{hex}\",\"size\":10}},\
{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{hex2}\",\"size\":12}}]}}"
    );
    assert_eq!(parse_manifest_layer_descriptor(&multi, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // Wrong mediaType on title-matched layer rejected.
    let bad_mt = format!(
        "{{\"schemaVersion\":2,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"mediaType\":\"application/octet-stream\",\"digest\":\"sha256:{hex}\",\"size\":10,\
\"annotations\":{{\"{OCI_TITLE_ANNOTATION}\":\"{MANIFEST_KEY}\"}}}}]}}"
    );
    assert_eq!(parse_manifest_layer_descriptor(&bad_mt, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // B-9: Missing mediaType on title-matched layer rejected.
    let missing_mt = format!(
        "{{\"schemaVersion\":2,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"digest\":\"sha256:{hex}\",\"size\":10,\
\"annotations\":{{\"{OCI_TITLE_ANNOTATION}\":\"{MANIFEST_KEY}\"}}}}]}}"
    );
    assert_eq!(parse_manifest_layer_descriptor(&missing_mt, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // Layer size capped at MAX_MANIFEST_BYTES.
    let too_big = format!(
        "{{\"schemaVersion\":2,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{hex}\",\"size\":{}}}]}}",
        MAX_MANIFEST_BYTES + 1
    );
    assert_eq!(parse_manifest_layer_descriptor(&too_big, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);
}

fn parse_content_length_header(raw_headers: &[u8]) -> std::result::Result<Option<usize>, String> {
    let text = std::str::from_utf8(raw_headers).map_err(|_| "invalid UTF-8 in HTTP headers".to_string())?;
    let mut lines = text.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    if req_line.is_empty() || req_line.bytes().any(|b| b == b'\r' || b == b'\n') {
        return Err("malformed HTTP request line".to_string());
    }
    let mut content_length = None;
    for line in lines {
        if line.bytes().any(|b| b == b'\r' || b == b'\n') {
            return Err("bare CR/LF in HTTP header".to_string());
        }
        let (name, value) = line.split_once(':').ok_or_else(|| "malformed HTTP header line".to_string())?;
        let valid_name = !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
        if !valid_name {
            return Err("invalid HTTP header name".to_string());
        }
        if name.eq_ignore_ascii_case("content-length") {
            let trimmed = value.trim_matches(|c| c == ' ' || c == '\t');
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err("invalid Content-Length value".to_string());
            }
            let parsed = trimmed.parse::<usize>().map_err(|_| "Content-Length overflow".to_string())?;
            if content_length.replace(parsed).is_some() {
                return Err("duplicate Content-Length header".to_string());
            }
        }
    }
    Ok(content_length)
}

fn read_http_request(s: &mut std::net::TcpStream) -> std::result::Result<bool, String> {
    const MAX_HEADER_BYTES: usize = 64 * 1024;
    let mut req = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let hdr_end = loop {
        match s.read(&mut chunk) {
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) if req.is_empty() => return Ok(false),
            Ok(0) => return Err("unexpected EOF before end of HTTP headers".to_string()),
            Err(e) => return Err(format!("read HTTP headers: {e}")),
            Ok(n) => {
                req.extend_from_slice(&chunk[..n]);
                if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
                if req.len() > MAX_HEADER_BYTES {
                    return Err("HTTP headers exceed maximum size".to_string());
                }
            }
        }
    };
    let content_length = parse_content_length_header(&req[..hdr_end])?;
    if let Some(cl) = content_length {
        let mut have = req.len().saturating_sub(hdr_end + 4);
        while have < cl {
            let need = (cl - have).min(chunk.len());
            match s.read(&mut chunk[..need]) {
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) => return Err("unexpected EOF in HTTP request body".to_string()),
                Err(e) => return Err(format!("read HTTP request body: {e}")),
                Ok(n) => have += n,
            }
        }
    } else {
        s.set_nonblocking(true).map_err(|e| format!("set_nonblocking(true): {e}"))?;
        let drain_res = loop {
            match s.read(&mut chunk) {
                Ok(0) => break Ok(()),
                Ok(_) => continue,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break Ok(()),
                Err(e) => break Err(format!("drain HTTP request body: {e}")),
            }
        };
        let restore_res = s.set_nonblocking(false).map_err(|e| format!("set_nonblocking(false): {e}"));
        restore_res?;
        drain_res?;
    }
    Ok(true)
}

fn serve_one(listener: &TcpListener, raw: &[u8]) {
    if let Ok((mut s, _)) = listener.accept() {
        let resp = match read_http_request(&mut s) {
            Ok(true) => raw,
            Ok(false) => return,
            Err(_) => b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        };
        let _ = s.write_all(resp);
        let _ = s.flush();
        let _ = s.shutdown(std::net::Shutdown::Write);
    }
}

#[test]
fn mock_http_header_parser_rejects_malformed_lines() {
    assert_eq!(parse_content_length_header(b"PUT /x HTTP/1.1\r\ncOnTeNt-LeNgTh:\t 12 \r\nHost: h").unwrap(), Some(12));
    assert_eq!(parse_content_length_header(b"GET /x HTTP/1.1\r\nHost: h").unwrap(), None);
    for bad in [
        b"PUT /x HTTP/1.1\r\nContent-Length : 5".as_slice(),
        b"PUT /x HTTP/1.1\r\n Content-Length: 5",
        b"PUT /x HTTP/1.1\r\nNoColonHeader",
        b"PUT /x HTTP/1.1\r\nX-A: b\rX-C: d",
        b"PUT /x HTTP/1.1\r\nX-A: b\nX-C: d",
        b"PUT /x HTTP/1.1\r\nContent-Length: +5",
        b"PUT /x HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 5",
        b"PUT /x HTTP/1.1\r\nX-Bad: \xff",
    ] {
        assert!(parse_content_length_header(bad).is_err(), "accepted {bad:?}");
    }
}

#[test]
fn put_status_restricted_and_digest_verified() {
    let data = b"oci-put-test-payload";
    let hex = hex32(&sha256_bytes(data));
    let spawn_upload = |put_resp: String| -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            serve_one(&listener, b"HTTP/1.1 202 Accepted\r\nLocation: /v2/pgarbor/db/blobs/uploads/1\r\nContent-Length: 0\r\n\r\n");
            serve_one(&listener, put_resp.as_bytes());
        });
        format!("http://{addr}")
    };

    // 204 on PUT blob rejected (must be 200 or 201).
    let mut cfg = OciConfig::new(spawn_upload("HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n".into()), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().upload_blob(&hex, data).is_err());

    // 202 on PUT blob rejected.
    let mut cfg = OciConfig::new(spawn_upload("HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".into()), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().upload_blob(&hex, data).is_err());

    // 201 with missing docker-content-digest rejected as DATA_CORRUPTED.
    let mut cfg = OciConfig::new(
        spawn_upload("HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n".into()),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    let err = OciObjectStore::new(cfg).unwrap().upload_blob(&hex, data).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
    assert!(err.message.contains("missing Docker-Content-Digest"), "unexpected msg: {}", err.message);

    // 201 with mismatched docker-content-digest rejected as DATA_CORRUPTED.
    let bad_digest = "0".repeat(64);
    let mut cfg = OciConfig::new(
        spawn_upload(format!("HTTP/1.1 201 Created\r\nDocker-Content-Digest: sha256:{bad_digest}\r\nContent-Length: 0\r\n\r\n")),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    assert_eq!(OciObjectStore::new(cfg).unwrap().upload_blob(&hex, data).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // 200 with matching docker-content-digest succeeds.
    let mut cfg = OciConfig::new(
        spawn_upload(format!("HTTP/1.1 200 OK\r\nDocker-Content-Digest: sha256:{hex}\r\nContent-Length: 0\r\n\r\n")),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().upload_blob(&hex, data).is_ok());

    // PUT manifest: 204 rejected and mismatched docker-content-digest rejected.
    let spawn_manifest_put = |put_resp: String| -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for _ in 0..2 {
                // HEAD empty config + HEAD manifest blob -> 200 present
                serve_one(&listener, b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
            // PUT manifest -> scripted response
            serve_one(&listener, put_resp.as_bytes());
        });
        format!("http://{addr}")
    };

    let mut cfg = OciConfig::new(spawn_manifest_put("HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n".into()), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().put_manifest(data).is_err());

    let mut cfg = OciConfig::new(
        spawn_manifest_put("HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n".into()),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    let err = OciObjectStore::new(cfg).unwrap().put_manifest(data).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
    assert!(err.message.contains("missing Docker-Content-Digest"), "unexpected msg: {}", err.message);

    let mut cfg = OciConfig::new(
        spawn_manifest_put(format!("HTTP/1.1 201 Created\r\nDocker-Content-Digest: sha256:{bad_digest}\r\nContent-Length: 0\r\n\r\n")),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    assert_eq!(OciObjectStore::new(cfg).unwrap().put_manifest(data).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    let empty_hex = hex32(&sha256_bytes(EMPTY_CONFIG_BYTES));
    let manifest_json = encode_oci_manifest(&empty_hex, &hex, data.len());
    let manifest_body_hex = hex32(&sha256_bytes(manifest_json.as_bytes()));
    let mut cfg = OciConfig::new(
        spawn_manifest_put(format!("HTTP/1.1 201 Created\r\nDocker-Content-Digest: sha256:{manifest_body_hex}\r\nContent-Length: 0\r\n\r\n")),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().put_manifest(data).is_ok());
}
