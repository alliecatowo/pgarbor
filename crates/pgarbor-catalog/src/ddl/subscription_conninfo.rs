//! libpq connection string parsing and proxy-safety validation for subscriptions.

use pgarbor_common::{PgError, Result, SqlState};

/// Every keyword of libpq 18's connection options (`PQconninfoOptions`).
const LIBPQ_KEYWORDS: &[&str] = &[
    "service", "user", "password", "passfile", "channel_binding", "connect_timeout", "dbname", "host", "hostaddr",
    "port", "client_encoding", "options", "application_name", "fallback_application_name", "keepalives",
    "keepalives_idle", "keepalives_interval", "keepalives_count", "tcp_user_timeout", "sslmode", "sslnegotiation",
    "sslcompression", "sslcert", "sslkey", "sslcertmode", "sslpassword", "sslrootcert", "sslcrl", "sslcrldir",
    "sslsni", "requirepeer", "require_auth", "min_protocol_version", "max_protocol_version",
    "ssl_min_protocol_version", "ssl_max_protocol_version", "gssencmode", "krbsrvname", "gsslib", "gssdelegation",
    "replication", "target_session_attrs", "load_balance_hosts", "scram_client_key", "scram_server_key",
    "oauth_issuer", "oauth_client_id", "oauth_client_secret", "oauth_scope", "sslkeylogfile",
];

/// The keywords `libpqsrv_is_valid_proxy_option` accepts (`backend/libpq/be-fe-helpers.c`). Not in it:
/// `sslkeylogfile` (it writes to arbitrary files) and the `oauth_*` options.
const PROXY_SAFE_KEYWORDS: &[&str] = &[
    "application_name", "channel_binding", "client_encoding", "connect_timeout", "dbname",
    "fallback_application_name", "gssdelegation", "gssencmode", "gsslib", "host", "hostaddr", "keepalives",
    "keepalives_count", "keepalives_idle", "keepalives_interval", "krbsrvname", "load_balance_hosts",
    "max_protocol_version", "min_protocol_version", "options", "passfile", "password", "port", "replication",
    "require_auth", "requirepeer", "scram_client_key", "scram_server_key", "service", "ssl_max_protocol_version",
    "ssl_min_protocol_version", "sslcert", "sslcertmode", "sslcompression", "sslcrl", "sslcrldir", "sslkey",
    "sslmode", "sslnegotiation", "sslpassword", "sslrootcert", "sslsni", "target_session_attrs",
    "tcp_user_timeout", "user",
];

/// What libpq's `PQconninfoParse` finds in a connection string: the `port`, whether a password is given,
/// and every keyword that is given (in order).
#[derive(Default)]
struct ConnInfo {
    port: Option<String>,
    password: bool,
    keywords: Vec<String>,
    values: Vec<(String, String)>,
}

impl ConnInfo {
    /// `conninfo_storeval`: the last value of an option counts. False for a keyword libpq does not know.
    fn store(&mut self, key: &str, value: String) -> bool {
        let (key, value) = match key {
            "requiressl" => ("sslmode", String::from(if value.starts_with('1') { "require" } else { "prefer" })),
            _ => (key, value),
        };
        if !LIBPQ_KEYWORDS.contains(&key) {
            return false;
        }
        self.values.retain(|(k, _)| k != key);
        self.values.push((key.to_string(), value.clone()));
        match key {
            "password" => self.password = !value.is_empty(),
            "port" => self.port = Some(value),
            _ => {}
        }
        if !self.keywords.iter().any(|k| k == key) {
            self.keywords.push(key.to_string());
        }
        true
    }
}

/// The settings of a libpq connection string (`PQconninfoParse`), checked as
/// `walrcv_check_conninfo` checks them. Returns the `port` and whether a password is given.
pub(super) fn check_conninfo(conninfo: &str) -> Result<(Option<String>, bool)> {
    let info = parse_conninfo(conninfo)?;
    Ok((info.port, info.password))
}

