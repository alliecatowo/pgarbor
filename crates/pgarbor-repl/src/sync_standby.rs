//! PostgreSQL 18.7 parsers, validators, and standby matchers for replication/archiving GUCs:
//! - `synchronous_standby_names` (`syncrep_gram.y` / `syncrep_scanner.l` / `syncrep.c`)
//! - `synchronized_standby_slots` (`ReplicationSlotValidateName` list)
//! - `sync_replication_slots` (cross-GUC validation with `hot_standby_feedback` and `primary_slot_name`)
//! - `archive_timeout` (`guc_table.rs` base unit `s`, range `0..=1073741823`)

use std::time::Duration;

use pgarbor_common::{PgError, Result, SqlState};

use crate::{ReplicationServerConfig, StandbyConfig};

/// Default `archive_timeout` in seconds (PostgreSQL 18.7 default: `0`, disabled).
pub const DEFAULT_ARCHIVE_TIMEOUT_SECS: u64 = 0;
/// Maximum `archive_timeout` in seconds (PostgreSQL 18.7 `max_val`: `1073741823`).
pub const MAX_ARCHIVE_TIMEOUT_SECS: u64 = 1_073_741_823;
/// Maximum PostgreSQL replication slot name length (`NAMEDATALEN - 1`).
pub const MAX_SLOT_NAME_LEN: usize = 63;

/// Selection method in `synchronous_standby_names`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncStandbyMethod {
    /// Priority-ordered selection (`FIRST num (...)`, or implicit bare list / `*`).
    First,
    /// Quorum selection (`ANY num (...)`).
    Any,
}

/// One entry in a `synchronous_standby_names` standby list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncStandbyMember {
    /// Unquoted `*`, matching any standby `application_name`.
    Any,
    /// Exact literal standby `application_name` match (case-sensitive, matching PG 18.7).
    Name(String),
}

impl SyncStandbyMember {
    /// Returns `true` when this member matches `application_name`.
    pub fn matches(&self, application_name: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Name(expected) => expected == application_name,
        }
    }
}

/// Synchronous replication state mirroring `pg_stat_replication.sync_state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncStandbyState {
    Async,
    Potential,
    Sync,
    Quorum,
}

impl SyncStandbyState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Async => "async",
            Self::Potential => "potential",
            Self::Sync => "sync",
            Self::Quorum => "quorum",
        }
    }
}

/// Parsed PostgreSQL 18.7 `synchronous_standby_names` configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SyncStandbyNames {
    /// Empty / whitespace-only setting: synchronous replication is disabled.
    #[default]
    Disabled,
    /// Active synchronous standby configuration.
    Configured {
        method: SyncStandbyMethod,
        num_sync: usize,
        members: Vec<SyncStandbyMember>,
    },
}

fn bad_param(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    KeywordFirst,
    KeywordAny,
    Star,
    LParen,
    RParen,
    Comma,
    Number(String),
    Ident(String),
    QuotedIdent(String),
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || !ch.is_ascii()
}

fn is_ident_cont(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' || !ch.is_ascii()
}

fn is_pg_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0c')
}

