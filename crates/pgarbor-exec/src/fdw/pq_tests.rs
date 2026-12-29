use super::*;
use std::net::TcpListener;

#[test]
fn rejects_scram_auth_skip_before_server_final() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        // Send AuthenticationSASL (10) with SCRAM-SHA-256
        let mut sasl = 10u32.to_be_bytes().to_vec();
        sasl.extend_from_slice(b"SCRAM-SHA-256\0\0");
        sock.write_all(&message(b'R', &sasl)).unwrap();
        // Read client SASLInitialResponse
        let _ = sock.read(&mut buf).unwrap();
        // Maliciously skip AuthenticationSASLContinue (11) & Final (12), jump straight to Ok (0)
        sock.write_all(&message(b'R', &0u32.to_be_bytes())).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
    });
    let target = Target {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: "postgres".into(),
        password: "secret".into(),
        dbname: "postgres".into(),
        sslmode: "disable".into(),
        connect_timeout: Some(Duration::from_secs(5)),
        startup: Vec::new(),
    };
    let res = Conn::connect(&target, &|| Ok(())).unwrap();
    let err = match res {
        Ok(_) => panic!("expected SCRAM auth-skip rejection"),
        Err(e) => e,
    };
    assert!(
        err.contains("server did not prove it knows the password"),
        "unexpected error: {err}"
    );
    server.join().unwrap();
}

fn mock_conn(server_fn: impl FnOnce(TcpStream) + Send + 'static) -> (Conn, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        server_fn(sock);
    });
    let target = Target {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: "postgres".into(),
        password: "secret".into(),
        dbname: "postgres".into(),
        sslmode: "disable".into(),
        connect_timeout: Some(Duration::from_secs(5)),
        startup: Vec::new(),
    };
    let conn = Conn::connect(&target, &|| Ok(())).unwrap().expect("mock connect ok");
    (conn, handle)
}

fn row_desc_one_col() -> Vec<u8> {
    let mut b = 1u16.to_be_bytes().to_vec();
    b.extend_from_slice(b"c\0");
    b.extend_from_slice(&[0u8; 18]);
    message(b'T', &b)
}

#[test]
fn rejects_excessive_scram_iterations() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        let mut sasl = 10u32.to_be_bytes().to_vec();
        sasl.extend_from_slice(b"SCRAM-SHA-256\0\0");
        sock.write_all(&message(b'R', &sasl)).unwrap();
        let n = sock.read(&mut buf).unwrap();
        let first = String::from_utf8_lossy(&buf[..n]);
        let nonce = first.split("r=").nth(1).unwrap_or("x").trim_end_matches('\0');
        let mut cont = 11u32.to_be_bytes().to_vec();
        cont.extend_from_slice(format!("r={nonce}srv,s=AAAA,i={}", MAX_SCRAM_ITERATIONS + 1).as_bytes());
        sock.write_all(&message(b'R', &cont)).unwrap();
    });
    let target = Target {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: "postgres".into(),
        password: "secret".into(),
        dbname: "postgres".into(),
        sslmode: "disable".into(),
        connect_timeout: Some(Duration::from_secs(5)),
        startup: Vec::new(),
    };
    let err = match Conn::connect(&target, &|| Ok(())) {
        Ok(Err(e)) => e,
        _ => panic!("expected SCRAM iteration limit rejection"),
    };
    assert!(err.contains("invalid SCRAM response"), "unexpected error: {err}");
    server.join().unwrap();
}

#[test]
fn rejects_invalid_negative_column_len_as_protocol_violation() {
    let (mut conn, handle) = mock_conn(|mut sock| {
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        sock.write_all(&message(b'R', &0u32.to_be_bytes())).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
        let _ = sock.read(&mut buf).unwrap();
        sock.write_all(&row_desc_one_col()).unwrap();
        let mut d = 1u16.to_be_bytes().to_vec();
        d.extend_from_slice(&(-2i32).to_be_bytes());
        sock.write_all(&message(b'D', &d)).unwrap();
        sock.write_all(&message(b'C', b"SELECT 1\0")).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
    });
    conn.send_query("SELECT 1", &|| Ok(())).unwrap();
    let err = conn.result(&|| Ok(())).err().expect("expected protocol violation");
    assert_eq!(err.sqlstate, SqlState::PROTOCOL_VIOLATION);
    handle.join().unwrap();
}

