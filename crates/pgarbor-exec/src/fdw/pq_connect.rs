//! TCP/Unix socket connection establishment, protocol 3 startup, and authentication (cleartext,
//! MD5, SCRAM-SHA-256) for [`Conn`].

use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use pgarbor_common::{PgError, Result, SqlState};
use sha2::{Digest, Sha256};

use super::{
    broken, cstr, hmac, message, report, take, take_cstr, Conn, Interrupted, Stream, Target,
    MAX_SCRAM_ITERATIONS, POLL,
};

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
                            use std::fmt::Write as _;
                            let digest = pgarbor_types::crypto::md5(data)?;
                            let mut out = String::with_capacity(digest.len() * 2);
                            for b in digest {
                                let _ = write!(out, "{b:02x}");
                            }
                            Ok(out)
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
}
