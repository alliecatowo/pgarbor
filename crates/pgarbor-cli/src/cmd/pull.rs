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

#[derive(Debug, Clone, PartialEq, Eq)]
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
    fn url_strips_fragment_before_query_and_parses_tls_sslmode() {
        let u = SourceUrl::parse("postgres://alice@127.0.0.1/app?port=5434&sslmode=disable#section")
            .expect("fragment stripped before query");
        assert_eq!(u.port, 5434);
        assert_eq!(u.database, "app");
        assert_eq!(u.sslmode, SslMode::Disable);
        assert_eq!(u.sslrootcert, None);

        let def = SourceUrl::parse("postgres://alice@127.0.0.1/app").expect("default sslmode");
        assert_eq!(def.sslmode, SslMode::Prefer);

        for (raw, expected) in [
            ("prefer", SslMode::Prefer),
            ("require", SslMode::Require),
            ("verify-ca", SslMode::VerifyCa),
            ("verify-full", SslMode::VerifyFull),
            ("VERIFY-FULL", SslMode::VerifyFull),
        ] {
            let parsed = SourceUrl::parse(&format!(
                "postgres://alice:pw@127.0.0.1/app?sslmode={raw}&sslrootcert=%2Fetc%2Fca.pem#frag"
            ))
            .expect("valid sslmode");
            assert_eq!(parsed.sslmode, expected, "raw={raw}");
            assert_eq!(parsed.sslrootcert, Some(PathBuf::from("/etc/ca.pem")));
            assert!(!parsed.redacted().contains("pw"));
        }

        for bad in ["allow", "bogus", ""] {
            let err = SourceUrl::parse(&format!("postgres://alice@127.0.0.1/app?sslmode={bad}#frag"))
                .expect_err("invalid sslmode must fail");
            assert_eq!(err.exit, Exit::USAGE, "bad={bad}");
        }

        let empty_ca = SourceUrl::parse("postgres://alice@127.0.0.1/app?sslrootcert=")
            .expect_err("empty sslrootcert must fail");
        assert_eq!(empty_ca.exit, Exit::USAGE);

        let unix_req = SourceUrl::parse("postgres://pg@/dev?host=/var/run/pg&sslmode=require").expect("parse unix");
        let Err(err) = unix_req.connect() else {
            panic!("unix tls must be rejected");
        };
        assert_eq!(err.exit, Exit::USAGE);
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
