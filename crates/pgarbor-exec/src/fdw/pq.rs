//! A client of PostgreSQL's protocol 3 over TCP and Unix sockets: what libpq is to dblink. Every
//! wait polls, so that cancel, statement_timeout and shutdown end it. Nothing the other server sends
//! is trusted. There is no TLS.
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{Hmac, Mac};
use pgarbor_common::{PgError, Result, SqlState};
use sha2::{Digest, Sha256};

/// How long one wait lasts before the interrupts are looked at.
const POLL: Duration = Duration::from_millis(20);
const MAX_MESSAGE: usize = 1 << 30;
/// Cap buffered unread bytes during non-blocking polls (`dblink_is_busy` / `consume`).
const MAX_BUFFERED_INPUT: usize = 64 * 1024 * 1024;
/// Cap queued asynchronous notifications per connection.
const MAX_NOTIFICATIONS: usize = 1024;
/// Cap untrusted server-chosen SCRAM-SHA-256 PBKDF2 iteration count.
const MAX_SCRAM_ITERATIONS: u32 = 1_000_000;
/// Cap accumulated `Outcome::Rows` memory per query result.
const MAX_RESULT_BYTES: usize = 256 * 1024 * 1024;

/// Ends a wait with the error of a cancel or a timeout.
pub(crate) type Interrupted<'a> = &'a dyn Fn() -> Result<()>;

/// What a connection is made of; empty strings are unset.
#[derive(Default)]
pub(crate) struct Target {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub dbname: String,
    pub sslmode: String,
    pub connect_timeout: Option<Duration>,
    /// Further startup parameters (`application_name`, `options`).
    pub startup: Vec<(String, String)>,
}

enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The fields of an ErrorResponse or NoticeResponse.
#[derive(Default, Clone)]
pub(crate) struct Report(Vec<(u8, String)>);

impl Report {
    pub(crate) fn field(&self, code: u8) -> Option<&str> {
        self.0.iter().find(|(c, _)| *c == code).map(|(_, v)| v.as_str())
    }
}

pub(crate) struct Column;

pub(crate) enum Outcome {
    /// Rows, described; the tag is that of CommandComplete.
    Rows { columns: Vec<Column>, rows: Vec<Vec<Option<String>>> },
    Command(String),
    Failed(Report),
}

pub(crate) struct Notification {
    pub channel: String,
    pub pid: i32,
    pub payload: String,
}

pub(crate) struct Conn {
    stream: Stream,
    input: Vec<u8>,
    /// The status byte of the last ReadyForQuery.
    pub txn_status: u8,
    /// The server asked for the password and got it.
    pub used_password: bool,
    pub notifications: Vec<Notification>,
    /// A query was sent and its ReadyForQuery has not come.
    pub busy: bool,
    pub last_error: String,
    /// `DateStyle` and `IntervalStyle` as the server last reported them: its values are written so.
    pub styles: Vec<(String, String)>,
    cancel_to: Option<std::net::SocketAddr>,
    cancel_key: Vec<u8>,
}

fn broken(what: &str) -> PgError {
    PgError::new(SqlState(*b"08006"), format!("connection to the other server failed: {what}"))
}

fn take_cstr(body: &mut &[u8]) -> Result<String> {
    let end = body.iter().position(|b| *b == 0).ok_or_else(|| broken("malformed message"))?;
    let (text, rest) = body.split_at(end);
    let text = String::from_utf8_lossy(text).into_owned();
    *body = rest.get(1..).unwrap_or_default();
    Ok(text)
}

fn take<const N: usize>(body: &mut &[u8]) -> Result<[u8; N]> {
    let (head, rest) = body.split_first_chunk::<N>().ok_or_else(|| broken("malformed message"))?;
    *body = rest;
    Ok(*head)
}

fn report(mut body: &[u8]) -> Result<Report> {
    let mut fields = Vec::new();
    while let Some((&code, rest)) = body.split_first() {
        if code == 0 {
            break;
        }
        body = rest;
        fields.push((code, take_cstr(&mut body)?));
    }
    Ok(Report(fields))
}

