//! `pgarbor pull`: pull schema and rows from a PostgreSQL / PGArbor server into a fresh `.pga`
//! file, optionally sampling rows and scrubbing PII with deterministic TOML masking rules.
use std::path::{Path, PathBuf};
use std::time::Duration;

use pgarbor::{Database, SessionOptions};
use pgarbor_wire::client::WireClient;
use pgarbor_wire::tls_client::{SslMode, TlsClientOptions};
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

#[derive(Clone, PartialEq, Eq)]
pub struct SourceUrl {
    pub user: String,
    pub password: Option<String>,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub unix_dir: Option<PathBuf>,
    pub sslmode: SslMode,
    pub sslrootcert: Option<PathBuf>,
}

impl std::fmt::Debug for SourceUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceUrl")
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("unix_dir", &self.unix_dir)
            .field("sslmode", &self.sslmode)
            .field("sslrootcert", &self.sslrootcert)
            .finish()
    }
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
                    Some(percent_decode_password(p)?),
                ),
                None => (percent_decode(ui)?, None),
            },
        };

        let mut port_override: Option<u16> = None;
        let mut unix_dir: Option<PathBuf> = None;
        let mut sslmode = SslMode::Prefer;
        let mut sslrootcert: Option<PathBuf> = None;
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
                        sslmode = SslMode::parse(&val).map_err(|e| CliError::usage(e.message.clone()))?;
                    }
                    "sslrootcert" => {
                        if val.is_empty() {
                            return Err(CliError::usage("invalid empty sslrootcert in --from URL"));
                        }
                        sslrootcert = Some(PathBuf::from(val));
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
            sslmode,
            sslrootcert,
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
            if matches!(self.sslmode, SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull) {
                return Err(CliError::usage(format!(
                    "sslmode={} is not supported for Unix-domain socket connections",
                    self.sslmode.as_str()
                )));
            }
            let sock = dir.join(format!(".s.PGSQL.{}", self.port));
            return WireClient::connect_unix(
                &sock,
                &self.user,
                &self.database,
                self.password.as_deref(),
            )
            .map_err(CliError::from);
        }
        let opts = TlsClientOptions {
            sslmode: self.sslmode,
            root_cert: self.sslrootcert.clone(),
            server_name: None,
            timeout: Duration::from_secs(10),
        };
        WireClient::connect_host_tls(
            &self.host,
            self.port,
            &self.user,
            &self.database,
            self.password.as_deref(),
            &opts,
        )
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
    percent_decode_inner(input, false)
}

fn percent_decode_password(input: &str) -> CliResult<String> {
    percent_decode_inner(input, true)
}

fn percent_decode_inner(input: &str, redact: bool) -> CliResult<String> {
    let invalid_pct = || {
        if redact {
            CliError::usage("invalid percent-encoding in password of --from URL")
        } else {
            CliError::usage(format!("invalid percent-encoding in --from URL: \"{input}\""))
        }
    };
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(invalid_pct());
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or_else(invalid_pct)?;
            let lo = hex_nibble(bytes[i + 2]).ok_or_else(invalid_pct)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| {
        if redact {
            CliError::usage("invalid UTF-8 after percent-decoding password in --from URL")
        } else {
            CliError::usage("invalid UTF-8 after percent-decoding --from URL")
        }
    })
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[path = "pull_mask_introspect.rs"]
mod mask_introspect;

#[cfg(test)]
use mask_introspect::digest_cell;
use mask_introspect::{introspect_tables, query_text_rows};
pub(crate) use mask_introspect::{
    build_create_table_sql, parse_pk_columns, resolve_mask_salt, TableColumn, TableMeta,
};
pub use mask_introspect::{apply_mask, MaskRule, MaskRules};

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
#[path = "pull_tests.rs"]
mod tests;
