use super::*;

fn http_request(addr: SocketAddr, req: &str) -> String {
    let mut stream = TcpStream::connect(addr).expect("connect metrics");
    stream.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
    stream.write_all(req.as_bytes()).expect("write req");
    stream.flush().expect("flush");
    let mut resp = String::new();
    stream.read_to_string(&mut resp).expect("read resp");
    resp
}

#[test]
fn render_prometheus_format_and_histogram_buckets() {
    let registry = MetricsRegistry::new();
    registry.inc_queries();
    registry.add_queries(4);
    registry.inc_active_connections();
    registry.inc_active_connections();
    registry.dec_active_connections();
    registry.inc_auth_failures();
    registry.inc_commits();
    registry.inc_errors();
    registry.observe_query_duration_secs(0.0005);
    registry.observe_query_duration_secs(0.02);
    registry.observe_query_duration_secs(12.5);
    registry.observe_query_duration_secs(f64::NAN);

    let text = registry.render_prometheus();
    assert!(text.ends_with('\n'));
    assert!(text.contains("# TYPE pgarbor_queries_total counter\npgarbor_queries_total 5\n"));
    assert!(text.contains("# TYPE pgarbor_active_connections gauge\npgarbor_active_connections 1\n"));
    assert!(text.contains("# TYPE pgarbor_auth_failures_total counter\npgarbor_auth_failures_total 1\n"));
    assert!(text.contains("# TYPE pgarbor_commits_total counter\npgarbor_commits_total 1\n"));
    assert!(text.contains("# TYPE pgarbor_errors_total counter\npgarbor_errors_total 1\n"));
    assert!(text.contains("# TYPE pgarbor_uptime_seconds gauge\npgarbor_uptime_seconds "));
    assert!(text.contains("# TYPE pgarbor_query_duration_seconds histogram\n"));
    assert!(text.contains("pgarbor_query_duration_seconds_bucket{le=\"0.001\"} 1\n"));
    assert!(text.contains("pgarbor_query_duration_seconds_bucket{le=\"0.025\"} 2\n"));
    assert!(text.contains("pgarbor_query_duration_seconds_bucket{le=\"10\"} 2\n"));
    assert!(text.contains("pgarbor_query_duration_seconds_bucket{le=\"+Inf\"} 3\n"));
    assert!(text.contains("pgarbor_query_duration_seconds_count 3\n"));
    assert!(text.contains("pgarbor_query_duration_seconds_sum 12.520500\n"));
}

#[test]
fn http_server_serves_metrics_healthz_and_errors() {
    let registry = Arc::new(MetricsRegistry::new());
    registry.add_queries(7);
    registry.set_active_connections(3);
    let shutdown = Arc::new(AtomicBool::new(false));
    let server = spawn_metrics_server(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        Arc::clone(&registry),
        Arc::clone(&shutdown),
    )
    .expect("spawn metrics server");
    let addr = server.local_addr();

    let metrics_resp = http_request(addr, "GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(metrics_resp.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(metrics_resp.contains("Content-Type: text/plain; version=0.0.4; charset=utf-8\r\n"));
    assert!(metrics_resp.contains("pgarbor_queries_total 7\n"));
    assert!(metrics_resp.contains("pgarbor_active_connections 3\n"));

    let health_resp = http_request(addr, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(health_resp.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(health_resp.contains("Content-Type: application/json\r\n"));
    assert!(health_resp.ends_with("{\"status\":\"ok\"}\n"));

    let head_resp = http_request(addr, "HEAD /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(head_resp.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(head_resp.ends_with("\r\n\r\n"));

    let not_found = http_request(addr, "GET /nope HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(not_found.starts_with("HTTP/1.1 404 Not Found\r\n"));

    let method_err = http_request(addr, "POST /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(method_err.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"));

    server.shutdown();
}

#[test]
fn slowloris_cannot_stall_healthz_503_or_shutdown() {
    let registry = Arc::new(MetricsRegistry::new());
    let shutdown = Arc::new(AtomicBool::new(false));
    let server = spawn_metrics_server(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        Arc::clone(&registry),
        Arc::clone(&shutdown),
    )
    .expect("spawn metrics server");
    let addr = server.local_addr();

    // Two slowloris connections sending partial headers must not block /healthz.
    let mut slow = Vec::new();
    for _ in 0..2 {
        let mut s = TcpStream::connect(addr).expect("connect slow");
        s.write_all(b"G").expect("write partial");
        s.flush().expect("flush");
        slow.push(s);
    }
    let start = Instant::now();
    let health_resp = http_request(addr, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(health_resp.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(start.elapsed() < Duration::from_millis(500), "healthz stalled: {:?}", start.elapsed());

    // Filling all 4 worker slots returns 503 Service Unavailable immediately.
    for _ in 2..MAX_CONCURRENT_CONNS {
        let mut s = TcpStream::connect(addr).expect("connect slow");
        s.write_all(b"G").expect("write partial");
        s.flush().expect("flush");
        slow.push(s);
    }
    std::thread::sleep(Duration::from_millis(50));
    let busy_resp = http_request(addr, "GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(busy_resp.starts_with("HTTP/1.1 503 Service Unavailable\r\n"), "{busy_resp}");

    // Shutdown must return promptly even while 4 slowloris sockets are still held open.
    let stop_start = Instant::now();
    server.shutdown();
    assert!(stop_start.elapsed() < Duration::from_millis(500), "shutdown stalled: {:?}", stop_start.elapsed());
    drop(slow);
}

#[test]
fn oversized_header_returns_431_immediately_and_503_drains_cleanly() {
    let registry = Arc::new(MetricsRegistry::new());
    let shutdown = Arc::new(AtomicBool::new(false));
    let server = spawn_metrics_server(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        Arc::clone(&registry),
        Arc::clone(&shutdown),
    )
    .expect("spawn metrics server");
    let addr = server.local_addr();

    // Exactly MAX_REQUEST_BYTES without terminator must return 431 (not 408 timeout).
    let prefix = b"GET /metrics HTTP/1.1\r\nX-Pad: ";
    let mut exact = Vec::with_capacity(MAX_REQUEST_BYTES);
    exact.extend_from_slice(prefix);
    exact.resize(MAX_REQUEST_BYTES, b'a');
    let start = Instant::now();
    let mut s = TcpStream::connect(addr).expect("connect exact");
    s.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
    s.write_all(&exact).expect("write exact");
    s.flush().expect("flush");
    let mut resp = String::new();
    s.read_to_string(&mut resp).expect("read 431");
    assert!(resp.starts_with("HTTP/1.1 431 Request Header Fields Too Large\r\n"), "{resp}");
    assert!(start.elapsed() < Duration::from_millis(500), "431 stalled: {:?}", start.elapsed());

    // Fill workers and send > 8 KiB body to 503 path; server remains responsive.
    let mut slow = Vec::new();
    for _ in 0..MAX_CONCURRENT_CONNS {
        let mut st = TcpStream::connect(addr).expect("connect slow");
        st.write_all(b"G").expect("write partial");
        st.flush().expect("flush");
        slow.push(st);
    }
    std::thread::sleep(Duration::from_millis(50));
    let mut flood = TcpStream::connect(addr).expect("connect flood");
    flood.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");
    let mut big = vec![b'a'; MAX_REQUEST_BYTES + 2048];
    big[..4].copy_from_slice(b"GET ");
    let _ = flood.write_all(&big);
    let mut busy = String::new();
    flood.read_to_string(&mut busy).expect("read 503");
    assert!(busy.starts_with("HTTP/1.1 503 Service Unavailable\r\n"), "{busy}");

    server.shutdown();
    drop(slow);
}