fn message(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 5);
    if tag != 0 {
        out.push(tag);
    }
    out.extend_from_slice(&u32::try_from(body.len() + 4).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn cstr(out: &mut Vec<u8>, text: &str) -> Result<()> {
    if text.as_bytes().contains(&0) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "string argument cannot contain NUL bytes",
        ));
    }
    out.extend_from_slice(text.as_bytes());
    out.push(0);
    Ok(())
}

fn hmac(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).map_err(|_| broken("SCRAM key"))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().to_vec())
}

impl Conn {
    /// The error is libpq's message, without the trailing newline.
    pub(crate) fn connect(to: &Target, check: Interrupted<'_>) -> Result<std::result::Result<Conn, String>> {
        let deadline = to.connect_timeout.map(|t| Instant::now() + t);
        let unix = to.host.starts_with('/');
        let place = if unix {
            format!("connection to server on socket \"{}/.s.PGSQL.{}\" failed", to.host, to.port)
        } else {
            format!("connection to server at \"{}\", port {} failed", to.host, to.port)
        };
        if matches!(to.sslmode.as_str(), "require" | "verify-ca" | "verify-full") && !unix {
            return Ok(Err(format!("{place}: sslmode \"{}\" is not possible: PGArbor's client has no TLS", to.sslmode)));
        }
        let (stream, cancel_to) = if unix {
            #[cfg(unix)]
            {
                match std::os::unix::net::UnixStream::connect(format!("{}/.s.PGSQL.{}", to.host, to.port)) {
                    Ok(s) => (Stream::Unix(s), None),
                    Err(e) => return Ok(Err(format!("{place}: {e}"))),
                }
            }
            #[cfg(not(unix))]
            return Ok(Err(format!("{place}: no Unix sockets on this platform")));
        } else {
            let addresses = match (to.host.as_str(), to.port).to_socket_addrs() {
                Ok(a) => a,
                Err(e) => return Ok(Err(format!("could not translate host name \"{}\" to address: {e}", to.host))),
            };
            let mut found = None;
            let mut failed = String::from("no address");
            for address in addresses {
                let mut waited = Duration::ZERO;
                // A connect cannot be resumed, so it is tried again while the host stays silent.
                loop {
                    check()?;
                    match TcpStream::connect_timeout(&address, Duration::from_secs(1)) {
                        Ok(s) => found = Some((s, address)),
                        Err(e) if e.kind() == ErrorKind::TimedOut => {
                            waited += Duration::from_secs(1);
                            failed = "timeout expired".into();
                            if waited < Duration::from_secs(75) && deadline.is_none_or(|d| Instant::now() < d) {
                                continue;
                            }
                        }
                        Err(e) => failed = e.to_string(),
                    }
                    break;
                }
                if found.is_some() {
                    break;
                }
            }
            let Some((s, address)) = found else { return Ok(Err(format!("{place}: {failed}"))) };
            (Stream::Tcp(s), Some(address))
        };
        match &stream {
            Stream::Tcp(s) => s.set_read_timeout(Some(POLL)).and_then(|()| s.set_write_timeout(Some(POLL))),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_read_timeout(Some(POLL)).and_then(|()| s.set_write_timeout(Some(POLL))),
        }
        .map_err(|e| PgError::io("socket", &e))?;
        let mut conn = Conn {
            stream,
            input: Vec::new(),
            txn_status: b'I',
            used_password: false,
            notifications: Vec::new(),
            busy: false,
            last_error: String::new(),
            styles: Vec::new(),
            cancel_to,
            cancel_key: Vec::new(),
        };
        let started = conn.start(to, deadline, check);
        match started {
            Ok(None) => Ok(Ok(conn)),
            Ok(Some(why)) => Ok(Err(format!("{place}: {why}"))),
            Err(e) if e.sqlstate == SqlState(*b"08006") => Ok(Err(format!("{place}: {}", e.message))),
            Err(e) => Err(e),
        }
    }

