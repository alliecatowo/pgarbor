//! Masking rules and PostgreSQL schema introspection helpers for `pgarbor pull`.
use std::collections::{BTreeMap, BTreeSet};

#[cfg(not(unix))]
use pgarbor::{Database, SessionOptions};
use pgarbor_common::crypto::hmac_sha256_parts;
use pgarbor_common::SqlState;
use pgarbor_wire::client::WireClient;

use crate::cmd::dump::quote_ident;
use crate::ctx::{CliError, CliResult};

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

pub(super) fn digest_cell(table: &str, column: &str, value: &str, salt: &[u8]) -> [u8; 32] {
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

pub(super) fn query_text_rows(client: &mut WireClient, sql: &str) -> CliResult<Vec<Vec<Option<String>>>> {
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

pub(super) fn introspect_tables(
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
