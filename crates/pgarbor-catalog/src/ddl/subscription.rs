//! Subscriptions: PG `commands/subscriptioncmds.c`. A subscription is a catalog row here and nothing
//! replicates, so whatever would have to reach the publisher is refused (`SQL-SUBSCRIPTION-CONNECT`).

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
fn check_slot_name(name: &str) -> Result<()> {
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
struct ConnInfo {
    port: Option<String>,
    password: bool,
    keywords: Vec<String>,
}

/// The settings of a libpq connection string (`PQconninfoParse`), checked as
/// `walrcv_check_conninfo` checks them. Returns the `port` and whether a password is given.
fn check_conninfo(conninfo: &str) -> Result<(Option<String>, bool)> {
    let info = parse_conninfo(conninfo)?;
    Ok((info.port, info.password))
}

/// `PQconninfoParse`: a `key=value` string or a URI. Every keyword must be one libpq 18 knows.
fn parse_conninfo(conninfo: &str) -> Result<ConnInfo> {
    // libpq ends its messages with a newline, which PG passes on.
    let bad = |msg: String| PgError::new(SqlState::SYNTAX_ERROR, format!("invalid connection string syntax: {msg}\n"));
    if conninfo.starts_with("postgresql://") || conninfo.starts_with("postgres://") {
        // The query parameters of a URI are keywords too; the authority and path are the safe ones.
        let query = conninfo.split_once('?').map_or("", |(_, q)| q);
        let mut keywords = Vec::new();
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let key = pair.split('=').next().unwrap_or_default();
            if !LIBPQ_KEYWORDS.contains(&key) {
                return Err(bad(format!("invalid URI query parameter: \"{key}\"")));
            }
            keywords.push(key.to_string());
        }
        let password = conninfo.contains('@') && conninfo.split('@').next().is_some_and(|s| s.matches(':').count() > 1);
        return Ok(ConnInfo { port: None, password, keywords });
    }
    let mut chars = conninfo.chars().peekable();
    let mut info = ConnInfo { port: None, password: false, keywords: Vec::new() };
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
        if !LIBPQ_KEYWORDS.contains(&key.as_str()) {
            return Err(bad(format!("invalid connection option \"{key}\"")));
        }
        info.password |= key == "password" && !value.is_empty();
        if key == "port" {
            info.port = Some(value);
        }
        info.keywords.push(key);
    }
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

/// A connection to the publisher: the checks that come before libpq connects. PGArbor cannot connect.
fn connect_publisher(conninfo: &str) -> Result<()> {
    check_proxy_conninfo(conninfo)?;
    Err(unreachable_publisher())
}

fn require_password(needed: bool, given: bool) -> Result<()> {
    if needed && !given {
        return Err(PgError::new(SqlState(*b"2F003"), "password is required")
            .with_detail("Non-superusers must provide a password in the connection string."));
    }
    Ok(())
}

fn superuser_only_password_setting() -> PgError {
    PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "password_required=false is superuser-only").with_hint(
        "Subscriptions with the password_required option set to false may only be created or modified by the superuser.",
    )
}

/// `check_duplicates_in_publist`.
fn check_publication_list(publications: &[String]) -> Result<()> {
    for (i, name) in publications.iter().enumerate() {
        if publications[..i].contains(name) {
            return Err(PgError::new(
                SqlState::DUPLICATE_OBJECT,
                format!("publication name \"{name}\" used more than once"),
            ));
        }
    }
    Ok(())
}

