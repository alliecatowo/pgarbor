//! `pgarbor pull`: pull schema and rows from a PostgreSQL / PGArbor server into a fresh `.pga`
//! file, optionally sampling rows and scrubbing PII with deterministic TOML masking rules.
use std::collections::{BTreeMap, BTreeSet};
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};

use pgarbor::{Database, SessionOptions};
use pgarbor_common::crypto::hmac_sha256_parts;
use pgarbor_common::SqlState;
use pgarbor_wire::client::WireClient;
use serde::Serialize;

use crate::cli::PullArgs;
use crate::cmd::dump::{quote_ident, quote_literal};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;

// ----------------------------------------------------------------------------- reports

#[derive(Debug, Clone, Serialize)]
pub struct MaskedColumnReport {
    pub column: String,
    pub rule: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PullTableReport {
    pub table: String,
    pub columns: usize,
    pub primary_key: Vec<String>,
    pub rows_copied: u64,
    pub masked_columns: Vec<MaskedColumnReport>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PullReport {
    pub source: String,
    pub out: String,
    pub branch: String,
    pub tables: Vec<PullTableReport>,
    pub total_rows: u64,
    pub sample_rows: Option<u64>,
    pub mask_file: Option<String>,
}

// ----------------------------------------------------------------------------- URL parsing

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceUrl {
    pub user: String,
    pub password: Option<String>,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub unix_dir: Option<PathBuf>,
}

impl SourceUrl {
    /// Parse a `postgres://` or `postgresql://` connection URL.
    pub fn parse(raw: &str) -> CliResult<Self> {
        let rest = raw
            .strip_prefix("postgres://")
            .or_else(|| raw.strip_prefix("postgresql://"))
            .or_else(|| {
                let lower = raw.to_ascii_lowercase();
                if lower.starts_with("postgres://") {
                    Some(&raw["postgres://".len()..])
                } else if lower.starts_with("postgresql://") {
                    Some(&raw["postgresql://".len()..])
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                CliError::usage(
                    "invalid --from URL: expected postgres:// or postgresql:// scheme",
                )
            })?;

        let without_fragment = rest
            .split_once('#')
            .map(|(before, _)| before)
            .unwrap_or(rest);
        let (without_query, query) = match without_fragment.split_once('?') {
            Some((before, q)) => (before, Some(q)),
            None => (without_fragment, None),
        };

        let (authority, db_part) = match without_query.split_once('/') {
            Some((auth, db)) => (auth, db),
            None => (without_query, ""),
        };

        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((ui, hp)) => (Some(ui), hp),
            None => (None, authority),
        };

        let (user, password) = match userinfo {
            None | Some("") => ("postgres".to_string(), None),
            Some(ui) => match ui.split_once(':') {
                Some((u, p)) => (
                    if u.is_empty() {
                        "postgres".to_string()
                    } else {
                        percent_decode(u)?
                    },
                    Some(percent_decode(p)?),
                ),
                None => (percent_decode(ui)?, None),
            },
        };

        let mut port_override: Option<u16> = None;
        let mut unix_dir: Option<PathBuf> = None;
        if let Some(q) = query {
            for pair in q.split('&').filter(|p| !p.is_empty()) {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                let key = percent_decode(k)?;
                let val = percent_decode(v)?;
                match key.as_str() {
                    "host" if val.starts_with('/') => unix_dir = Some(PathBuf::from(val)),
                    "port" => {
                        let p = val.parse::<u16>().map_err(|_| {
                            CliError::usage(format!("invalid port \"{val}\" in --from URL"))
                        })?;
                        port_override = Some(p);
                    }
                    "sslmode" => {
                        let mode = val.to_ascii_lowercase();
                        if mode != "disable" {
                            return Err(CliError::from(pgarbor_common::PgError::unimplemented(
                                "PULL-TLS",
                                format!(
                                    "sslmode={val} is not supported by pgarbor pull (WireClient is plaintext-only); pass sslmode=disable for trusted local or tunneled connections"
                                ),
                            )));
                        }
                    }
                    _ => {}
                }
            }
        }

        let (host, parsed_port) = parse_host_port(hostport)?;
        let port = port_override.or(parsed_port).unwrap_or(5432);
        if host.is_empty() && unix_dir.is_none() {
            return Err(CliError::usage(
                "invalid --from URL: missing host (use host:port or ?host=/socket/dir)",
            ));
        }

        let database = if db_part.is_empty() {
            "postgres".to_string()
        } else {
            percent_decode(db_part)?
        };

        Ok(Self {
            user,
            password,
            host,
            port,
            database,
            unix_dir,
        })
    }

    /// URL string with any password removed, safe for logs and JSON output.
    pub fn redacted(&self) -> String {
        if let Some(dir) = &self.unix_dir {
            return format!(
                "postgres://{}@/{}?host={}&port={}",
                self.user,
                self.database,
                dir.display(),
                self.port
            );
        }
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("postgres://{}@{}:{}/{}", self.user, host, self.port, self.database)
    }

    fn connect(&self) -> CliResult<WireClient> {
        if let Some(dir) = &self.unix_dir {
            let sock = dir.join(format!(".s.PGSQL.{}", self.port));
            return WireClient::connect_unix(
                &sock,
                &self.user,
                &self.database,
                self.password.as_deref(),
            )
            .map_err(CliError::from);
        }
        let lookup = format!("{}:{}", self.host, self.port);
        let addr = lookup
            .to_socket_addrs()
            .map_err(|e| CliError::io(&format!("could not resolve \"{}\"", self.host), &e))?
            .next()
            .ok_or_else(|| {
                CliError::failure(format!("could not resolve host \"{}\"", self.host))
            })?;
        WireClient::connect_tcp(addr, &self.user, &self.database, self.password.as_deref())
            .map_err(CliError::from)
    }
}

fn parse_host_port(hostport: &str) -> CliResult<(String, Option<u16>)> {
    if hostport.is_empty() {
        return Ok((String::new(), None));
    }
    if let Some(rest) = hostport.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or_else(|| {
            CliError::usage("invalid --from URL: unterminated IPv6 address literal")
        })?;
        if after.is_empty() {
            return Ok((host.to_string(), None));
        }
        let port_str = after.strip_prefix(':').ok_or_else(|| {
            CliError::usage("invalid --from URL: expected ':PORT' after IPv6 address")
        })?;
        let port = port_str.parse::<u16>().map_err(|_| {
            CliError::usage(format!("invalid port \"{port_str}\" in --from URL"))
        })?;
        return Ok((host.to_string(), Some(port)));
    }
    if let Some((host, port_str)) = hostport.rsplit_once(':') {
        if port_str.is_empty() {
            return Ok((host.to_string(), None));
        }
        let port = port_str.parse::<u16>().map_err(|_| {
            CliError::usage(format!("invalid port \"{port_str}\" in --from URL"))
        })?;
        return Ok((host.to_string(), Some(port)));
    }
    Ok((percent_decode(hostport)?, None))
}

fn percent_decode(input: &str) -> CliResult<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(CliError::usage(format!(
                    "invalid percent-encoding in --from URL: \"{input}\""
                )));
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or_else(|| {
                CliError::usage(format!(
                    "invalid percent-encoding in --from URL: \"{input}\""
                ))
            })?;
            let lo = hex_nibble(bytes[i + 2]).ok_or_else(|| {
                CliError::usage(format!(
                    "invalid percent-encoding in --from URL: \"{input}\""
                ))
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| CliError::usage("invalid UTF-8 after percent-decoding --from URL"))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ----------------------------------------------------------------------------- masking rules

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskRule {
    Email,
    Phone,
    Redact,
    Hash,
    Null,
    FakeName,
    Keep,
}

impl MaskRule {
    pub fn parse(raw: &str) -> CliResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "email" => Ok(Self::Email),
            "phone" => Ok(Self::Phone),
            "redact" => Ok(Self::Redact),
            "hash" => Ok(Self::Hash),
            "null" => Ok(Self::Null),
            "fake_name" => Ok(Self::FakeName),
            "keep" => Ok(Self::Keep),
            other => Err(CliError::usage(format!(
                "unknown mask rule \"{other}\" (expected email, phone, redact, hash, null, fake_name, or keep)"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Email => "email",
            Self::Phone => "phone",
            Self::Redact => "redact",
            Self::Hash => "hash",
            Self::Null => "null",
            Self::FakeName => "fake_name",
            Self::Keep => "keep",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaskRules {
    /// Exact `"table.column"` (lowercased) rules.
    exact: BTreeMap<String, MaskRule>,
    /// Wildcard `"*.column"` (lowercased column name) rules.
    wildcard: BTreeMap<String, MaskRule>,
}

impl MaskRules {
    /// Parse masking rules from TOML text.
    ///
    /// Supported forms:
    /// ```toml
    /// [mask]
    /// "users.email" = "email"
    /// "*.phone" = "phone"
    /// ```
    /// Unquoted dotted keys (`users.email = "email"`) are also accepted.
    pub fn parse(toml_text: &str) -> CliResult<Self> {
        let doc: toml_edit::DocumentMut = toml_text
            .parse()
            .map_err(|e| CliError::usage(format!("invalid mask rules TOML: {e}")))?;
        let mut rules = Self::default();
        for (top_key, item) in doc.as_table().iter() {
            if top_key != "mask" {
                return Err(CliError::usage(format!(
                    "unexpected top-level key \"{top_key}\" in mask rules TOML (expected [mask])"
                )));
            }
            let table = item.as_table_like().ok_or_else(|| {
                CliError::usage("[mask] in mask rules TOML must be a table")
            })?;
            rules.collect_entries("", table)?;
        }
        Ok(rules)
    }

    fn collect_entries(
        &mut self,
        prefix: &str,
        table: &dyn toml_edit::TableLike,
    ) -> CliResult<()> {
        for (key, item) in table.iter() {
            let full_key = if prefix.is_empty() {
                key.to_string()
            } else {
                format!("{prefix}.{key}")
            };
            if let Some(sub) = item.as_table_like() {
                self.collect_entries(&full_key, sub)?;
                continue;
            }
            let value = item.as_str().ok_or_else(|| {
                CliError::usage(format!(
                    "mask rule for \"{full_key}\" must be a string"
                ))
            })?;
            let rule = MaskRule::parse(value)?;
            self.insert_rule(&full_key, rule)?;
        }
        Ok(())
    }

    fn insert_rule(&mut self, selector: &str, rule: MaskRule) -> CliResult<()> {
        let norm = selector.trim().to_ascii_lowercase();
        let parts: Vec<&str> = norm.split('.').collect();
        match parts.as_slice() {
            ["*", col] if !col.is_empty() => {
                self.wildcard.insert((*col).to_string(), rule);
                Ok(())
            }
            [tbl, col] if !tbl.is_empty() && !col.is_empty() => {
                self.exact.insert(format!("{tbl}.{col}"), rule);
                Ok(())
            }
            ["public", tbl, col] if !tbl.is_empty() && !col.is_empty() => {
                self.exact.insert(format!("{tbl}.{col}"), rule);
                Ok(())
            }
            _ => Err(CliError::usage(format!(
                "invalid mask selector \"{selector}\" (expected \"table.column\" or \"*.column\")"
            ))),
        }
    }

    /// Resolve the rule for `(table, column)` in `public`: exact match beats wildcard `*.column`.
    pub fn rule_for(&self, table: &str, column: &str) -> MaskRule {
        let tbl = table.strip_prefix("public.").unwrap_or(table).to_ascii_lowercase();
        let col = column.to_ascii_lowercase();
        let exact_key = format!("{tbl}.{col}");
        if let Some(rule) = self.exact.get(&exact_key) {
            return *rule;
        }
        if let Some(rule) = self.wildcard.get(&col) {
            return *rule;
        }
        MaskRule::Keep
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.wildcard.is_empty()
    }
}

/// Apply a deterministic, HMAC-salted masking rule to a single cell value.
/// SQL `NULL` (`None`) stays `None` for every rule.
pub fn apply_mask(
    rule: MaskRule,
    table: &str,
    column: &str,
    raw: Option<&str>,
    salt: &[u8],
) -> Option<String> {
    let val = raw?;
    match rule {
        MaskRule::Keep => Some(val.to_string()),
        MaskRule::Null => None,
        MaskRule::Redact => Some("[REDACTED]".to_string()),
        MaskRule::Email => {
            let d = digest_cell(table, column, val, salt);
            Some(format!(
                "user_{:02x}{:02x}{:02x}{:02x}@example.invalid",
                d[0], d[1], d[2], d[3]
            ))
        }
        MaskRule::Phone => {
            let d = digest_cell(table, column, val, salt);
            let n = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 10_000;
            Some(format!("+1-555-010-{n:04}"))
        }
        MaskRule::Hash => {
            let d = digest_cell(table, column, val, salt);
            Some(format!(
                "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
            ))
        }
        MaskRule::FakeName => {
            let d = digest_cell(table, column, val, salt);
            Some(format!("User {:02x}{:02x}{:02x}", d[0], d[1], d[2]))
        }
    }
}

fn digest_cell(table: &str, column: &str, value: &str, salt: &[u8]) -> [u8; 32] {
    let (t, c) = (table.to_ascii_lowercase(), column.to_ascii_lowercase());
    let (tl, cl, vl) = ((t.len() as u64).to_be_bytes(), (c.len() as u64).to_be_bytes(), (value.len() as u64).to_be_bytes());
    hmac_sha256_parts(salt, &[&tl, t.as_bytes(), &cl, c.as_bytes(), &vl, value.as_bytes()])
}

/// Load `PGARBOR_MASK_SALT` if set and non-empty, otherwise generate a fresh 32-byte per-run salt.
pub(crate) fn resolve_mask_salt() -> CliResult<Vec<u8>> {
    if let Some(s) = std::env::var_os("PGARBOR_MASK_SALT").filter(|v| !v.is_empty()) {
        return Ok(s.to_string_lossy().into_owned().into_bytes());
    }
    #[cfg(unix)]
    {
        use std::io::Read as _;
        let mut salt = vec![0u8; 32];
        let mut f = std::fs::File::open("/dev/urandom")
            .map_err(|e| CliError::io("could not open /dev/urandom for mask salt", &e))?;
        f.read_exact(&mut salt)
            .map_err(|e| CliError::io("could not read random bytes for mask salt", &e))?;
        Ok(salt)
    }
    #[cfg(not(unix))]
    {
        // Obtain OS CSPRNG bytes via `pgarbor_core::session::random_bytes(32)` (exposed through
        // `Session::backend_key` without adding a direct `pgarbor-core` dependency).
        let db = Database::in_memory().map_err(CliError::from)?;
        let opts = SessionOptions { cancel_key_len: 32, ..SessionOptions::default() };
        let session = db.session("main", opts).map_err(|e| {
            let _ = db.close();
            CliError::from(e)
        })?;
        let (_, salt) = session.backend_key();
        session.close();
        let _ = db.close();
        if salt.len() != 32 {
            return Err(CliError::failure("unexpected mask salt length from CSPRNG"));
        }
        Ok(salt)
    }
}

// ----------------------------------------------------------------------------- introspection

pub(crate) struct TableColumn {
    pub(crate) name: String,
    pub(crate) data_type: String,
    pub(crate) not_null: bool,
}

pub(crate) struct TableMeta {
    pub(crate) oid: String,
    pub(crate) name: String,
    pub(crate) columns: Vec<TableColumn>,
    pub(crate) pk_def: Option<String>,
    pub(crate) pk_columns: Vec<String>,
}

fn query_text_rows(client: &mut WireClient, sql: &str) -> CliResult<Vec<Vec<Option<String>>>> {
    let resp = client.simple_query(sql).map_err(CliError::from)?;
    if let Some(err) = resp.error {
        let code = SqlState::from_code(err.sqlstate()).unwrap_or(SqlState::INTERNAL_ERROR);
        return Err(CliError::from(pgarbor_common::PgError::new(code, err.message())));
    }
    let Some(result) = resp.results.into_iter().last() else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::with_capacity(result.rows.len());
    for row in result.rows {
        let mut out = Vec::with_capacity(row.len());
        for cell in row {
            match cell {
                None => out.push(None),
                Some(bytes) => {
                    let s = String::from_utf8(bytes).map_err(|_| {
                        CliError::data("source server returned non-UTF-8 column value")
                    })?;
                    out.push(Some(s));
                }
            }
        }
        rows.push(out);
    }
    Ok(rows)
}

fn req_cell<'a>(row: &'a [Option<String>], idx: usize, ctx: &str) -> CliResult<&'a str> {
    row.get(idx)
        .and_then(|c| c.as_deref())
        .ok_or_else(|| CliError::data(format!("missing {ctx} in introspection query result")))
}

fn introspect_tables(
    client: &mut WireClient,
    filter: &[String],
) -> CliResult<Vec<TableMeta>> {
    let table_rows = query_text_rows(
        client,
        "SELECT c.oid, c.relname \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public' AND c.relkind = 'r' \
         ORDER BY c.relname",
    )?;
    let mut available: Vec<(String, String)> = Vec::with_capacity(table_rows.len());
    for row in &table_rows {
        let oid = req_cell(row, 0, "table oid")?.to_string();
        let name = req_cell(row, 1, "table name")?.to_string();
        available.push((oid, name));
    }

    let selected: Vec<(String, String)> = if filter.is_empty() {
        available
    } else {
        let wanted: BTreeSet<String> = filter
            .iter()
            .map(|t| t.strip_prefix("public.").unwrap_or(t).to_string())
            .collect();
        let found: BTreeSet<&str> = available.iter().map(|(_, n)| n.as_str()).collect();
        for name in &wanted {
            if !found.contains(name.as_str()) {
                return Err(CliError::not_found(format!(
                    "table \"public.{name}\" not found on source server"
                )));
            }
        }
        available
            .into_iter()
            .filter(|(_, n)| wanted.contains(n))
            .collect()
    };

    let mut tables = Vec::with_capacity(selected.len());
    for (oid, name) in selected {
        if !oid.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CliError::data(format!("invalid table oid \"{oid}\" for public.{name}")));
        }
        let col_rows = query_text_rows(
            client,
            &format!(
                "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull \
                 FROM pg_catalog.pg_attribute a \
                 WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY a.attnum"
            ),
        )?;
        let mut columns = Vec::with_capacity(col_rows.len());
        for row in &col_rows {
            let col_name = req_cell(row, 0, "column name")?.to_string();
            let data_type = req_cell(row, 1, "column data type")?.to_string();
            let not_null = matches!(req_cell(row, 2, "column not_null")?, "t" | "true");
            columns.push(TableColumn {
                name: col_name,
                data_type,
                not_null,
            });
        }

        let pk_rows = query_text_rows(
            client,
            &format!(
                "SELECT pg_catalog.pg_get_constraintdef(con.oid) \
                 FROM pg_catalog.pg_constraint con \
                 WHERE con.conrelid = {oid} AND con.contype = 'p' \
                 ORDER BY con.oid"
            ),
        )?;
        let pk_def = pk_rows
            .first()
            .and_then(|r| r.first())
            .and_then(|c| c.clone());
        let pk_columns = pk_def
            .as_deref()
            .map(parse_pk_columns)
            .unwrap_or_default();

        tables.push(TableMeta {
            oid,
            name,
            columns,
            pk_def,
            pk_columns,
        });
    }
    Ok(tables)
}

pub(crate) fn parse_pk_columns(constraint_def: &str) -> Vec<String> {
    let trimmed_def = constraint_def.trim();
    if trimmed_def.len() < "PRIMARY KEY".len()
        || !trimmed_def[.."PRIMARY KEY".len()].eq_ignore_ascii_case("PRIMARY KEY")
    {
        return Vec::new();
    }
    let after_kw = trimmed_def["PRIMARY KEY".len()..].trim_start();
    let Some(rest) = after_kw.strip_prefix('(') else {
        return Vec::new();
    };
    let mut cols = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut closed = false;
    let mut trailing = "";
    let mut chars = rest.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek().is_some_and(|(_, next)| *next == '"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == ',' {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                cols.push(trimmed.to_string());
            }
            cur.clear();
        } else if ch == ')' {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                cols.push(trimmed.to_string());
            }
            closed = true;
            trailing = rest[idx + 1..].trim();
            break;
        } else {
            cur.push(ch);
        }
    }
    if !closed || in_quotes || !trailing.is_empty() {
        return Vec::new();
    }
    cols
}