fn lex_sync_standby_names(raw: &str) -> Result<Vec<Token>> {
    let mut chars = raw.chars().peekable();
    let mut tokens = Vec::new();
    while let Some(&ch) = chars.peek() {
        if is_pg_space(ch) {
            chars.next();
            continue;
        }
        match ch {
            '*' => {
                chars.next();
                tokens.push(Token::Star);
            }
            '(' => {
                chars.next();
                tokens.push(Token::LParen);
            }
            ')' => {
                chars.next();
                tokens.push(Token::RParen);
            }
            ',' => {
                chars.next();
                tokens.push(Token::Comma);
            }
            '"' => {
                chars.next();
                let mut ident = String::new();
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        if chars.peek() == Some(&'"') {
                            chars.next();
                            ident.push('"');
                        } else {
                            closed = true;
                            break;
                        }
                    } else {
                        ident.push(c);
                    }
                }
                if !closed {
                    return Err(bad_param(
                        "invalid value for parameter \"synchronous_standby_names\": unterminated quoted identifier",
                    ));
                }
                if ident.is_empty() {
                    return Err(bad_param(
                        "invalid value for parameter \"synchronous_standby_names\": zero-length delimited identifier",
                    ));
                }
                tokens.push(Token::QuotedIdent(ident));
            }
            c if c.is_ascii_digit() => {
                let mut digits = String::new();
                while let Some(&d) = chars.peek() {
                    if d.is_ascii_digit() {
                        digits.push(d);
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(Token::Number(digits));
            }
            c if is_ident_start(c) => {
                let mut ident = String::new();
                while let Some(&c2) = chars.peek() {
                    if is_ident_cont(c2) {
                        ident.push(c2);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if ident.eq_ignore_ascii_case("first") {
                    tokens.push(Token::KeywordFirst);
                } else if ident.eq_ignore_ascii_case("any") {
                    tokens.push(Token::KeywordAny);
                } else {
                    tokens.push(Token::Ident(ident));
                }
            }
            other => {
                return Err(bad_param(format!(
                    "invalid value for parameter \"synchronous_standby_names\": unexpected character '{other}'"
                ))
                .with_hint("Double-quote standby names that contain hyphens, spaces, or special characters."));
            }
        }
    }
    Ok(tokens)
}

fn parse_member_token(tok: Option<&Token>) -> Result<SyncStandbyMember> {
    match tok {
        Some(Token::Star) => Ok(SyncStandbyMember::Any),
        Some(Token::Ident(s) | Token::QuotedIdent(s)) => Ok(SyncStandbyMember::Name(s.clone())),
        Some(Token::KeywordFirst | Token::KeywordAny) => Err(bad_param(
            "invalid value for parameter \"synchronous_standby_names\": reserved keyword must be double-quoted",
        )),
        Some(other) => Err(bad_param(format!(
            "invalid value for parameter \"synchronous_standby_names\": unexpected token {other:?} in standby list"
        ))),
        None => Err(bad_param(
            "invalid value for parameter \"synchronous_standby_names\": expected standby name",
        )),
    }
}

fn parse_member_list(tokens: &[Token], pos: &mut usize) -> Result<Vec<SyncStandbyMember>> {
    let mut members = Vec::new();
    loop {
        members.push(parse_member_token(tokens.get(*pos))?);
        *pos = pos.saturating_add(1);
        if tokens.get(*pos) == Some(&Token::Comma) {
            *pos = pos.saturating_add(1);
            continue;
        }
        break;
    }
    Ok(members)
}

impl SyncStandbyNames {
    /// Parse a PostgreSQL 18.7 `synchronous_standby_names` string.
    ///
    /// Supports:
    /// - empty / whitespace-only (`Disabled`)
    /// - `*`
    /// - comma-separated standby names (unquoted or double-quoted)
    /// - `FIRST num (name1, name2, ...)`
    /// - `ANY num (name1, name2, ...)`
    pub fn parse(raw: &str) -> Result<Self> {
        let tokens = lex_sync_standby_names(raw)?;
        if tokens.is_empty() {
            return Ok(Self::Disabled);
        }
        let mut pos = 0usize;
        let first = tokens.first();
        if matches!(first, Some(Token::KeywordFirst | Token::KeywordAny)) {
            let method = match first {
                Some(Token::KeywordFirst) => SyncStandbyMethod::First,
                Some(Token::KeywordAny) => SyncStandbyMethod::Any,
                _ => {
                    return Err(bad_param(
                        "invalid value for parameter \"synchronous_standby_names\"",
                    ));
                }
            };
            pos = 1;
            let num_sync = match tokens.get(pos) {
                Some(Token::Number(digits)) => {
                    let parsed = digits.parse::<i32>().map_err(|_| {
                        bad_param(format!(
                            "invalid value for parameter \"synchronous_standby_names\": number of synchronous standbys \"{digits}\" out of range"
                        ))
                    })?;
                    if parsed <= 0 {
                        return Err(bad_param(format!(
                            "invalid value for parameter \"synchronous_standby_names\": number of synchronous standbys ({parsed}) must be greater than zero"
                        )));
                    }
                    usize::try_from(parsed).map_err(|_| {
                        bad_param("invalid value for parameter \"synchronous_standby_names\": number of synchronous standbys out of range")
                    })?
                }
                _ => {
                    return Err(bad_param(
                        "invalid value for parameter \"synchronous_standby_names\": expected positive integer after FIRST/ANY",
                    ));
                }
            };
            pos = pos.saturating_add(1);
            if tokens.get(pos) != Some(&Token::LParen) {
                return Err(bad_param(
                    "invalid value for parameter \"synchronous_standby_names\": expected '(' after standby count",
                ));
            }
            pos = pos.saturating_add(1);
            let members = parse_member_list(&tokens, &mut pos)?;
            if tokens.get(pos) != Some(&Token::RParen) {
                return Err(bad_param(
                    "invalid value for parameter \"synchronous_standby_names\": expected ')' after standby list",
                ));
            }
            pos = pos.saturating_add(1);
            if pos != tokens.len() {
                return Err(bad_param(
                    "invalid value for parameter \"synchronous_standby_names\": unexpected trailing token",
                ));
            }
            return Ok(Self::Configured { method, num_sync, members });
        }

        let members = parse_member_list(&tokens, &mut pos)?;
        if pos != tokens.len() {
            return Err(bad_param(
                "invalid value for parameter \"synchronous_standby_names\": unexpected trailing token",
            ));
        }
        Ok(Self::Configured { method: SyncStandbyMethod::First, num_sync: 1, members })
    }

    /// Returns `true` when synchronous standby waiting is enabled.
    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::Configured { .. })
    }

    /// Minimum number of matching standbys required (`0` when disabled).
    pub fn required_standbys(&self) -> usize {
        match self {
            Self::Disabled => 0,
            Self::Configured { num_sync, .. } => *num_sync,
        }
    }

    /// Selection method when enabled.
    pub fn method(&self) -> Option<SyncStandbyMethod> {
        match self {
            Self::Disabled => None,
            Self::Configured { method, .. } => Some(*method),
        }
    }

    /// Configured member entries (empty when disabled).
    pub fn members(&self) -> &[SyncStandbyMember] {
        match self {
            Self::Disabled => &[],
            Self::Configured { members, .. } => members,
        }
    }

    /// 1-based `sync_priority` matching PG 18.7 (`0` if disabled or unmatched; `1` for any
    /// match under `ANY`; 1-based position of the first matching entry under `FIRST`).
    pub fn priority_of(&self, application_name: &str) -> usize {
        match self {
            Self::Disabled => 0,
            Self::Configured { method, members, .. } => {
                let Some(idx) = members.iter().position(|m| m.matches(application_name)) else {
                    return 0;
                };
                match method {
                    SyncStandbyMethod::First => idx.saturating_add(1),
                    SyncStandbyMethod::Any => 1,
                }
            }
        }
    }

    /// Returns `true` if `application_name` matches at least one configured standby entry.
    pub fn matches(&self, application_name: &str) -> bool {
        self.priority_of(application_name) > 0
    }

    /// Compute the `SyncStandbyState` for each connected standby `(application_name, flushed_seq)`.
    pub fn sync_states(&self, standbys: &[(&str, u64)]) -> Vec<SyncStandbyState> {
        let mut states = vec![SyncStandbyState::Async; standbys.len()];
        let Self::Configured { method, num_sync, .. } = self else {
            return states;
        };
        let mut candidates: Vec<(usize, usize, u64)> = standbys
            .iter()
            .enumerate()
            .filter_map(|(idx, &(name, seq))| {
                let prio = self.priority_of(name);
                (prio > 0).then_some((idx, prio, seq))
            })
            .collect();
        match method {
            SyncStandbyMethod::Any => {
                for (idx, _, _) in candidates {
                    if let Some(slot) = states.get_mut(idx) {
                        *slot = SyncStandbyState::Quorum;
                    }
                }
            }
            SyncStandbyMethod::First => {
                candidates.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.2.cmp(&a.2)).then_with(|| a.0.cmp(&b.0)));
                for (rank, (idx, _, _)) in candidates.into_iter().enumerate() {
                    if let Some(slot) = states.get_mut(idx) {
                        *slot = if rank < *num_sync {
                            SyncStandbyState::Sync
                        } else {
                            SyncStandbyState::Potential
                        };
                    }
                }
            }
        }
        states
    }

    /// Return the highest `commit_seq` guaranteed durable by the configured synchronous set,
    /// or `None` if disabled or fewer than `num_sync` matching standbys are connected.
    pub fn satisfied_commit_seq(&self, standbys: &[(&str, u64)]) -> Option<u64> {
        let Self::Configured { method, num_sync, .. } = self else {
            return None;
        };
        if *num_sync == 0 {
            return None;
        }
        match method {
            SyncStandbyMethod::Any => {
                let mut seqs: Vec<u64> = standbys
                    .iter()
                    .filter(|&&(name, _)| self.matches(name))
                    .map(|&(_, seq)| seq)
                    .collect();
                if seqs.len() < *num_sync {
                    return None;
                }
                seqs.sort_unstable_by(|a, b| b.cmp(a));
                seqs.get(num_sync.saturating_sub(1)).copied()
            }
            SyncStandbyMethod::First => {
                let mut matching: Vec<(usize, u64)> = standbys
                    .iter()
                    .filter_map(|&(name, seq)| {
                        let prio = self.priority_of(name);
                        (prio > 0).then_some((prio, seq))
                    })
                    .collect();
                if matching.len() < *num_sync {
                    return None;
                }
                matching.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
                matching.iter().take(*num_sync).map(|&(_, seq)| seq).min()
            }
        }
    }

    /// Returns `true` when `commit_seq` satisfies the synchronous standby policy.
    /// Always returns `true` when disabled.
    pub fn is_commit_satisfied(&self, commit_seq: u64, standbys: &[(&str, u64)]) -> bool {
        if !self.is_enabled() {
            return true;
        }
        self.satisfied_commit_seq(standbys).is_some_and(|s| s >= commit_seq)
    }
}