#[test]
fn bounds_outcome_rows_accumulation() {
    let (mut conn, handle) = mock_conn(|mut sock| {
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        sock.write_all(&message(b'R', &0u32.to_be_bytes())).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
        let _ = sock.read(&mut buf).unwrap();
        sock.write_all(&row_desc_one_col()).unwrap();
        for _ in 0..5 {
            let mut d = 1u16.to_be_bytes().to_vec();
            d.extend_from_slice(&64i32.to_be_bytes());
            d.extend_from_slice(&[b'a'; 64]);
            sock.write_all(&message(b'D', &d)).unwrap();
        }
        sock.write_all(&message(b'C', b"SELECT 5\0")).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
    });
    conn.send_query("SELECT x", &|| Ok(())).unwrap();
    let err = conn.result_with_limit(&|| Ok(()), 200).err().expect("expected limit exceeded");
    assert_eq!(err.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    handle.join().unwrap();
}

#[test]
fn rejects_cleartext_auth_unless_sslmode_disable() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        sock.write_all(&message(b'R', &3u32.to_be_bytes())).unwrap();
    });
    let target = Target {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: "postgres".into(),
        password: "secret".into(),
        dbname: "postgres".into(),
        sslmode: "prefer".into(),
        connect_timeout: Some(Duration::from_secs(5)),
        startup: Vec::new(),
    };
    let err = match Conn::connect(&target, &|| Ok(())) {
        Ok(Err(e)) => e,
        _ => panic!("expected cleartext rejection under sslmode=prefer"),
    };
    assert!(err.contains("refusing to send cleartext password"), "unexpected error: {err}");
    server.join().unwrap();
}