fn validate_data_type(data_type: &str, table: &str, col: &str) -> CliResult<()> {
    let trimmed = data_type.trim();
    if trimmed.is_empty()
        || trimmed.contains(';')
        || trimmed.contains("--")
        || trimmed.contains("/*")
        || trimmed.contains("*/")
        || trimmed.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r')
    {
        return Err(CliError::data(format!(
            "unsafe column data type \"{data_type}\" returned for public.{table}.{col}"
        )));
    }
    Ok(())
}

pub(crate) fn build_create_table_sql(meta: &TableMeta, rules: &MaskRules) -> CliResult<String> {
    let _ = &meta.oid;
    let tbl = quote_ident(&meta.name)?;
    let pk_set: BTreeSet<&str> = meta.pk_columns.iter().map(String::as_str).collect();
    let mut defs = Vec::with_capacity(meta.columns.len() + usize::from(meta.pk_def.is_some()));
    for col in &meta.columns {
        let col_ident = quote_ident(&col.name)?;
        validate_data_type(&col.data_type, &meta.name, &col.name)?;
        let rule = rules.rule_for(&meta.name, &col.name);
        let keep_not_null = col.not_null && (rule != MaskRule::Null || pk_set.contains(col.name.as_str()));
        if keep_not_null {
            defs.push(format!("{col_ident} {} NOT NULL", col.data_type));
        } else {
            defs.push(format!("{col_ident} {}", col.data_type));
        }
    }
    if !meta.pk_columns.is_empty() {
        let quoted_pk: Vec<String> = meta
            .pk_columns
            .iter()
            .map(|c| quote_ident(c))
            .collect::<CliResult<Vec<_>>>()?;
        defs.push(format!("PRIMARY KEY ({})", quoted_pk.join(", ")));
    } else if let Some(pk) = &meta.pk_def {
        return Err(CliError::data(format!(
            "could not safely parse primary key definition for public.{}: \"{pk}\"",
            meta.name
        )));
    }
    Ok(format!("CREATE TABLE public.{tbl} ({})", defs.join(", ")))
}