/// Validate a PostgreSQL replication slot name (`ReplicationSlotValidateName`).
pub fn validate_slot_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(PgError::new(
            SqlState(*b"42602"),
            format!("replication slot name \"{name}\" is too short"),
        ));
    }
    if name.len() > MAX_SLOT_NAME_LEN {
        return Err(PgError::new(
            SqlState(*b"42622"),
            format!("replication slot name \"{name}\" is too long"),
        ));
    }
    if !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
        return Err(PgError::new(
            SqlState(*b"42602"),
            format!("replication slot name \"{name}\" contains invalid character"),
        )
        .with_hint(
            "Replication slot names may only contain lower case letters, numbers, and the underscore character.",
        ));
    }
    Ok(())
}

/// Parse and validate a PostgreSQL 18.7 `synchronized_standby_slots` list.
///
/// Empty or whitespace-only returns an empty vector. Elements are comma-separated (optional
/// double quotes with `""` escape) and each slot name must pass [`validate_slot_name`].
pub fn parse_synchronized_standby_slots(raw: &str) -> Result<Vec<String>> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut slots = Vec::new();
    let mut chars = raw.chars().peekable();
    loop {
        while chars.peek().is_some_and(|&c| is_pg_space(c)) {
            chars.next();
        }
        let name = if chars.peek() == Some(&'"') {
            chars.next();
            let mut ident = String::new();
            let mut closed = false;
            while let Some(c) = chars.next() {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        ident.push('"');
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    ident.push(c);
                }
            }
            if !closed {
                return Err(bad_param(
                    "invalid list syntax in parameter \"synchronized_standby_slots\"",
                ));
            }
            ident
        } else {
            let mut ident = String::new();
            while let Some(&c) = chars.peek() {
                if c == ',' || is_pg_space(c) {
                    break;
                }
                ident.push(c);
                chars.next();
            }
            ident
        };
        if name.is_empty() {
            return Err(bad_param(
                "invalid list syntax in parameter \"synchronized_standby_slots\": empty slot name",
            ));
        }
        validate_slot_name(&name)?;
        slots.push(name);

        while chars.peek().is_some_and(|&c| is_pg_space(c)) {
            chars.next();
        }
        match chars.peek() {
            None => break,
            Some(&',') => {
                chars.next();
            }
            Some(&other) => {
                return Err(bad_param(format!(
                    "invalid list syntax in parameter \"synchronized_standby_slots\": unexpected character '{other}'"
                )));
            }
        }
    }
    Ok(slots)
}

