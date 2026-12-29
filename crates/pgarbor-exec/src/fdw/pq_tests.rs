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