fn unreachable_publisher() -> PgError {
    PgError::unimplemented("SQL-SUBSCRIPTION-CONNECT", "connecting a subscription to its publisher")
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
    let refreshes = |defs: &[DefItem]| {
        parse_options(defs, REFRESH_OPTIONS).is_ok_and(|o| o.refresh != Some(false)) && sub.enabled
    };
    match change {
        AlterSubscription::Refresh { .. } => sub.enabled.then_some("ALTER SUBSCRIPTION ... REFRESH"),
        AlterSubscription::Publications { options, .. } => {
            refreshes(options).then_some("ALTER SUBSCRIPTION with refresh")
        }
        AlterSubscription::Set(defs) => {
            let o = parse_options(defs, SET_OPTIONS).ok()?;
            let free = !sub.enabled && sub.slot_name.is_some();
            (o.failover.is_some() && free).then_some("ALTER SUBSCRIPTION ... SET (failover)")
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

    /// CREATE SUBSCRIPTION (`CreateSubscription`).
    pub fn create_subscription(
        &mut self,
        name: &str,
        conninfo: &str,
        publications: &[String],
        defs: &[DefItem],
    ) -> Result<()> {
        let o = create_options(defs)?;
        check_publication_list(publications)?;
        let database = self.session_database()?;
        let owner = self.current_user();
        let superuser = self.current_is_superuser_ext()?;
        let snap = self.snapshot()?;
        let graph = RoleGraph::build(&snap, database)?;
        if !superuser && !graph.has_privs_of_role(owner, ROLE_CREATE_SUBSCRIPTION)? {
            return Err(PgError::new(SqlState::INSUFFICIENT_PRIVILEGE, "permission denied to create subscription")
                .with_detail("Only roles with privileges of the \"pg_create_subscription\" role may create subscriptions."));
        }
        check_database_create(&snap, &graph, database, owner)?;
        let password_required = o.password_required.unwrap_or(true);
        if !password_required && !superuser {
            return Err(superuser_only_password_setting());
        }
        if self.subscription_by_name(name)?.is_some() {
            return Err(PgError::new(SqlState::DUPLICATE_OBJECT, format!("subscription \"{name}\" already exists")));
        }
        let (port, password) = check_conninfo(conninfo)?;
        require_password(password_required && !superuser, password)?;
        let connect = o.connect.unwrap_or(true);
        if connect {
            check_proxy_conninfo(conninfo)?;
            if let Some(port) = port.filter(|p| !p.parse::<u16>().is_ok_and(|n| n > 0)) {
                return Err(PgError::new(
                    SqlState::CONNECTION_FAILURE,
                    format!("subscription \"{name}\" could not connect to the publisher: invalid port number: \"{port}\""),
                ));
            }
            return Err(unreachable_publisher());
        }
        let oid = self.new_oid()?;
        let sub = Subscription {
            oid,
            name: name.into(),
            database,
            owner,
            enabled: false,
            binary: o.binary.unwrap_or(false),
            streaming: o.streaming.unwrap_or(b'p'),
            two_phase: o.two_phase.unwrap_or(false),
            disable_on_error: o.disable_on_error.unwrap_or(false),
            password_required,
            run_as_owner: o.run_as_owner.unwrap_or(false),
            failover: o.failover.unwrap_or(false),
            conninfo: conninfo.into(),
            slot_name: o.slot_name.unwrap_or_else(|| Some(name.into())),
            synchronous_commit: o.synchronous_commit.unwrap_or_else(|| "off".into()),
            publications: publications.to_vec(),
            origin: o.origin.unwrap_or_else(|| "any".into()),
            skip_lsn: 0,
        };
        self.put_ext(ExtObject::Subscription(sub))?;
        self.notice(
            PgError::new(SqlState::WARNING, "subscription was created, but is not connected")
                .with_hint("To initiate replication, you must manually create the replication slot, enable the subscription, and refresh the subscription.")
                .with_severity(Severity::Warning),
        );
        Ok(())
    }

    /// ALTER SUBSCRIPTION (`AlterSubscription`).
    pub fn alter_subscription(&mut self, name: &str, change: &AlterSubscription) -> Result<()> {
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
            return self.put_ext(ExtObject::Subscription(sub));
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
                // PG changes the slot on the publisher too (`walrcv_alter_slot`), so the change is refused before it
                // is stored: a catalog that said `failover` while the publisher's slot did not would be wrong.
                if o.two_phase.is_some() || o.failover.is_some() {
                    return connect_publisher(&sub.conninfo);
                }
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
                // An enabled subscription only records the wish: no worker replicates.
                sub.enabled = *enabled;
            }
            AlterSubscription::Connection(conninfo) => {
                let (_, password) = check_conninfo(conninfo)?;
                let owner_is_superuser = self.is_superuser(sub.owner)?;
                require_password(sub.password_required && !owner_is_superuser, password)?;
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
                    return connect_publisher(&sub.conninfo);
                }
            }
            AlterSubscription::Refresh { options } => {
                if !sub.enabled {
                    return Err(PgError::new(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        "ALTER SUBSCRIPTION ... REFRESH is not allowed for disabled subscriptions",
                    ));
                }
                parse_options(options, &["copy_data"])?;
                return connect_publisher(&sub.conninfo);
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
        self.put_ext(ExtObject::Subscription(sub))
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

    /// DROP SUBSCRIPTION (`DropSubscription`). A slot would have to be dropped at the publisher.
    pub fn drop_subscription(&mut self, name: &str, if_exists: bool) -> Result<()> {
        if self.subscription_by_name(name)?.is_none() {
            if if_exists {
                self.notice(PgError::notice(format!("subscription \"{name}\" does not exist, skipping")));
                return Ok(());
            }
            return Err(does_not_exist(name));
        }
        let sub = self.owned_subscription(name)?;
        if sub.slot_name.is_some() {
            return connect_publisher(&sub.conninfo);
        }
        self.drop_objects(&[ObjectAddress::new(ObjClass::Subscription, sub.oid)], DropBehavior::Restrict)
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
    }
}
