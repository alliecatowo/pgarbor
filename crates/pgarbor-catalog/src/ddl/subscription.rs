//! Subscriptions: PG `commands/subscriptioncmds.c`. Pure validation and catalog updates live here;
//! publisher TCP connections run in `pgarbor-exec::sub_sync`.

use super::ext_operator::def_string;
use super::ext_spec::{AlterExt, AlterSubscription, DefItem};
#[cfg(test)]
use super::ext_spec::DefVal;
use super::range_type::conflicting_options;
use super::schema::{check_can_set_role, check_database_create};
use crate::acl::RoleGraph;
use crate::errors;
use crate::model::ext::{ExtObject, Subscription};
use crate::model::{ObjClass, ObjectAddress};
use crate::snapshot::CatalogSnapshot;
use crate::txn::CatalogTxn;
use crate::DropBehavior;
use pgarbor_common::{Oid, PgError, Result, Severity, SqlState};

/// `pg_create_subscription`.
const ROLE_CREATE_SUBSCRIPTION: Oid = 6304;

/// The options a WITH or SET list names; `None` means not written.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Options {
    connect: Option<bool>,
    enabled: Option<bool>,
    create_slot: Option<bool>,
    /// `Some(None)` is `slot_name = NONE`.
    slot_name: Option<Option<String>>,
    copy_data: Option<bool>,
    synchronous_commit: Option<String>,
    refresh: Option<bool>,
    binary: Option<bool>,
    streaming: Option<u8>,
    two_phase: Option<bool>,
    disable_on_error: Option<bool>,
    password_required: Option<bool>,
    run_as_owner: Option<bool>,
    failover: Option<bool>,
    origin: Option<String>,
    lsn: Option<u64>,
}

const CREATE_OPTIONS: &[&str] = &[
    "connect", "enabled", "create_slot", "slot_name", "copy_data", "synchronous_commit", "binary", "streaming",
    "two_phase", "disable_on_error", "password_required", "run_as_owner", "failover", "origin",
];
const SET_OPTIONS: &[&str] = &[
    "slot_name", "synchronous_commit", "binary", "streaming", "two_phase", "disable_on_error", "password_required",
    "run_as_owner", "failover", "origin",
];
const REFRESH_OPTIONS: &[&str] = &["refresh", "copy_data"];

fn boolean(d: &DefItem) -> Option<bool> {
    if d.value.is_none() {
        return Some(true);
    }
    match def_string(d).ok()?.to_ascii_lowercase().as_str() {
        "true" | "on" | "1" => Some(true),
        "false" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn require_bool(d: &DefItem) -> Result<bool> {
    boolean(d).ok_or_else(|| PgError::new(SqlState::SYNTAX_ERROR, format!("{} requires a Boolean value", d.name)))
}

/// `ReplicationSlotValidateName`.
pub fn check_slot_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(PgError::new(SqlState(*b"42602"), format!("replication slot name \"{name}\" is too short")));
    }
    if name.len() > 63 {
        return Err(PgError::new(SqlState(*b"42622"), format!("replication slot name \"{name}\" is too long")));
    }
    if !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
        return Err(PgError::new(
            SqlState(*b"42602"),
            format!("replication slot name \"{name}\" contains invalid character"),
        )
        .with_hint("Replication slot names may only contain lower case letters, numbers, and the underscore character."));
    }
    Ok(())
}

fn parse_lsn(text: &str) -> Result<u64> {
    let parsed = text.split_once('/').and_then(|(high, low)| {
        let part = |s: &str| {
            let hex = !s.is_empty() && s.len() <= 8 && s.bytes().all(|b| b.is_ascii_hexdigit());
            hex.then(|| u64::from_str_radix(s, 16).ok()).flatten()
        };
        Some(part(high)? << 32 | part(low)?)
    });
    parsed.ok_or_else(|| {
        PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type pg_lsn: \"{text}\""))
    })
}

fn invalid_value(msg: String) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg)
}