    /// Startup and authentication; `Some` says why the server or this client refuses.
    fn start(&mut self, to: &Target, deadline: Option<Instant>, check: Interrupted<'_>) -> Result<Option<String>> {
        let check = || {
            check()?;
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(broken("timeout expired"));
            }
            Ok(())
        };
        let mut body = 196_608u32.to_be_bytes().to_vec();
        let fixed = [("user", to.user.as_str()), ("database", to.dbname.as_str()), ("client_encoding", "UTF8")];
        for (name, value) in fixed.into_iter().chain(to.startup.iter().map(|(n, v)| (n.as_str(), v.as_str()))) {
            cstr(&mut body, name)?;
            cstr(&mut body, value)?;
        }
        body.push(0);
        self.send(&message(0, &body), &check)?;
        let no_password = || Ok(Some("fe_sendauth: no password supplied".to_string()));
        let mut scram: Option<(String, String)> = None;
        let mut server_signature: Option<Vec<u8>> = None;
        loop {
            let (tag, body) = self.receive(&check)?;
            let mut body = body.as_slice();
            match tag {
                b'E' => {
                    let r = report(body)?;
                    return Ok(Some(format!(
                        "{}:  {}",
                        r.field(b'S').unwrap_or("FATAL"),
                        r.field(b'M').unwrap_or_default()
                    )));
                }
                b'R' => match u32::from_be_bytes(take::<4>(&mut body)?) {
                    0 => {
                        if scram.is_some() {
                            return Ok(Some("server did not prove it knows the password".into()));
                        }
                    }
                    3 => {
                        if !to.host.starts_with('/') && to.sslmode != "disable" {
                            return Ok(Some(format!(
                                "refusing to send cleartext password with sslmode=\"{}\" (no TLS); set sslmode=disable to allow",
                                to.sslmode
                            )));
                        }
                        if to.password.is_empty() {
                            return no_password();
                        }
                        let mut p = Vec::new();
                        cstr(&mut p, &to.password)?;
                        self.send(&message(b'p', &p), &check)?;
                        self.used_password = true;
                    }
                    5 => {
                        if to.password.is_empty() {
                            return no_password();
                        }
                        let salt = take::<4>(&mut body)?;
                        let hex = |data: &[u8]| -> Result<String> {
                            Ok(pgarbor_types::crypto::md5(data)?.iter().map(|b| format!("{b:02x}")).collect())
                        };
                        let inner = hex(format!("{}{}", to.password, to.user).as_bytes())?;
                        let mut salted = inner.into_bytes();
                        salted.extend_from_slice(&salt);
                        let mut p = Vec::new();
                        cstr(&mut p, &format!("md5{}", hex(&salted)?))?;
                        self.send(&message(b'p', &p), &check)?;
                        self.used_password = true;
                    }
                    10 => {
                        if to.password.is_empty() {
                            return no_password();
                        }
                        let mut offered = false;
                        while body.first().is_some_and(|b| *b != 0) {
                            offered |= take_cstr(&mut body)? == "SCRAM-SHA-256";
                        }
                        if !offered {
                            return Ok(Some("none of the server's SASL authentication mechanisms are supported".into()));
                        }
                        let nonce: [u8; 18] = rand::random();
                        let nonce = STANDARD.encode(nonce);
                        let bare = format!("n=,r={nonce}");
                        let first = format!("n,,{bare}");
                        let mut p = Vec::new();
                        cstr(&mut p, "SCRAM-SHA-256")?;
                        p.extend_from_slice(&u32::try_from(first.len()).unwrap_or(0).to_be_bytes());
                        p.extend_from_slice(first.as_bytes());
                        self.send(&message(b'p', &p), &check)?;
                        scram = Some((nonce, bare));
                    }
                    11 => {
                        let Some((nonce, bare)) = &scram else { return Err(broken("unexpected SASL message")) };
                        let server_first = String::from_utf8_lossy(body).into_owned();
                        let part = |key: &str| server_first.split(',').find_map(|p| p.strip_prefix(key));
                        let (Some(r), Some(s), Some(i)) = (part("r="), part("s="), part("i=")) else {
                            return Err(broken("malformed SCRAM message"));
                        };
                        let salt = STANDARD.decode(s).map_err(|_| broken("malformed SCRAM message"))?;
                        let iterations: u32 = i.parse().map_err(|_| broken("malformed SCRAM message"))?;
                        if !r.starts_with(nonce.as_str()) || iterations == 0 || iterations > MAX_SCRAM_ITERATIONS {
                            return Err(broken("invalid SCRAM response"));
                        }
                        // PBKDF2 with one block, in steps a cancel can end: the server chose the count.
                        let mut block = salt.clone();
                        block.extend_from_slice(&1u32.to_be_bytes());
                        let mut u = hmac(to.password.as_bytes(), &block)?;
                        let mut salted = u.clone();
                        for n in 1..iterations {
                            if n % 4096 == 0 {
                                check()?;
                            }
                            u = hmac(to.password.as_bytes(), &u)?;
                            salted.iter_mut().zip(&u).for_each(|(a, b)| *a ^= b);
                        }
                        let client_key = hmac(&salted, b"Client Key")?;
                        let stored = Sha256::digest(&client_key);
                        let without_proof = format!("c=biws,r={r}");
                        let auth = format!("{bare},{server_first},{without_proof}");
                        let signature = hmac(&stored, auth.as_bytes())?;
                        let proof: Vec<u8> = client_key.iter().zip(&signature).map(|(a, b)| a ^ b).collect();
                        server_signature = Some(hmac(&hmac(&salted, b"Server Key")?, auth.as_bytes())?);
                        let last = format!("{without_proof},p={}", STANDARD.encode(proof));
                        self.send(&message(b'p', last.as_bytes()), &check)?;
                    }
                    12 => {
                        let said = String::from_utf8_lossy(body);
                        let got = said.strip_prefix("v=").and_then(|v| STANDARD.decode(v.trim_end()).ok());
                        if got.is_none() || got != server_signature.take() {
                            return Ok(Some("incorrect server signature".into()));
                        }
                        scram = None;
                        self.used_password = true;
                    }
                    other => return Ok(Some(format!("authentication method {other} not supported"))),
                },
                b'K' => self.cancel_key = body.to_vec(),
                b'S' => self.parameter(body)?,
                b'N' | b'v' => {}
                b'Z' => {
                    self.txn_status = body.first().copied().unwrap_or(b'I');
                    return Ok(None);
                }
                _ => return Err(broken("unexpected message during startup")),
            }
        }
    }

    fn send(&mut self, mut data: &[u8], check: Interrupted<'_>) -> Result<()> {
        while !data.is_empty() {
            match self.stream.write(data) {
                Ok(0) => return Err(broken("server closed the connection unexpectedly")),
                Ok(n) => data = data.get(n..).unwrap_or_default(),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                    check()?
                }
                Err(e) => return Err(broken(&e.to_string())),
            }
        }
        Ok(())
    }

    /// The length of the whole message at the start of the input, once all of it is there.
    fn complete(&self) -> Result<Option<usize>> {
        let Some(header) = self.input.first_chunk::<5>() else { return Ok(None) };
        let [_, a, b, c, d] = *header;
        let length = u32::from_be_bytes([a, b, c, d]) as usize;
        if !(4..MAX_MESSAGE).contains(&length) {
            return Err(broken("invalid message length"));
        }
        if length > MAX_BUFFERED_INPUT {
            return Err(broken("message exceeds maximum buffered input size"));
        }
        Ok((self.input.len() > length).then_some(length + 1))
    }

    /// Read what has arrived; false when there was nothing.
    fn fill(&mut self) -> Result<bool> {
        let mut buf = [0u8; 8192];
        match self.stream.read(&mut buf) {
            Ok(0) => Err(broken("server closed the connection unexpectedly")),
            Ok(n) => {
                if self.input.len().saturating_add(n) > MAX_BUFFERED_INPUT {
                    return Err(broken("input buffer exceeds maximum size"));
                }
                self.input.extend_from_slice(buf.get(..n).unwrap_or_default());
                Ok(true)
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => Ok(false),
            Err(e) => Err(broken(&e.to_string())),
        }
    }

    fn receive(&mut self, check: Interrupted<'_>) -> Result<(u8, Vec<u8>)> {
        loop {
            if let Some(length) = self.complete()? {
                let mut message: Vec<u8> = self.input.drain(..length).collect();
                let body = message.split_off(5);
                return Ok((message.first().copied().unwrap_or(0), body));
            }
            if !self.fill()? {
                check()?;
            }
        }
    }

    pub(crate) fn send_query(&mut self, sql: &str, check: Interrupted<'_>) -> Result<()> {
        let mut body = Vec::with_capacity(sql.len() + 1);
        cstr(&mut body, sql)?;
        self.busy = true;
        self.send(&message(b'Q', &body), check)
    }

    /// Whether [`Self::result`] would have to wait (PG `PQisBusy`).
    pub(crate) fn would_block(&mut self, check: Interrupted<'_>) -> Result<bool> {
        while self.input.len() < MAX_BUFFERED_INPUT && self.fill()? {
            check()?;
        }
        let mut rest = self.input.as_slice();
        while let Some(([tag, a, b, c, d], _)) = rest.split_first_chunk::<5>().map(|(h, t)| (*h, t)) {
            let length = u32::from_be_bytes([a, b, c, d]) as usize;
            if !(4..MAX_MESSAGE).contains(&length) {
                return Err(broken("invalid message length"));
            }
            if rest.len() <= length {
                break;
            }
            if matches!(tag, b'C' | b'E' | b'I' | b'Z') {
                return Ok(false);
            }
            rest = rest.get(length + 1..).unwrap_or_default();
        }
        Ok(self.busy)
    }

    /// The next result of the query sent, `None` after the last (PG `PQgetResult`).
    pub(crate) fn result(&mut self, check: Interrupted<'_>) -> Result<Option<Outcome>> {
        self.result_with_limit(check, MAX_RESULT_BYTES)
    }

    fn result_with_limit(&mut self, check: Interrupted<'_>, max_bytes: usize) -> Result<Option<Outcome>> {
        let mut columns = None;
        let mut rows = Vec::new();
        let mut result_bytes: usize = 0;
        while self.busy {
            let (tag, body) = self.receive(check)?;
            let mut body = body.as_slice();
            match tag {
                b'T' => {
                    let count = u16::from_be_bytes(take::<2>(&mut body)?);
                    let mut described = Vec::new();
                    for _ in 0..count {
                        let _name = take_cstr(&mut body)?;
                        take::<18>(&mut body)?;
                        described.push(Column);
                    }
                    columns = Some(described);
                }
                b'D' => {
                    let count = u16::from_be_bytes(take::<2>(&mut body)?);
                    let mut row = Vec::new();
                    let mut row_bytes = std::mem::size_of::<Vec<Option<String>>>();
                    for _ in 0..count {
                        let length = i32::from_be_bytes(take::<4>(&mut body)?);
                        row_bytes = row_bytes.saturating_add(std::mem::size_of::<Option<String>>());
                        if length == -1 {
                            row.push(None);
                            continue;
                        }
                        if length < -1 {
                            return Err(PgError::new(
                                SqlState::PROTOCOL_VIOLATION,
                                format!("invalid column length {length} in DataRow message"),
                            ));
                        }
                        let n = length as usize;
                        if n > body.len() {
                            return Err(broken("malformed message"));
                        }
                        let (value, rest) = body.split_at(n);
                        body = rest;
                        row_bytes = row_bytes.saturating_add(n);
                        row.push(Some(String::from_utf8(value.to_vec()).map_err(|_| {
                            PgError::new(SqlState(*b"22021"), "invalid byte sequence for encoding \"UTF8\"")
                        })?));
                    }
                    if columns.as_ref().is_none_or(|c: &Vec<Column>| c.len() != row.len()) {
                        return Err(broken("malformed message"));
                    }
                    result_bytes = result_bytes.saturating_add(row_bytes);
                    if result_bytes > max_bytes {
                        return Err(PgError::new(
                            SqlState::PROGRAM_LIMIT_EXCEEDED,
                            "remote query result exceeds maximum allowed size",
                        ));
                    }
                    rows.push(row);
                }
                b'C' => {
                    let tag = take_cstr(&mut body)?;
                    return Ok(Some(match columns {
                        Some(columns) => Outcome::Rows { columns, rows },
                        None => Outcome::Command(tag),
                    }));
                }
                b'I' => return Ok(Some(Outcome::Command(String::new()))),
                b'E' => {
                    let r = report(body)?;
                    self.last_error = format!("ERROR:  {}\n", r.field(b'M').unwrap_or_default());
                    return Ok(Some(Outcome::Failed(r)));
                }
                b'A' => self.notification(body)?,
                b'Z' => {
                    self.txn_status = body.first().copied().unwrap_or(b'I');
                    self.busy = false;
                }
                // COPY needs a partner the functions do not have.
                b'G' => self.send(&message(b'f', b"COPY is not supported\0"), check)?,
                b'S' => self.parameter(body)?,
                b'H' | b'd' | b'c' | b'N' | b'K' => {}
                _ => return Err(broken("unexpected message")),
            }
        }
        Ok(None)
    }

    /// Send `sql` and give its last result, or the first failed one (PG `PQexec`).
    pub(crate) fn execute(&mut self, sql: &str, check: Interrupted<'_>) -> Result<Outcome> {
        // What is left of an earlier query is thrown away.
        while self.result(check)?.is_some() {}
        self.send_query(sql, check)?;
        let mut last = Outcome::Command(String::new());
        let mut failed = false;
        while let Some(next) = self.result(check)? {
            if !failed {
                failed = matches!(next, Outcome::Failed(_));
                last = next;
            }
        }
        Ok(last)
    }

    fn parameter(&mut self, mut body: &[u8]) -> Result<()> {
        let name = take_cstr(&mut body)?;
        if name == "DateStyle" || name == "IntervalStyle" {
            let value = take_cstr(&mut body)?;
            self.styles.retain(|(n, _)| *n != name);
            self.styles.push((name, value));
        }
        Ok(())
    }

    fn notification(&mut self, mut body: &[u8]) -> Result<()> {
        if self.notifications.len() >= MAX_NOTIFICATIONS {
            return Err(PgError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!("too many queued notifications (limit {MAX_NOTIFICATIONS})"),
            ));
        }
        let pid = i32::from_be_bytes(take::<4>(&mut body)?);
        let channel = take_cstr(&mut body)?;
        let payload = take_cstr(&mut body)?;
        self.notifications.push(Notification { channel, pid, payload });
        Ok(())
    }

    /// Take in what the server sent on its own (PG `PQconsumeInput`).
    pub(crate) fn consume(&mut self, check: Interrupted<'_>) -> Result<()> {
        while self.input.len() < MAX_BUFFERED_INPUT && self.fill()? {
            check()?;
        }
        while !self.busy && self.complete()?.is_some() {
            let (tag, body) = self.receive(check)?;
            if tag == b'A' {
                self.notification(&body)?;
            }
        }
        Ok(())
    }

    /// Ask the server to cancel what this connection runs.
    pub(crate) fn cancel(&self) -> std::result::Result<(), String> {
        let Some(address) = self.cancel_to else { return Err("cancel over a Unix socket is not supported".into()) };
        let mut body = 80_877_102u32.to_be_bytes().to_vec();
        body.extend_from_slice(&self.cancel_key);
        TcpStream::connect_timeout(&address, Duration::from_secs(5))
            .and_then(|mut s| s.write_all(&message(0, &body)))
            .map_err(|e| e.to_string())
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        let _ = self.stream.write_all(&message(b'X', &[]));
    }
}

#[cfg(test)]
mod tests {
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
}