// ----------------------------------------------------------------------------- entry point

pub fn run(ctx: &mut Ctx, args: &PullArgs) -> CliResult<Exit> {
    if crate::cmd::oci::is_oci_uri(&args.from) {
        return crate::cmd::oci::run_pull_oci(ctx, args);
    }
    if args.endpoint.is_some() || args.verify || args.timeout_secs.is_some() || args.max_retries.is_some() {
        return Err(CliError::usage(
            "--endpoint, --verify, --timeout-secs, and --max-retries are only supported with oci:// sources",
        ));
    }
    let source = SourceUrl::parse(&args.from)?;
    let rules = match &args.mask {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| {
                CliError::io(&format!("could not read mask file \"{}\"", path.display()), &e)
            })?;
            MaskRules::parse(&text)?
        }
        None => MaskRules::default(),
    };

    if args.out.exists() && !args.force {
        return Err(CliError::new(
            Exit::EXISTS,
            format!("output file \"{}\" already exists", args.out.display()),
        )
        .with_hint("pass --force to overwrite it"));
    }
    let parent = args
        .out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(CliError::not_found(format!(
            "output directory \"{}\" does not exist",
            parent.display()
        )));
    }

    ctx.info(&format!("connecting to {} ...", source.redacted()));
    let mut client = source.connect()?;
    let tables = introspect_tables(&mut client, &args.tables)?;

    let file_name = args
        .out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "pull.pga".to_string());
    let tmp_path = parent.join(format!(".{file_name}.pull.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp_path);

    let mask_salt = if rules.is_empty() {
        Vec::new()
    } else {
        resolve_mask_salt()?
    };
    let result = pull_into_temp(
        &mut client,
        &tmp_path,
        &args.branch,
        &tables,
        &rules,
        &mask_salt,
        args.sample_rows,
    );
    let _ = client.terminate();
    let table_reports = match result {
        Ok(reports) => reports,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    if let Err(err) = std::fs::rename(&tmp_path, &args.out) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(CliError::io(
            &format!("could not move pulled database to \"{}\"", args.out.display()),
            &err,
        ));
    }

    let total_rows = table_reports.iter().map(|t| t.rows_copied).sum();
    let report = PullReport {
        source: source.redacted(),
        out: args.out.display().to_string(),
        branch: args.branch.clone(),
        tables: table_reports,
        total_rows,
        sample_rows: args.sample_rows,
        mask_file: args.mask.as_ref().map(|p| p.display().to_string()),
    };

    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        ctx.out_line(&format!(
            "pulled {} tables ({} rows) from {} -> {} (branch {})",
            report.tables.len(),
            report.total_rows,
            report.source,
            report.out,
            report.branch
        ));
        for t in &report.tables {
            if t.masked_columns.is_empty() {
                ctx.out_line(&format!("  public.{}: {} rows", t.table, t.rows_copied));
            } else {
                let masked: Vec<String> = t
                    .masked_columns
                    .iter()
                    .map(|m| format!("{}={}", m.column, m.rule))
                    .collect();
                ctx.out_line(&format!(
                    "  public.{}: {} rows (masked: {})",
                    t.table,
                    t.rows_copied,
                    masked.join(", ")
                ));
            }
        }
    }
    Ok(Exit::OK)
}

