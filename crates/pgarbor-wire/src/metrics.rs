// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Zero-dependency Prometheus metrics registry and tiny HTTP/1.1 `/metrics` + `/healthz` server.
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Upper bounds (in seconds) for `pgarbor_query_duration_seconds`.
pub const DEFAULT_LATENCY_BUCKETS: [f64; 12] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

const BUCKET_LABELS: [&str; 12] = [
    "0.001", "0.005", "0.01", "0.025", "0.05", "0.1", "0.25", "0.5", "1", "2.5", "5", "10",
];

const MAX_REQUEST_BYTES: usize = 8192;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const READ_POLL_SLICE: Duration = Duration::from_millis(100);
const WRITE_POLL_SLICE: Duration = Duration::from_millis(100);
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
const MAX_CONCURRENT_CONNS: usize = 4;

/// Lock-free atomic metrics registry emitting Prometheus text exposition format 0.0.4.
pub struct MetricsRegistry {
    started_at: Instant,
    queries_total: AtomicU64,
    active_connections: AtomicI64,
    auth_failures_total: AtomicU64,
    commits_total: AtomicU64,
    errors_total: AtomicU64,
    query_buckets: [AtomicU64; 12],
    query_overflow: AtomicU64,
    query_count: AtomicU64,
    query_sum_nanos: AtomicU64,
}

impl Default for MetricsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for MetricsRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetricsRegistry")
            .field("queries_total", &self.queries_total())
            .field("active_connections", &self.active_connections())
            .field("auth_failures_total", &self.auth_failures_total())
            .field("commits_total", &self.commits_total())
            .field("errors_total", &self.errors_total())
            .finish()
    }
}