/// Parse and validate PostgreSQL 18.7 `archive_timeout` using the canonical `guc_table.rs`
/// definition (`unit: "s"`, range `0..=1073741823`; `0` disables).
pub fn parse_archive_timeout(raw: &str) -> Result<Duration> {
    let def = pgarbor::guc_def::find_def("archive_timeout")
        .ok_or_else(|| PgError::internal("missing archive_timeout GUC definition"))?;
    let secs = pgarbor::guc_value::parse_int(def, raw)?;
    let secs_u64 = u64::try_from(secs).map_err(|_| {
        bad_param(format!(
            "{secs} s is outside the valid range for parameter \"archive_timeout\" (0 s .. {MAX_ARCHIVE_TIMEOUT_SECS} s)"
        ))
    })?;
    Ok(Duration::from_secs(secs_u64))
}

/// Validate `sync_replication_slots` and `primary_slot_name` on a [`StandbyConfig`].
pub fn validate_standby_slot_sync(cfg: &StandbyConfig) -> Result<()> {
    let slot_name = cfg.primary_slot_name.trim();
    if cfg.sync_replication_slots {
        if !cfg.hot_standby_feedback {
            return Err(bad_param("bad configuration for slot synchronization")
                .with_detail("\"sync_replication_slots\" requires \"hot_standby_feedback\" to be enabled."));
        }
        if slot_name.is_empty() {
            return Err(bad_param("bad configuration for slot synchronization")
                .with_detail("\"sync_replication_slots\" requires \"primary_slot_name\" to be specified."));
        }
    }
    if !slot_name.is_empty() {
        validate_slot_name(slot_name)?;
    }
    Ok(())
}