fn exec_sql(session: &mut pgarbor::Session, sql: &str) -> CliResult<()> {
    let out = session.simple_query_raw(sql);
    if let Some(err) = out.error {
        return Err(CliError::from(err));
    }
    Ok(())
}

fn pull_into_temp(
    client: &mut WireClient,
    tmp_path: &Path,
    branch: &str,
    tables: &[TableMeta],
    rules: &MaskRules,
    mask_salt: &[u8],
    sample_rows: Option<u64>,
) -> CliResult<Vec<PullTableReport>> {
    let opts = pgarbor::OpenOptions {
        initial_branch: branch.to_string(),
        encryption_key: crate::open::active_encryption_key(),
        ..pgarbor::OpenOptions::default()
    };
    let db = Database::create(tmp_path, opts).map_err(CliError::from)?;
    let run_res = (|| -> CliResult<Vec<PullTableReport>> {
        let mut session = db
            .session(branch, SessionOptions::default())
            .map_err(CliError::from)?;
        let tx_res = (|| -> CliResult<Vec<PullTableReport>> {
            exec_sql(&mut session, "BEGIN")?;

            let mut reports = Vec::with_capacity(tables.len());
            for meta in tables {
                let create_sql = build_create_table_sql(meta, rules)?;
                exec_sql(&mut session, &create_sql)?;

                let mut masked_columns = Vec::new();
                let mut col_rules = Vec::with_capacity(meta.columns.len());
                for col in &meta.columns {
                    let rule = rules.rule_for(&meta.name, &col.name);
                    if rule != MaskRule::Keep {
                        masked_columns.push(MaskedColumnReport {
                            column: col.name.clone(),
                            rule: rule.as_str().to_string(),
                        });
                    }
                    col_rules.push(rule);
                }

                let mut rows_copied = 0u64;
                if !meta.columns.is_empty() && sample_rows != Some(0) {
                    let tbl_ident = quote_ident(&meta.name)?;
                    let col_idents: Vec<String> = meta
                        .columns
                        .iter()
                        .map(|c| quote_ident(&c.name))
                        .collect::<CliResult<Vec<_>>>()?;
                    let mut select_sql = format!(
                        "SELECT {} FROM public.{tbl_ident}",
                        col_idents.join(", ")
                    );
                    if let Some(limit) = sample_rows {
                        select_sql.push_str(&format!(" LIMIT {limit}"));
                    }
                    let rows = query_text_rows(client, &select_sql)?;
                    let cols_csv = col_idents.join(", ");
                    for row in rows {
                        let mut values_sql = Vec::with_capacity(meta.columns.len());
                        for (idx, col) in meta.columns.iter().enumerate() {
                            let raw = row.get(idx).and_then(|c| c.as_deref());
                            let masked = apply_mask(col_rules[idx], &meta.name, &col.name, raw, mask_salt);
                            match masked {
                                None => values_sql.push("NULL".to_string()),
                                Some(val) => values_sql.push(quote_literal(&val)?),
                            }
                        }
                        let insert_sql = format!(
                            "INSERT INTO public.{tbl_ident} ({cols_csv}) VALUES ({})",
                            values_sql.join(", ")
                        );
                        exec_sql(&mut session, &insert_sql)?;
                        rows_copied += 1;
                    }
                }

                reports.push(PullTableReport {
                    table: meta.name.clone(),
                    columns: meta.columns.len(),
                    primary_key: meta.pk_columns.clone(),
                    rows_copied,
                    masked_columns,
                });
            }

            exec_sql(&mut session, "COMMIT")?;
            Ok(reports)
        })();
        session.close();
        tx_res
    })();

    let close_res = db.close().map_err(CliError::from);
    let reports = run_res?;
    close_res?;
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_postgres_urls() {
        let u = SourceUrl::parse("postgres://alice:s%40cret@db.example.com:5439/app?sslmode=disable")
            .expect("parse url");
        assert_eq!(u.user, "alice");
        assert_eq!(u.password.as_deref(), Some("s@cret"));
        assert_eq!(u.host, "db.example.com");
        assert_eq!(u.port, 5439);
        assert_eq!(u.database, "app");
        assert_eq!(u.redacted(), "postgres://alice@db.example.com:5439/app");

        let v6 = SourceUrl::parse("postgresql://[::1]:5433/mydb").expect("ipv6");
        assert_eq!(v6.user, "postgres");
        assert_eq!(v6.password, None);
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.port, 5433);
        assert_eq!(v6.database, "mydb");

        let bare = SourceUrl::parse("postgres://127.0.0.1").expect("defaults");
        assert_eq!(bare.port, 5432);
        assert_eq!(bare.database, "postgres");

        let unix = SourceUrl::parse("postgres://pg@/dev?host=/var/run/pg&port=5434").expect("unix");
        assert_eq!(unix.unix_dir, Some(PathBuf::from("/var/run/pg")));
        assert_eq!(unix.port, 5434);
        assert_eq!(unix.database, "dev");

        assert!(SourceUrl::parse("mysql://127.0.0.1/db").is_err());
        assert!(SourceUrl::parse("postgres://127.0.0.1:notaport/db").is_err());
        assert!(SourceUrl::parse("postgres:///db").is_err());
        assert!(SourceUrl::parse("postgres://u%ZZ@127.0.0.1/db").is_err());
    }

    #[test]
    fn parses_mask_rules_with_wildcards_and_errors() {
        let rules = MaskRules::parse(
            r#"
            [mask]
            "users.email" = "redact"
            "*.email" = "email"
            "*.phone" = "phone"
            "public.accounts.ssn" = "hash"
            "users.note" = "null"
            "users.name" = "fake_name"
            "users.role" = "keep"
            "#,
        )
        .expect("parse rules");
        assert_eq!(rules.rule_for("users", "email"), MaskRule::Redact);
        assert_eq!(rules.rule_for("admins", "email"), MaskRule::Email);
        assert_eq!(rules.rule_for("users", "phone"), MaskRule::Phone);
        assert_eq!(rules.rule_for("accounts", "ssn"), MaskRule::Hash);
        assert_eq!(rules.rule_for("users", "note"), MaskRule::Null);
        assert_eq!(rules.rule_for("users", "name"), MaskRule::FakeName);
        assert_eq!(rules.rule_for("users", "role"), MaskRule::Keep);
        assert_eq!(rules.rule_for("users", "id"), MaskRule::Keep);
        // Case-insensitive lookup.
        assert_eq!(rules.rule_for("USERS", "EMAIL"), MaskRule::Redact);

        // Dotted bare keys also parse cleanly.
        let dotted = MaskRules::parse("[mask]\nusers.email = \"email\"\n").expect("dotted");
        assert_eq!(dotted.rule_for("users", "email"), MaskRule::Email);

        assert!(MaskRules::parse("[mask]\n\"users.email\" = \"bogus\"\n").is_err());
        assert!(MaskRules::parse("[other]\n\"users.email\" = \"email\"\n").is_err());
        assert!(MaskRules::parse("[mask]\n\"badselector\" = \"email\"\n").is_err());
        assert!(MaskRules::parse("[mask]\n\"users.email\" = 123\n").is_err());
    }

    #[test]
    fn masking_is_deterministic_and_matches_formats() {
        let salt = b"test-salt-1";
        let other_salt = b"test-salt-2";
        let e1 = apply_mask(MaskRule::Email, "users", "email", Some("alice@corp.com"), salt).unwrap();
        let e2 = apply_mask(MaskRule::Email, "users", "email", Some("alice@corp.com"), salt).unwrap();
        let e3 = apply_mask(MaskRule::Email, "users", "email", Some("bob@corp.com"), salt).unwrap();
        assert_eq!(e1, e2); assert_ne!(e1, e3);
        assert_ne!(e1, apply_mask(MaskRule::Email, "users", "email", Some("alice@corp.com"), other_salt).unwrap());
        assert!(e1.starts_with("user_") && e1.ends_with("@example.invalid"));
        assert_eq!(e1.len(), "user_".len() + 8 + "@example.invalid".len());

        let p = apply_mask(MaskRule::Phone, "users", "phone", Some("555-1234"), salt).unwrap();
        assert_eq!(p, apply_mask(MaskRule::Phone, "users", "phone", Some("555-1234"), salt).unwrap());
        assert!(p.starts_with("+1-555-010-") && p.len() == "+1-555-010-0000".len());

        assert_eq!(apply_mask(MaskRule::Redact, "users", "ssn", Some("123-45-6789"), salt).as_deref(), Some("[REDACTED]"));

        let h = apply_mask(MaskRule::Hash, "users", "secret", Some("tok"), salt).unwrap();
        assert_eq!(h.len(), 16);
        assert!(h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

        assert_eq!(apply_mask(MaskRule::Null, "users", "x", Some("val"), salt), None);
        assert_eq!(apply_mask(MaskRule::Email, "users", "email", None, salt), None);

        let n = apply_mask(MaskRule::FakeName, "users", "name", Some("Alice"), salt).unwrap();
        assert!(n.starts_with("User ") && n.len() == "User ".len() + 6);

        assert_eq!(apply_mask(MaskRule::Keep, "users", "role", Some("admin"), salt).as_deref(), Some("admin"));
        assert_ne!(digest_cell("a.b", "c", "v", salt), digest_cell("a", "b.c", "v", salt));
        assert_ne!(digest_cell("t", "c\0x", "y", salt), digest_cell("t", "c", "x\0y", salt));
    }

    #[test]
    fn url_strips_fragment_before_query_and_rejects_tls_sslmode() {
        let u = SourceUrl::parse("postgres://alice@127.0.0.1/app?port=5434&sslmode=disable#section")
            .expect("fragment stripped before query");
        assert_eq!(u.port, 5434);
        assert_eq!(u.database, "app");

        for mode in ["prefer", "allow", "require", "verify-ca", "verify-full"] {
            let err = SourceUrl::parse(&format!("postgres://alice@127.0.0.1/app?sslmode={mode}#frag"))
                .expect_err("non-disable sslmode must fail");
            assert_eq!(err.sqlstate.as_deref(), Some("0A000"), "mode={mode}");
        }
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_case2() {
        assert_eq!(
            pgarbor_common::crypto::hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn parses_primary_key_columns_with_quotes() {
        assert_eq!(parse_pk_columns("PRIMARY KEY (id)"), vec!["id"]);
        assert_eq!(
            parse_pk_columns("PRIMARY KEY (\"tenant,id\", \"a\"\"b\", seq)"),
            vec!["tenant,id", "a\"b", "seq"]
        );
        assert!(parse_pk_columns("PRIMARY KEY (id); DROP TABLE users").is_empty());
        assert!(parse_pk_columns("CHECK (id > 0)").is_empty());
    }

    #[test]
    fn build_create_table_sql_quotes_pk_and_rejects_injection() {
        let rules = MaskRules::default();
        let meta = TableMeta {
            oid: "1".into(),
            name: "items".into(),
            columns: vec![TableColumn {
                name: "a\"b".into(),
                data_type: "integer".into(),
                not_null: true,
            }],
            pk_def: Some("PRIMARY KEY (\"a\"\"b\")".into()),
            pk_columns: vec!["a\"b".into()],
        };
        let sql = build_create_table_sql(&meta, &rules).expect("safe sql");
        assert_eq!(sql, "CREATE TABLE public.items (\"a\"\"b\" integer NOT NULL, PRIMARY KEY (\"a\"\"b\"))");

        let bad_pk = TableMeta {
            pk_def: Some("PRIMARY KEY (id); DROP TABLE x".into()),
            pk_columns: Vec::new(),
            ..meta
        };
        assert!(build_create_table_sql(&bad_pk, &rules).is_err());

        let bad_type = TableMeta {
            oid: "1".into(),
            name: "items".into(),
            columns: vec![TableColumn {
                name: "id".into(),
                data_type: "int); DROP TABLE x; --".into(),
                not_null: false,
            }],
            pk_def: None,
            pk_columns: Vec::new(),
        };
        assert!(build_create_table_sql(&bad_type, &rules).is_err());
    }
}