#[test]
fn rejects_oversized_header_and_embedded_nul_and_caps_notifications() {
    let mut out = Vec::new();
    assert_eq!(cstr(&mut out, "abc\0def").unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);

    let (mut conn, handle) = mock_conn(|mut sock| {
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        sock.write_all(&message(b'R', &0u32.to_be_bytes())).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
        let _ = sock.read(&mut buf).unwrap();
        let mut hdr = vec![b'D'];
        hdr.extend_from_slice(&((MAX_BUFFERED_INPUT as u32) + 1).to_be_bytes());
        let _ = sock.write_all(&hdr);
    });
    conn.send_query("SELECT 1", &|| Ok(())).unwrap();
    let err = conn.result(&|| Ok(())).err().expect("expected oversized message error");
    assert!(err.message.contains("maximum buffered input"), "unexpected error: {}", err.message);
    handle.join().unwrap();

    let (mut conn, handle) = mock_conn(|mut sock| {
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        sock.write_all(&message(b'R', &0u32.to_be_bytes())).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
    });
    let mut nbody = 1i32.to_be_bytes().to_vec();
    nbody.extend_from_slice(b"ch\0payload\0");
    for _ in 0..MAX_NOTIFICATIONS {
        conn.notification(&nbody).unwrap();
    }
    assert_eq!(conn.notification(&nbody).unwrap_err().sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    handle.join().unwrap();
}

#[test]
fn exact_64mib_boundary_completes_and_plus_one_rejected_in_complete_and_would_block() {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let (mut conn, handle) = mock_conn(move |mut sock| {
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        sock.write_all(&message(b'R', &0u32.to_be_bytes())).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
        let _ = done_rx.recv();
    });
    // Exact MAX_BUFFERED_INPUT total frame size = 1 tag + (MAX_BUFFERED_INPUT - 1) length.
    let exact_len = (MAX_BUFFERED_INPUT - 1) as u32;
    conn.input.clear();
    conn.input.push(b'D');
    conn.input.extend_from_slice(&exact_len.to_be_bytes());
    // Not yet complete until all MAX_BUFFERED_INPUT bytes are present.
    assert_eq!(conn.complete().unwrap(), None);
    conn.input.resize(MAX_BUFFERED_INPUT, 0);
    assert_eq!(conn.complete().unwrap(), Some(MAX_BUFFERED_INPUT));

    // length == MAX_BUFFERED_INPUT implies wire frame size MAX_BUFFERED_INPUT + 1 -> rejected.
    let over_len = MAX_BUFFERED_INPUT as u32;
    conn.input.clear();
    conn.input.push(b'D');
    conn.input.extend_from_slice(&over_len.to_be_bytes());
    let err = conn.complete().unwrap_err();
    assert!(err.message.contains("maximum buffered input"), "got: {}", err.message);

    // would_block must also reject oversized headers instead of returning busy forever.
    conn.busy = true;
    let err = conn.would_block(&|| Ok(())).unwrap_err();
    assert!(err.message.contains("maximum buffered input"), "got: {}", err.message);
    let _ = done_tx.send(());
    handle.join().unwrap();
}

#[test]
fn consume_applies_parameter_status_and_surfaces_error_response() {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let (mut conn, handle) = mock_conn(move |mut sock| {
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        sock.write_all(&message(b'R', &0u32.to_be_bytes())).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
        let _ = done_rx.recv();
    });
    // Feed ParameterStatus for DateStyle and verify conn.styles is updated.
    conn.input.extend_from_slice(&message(b'S', b"DateStyle\0ISO, DMY\0"));
    conn.consume(&|| Ok(())).unwrap();
    assert_eq!(
        conn.styles.iter().find(|(k, _)| k == "DateStyle").map(|(_, v)| v.as_str()),
        Some("ISO, DMY")
    );

    // Feed unsolicited ErrorResponse and verify it is surfaced and stored in last_error.
    conn.input.extend_from_slice(&message(
        b'E',
        b"SFATAL\0C57P01\0Mterminating connection\0Dadmin shutdown\0Hreconnect\0\0",
    ));
    let err = conn.consume(&|| Ok(())).unwrap_err();
    assert_eq!(err.sqlstate, SqlState(*b"57P01"));
    assert_eq!(err.message, "terminating connection");
    assert_eq!(err.detail.as_deref(), Some("admin shutdown"));
    assert_eq!(err.hint.as_deref(), Some("reconnect"));
    assert_eq!(conn.last_error, "FATAL:  terminating connection\n");
    let _ = done_tx.send(());
    handle.join().unwrap();
}

#[test]
fn fill_caps_at_max_buffered_input_so_near_limit_frame_and_trailing_cz_succeed() {
    // Frame of MAX_BUFFERED_INPUT - 16 bytes followed immediately by CommandComplete + ReadyForQuery.
    let frame_total = MAX_BUFFERED_INPUT - 16;
    let body_len = frame_total - 5;
    let (mut conn, handle) = mock_conn(move |mut sock| {
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        sock.write_all(&message(b'R', &0u32.to_be_bytes())).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
        let _ = sock.read(&mut buf).unwrap();
        // Send a harmless NoticeResponse ('N') frame of size frame_total, followed by 'C' and 'Z'.
        let mut hdr = [0u8; 5];
        hdr[0] = b'N';
        hdr[1..5].copy_from_slice(&((body_len + 4) as u32).to_be_bytes());
        sock.write_all(&hdr).unwrap();
        let chunk = [b'x'; 65536];
        let mut rem = body_len - 1;
        while rem > 0 {
            let n = rem.min(chunk.len());
            sock.write_all(&chunk[..n]).unwrap();
            rem -= n;
        }
        sock.write_all(&[0u8]).unwrap();
        sock.write_all(&message(b'C', b"SELECT 0\0")).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
    });
    conn.send_query("SELECT 0", &|| Ok(())).unwrap();
    let out = conn.result(&|| Ok(())).expect("near-64MiB frame + C/Z must succeed");
    assert!(matches!(out, Some(Outcome::Command(ref t)) if t == "SELECT 0"));
    assert!(conn.result(&|| Ok(())).unwrap().is_none());
    handle.join().unwrap();
}

#[test]
fn would_block_and_consume_handle_stream_exceeding_max_buffered_input() {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let (mut conn, handle) = mock_conn(move |mut sock| {
        let mut buf = [0u8; 4096];
        let _ = sock.read(&mut buf).unwrap();
        sock.write_all(&message(b'R', &0u32.to_be_bytes())).unwrap();
        sock.write_all(&message(b'Z', b"I")).unwrap();
        let _ = sock.set_write_timeout(Some(Duration::from_millis(200)));
        // Queue a single complete ParameterStatus message plus extra bytes pushing total > 64 MiB.
        let p = message(b'S', b"DateStyle\0ISO, YMD\0");
        let _ = sock.write_all(&p);
        let pad = [b'z'; 8192];
        let mut sent = p.len();
        while sent < MAX_BUFFERED_INPUT + 16384 && done_rx.try_recv().is_err() {
            if sock.write_all(&pad).is_err() {
                break;
            }
            sent += pad.len();
        }
        let _ = done_rx.recv();
    });
    // Pre-fill just below MAX_BUFFERED_INPUT with a complete ParameterStatus frame followed by incomplete bytes.
    let p = message(b'S', b"DateStyle\0ISO, DMY\0");
    conn.input.clear();
    conn.input.extend_from_slice(&p);
    // An incomplete 'D' frame of size MAX_BUFFERED_INPUT - 1 would exceed budget if fill() didn't cap.
    conn.input.push(b'D');
    conn.input.extend_from_slice(&((MAX_BUFFERED_INPUT - 1) as u32).to_be_bytes());
    conn.input.resize(MAX_BUFFERED_INPUT - 4, 0);
    conn.busy = true;
    // would_block caps fill() to remaining bytes (4) and returns Ok(true) without error.
    assert!(conn.would_block(&|| Ok(())).expect("would_block must cap fill()"));
    assert_eq!(conn.input.len(), MAX_BUFFERED_INPUT);

    // consume() stops cleanly at MAX_BUFFERED_INPUT and drains the complete prefix frame.
    conn.busy = false;
    conn.input.clear();
    conn.input.extend_from_slice(&p);
    conn.input.push(b'D');
    conn.input.extend_from_slice(&((MAX_BUFFERED_INPUT - 1) as u32).to_be_bytes());
    conn.input.resize(MAX_BUFFERED_INPUT, 0);
    conn.consume(&|| Ok(())).expect("consume must cap fill() and drain complete prefix");
    assert_eq!(
        conn.styles.iter().find(|(k, _)| k == "DateStyle").map(|(_, v)| v.as_str()),
        Some("ISO, DMY")
    );
    let _ = done_tx.send(());
    drop(conn);
    handle.join().unwrap();
}