/// `parse_subscription_options`.
fn parse_options(defs: &[DefItem], supported: &[&str]) -> Result<Options> {
    let mut o = Options::default();
    let mut seen: Vec<&str> = Vec::new();
    for d in defs {
        let name = d.name.as_str();
        if !supported.contains(&name) {
            return Err(PgError::new(SqlState::SYNTAX_ERROR, format!("unrecognized subscription parameter: \"{name}\"")));
        }
        if seen.contains(&name) {
            return Err(conflicting_options(d));
        }
        seen.push(name);
        match name {
            "connect" => o.connect = Some(require_bool(d)?),
            "enabled" => o.enabled = Some(require_bool(d)?),
            "create_slot" => o.create_slot = Some(require_bool(d)?),
            "slot_name" => {
                let slot = def_string(d)?;
                if slot == "none" {
                    o.slot_name = Some(None);
                } else {
                    check_slot_name(&slot)?;
                    o.slot_name = Some(Some(slot));
                }
            }
            "copy_data" => o.copy_data = Some(require_bool(d)?),
            "synchronous_commit" => {
                let value = def_string(d)?;
                let known = ["local", "remote_write", "remote_apply", "on", "off", "true", "false", "yes", "no", "1", "0"];
                if !known.contains(&value.to_ascii_lowercase().as_str()) {
                    return Err(invalid_value(format!("invalid value for parameter \"synchronous_commit\": \"{value}\""))
                        .with_hint("Available values: local, remote_write, remote_apply, on, off."));
                }
                o.synchronous_commit = Some(value);
            }
            "refresh" => o.refresh = Some(require_bool(d)?),
            "binary" => o.binary = Some(require_bool(d)?),
            "streaming" => {
                o.streaming = Some(match boolean(d) {
                    Some(true) => b't',
                    Some(false) => b'f',
                    None if def_string(d)?.eq_ignore_ascii_case("parallel") => b'p',
                    None => {
                        return Err(PgError::new(
                            SqlState::SYNTAX_ERROR,
                            format!("{name} requires a Boolean value or \"parallel\""),
                        ))
                    }
                })
            }
            "two_phase" => o.two_phase = Some(require_bool(d)?),
            "disable_on_error" => o.disable_on_error = Some(require_bool(d)?),
            "password_required" => o.password_required = Some(require_bool(d)?),
            "run_as_owner" => o.run_as_owner = Some(require_bool(d)?),
            "failover" => o.failover = Some(require_bool(d)?),
            "origin" => {
                let value = def_string(d)?;
                if !value.eq_ignore_ascii_case("none") && !value.eq_ignore_ascii_case("any") {
                    return Err(invalid_value(format!("unrecognized origin value: \"{value}\"")));
                }
                o.origin = Some(value);
            }
            "lsn" => {
                let text = def_string(d)?;
                let lsn = if text == "none" { 0 } else { parse_lsn(&text)? };
                if text != "none" && lsn == 0 {
                    return Err(invalid_value(format!("invalid WAL location (LSN): {text}")));
                }
                o.lsn = Some(lsn);
            }
            _ => return Err(PgError::internal(format!("unhandled subscription option {name}"))),
        }
    }
    Ok(o)
}