/// The options a libpq connection string gives, each with its last value.
pub fn conninfo_options(conninfo: &str) -> Result<Vec<(String, String)>> {
    parse_conninfo(conninfo).map(|info| info.values)
}

/// PG `libpqsrv_is_valid_proxy_option` for every option of `conninfo`.
pub fn check_proxy_options(conninfo: &str) -> Result<()> {
    check_proxy_conninfo(conninfo).map(|_| ())
}

/// `PQconninfoParse`: a `key=value` string or a URI. Every keyword must be one libpq 18 knows.
fn parse_conninfo(conninfo: &str) -> Result<ConnInfo> {
    // libpq ends its messages with a newline, which PG passes on.
    let bad = |msg: String| PgError::new(SqlState::SYNTAX_ERROR, format!("invalid connection string syntax: {msg}\n"));
    for designator in ["postgresql://", "postgres://"] {
        if conninfo.starts_with(designator) {
            return parse_uri(conninfo, designator.len()).map_err(bad);
        }
    }
    let mut info = ConnInfo::default();
    let mut chars = conninfo.chars().peekable();
    loop {
        while chars.next_if(|c| c.is_ascii_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return Ok(info);
        }
        let mut key = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && !c.is_ascii_whitespace()) {
            key.push(c);
        }
        while chars.next_if(|c| c.is_ascii_whitespace()).is_some() {}
        if chars.next_if_eq(&'=').is_none() {
            return Err(bad(format!("missing \"=\" after \"{key}\" in connection info string")));
        }
        while chars.next_if(|c| c.is_ascii_whitespace()).is_some() {}
        let quoted = chars.next_if_eq(&'\'').is_some();
        let mut value = String::new();
        loop {
            match chars.next() {
                None if quoted => return Err(bad("unterminated quoted string in connection info string".into())),
                None => break,
                Some('\'') if quoted => break,
                Some(c) if !quoted && c.is_ascii_whitespace() => break,
                Some('\\') => value.extend(chars.next()),
                Some(c) => value.push(c),
            }
        }
        if !info.store(&key, value) {
            return Err(bad(format!("invalid connection option \"{key}\"")));
        }
    }
}