/// Returns `true` when `wal_receiver_create_temp_slot` takes effect (`primary_slot_name` is empty).
pub fn standby_uses_temp_slot(cfg: &StandbyConfig) -> bool {
    cfg.wal_receiver_create_temp_slot && cfg.primary_slot_name.trim().is_empty()
}

impl ReplicationServerConfig {
    /// Build a [`ReplicationServerConfig`] initialized with PostgreSQL 18.7 defaults and apply
    /// replication/archiving GUCs from `lookup`, failing loudly on invalid values.
    pub fn from_guc_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let mut cfg = Self::default();
        cfg.apply_guc_lookup(lookup)?;
        Ok(cfg)
    }

    /// Apply `synchronous_standby_names`, `synchronized_standby_slots`, and `archive_timeout`
    /// from `lookup`, failing loudly on invalid values.
    pub fn apply_guc_lookup(&mut self, lookup: impl Fn(&str) -> Option<String>) -> Result<()> {
        if let Some(raw) = lookup("synchronous_standby_names") {
            self.synchronous_standby_names = SyncStandbyNames::parse(&raw)?;
        }
        if let Some(raw) = lookup("synchronized_standby_slots") {
            self.synchronized_standby_slots = parse_synchronized_standby_slots(&raw)?;
        }
        if let Some(raw) = lookup("archive_timeout") {
            self.archive_timeout = parse_archive_timeout(&raw)?;
        }
        self.validate()
    }

    /// Apply replication/archiving GUCs from `db`'s server settings.
    pub fn with_database_gucs(mut self, db: &pgarbor::Database) -> Result<Self> {
        self.apply_guc_lookup(|name| db.server_setting(name))?;
        Ok(self)
    }

    /// Validate all configured replication/archiving GUC fields against PostgreSQL 18.7 bounds.
    pub fn validate(&self) -> Result<()> {
        for slot in &self.synchronized_standby_slots {
            validate_slot_name(slot)?;
        }
        if self.archive_timeout.as_secs() > MAX_ARCHIVE_TIMEOUT_SECS
            || (self.archive_timeout.as_secs() == MAX_ARCHIVE_TIMEOUT_SECS
                && self.archive_timeout.subsec_nanos() > 0)
        {
            return Err(bad_param(format!(
                "archive_timeout exceeds maximum allowed value of {MAX_ARCHIVE_TIMEOUT_SECS} s"
            )));
        }
        Ok(())
    }
}

impl StandbyConfig {
    /// Validate slot synchronization and slot name settings against PostgreSQL 18.7 rules.
    pub fn validate(&self) -> Result<()> {
        validate_standby_slot_sync(self)
    }

    /// Returns `true` when `wal_receiver_create_temp_slot` is enabled and no permanent
    /// `primary_slot_name` is configured.
    pub fn uses_temp_slot(&self) -> bool {
        standby_uses_temp_slot(self)
    }
}

#[cfg(test)]
#[path = "sync_standby_tests.rs"]
mod tests;