/// The exclusions among the options of CREATE SUBSCRIPTION.
fn create_options(defs: &[DefItem]) -> Result<Options> {
    let o = parse_options(defs, CREATE_OPTIONS)?;
    let clash = |a: &str, b: &str| PgError::new(SqlState::SYNTAX_ERROR, format!("{a} and {b} are mutually exclusive options"));
    if o.connect == Some(false) {
        for (given, what) in
            [(o.enabled, "enabled = true"), (o.create_slot, "create_slot = true"), (o.copy_data, "copy_data = true")]
        {
            if given == Some(true) {
                return Err(clash("connect = false", what));
            }
        }
    }
    if o.slot_name == Some(None) {
        for (given, what) in [(o.enabled, "enabled = true"), (o.create_slot, "create_slot = true")] {
            if given == Some(true) {
                return Err(clash("slot_name = NONE", what));
            }
        }
        // Both default to true unless connect = false turns them off.
        for (given, what) in [(o.enabled, "enabled = false"), (o.create_slot, "create_slot = false")] {
            if given.is_none() && o.connect != Some(false) {
                return Err(PgError::new(
                    SqlState::SYNTAX_ERROR,
                    format!("subscription with slot_name = NONE must also set {what}"),
                ));
            }
        }
    }
    Ok(o)
}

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
fn check_conninfo(conninfo: &str) -> Result<(Option<String>, bool)> {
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
    let at = find(p, b"@/?");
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
fn check_proxy_conninfo(conninfo: &str) -> Result<Option<String>> {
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

/// Validated plan for `CREATE SUBSCRIPTION`.
pub struct CreateSubscriptionPlan { pub sub: Subscription, pub connect: bool, pub create_slot: bool, pub copy_data: bool }

/// Validated plan for `ALTER SUBSCRIPTION`.
pub enum AlterSubscriptionPlan { Store(Subscription), Refresh { sub: Subscription, copy_data: bool } }

fn no_publisher_connection(name: &str) -> PgError {
    PgError::new(SqlState::CONNECTION_FAILURE, format!("subscription \"{name}\" could not connect to the publisher: no executor connection available"))
}

fn alter_slot_unimplemented() -> PgError {
    PgError::unimplemented("SQL-SUBSCRIPTION-ALTER-SLOT", "altering a subscription's replication slot on the publisher")
}

fn require_password(needed: bool, given: bool) -> Result<()> {
    if needed && !given {
        return Err(PgError::new(SqlState(*b"2F003"), "password is required").with_detail("Non-superusers must provide a password in the connection string."));
    }
    Ok(())
}

fn superuser_only_password_setting() -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "password_required=false is superuser-only")
        .with_hint("Subscriptions with the password_required option set to false may only be created or modified by the superuser.")
}

/// `check_duplicates_in_publist`.
fn check_publication_list(publications: &[String]) -> Result<()> {
    for (i, name) in publications.iter().enumerate() {
        if publications[..i].contains(name) {
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("publication name \"{name}\" used more than once")));
        }
    }
    Ok(())
}

fn does_not_exist(name: &str) -> PgError {
    PgError::new(SqlState::UNDEFINED_OBJECT, format!("subscription \"{name}\" does not exist"))
}

/// The statement, as `PreventInTransactionBlock` names it, when `name` needs to run outside a
/// transaction block; `change` is `None` for DROP. Statements that fail for another reason first
/// are left to report it.
pub fn outside_block_only(
    snap: &CatalogSnapshot,
    database: Oid,
    name: &str,
    change: Option<&AlterSubscription>,
) -> Option<&'static str> {
    let sub = snap.subscriptions().into_iter().find(|s| s.database == database && s.name == name)?;
    let Some(change) = change else { return sub.slot_name.is_some().then_some("DROP SUBSCRIPTION") };
    let refreshes = |defs: &[DefItem]| parse_options(defs, REFRESH_OPTIONS).is_ok_and(|o| o.refresh != Some(false)) && sub.enabled;
    match change {
        AlterSubscription::Refresh { .. } => sub.enabled.then_some("ALTER SUBSCRIPTION ... REFRESH"),
        AlterSubscription::Publications { options, .. } => refreshes(options).then_some("ALTER SUBSCRIPTION with refresh"),
        AlterSubscription::Set(defs) => {
            let o = parse_options(defs, SET_OPTIONS).ok()?;
            (o.failover.is_some() && !sub.enabled && sub.slot_name.is_some()).then_some("ALTER SUBSCRIPTION ... SET (failover)")
        }
        _ => None,
    }
}

/// The name of CREATE SUBSCRIPTION when it would make a slot, which cannot be rolled back.
pub fn create_outside_block_only(defs: &[DefItem]) -> Option<&'static str> {
    let o = create_options(defs).ok()?;
    let creates = o.create_slot.unwrap_or(o.connect != Some(false));
    creates.then_some("CREATE SUBSCRIPTION ... WITH (create_slot = true)")
}