/// `conninfo_uri_parse_options`: `scheme://[user[:password]@][host[:port][,...]][/dbname][?key=value&...]`.
/// The error is libpq's message.
fn parse_uri(uri: &str, prefix: usize) -> std::result::Result<ConnInfo, String> {
    let bytes = uri.as_bytes();
    // The position of the first byte at or after `from` that is one of `stops`, or the end.
    let find = |from: usize, stops: &[u8]| {
        from + bytes[from..].iter().position(|b| stops.contains(b)).unwrap_or(bytes.len() - from)
    };
    let part = |from: usize, to: usize| String::from_utf8_lossy(&bytes[from..to]).into_owned();
    // A part of the URI before the query: stored if it is not empty.
    let put = |info: &mut ConnInfo, key: &str, value: &str| -> std::result::Result<(), String> {
        if !value.is_empty() {
            let value = uri_decode(value)?;
            info.store(key, value);
        }
        Ok(())
    };
    let mut info = ConnInfo::default();
    let mut p = prefix;
    let at = find(p, b"@/");
    if bytes.get(at) == Some(&b'@') {
        let colon = find(p, b":@");
        put(&mut info, "user", &part(p, colon))?;
        if colon < at {
            put(&mut info, "password", &part(colon + 1, at))?;
        }
        p = at + 1;
    }
    let (mut hosts, mut ports) = (String::new(), String::new());
    let mut end;
    loop {
        if bytes.get(p) == Some(&b'[') {
            let close = find(p + 1, b"]");
            if close == bytes.len() {
                return Err(format!("end of string reached when looking for matching \"]\" in IPv6 host address in URI: \"{uri}\""));
            }
            if close == p + 1 {
                return Err(format!("IPv6 host address may not be empty in URI: \"{uri}\""));
            }
            hosts.push_str(&part(p + 1, close));
            p = close + 1;
            if let Some(&c) = bytes.get(p).filter(|c| !b":/?,".contains(c)) {
                return Err(format!(
                    "unexpected character \"{}\" at position {} in URI (expected \":\" or \"/\"): \"{uri}\"",
                    char::from(c),
                    p + 1
                ));
            }
        } else {
            let stop = find(p, b":/?,");
            hosts.push_str(&part(p, stop));
            p = stop;
        }
        end = bytes.get(p).copied();
        if end == Some(b':') {
            let stop = find(p + 1, b"/?,");
            ports.push_str(&part(p + 1, stop));
            p = stop;
            end = bytes.get(p).copied();
        }
        if end != Some(b',') {
            break;
        }
        p += 1;
        hosts.push(',');
        ports.push(',');
    }
    put(&mut info, "host", &hosts)?;
    put(&mut info, "port", &ports)?;
    if end.is_some_and(|c| c != b'?') {
        let stop = find(p + 1, b"?");
        put(&mut info, "dbname", &part(p + 1, stop))?;
        p = stop;
        end = bytes.get(p).copied();
    }
    if end.is_none() {
        return Ok(info);
    }
    let mut params = &uri[p + 1..];
    while !params.is_empty() {
        let (pair, rest) = params.split_once('&').unwrap_or((params, ""));
        params = rest;
        let Some((key, value)) = pair.split_once('=') else {
            return Err(format!("missing key/value separator \"=\" in URI query parameter: \"{pair}\""));
        };
        if value.contains('=') {
            return Err(format!("extra key/value separator \"=\" in URI query parameter: \"{key}\""));
        }
        let (mut key, mut value) = (uri_decode(key)?, uri_decode(value)?);
        // For compatibility with JDBC.
        if key == "ssl" && value == "true" {
            (key, value) = ("sslmode".into(), "require".into());
        }
        if !info.store(&key, value) {
            return Err(format!("invalid URI query parameter: \"{key}\""));
        }
    }
    Ok(info)
}

/// `conninfo_uri_decode`: percent-decoding; spaces may only surround the value.
fn uri_decode(text: &str) -> std::result::Result<String, String> {
    let mut rest = text.trim_start_matches(' ').bytes();
    let mut out = Vec::with_capacity(text.len());
    while let Some(b) = rest.next() {
        match b {
            b' ' => {
                if rest.any(|b| b != b' ') {
                    return Err(format!("unexpected spaces found in \"{text}\", use percent-encoded spaces (%20) instead"));
                }
            }
            b'%' => {
                let mut digit = || rest.next().and_then(|b| char::from(b).to_digit(16));
                let (Some(high), Some(low)) = (digit(), digit()) else {
                    return Err(format!("invalid percent-encoded token: \"{text}\""));
                };
                match (high * 16 + low) as u8 {
                    0 => return Err(format!("forbidden value %00 in percent-encoded value: \"{text}\"")),
                    byte => out.push(byte),
                }
            }
            _ => out.push(b),
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// `libpqsrv_check_proxy_conninfo`: a connection that a subscription makes may set only the libpq options
/// that are safe for an unprivileged role. `libpqrcv_connect` checks this before libpq connects, so it runs
/// before any other error of the connection. Returns the `port` of the string.
pub(super) fn check_proxy_conninfo(conninfo: &str) -> Result<Option<String>> {
    let info = parse_conninfo(conninfo)?;
    for key in &info.keywords {
        if !PROXY_SAFE_KEYWORDS.contains(&key.as_str()) {
            return Err(PgError::new(
                SqlState::INSUFFICIENT_PRIVILEGE,
                format!("permission denied to set connection option \"{key}\""),
            ));
        }
    }
    Ok(info.port)
}