impl MetricsRegistry {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            queries_total: AtomicU64::new(0),
            active_connections: AtomicI64::new(0),
            auth_failures_total: AtomicU64::new(0),
            commits_total: AtomicU64::new(0),
            errors_total: AtomicU64::new(0),
            query_buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            query_overflow: AtomicU64::new(0),
            query_count: AtomicU64::new(0),
            query_sum_nanos: AtomicU64::new(0),
        }
    }

    pub fn inc_queries(&self) {
        self.queries_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_queries(&self, count: u64) {
        self.queries_total.fetch_add(count, Ordering::Relaxed);
    }

    pub fn inc_active_connections(&self) {
        self.active_connections.fetch_add(1, Ordering::Relaxed);
    }

    pub fn dec_active_connections(&self) {
        self.active_connections.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn set_active_connections(&self, count: i64) {
        self.active_connections.store(count.max(0), Ordering::Relaxed);
    }

    pub fn inc_auth_failures(&self) {
        self.auth_failures_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_commits(&self) {
        self.commits_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_errors(&self) {
        self.errors_total.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a single query execution duration into the latency histogram.
    pub fn observe_query_duration(&self, duration: Duration) {
        let secs = duration.as_secs_f64();
        let nanos = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        self.record_bucket(secs, nanos);
    }

    /// Record a query execution duration specified in seconds.
    pub fn observe_query_duration_secs(&self, secs: f64) {
        if secs.is_nan() {
            return;
        }
        let clamped = if secs < 0.0 { 0.0 } else { secs };
        let nanos = if clamped.is_finite() {
            (clamped * 1_000_000_000.0).min(u64::MAX as f64) as u64
        } else {
            u64::MAX
        };
        self.record_bucket(clamped, nanos);
    }

    fn record_bucket(&self, secs: f64, nanos: u64) {
        let mut placed = false;
        for (idx, bound) in DEFAULT_LATENCY_BUCKETS.iter().enumerate() {
            if secs <= *bound {
                self.query_buckets[idx].fetch_add(1, Ordering::Relaxed);
                placed = true;
                break;
            }
        }
        if !placed {
            self.query_overflow.fetch_add(1, Ordering::Relaxed);
        }
        self.query_count.fetch_add(1, Ordering::Relaxed);
        self.query_sum_nanos.fetch_add(nanos, Ordering::Relaxed);
    }

    pub fn queries_total(&self) -> u64 {
        self.queries_total.load(Ordering::Relaxed)
    }

    pub fn active_connections(&self) -> i64 {
        self.active_connections.load(Ordering::Relaxed).max(0)
    }

    pub fn auth_failures_total(&self) -> u64 {
        self.auth_failures_total.load(Ordering::Relaxed)
    }

    pub fn commits_total(&self) -> u64 {
        self.commits_total.load(Ordering::Relaxed)
    }

    pub fn errors_total(&self) -> u64 {
        self.errors_total.load(Ordering::Relaxed)
    }

    pub fn uptime_seconds(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64()
    }

    /// Render all metrics in Prometheus text exposition format 0.0.4.
    pub fn render_prometheus(&self) -> String {
        let mut out = String::with_capacity(1536);
        let _ = writeln!(out, "# HELP pgarbor_queries_total Total number of SQL queries executed.");
        let _ = writeln!(out, "# TYPE pgarbor_queries_total counter");
        let _ = writeln!(out, "pgarbor_queries_total {}", self.queries_total());

        let _ = writeln!(out, "# HELP pgarbor_active_connections Number of currently active client connections.");
        let _ = writeln!(out, "# TYPE pgarbor_active_connections gauge");
        let _ = writeln!(out, "pgarbor_active_connections {}", self.active_connections());

        let _ = writeln!(out, "# HELP pgarbor_auth_failures_total Total number of failed authentication attempts.");
        let _ = writeln!(out, "# TYPE pgarbor_auth_failures_total counter");
        let _ = writeln!(out, "pgarbor_auth_failures_total {}", self.auth_failures_total());

        let _ = writeln!(out, "# HELP pgarbor_commits_total Total number of committed transactions.");
        let _ = writeln!(out, "# TYPE pgarbor_commits_total counter");
        let _ = writeln!(out, "pgarbor_commits_total {}", self.commits_total());

        let _ = writeln!(out, "# HELP pgarbor_errors_total Total number of errors encountered.");
        let _ = writeln!(out, "# TYPE pgarbor_errors_total counter");
        let _ = writeln!(out, "pgarbor_errors_total {}", self.errors_total());

        let _ = writeln!(out, "# HELP pgarbor_uptime_seconds Server uptime in seconds.");
        let _ = writeln!(out, "# TYPE pgarbor_uptime_seconds gauge");
        let _ = writeln!(out, "pgarbor_uptime_seconds {:.6}", self.uptime_seconds());

        let _ = writeln!(out, "# HELP pgarbor_query_duration_seconds SQL query execution duration in seconds.");
        let _ = writeln!(out, "# TYPE pgarbor_query_duration_seconds histogram");
        let mut cumulative: u64 = 0;
        for (idx, label) in BUCKET_LABELS.iter().enumerate() {
            cumulative = cumulative.saturating_add(self.query_buckets[idx].load(Ordering::Relaxed));
            let _ = writeln!(out, "pgarbor_query_duration_seconds_bucket{{le=\"{label}\"}} {cumulative}");
        }
        let inf = cumulative.saturating_add(self.query_overflow.load(Ordering::Relaxed));
        let sum_secs = self.query_sum_nanos.load(Ordering::Relaxed) as f64 / 1_000_000_000.0;
        let count = self.query_count.load(Ordering::Relaxed);
        let _ = writeln!(out, "pgarbor_query_duration_seconds_bucket{{le=\"+Inf\"}} {inf}");
        let _ = writeln!(out, "pgarbor_query_duration_seconds_sum {sum_secs:.6}");
        let _ = writeln!(out, "pgarbor_query_duration_seconds_count {count}");
        out
    }
}

/// Running HTTP/1.1 metrics and health server with bounded concurrent workers.
pub struct MetricsServer {
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MetricsServer {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Signal the server thread to stop and wait for it to exit.
    pub fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for MetricsServer {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

struct WorkerGuard(Arc<AtomicUsize>);

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_worker(counter: &Arc<AtomicUsize>) -> Option<WorkerGuard> {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        if cur >= MAX_CONCURRENT_CONNS {
            return None;
        }
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Some(WorkerGuard(Arc::clone(counter))),
            Err(next) => cur = next,
        }
    }
}

fn reap_finished(workers: &mut Vec<JoinHandle<()>>) {
    let mut i = 0;
    while i < workers.len() {
        if workers[i].is_finished() {
            let _ = workers.swap_remove(i).join();
        } else {
            i += 1;
        }
    }
}

/// Start an HTTP/1.1 server exposing `/metrics` and `/healthz` on bounded worker threads.
pub fn spawn_metrics_server(
    bind_addr: SocketAddr,
    registry: Arc<MetricsRegistry>,
    shutdown: Arc<AtomicBool>,
) -> io::Result<MetricsServer> {
    let listener = TcpListener::bind(bind_addr)?;
    listener.set_nonblocking(true)?;
    let local_addr = listener.local_addr()?;
    let stop_flag = Arc::clone(&shutdown);
    let active_workers = Arc::new(AtomicUsize::new(0));
    let thread = std::thread::Builder::new()
        .name("pgarbor-metrics".into())
        .spawn(move || {
            let mut workers: Vec<JoinHandle<()>> = Vec::new();
            while !stop_flag.load(Ordering::Acquire) {
                reap_finished(&mut workers);
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let Some(guard) = try_acquire_worker(&active_workers) else {
                            let _ = stream.set_nonblocking(false);
                            let _ = write_response_deadline(
                                &mut stream,
                                Instant::now() + Duration::from_millis(50),
                                &stop_flag,
                                HttpResponse::text("503 Service Unavailable", b"server busy\n"),
                            );
                            // Drain already-arrived bytes (bounded) so closing emits FIN instead of RST.
                            let _ = stream.set_nonblocking(true);
                            let drain_deadline = Instant::now() + Duration::from_millis(10);
                            let mut sink = [0u8; 4096];
                            let mut drained = 0usize;
                            while drained < 64 * 1024
                                && !stop_flag.load(Ordering::Acquire)
                                && Instant::now() < drain_deadline
                            {
                                match stream.read(&mut sink) {
                                    Ok(0) => break,
                                    Ok(n) => drained += n,
                                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                                    Err(_) => break,
                                }
                            }
                            continue;
                        };
                        let reg = Arc::clone(&registry);
                        let stop = Arc::clone(&stop_flag);
                        if let Ok(handle) = std::thread::Builder::new()
                            .name("pgarbor-metrics-conn".into())
                            .spawn(move || {
                                let _guard = guard;
                                let _ = handle_connection(stream, &reg, &stop);
                            })
                        {
                            workers.push(handle);
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(ACCEPT_POLL_INTERVAL);
                    }
                    Err(_) => {
                        std::thread::sleep(ACCEPT_POLL_INTERVAL);
                    }
                }
            }
            for handle in workers {
                let _ = handle.join();
            }
        })?;
    Ok(MetricsServer {
        local_addr,
        shutdown,
        thread: Some(thread),
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some(pos + 4);
    }
    buf.windows(2).position(|w| w == b"\n\n").map(|pos| pos + 2)
}

fn remaining_until(deadline: Instant) -> Option<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
}

fn handle_connection(
    mut stream: TcpStream,
    registry: &MetricsRegistry,
    stop_flag: &AtomicBool,
) -> io::Result<()> {
    let deadline = Instant::now() + IO_TIMEOUT;
    stream.set_nonblocking(false)?;
    let _ = stream.set_nodelay(true);

    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    loop {
        if stop_flag.load(Ordering::Acquire) {
            return Ok(());
        }
        let Some(remaining) = remaining_until(deadline) else {
            if buf.is_empty() {
                return Ok(());
            }
            return write_response_deadline(
                &mut stream,
                Instant::now() + Duration::from_millis(50),
                stop_flag,
                HttpResponse::text("408 Request Timeout", b"request timeout\n"),
            );
        };
        let _ = stream.set_read_timeout(Some(remaining.min(READ_POLL_SLICE)));
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                continue;
            }
            Err(err) => return Err(err),
        };
        let space = MAX_REQUEST_BYTES.saturating_sub(buf.len());
        if space == 0 {
            return write_response_deadline(
                &mut stream,
                deadline,
                stop_flag,
                HttpResponse::text("431 Request Header Fields Too Large", b"request header too large\n"),
            );
        }
        buf.extend_from_slice(&chunk[..n.min(space)]);
        if find_header_end(&buf).is_some() {
            break;
        }
        if buf.len() >= MAX_REQUEST_BYTES {
            return write_response_deadline(
                &mut stream,
                deadline,
                stop_flag,
                HttpResponse::text("431 Request Header Fields Too Large", b"request header too large\n"),
            );
        }
    }

    let request = match std::str::from_utf8(&buf) {
        Ok(s) => s,
        Err(_) => {
            return write_response_deadline(
                &mut stream,
                deadline,
                stop_flag,
                HttpResponse::text("400 Bad Request", b"invalid request encoding\n"),
            );
        }
    };
    let Some(first_line) = request.lines().next() else {
        return write_response_deadline(
            &mut stream,
            deadline,
            stop_flag,
            HttpResponse::text("400 Bad Request", b"empty request\n"),
        );
    };
    let mut parts = first_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return write_response_deadline(
            &mut stream,
            deadline,
            stop_flag,
            HttpResponse::text("400 Bad Request", b"malformed request line\n"),
        );
    };
    let is_head = method == "HEAD";
    if method != "GET" && !is_head {
        return write_response_deadline(
            &mut stream,
            deadline,
            stop_flag,
            HttpResponse {
                status: "405 Method Not Allowed",
                content_type: "text/plain; charset=utf-8",
                body: b"method not allowed\n",
                head_only: false,
                allow: Some("GET, HEAD"),
            },
        );
    }
    let path = target.split('?').next().unwrap_or(target);
    match path {
        "/metrics" => {
            let body = registry.render_prometheus();
            write_response_deadline(
                &mut stream,
                deadline,
                stop_flag,
                HttpResponse {
                    status: "200 OK",
                    content_type: "text/plain; version=0.0.4; charset=utf-8",
                    body: body.as_bytes(),
                    head_only: is_head,
                    allow: None,
                },
            )
        }
        "/healthz" => write_response_deadline(
            &mut stream,
            deadline,
            stop_flag,
            HttpResponse {
                status: "200 OK",
                content_type: "application/json",
                body: b"{\"status\":\"ok\"}\n",
                head_only: is_head,
                allow: None,
            },
        ),
        _ => write_response_deadline(
            &mut stream,
            deadline,
            stop_flag,
            HttpResponse {
                status: "404 Not Found",
                content_type: "text/plain; charset=utf-8",
                body: b"not found\n",
                head_only: is_head,
                allow: None,
            },
        ),
    }
}

fn write_all_deadline(
    stream: &mut TcpStream,
    deadline: Instant,
    stop_flag: &AtomicBool,
    mut data: &[u8],
) -> io::Result<()> {
    while !data.is_empty() {
        if stop_flag.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "metrics server stopping"));
        }
        let Some(remaining) = remaining_until(deadline) else {
            return Err(io::ErrorKind::TimedOut.into());
        };
        stream.set_write_timeout(Some(remaining.min(WRITE_POLL_SLICE)))?;
        match stream.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(err) if matches!(err.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn flush_deadline(
    stream: &mut TcpStream,
    deadline: Instant,
    stop_flag: &AtomicBool,
) -> io::Result<()> {
    loop {
        if stop_flag.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "metrics server stopping"));
        }
        let Some(remaining) = remaining_until(deadline) else {
            return Err(io::ErrorKind::TimedOut.into());
        };
        stream.set_write_timeout(Some(remaining.min(WRITE_POLL_SLICE)))?;
        match stream.flush() {
            Ok(()) => return Ok(()),
            Err(err) if matches!(err.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
}

struct HttpResponse<'a> {
    status: &'a str,
    content_type: &'a str,
    body: &'a [u8],
    head_only: bool,
    allow: Option<&'a str>,
}

impl<'a> HttpResponse<'a> {
    fn text(status: &'a str, body: &'a [u8]) -> Self {
        Self { status, content_type: "text/plain; charset=utf-8", body, head_only: false, allow: None }
    }
}

fn write_response_deadline(
    stream: &mut TcpStream,
    deadline: Instant,
    stop_flag: &AtomicBool,
    resp: HttpResponse<'_>,
) -> io::Result<()> {
    let mut header = String::with_capacity(192);
    let _ = write!(header, "HTTP/1.1 {}\r\n", resp.status);
    let _ = write!(header, "Content-Type: {}\r\n", resp.content_type);
    let _ = write!(header, "Content-Length: {}\r\n", resp.body.len());
    if let Some(methods) = resp.allow {
        let _ = write!(header, "Allow: {methods}\r\n");
    }
    let _ = write!(header, "Connection: close\r\n\r\n");
    write_all_deadline(stream, deadline, stop_flag, header.as_bytes())?;
    if !resp.head_only {
        write_all_deadline(stream, deadline, stop_flag, resp.body)?;
    }
    flush_deadline(stream, deadline, stop_flag)?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

#[cfg(test)]
mod tests {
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
}