impl CatalogTxn<'_> {
    fn subscription_by_name(&mut self, name: &str) -> Result<Option<Subscription>> {
        let database = self.session_database()?;
        let snap = self.snapshot()?;
        Ok(snap.subscriptions().into_iter().find(|s| s.database == database && s.name == name).cloned())
    }

    /// The stored subscription `name`, which the current user must own.
    fn owned_subscription(&mut self, name: &str) -> Result<Subscription> {
        let sub = self.subscription_by_name(name)?.ok_or_else(|| does_not_exist(name))?;
        if !self.current_is_superuser_ext()? {
            let database = self.session_database()?;
            let snap = self.snapshot()?;
            if !RoleGraph::build(&snap, database)?.has_privs_of_role(self.current_user(), sub.owner)? {
                return Err(errors::must_be_owner("subscription", name));
            }
        }
        Ok(sub)
    }

    /// CREATE SUBSCRIPTION (`CreateSubscription`), validated for executor-side connect.
    pub fn prepare_create_subscription(&mut self, name: &str, conninfo: &str, publications: &[String], defs: &[DefItem]) -> Result<CreateSubscriptionPlan> {
        let o = create_options(defs)?;
        check_publication_list(publications)?;
        let (database, owner, superuser) = (self.session_database()?, self.current_user(), self.current_is_superuser_ext()?);
        let snap = self.snapshot()?;
        let graph = RoleGraph::build(&snap, database)?;
        if !superuser && !graph.has_privs_of_role(owner, ROLE_CREATE_SUBSCRIPTION)? {
            return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "permission denied to create subscription")
                .with_detail("Only roles with privileges of the \"pg_create_subscription\" role may create subscriptions."));
        }
        check_database_create(&snap, &graph, database, owner)?;
        let password_required = o.password_required.unwrap_or(true);
        if !password_required && !superuser { return Err(superuser_only_password_setting()); }
        if self.subscription_by_name(name)?.is_some() {
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("subscription \"{name}\" already exists")));
        }
        let (port, password) = check_conninfo(conninfo)?;
        require_password(password_required && !superuser, password)?;
        let connect = o.connect.unwrap_or(true);
        if connect {
            check_proxy_conninfo(conninfo)?;
            if let Some(p) = port.iter().flat_map(|p| p.split(',')).find(|p| !p.is_empty() && !p.parse::<u16>().is_ok_and(|n| n > 0)) {
                let reason = if p.parse::<i32>().is_ok() { format!("invalid port number: \"{p}\"") } else { format!("invalid integer value \"{p}\" for connection option \"port\"") };
                return Err(PgError::new(SqlState::CONNECTION_FAILURE, format!("subscription \"{name}\" could not connect to the publisher: {reason}")));
            }
        }
        let slot_name = match o.slot_name { Some(s) => s, None => { check_slot_name(name)?; Some(name.into()) } };
        let sub = Subscription {
            oid: self.new_oid()?, name: name.into(), database, owner,
            enabled: connect && o.enabled.unwrap_or(true), binary: o.binary.unwrap_or(false),
            streaming: o.streaming.unwrap_or(b'p'), two_phase: o.two_phase.unwrap_or(false),
            disable_on_error: o.disable_on_error.unwrap_or(false), password_required,
            run_as_owner: o.run_as_owner.unwrap_or(false), failover: o.failover.unwrap_or(false),
            conninfo: conninfo.into(), slot_name, synchronous_commit: o.synchronous_commit.unwrap_or_else(|| "off".into()),
            publications: publications.to_vec(), origin: o.origin.unwrap_or_else(|| "any".into()), skip_lsn: 0,
        };
        Ok(CreateSubscriptionPlan { sub, connect, create_slot: connect && o.create_slot.unwrap_or(true), copy_data: connect && o.copy_data.unwrap_or(true) })
    }

    /// Persist a validated subscription row (and optionally emit the unconnected warning).
    pub fn store_subscription(&mut self, sub: Subscription, creating: bool, warn_unconnected: bool) -> Result<()> {
        if creating && self.subscription_by_name(&sub.name)?.is_some() {
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("subscription \"{}\" already exists", sub.name)));
        }
        if !creating && !self.snapshot()?.subscriptions().iter().any(|s| s.oid == sub.oid) {
            return Err(does_not_exist(&sub.name));
        }
        self.put_ext(ExtObject::Subscription(sub))?;
        if warn_unconnected {
            self.notice(PgError::new(SqlState::WARNING, "subscription was created, but is not connected")
                .with_hint("To initiate replication, you must manually create the replication slot, enable the subscription, and refresh the subscription.")
                .with_severity(Severity::Warning));
        }
        Ok(())
    }

    /// CREATE SUBSCRIPTION (`CreateSubscription`).
    pub fn create_subscription(&mut self, name: &str, conninfo: &str, publications: &[String], defs: &[DefItem]) -> Result<()> {
        let plan = self.prepare_create_subscription(name, conninfo, publications, defs)?;
        if plan.connect { return Err(no_publisher_connection(name)); }
        self.store_subscription(plan.sub, true, true)
    }

    /// ALTER SUBSCRIPTION (`AlterSubscription`), validated for executor-side refresh.
    pub fn prepare_alter_subscription(&mut self, name: &str, change: &AlterSubscription) -> Result<AlterSubscriptionPlan> {
        let mut sub = self.owned_subscription(name)?;
        let superuser = self.current_is_superuser_ext()?;
        if let AlterSubscription::Object(action) = change {
            match action {
                AlterExt::Rename(new_name) => {
                    let database = self.session_database()?;
                    let snap = self.snapshot()?;
                    check_database_create(&snap, &RoleGraph::build(&snap, database)?, database, self.current_user())?;
                    if !sub.password_required && !superuser {
                        return Err(superuser_only_password_setting());
                    }
                    if self.subscription_by_name(new_name)?.is_some() {
                        return Err(PgError::new(
                            SqlState::DUPLICATE_OBJECT,
                            format!("subscription \"{new_name}\" already exists"),
                        ));
                    }
                    sub.name = new_name.clone();
                }
                AlterExt::Owner(owner) => self.set_subscription_owner(&mut sub, *owner)?,
                AlterExt::SetSchema(_) => return Err(PgError::internal("subscriptions have no schema")),
            }
            return Ok(AlterSubscriptionPlan::Store(sub));
        }
        if !sub.password_required && !superuser {
            return Err(superuser_only_password_setting());
        }
        match change {
            AlterSubscription::Set(defs) => {
                let o = parse_options(defs, SET_OPTIONS)?;
                if let Some(slot) = o.slot_name.clone() {
                    if sub.enabled && slot.is_none() {
                        return Err(PgError::new(
                            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            "cannot set slot_name = NONE for enabled subscription",
                        ));
                    }
                    sub.slot_name = slot;
                }
                if let Some(required) = o.password_required {
                    if !required && !superuser {
                        return Err(superuser_only_password_setting());
                    }
                    sub.password_required = required;
                }
                for (given, option) in [(o.two_phase, "two_phase"), (o.failover, "failover")] {
                    if given.is_none() {
                        continue;
                    }
                    let why = if sub.enabled {
                        "enabled subscription"
                    } else if sub.slot_name.is_none() {
                        "a subscription that does not have a slot name"
                    } else {
                        continue;
                    };
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!("cannot set option \"{option}\" for {why}"),
                    ));
                }
                if o.two_phase.is_some() || o.failover.is_some() { check_proxy_conninfo(&sub.conninfo)?; return Err(alter_slot_unimplemented()); }
                sub.binary = o.binary.unwrap_or(sub.binary);
                sub.streaming = o.streaming.unwrap_or(sub.streaming);
                sub.two_phase = o.two_phase.unwrap_or(sub.two_phase);
                sub.disable_on_error = o.disable_on_error.unwrap_or(sub.disable_on_error);
                sub.run_as_owner = o.run_as_owner.unwrap_or(sub.run_as_owner);
                sub.failover = o.failover.unwrap_or(sub.failover);
                sub.synchronous_commit = o.synchronous_commit.unwrap_or(sub.synchronous_commit);
                sub.origin = o.origin.unwrap_or(sub.origin);
            }
            AlterSubscription::Enable(enabled) => {
                if *enabled && sub.slot_name.is_none() {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        "cannot enable subscription that does not have a slot name",
                    ));
                }
                sub.enabled = *enabled;
            }
            AlterSubscription::Connection(conninfo) => {
                let (_, password) = check_conninfo(conninfo)?;
                check_proxy_conninfo(conninfo)?;
                require_password(sub.password_required && !self.is_superuser(sub.owner)?, password)?;
                sub.conninfo = conninfo.clone();
            }
            AlterSubscription::Publications { add, publications, options } => {
                let o = parse_options(options, REFRESH_OPTIONS)?;
                check_publication_list(publications)?;
                match add {
                    None => sub.publications = publications.clone(),
                    Some(true) => {
                        for p in publications {
                            if sub.publications.contains(p) {
                                return Err(PgError::new(
                                    SqlState::DUPLICATE_OBJECT,
                                    format!("publication \"{p}\" is already in subscription \"{name}\""),
                                ));
                            }
                            sub.publications.push(p.clone());
                        }
                    }
                    Some(false) => {
                        for p in publications {
                            if !sub.publications.contains(p) {
                                return Err(PgError::new(
                                    SqlState::INVALID_OBJECT_DEFINITION,
                                    format!("publication \"{p}\" is not in subscription \"{name}\""),
                                ));
                            }
                            sub.publications.retain(|have| have != p);
                        }
                        if sub.publications.is_empty() {
                            return Err(PgError::new(
                                SqlState::INVALID_OBJECT_DEFINITION,
                                "cannot drop all the publications from a subscription",
                            ));
                        }
                    }
                }
                if o.refresh.unwrap_or(true) {
                    if !sub.enabled {
                        let form = match add {
                            None => "SET PUBLICATION ...",
                            Some(true) => "ADD PUBLICATION ...",
                            Some(false) => "DROP PUBLICATION ...",
                        };
                        return Err(PgError::new(
                            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                            "ALTER SUBSCRIPTION with refresh is not allowed for disabled subscriptions",
                        )
                        .with_hint(format!("Use ALTER SUBSCRIPTION ... {form} WITH (refresh = false).").replace("... ...", "...")));
                    }
                    return Ok(AlterSubscriptionPlan::Refresh { sub, copy_data: o.copy_data.unwrap_or(true) });
                }
            }
            AlterSubscription::Refresh { options } => {
                if !sub.enabled {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        "ALTER SUBSCRIPTION ... REFRESH is not allowed for disabled subscriptions",
                    ));
                }
                let o = parse_options(options, &["copy_data"])?;
                return Ok(AlterSubscriptionPlan::Refresh { sub, copy_data: o.copy_data.unwrap_or(true) });
            }
            AlterSubscription::Skip(defs) => {
                let o = parse_options(defs, &["lsn"])?;
                if !superuser {
                    return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "must be superuser to skip transaction"));
                }
                sub.skip_lsn = o.lsn.unwrap_or(0);
            }
            AlterSubscription::Object(_) => {}
        }
        Ok(AlterSubscriptionPlan::Store(sub))
    }

    /// ALTER SUBSCRIPTION (`AlterSubscription`).
    pub fn alter_subscription(&mut self, name: &str, change: &AlterSubscription) -> Result<()> {
        match self.prepare_alter_subscription(name, change)? {
            AlterSubscriptionPlan::Store(sub) => self.put_ext(ExtObject::Subscription(sub)),
            AlterSubscriptionPlan::Refresh { sub, .. } => Err(no_publisher_connection(&sub.name)),
        }
    }

    /// `AlterSubscriptionOwner_internal`.
    pub(super) fn set_subscription_owner(&mut self, sub: &mut Subscription, owner: Oid) -> Result<()> {
        if sub.owner == owner {
            return Ok(());
        }
        if !self.current_is_superuser_ext()? {
            if !sub.password_required {
                return Err(superuser_only_password_setting());
            }
            let snap = self.snapshot()?;
            let database = self.session_database()?;
            let graph = RoleGraph::build(&snap, database)?;
            check_can_set_role(&snap, &graph, self.current_user(), owner)?;
            check_database_create(&snap, &graph, database, owner)?;
        }
        sub.owner = owner;
        Ok(())
    }

    /// Validate `DROP SUBSCRIPTION`; returns `None` when `IF EXISTS` skipped a missing object.
    pub fn prepare_drop_subscription(&mut self, name: &str, if_exists: bool) -> Result<Option<Subscription>> {
        if self.subscription_by_name(name)?.is_none() {
            if if_exists {
                self.notice(PgError::notice(format!("subscription \"{name}\" does not exist, skipping")));
                return Ok(None);
            }
            return Err(does_not_exist(name));
        }
        self.owned_subscription(name).map(Some)
    }

    /// Remove a subscription row from the catalog.
    pub fn remove_subscription(&mut self, oid: Oid) -> Result<()> {
        self.drop_objects(&[ObjectAddress::new(ObjClass::Subscription, oid)], DropBehavior::Restrict)
    }

    /// DROP SUBSCRIPTION (`DropSubscription`).
    pub fn drop_subscription(&mut self, name: &str, if_exists: bool) -> Result<()> {
        let Some(sub) = self.prepare_drop_subscription(name, if_exists)? else { return Ok(()) };
        if sub.slot_name.is_some() {
            return Err(no_publisher_connection(name));
        }
        self.remove_subscription(sub.oid)
    }
}

/// `DefVal` of a plain string, for tests.
#[cfg(test)]
fn option(name: &str, value: &str) -> DefItem {
    DefItem { name: name.into(), value: Some(DefVal::Str(value.into())), pos: None, arg_pos: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_strings_are_checked_like_libpq() {
        let e = check_conninfo("testconn").unwrap_err();
        assert_eq!(e.message, "invalid connection string syntax: missing \"=\" after \"testconn\" in connection info string\n");
        assert!(check_conninfo("dbname=db i_dont_exist=x").is_err());
        assert_eq!(check_conninfo("port=-1 password='a b'").unwrap(), (Some("-1".into()), true));
    }

    #[test]
    fn libpq_18_options_parse_and_only_the_safe_ones_may_connect() {
        // PG `PQconninfoOptions` knows these, so the string is valid; `sslkeylogfile` is not proxy-safe.
        assert!(check_conninfo("dbname=db sslkeylogfile=./log oauth_client_id=abcd").is_ok());
        let e = check_proxy_conninfo("password=foo sslkeylogfile=./noexist/log").unwrap_err();
        assert_eq!(e.message, "permission denied to set connection option \"sslkeylogfile\"");
        assert_eq!(e.sqlstate, SqlState::INSUFFICIENT_PRIVILEGE);
        let e = check_proxy_conninfo("password=foo oauth_client_id=abcd").unwrap_err();
        assert_eq!(e.message, "permission denied to set connection option \"oauth_client_id\"");
        assert!(check_proxy_conninfo("host=h port=5432 sslmode=require").is_ok());
        assert!(check_conninfo("postgresql://u@h/db?sslkeylogfile=x").is_ok());
        assert!(check_conninfo("postgresql://u@h/db?bogus=x").is_err());
    }

    #[test]
    fn a_missing_slot_needs_the_subscription_disabled() {
        let e = create_options(&[option("slot_name", "none")]).unwrap_err();
        assert_eq!(e.message, "subscription with slot_name = NONE must also set enabled = false");
        assert!(check_slot_name("s; DROP TABLE x; --").is_err()); }
}
