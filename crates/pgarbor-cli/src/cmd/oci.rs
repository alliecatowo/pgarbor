//! `pgarbor push` and `pgarbor pull --from oci://...`: OCI Distribution v1.1 push/pull commands
//! built on `pgarbor_repl::oci_store` and `pgarbor_repl::object_store`.
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use pgarbor::{Database, OpenOptions, Session, SessionOptions};
use pgarbor_repl::object_store::{restore_to, sync_database, verify_store, ObjStoreVerifyReport, SegmentKind};
use pgarbor_repl::oci_store::{OciAuth, OciConfig, OciObjectStore};
use serde::Serialize;

use crate::cli::{PullArgs, PushArgs};
use crate::cmd::dump::{quote_ident, quote_literal, required, text_rows};
use crate::cmd::pull::{apply_mask, build_create_table_sql, parse_pk_columns, resolve_mask_salt, MaskRules, TableColumn, TableMeta};
use crate::ctx::{CliError, CliResult, Ctx};
use crate::exit::Exit;
use crate::open::{active_encryption_key, require_exists};
use crate::paths::resolve_db;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OciRef {
    pub endpoint: String,
    pub repository: String,
    pub tag: String,
}

/// True when `raw` uses an `oci://`, `oci+http://`, or `oci+https://` scheme (case-insensitive).
pub fn is_oci_uri(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.starts_with("oci://") || lower.starts_with("oci+http://") || lower.starts_with("oci+https://")
}

impl OciRef {
    /// Parse `oci://<host>[:<port>]/<repo>[:<tag>]` (`oci+http://` and `oci+https://` aliases).
    pub fn parse(raw: &str) -> CliResult<Self> {
        let lower = raw.to_ascii_lowercase();
        let (scheme, rest) = if lower.starts_with("oci+https://") {
            ("https", &raw["oci+https://".len()..])
        } else if lower.starts_with("oci+http://") {
            ("http", &raw["oci+http://".len()..])
        } else if lower.starts_with("oci://") {
            ("http", &raw["oci://".len()..])
        } else {
            return Err(CliError::usage("invalid OCI reference: expected oci://<host>[:<port>]/<repo>[:<tag>]"));
        };
        if rest.contains('?') || rest.contains('#') {
            return Err(CliError::usage("OCI reference must not contain query string or fragment"));
        }
        let Some((authority, repo_part)) = rest.split_once('/') else {
            return Err(CliError::usage("invalid OCI reference: missing repository path"));
        };
        if authority.contains('@') {
            return Err(CliError::usage("OCI reference must not contain '@' userinfo; use PGARBOR_OCI_TOKEN or PGARBOR_OCI_USERNAME/PGARBOR_OCI_PASSWORD"));
        }
        if repo_part.contains('@') {
            return Err(CliError::usage("OCI digest references (@sha256:...) are not supported; use a tag"));
        }
        let endpoint = format_scheme_authority(scheme, authority)?;
        if repo_part.is_empty() || repo_part.starts_with('/') || repo_part.ends_with('/') {
            return Err(CliError::usage("invalid OCI reference: empty or malformed repository path"));
        }
        let (repository, tag) = match repo_part.rsplit_once(':') {
            Some((repo, t)) if !repo.is_empty() && !t.is_empty() => (repo.to_string(), t.to_string()),
            Some((repo, _)) if !repo.is_empty() => return Err(CliError::usage("invalid OCI reference: empty tag after ':'")),
            Some(_) => return Err(CliError::usage("invalid OCI reference: missing repository before ':'")),
            None => (repo_part.to_string(), "latest".to_string()),
        };
        Ok(Self { endpoint, repository, tag })
    }

    pub fn display_ref(&self) -> String {
        format!("{}/{}:{}", self.endpoint.trim_end_matches('/'), self.repository, self.tag)
    }
}

fn format_scheme_authority(scheme: &str, authority: &str) -> CliResult<String> {
    if authority.is_empty() { return Err(CliError::usage("invalid OCI reference: missing host")); }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or_else(|| CliError::usage("invalid OCI reference: unterminated IPv6 host"))?;
        if host.is_empty() { return Err(CliError::usage("invalid OCI reference: empty IPv6 host")); }
        if after.is_empty() { return Ok(format!("{scheme}://[{host}]")); }
        let port = parse_port(after.strip_prefix(':').ok_or_else(|| CliError::usage("invalid OCI reference: expected ':PORT' after IPv6 host"))?)?;
        return Ok(format!("{scheme}://[{host}]:{port}"));
    }
    if let Some((host, port_str)) = authority.rsplit_once(':') {
        if host.is_empty() { return Err(CliError::usage("invalid OCI reference: missing host")); }
        return Ok(format!("{scheme}://{host}:{}", parse_port(port_str)?));
    }
    Ok(format!("{scheme}://{authority}"))
}

fn parse_port(raw: &str) -> CliResult<u16> {
    let port: u16 = raw.parse().map_err(|_| CliError::usage(format!("invalid port \"{raw}\" in OCI reference")))?;
    if port == 0 { return Err(CliError::usage("OCI port must be in 1..=65535")); }
    Ok(port)
}

fn read_optional_env_utf8(name: &str) -> CliResult<Option<String>> {
    let Some(raw) = std::env::var_os(name) else { return Ok(None) };
    raw.into_string()
        .map(Some)
        .map_err(|_| CliError::refused(format!("invalid {name}: must be valid UTF-8")))
}

fn resolve_endpoint(parsed: &OciRef, cli_override: Option<&str>) -> CliResult<String> {
    if let Some(ep) = cli_override {
        if ep.trim().is_empty() { return Err(CliError::usage("--endpoint must not be empty")); }
        return Ok(ep.to_string());
    }
    Ok(read_optional_env_utf8("PGARBOR_OCI_ENDPOINT")?.filter(|v| !v.is_empty()).unwrap_or_else(|| parsed.endpoint.clone()))
}

fn resolve_oci_auth_from(lookup: impl Fn(&str) -> CliResult<Option<String>>) -> CliResult<Option<OciAuth>> {
    let (token, username, password) = (
        lookup("PGARBOR_OCI_TOKEN")?.filter(|s| !s.is_empty()),
        lookup("PGARBOR_OCI_USERNAME")?.filter(|s| !s.is_empty()),
        lookup("PGARBOR_OCI_PASSWORD")?.filter(|s| !s.is_empty()),
    );
    if token.is_some() && (username.is_some() || password.is_some()) {
        return Err(CliError::refused("set either PGARBOR_OCI_TOKEN or PGARBOR_OCI_USERNAME/PGARBOR_OCI_PASSWORD, not both"));
    }
    if let Some(tok) = token { return Ok(Some(OciAuth::Bearer { token: tok })); }
    match (username, password) {
        (Some(u), Some(p)) => Ok(Some(OciAuth::Basic { username: u, password: p })),
        (Some(_), None) => Err(CliError::refused("PGARBOR_OCI_USERNAME requires PGARBOR_OCI_PASSWORD")),
        (None, Some(_)) => Err(CliError::refused("PGARBOR_OCI_PASSWORD requires PGARBOR_OCI_USERNAME")),
        (None, None) => Ok(None),
    }
}

fn build_store(
    raw_ref: &str, endpoint_override: Option<&str>, timeout_secs: Option<u64>, max_retries: Option<usize>,
) -> CliResult<(OciRef, OciObjectStore)> {
    let mut parsed = OciRef::parse(raw_ref)?;
    parsed.endpoint = resolve_endpoint(&parsed, endpoint_override)?;
    let mut cfg = OciConfig::new(parsed.endpoint.clone(), parsed.repository.clone(), parsed.tag.clone());
    cfg.auth = resolve_oci_auth_from(read_optional_env_utf8)?;
    cfg.sslrootcert = read_optional_env_utf8("PGARBOR_OCI_CA_CERT")?.filter(|s| !s.is_empty()).map(PathBuf::from);
    if let Some(secs) = timeout_secs {
        if secs == 0 { return Err(CliError::usage("--timeout-secs must be greater than 0")); }
        cfg.timeout = Duration::from_secs(secs);
    }
    if let Some(retries) = max_retries { cfg.max_retries = retries; }
    Ok((parsed, OciObjectStore::new(cfg).map_err(CliError::from)?))
}

#[derive(Debug, Clone, Serialize)]
struct OciPushReport {
    db: String, target: String, committed: bool, kind: Option<&'static str>, commit_seq: u64,
    page_count: u64, pages_uploaded: u64, pages_deduplicated: u64, pages_skipped: u64,
    bytes_uploaded: u64, segment_key: Option<String>, masked: bool, branches_omitted: usize,
    verified: bool, segments_verified: Option<usize>, objects_verified: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
struct OciPullReport {
    source: String, out: String, commit_seq: u64, page_count: u64, page_size: u32,
    segments_applied: usize, pages_restored: u64, bytes_written: u64, masked: bool,
    branches_omitted: usize, verified: bool, segments_verified: Option<usize>, objects_verified: Option<u64>,
}

struct PrivateTempDir(PathBuf);
impl PrivateTempDir {
    fn create_in(parent: &Path, tag: &str) -> CliResult<Self> {
        for _ in 0..32 {
            let dir = parent.join(format!(".pgarbor-{tag}-{}-{}", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(CliError::io("create private temporary directory", &e)),
            }
        }
        Err(CliError::failure("could not allocate unique temporary directory"))
    }
    fn path(&self) -> &Path { &self.0 }
}
impl Drop for PrivateTempDir { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

#[cfg(unix)]
fn set_private_mode(path: &Path) -> CliResult<()> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let not_regular = || CliError::refused(format!("temporary database path \"{}\" is not a regular file", path.display()));
    let file = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(f) => f,
        Err(e) if crate::open::is_symlink_open_error(&e) => return Err(not_regular()),
        Err(e) => return Err(CliError::io("open temp database to set permissions", &e)),
    };
    if !file.metadata().map_err(|e| CliError::io("inspect temp database permissions", &e))?.is_file() {
        return Err(not_regular());
    }
    file.set_permissions(fs::Permissions::from_mode(0o600)).map_err(|e| CliError::io("set private permissions on temp database", &e))
}
#[cfg(windows)]
fn set_private_mode(path: &Path) -> CliResult<()> {
    use std::os::windows::fs::MetadataExt as _;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    let meta = fs::symlink_metadata(path).map_err(|e| CliError::io("inspect temp database permissions", &e))?;
    if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 || meta.file_type().is_symlink() || !meta.is_file() {
        return Err(CliError::refused(format!("temporary database path \"{}\" is not a regular file", path.display())));
    }
    Ok(())
}
#[cfg(not(any(unix, windows)))]
fn set_private_mode(_path: &Path) -> CliResult<()> {
    Err(CliError::refused("cannot enforce private temp file permissions on this platform"))
}

fn warn_windows_temp_privacy(_ctx: &mut Ctx) {
    #[cfg(windows)]
    _ctx.info("warning: Windows temp file DACL is inherited from the parent directory; ensure the directory is restricted to the current user");
}

fn remove_wal_sidecars(path: &Path) {
    let _ = fs::remove_file(pgarbor_storage::wal::wal_path_for(path));
    let _ = fs::remove_file(pgarbor_storage::wal::wal_tmp_path_for(path));
}

fn load_mask_rules(path: &Path) -> CliResult<MaskRules> {
    let text = fs::read_to_string(path).map_err(|e| CliError::io(&format!("could not read mask file \"{}\"", path.display()), &e))?;
    MaskRules::parse(&text)
}

fn exec_sql(session: &mut Session, sql: &str) -> CliResult<()> {
    if let Some(err) = session.simple_query_raw(sql).error { return Err(CliError::from(err)); }
    Ok(())
}

fn is_temp_schema(name: &str) -> bool {
    name == "pg_temp"
        || name == "pg_toast_temp"
        || name.starts_with("pg_temp_")
        || name.starts_with("pg_toast_temp_")
}

fn check_no_unsupported_mask_objects(session: &mut Session) -> CliResult<()> {
    let rows = text_rows(
        session,
        "SELECT n.nspname, c.relname, c.relkind FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') ORDER BY n.nspname, c.relname",
    )?;
    let mut unsupported = Vec::new();
    for row in &rows {
        let (schema, name, relkind) = (required(row, 0)?, required(row, 1)?, required(row, 2)?);
        if is_temp_schema(schema) { continue; }
        if schema != "public" || relkind != "r" {
            unsupported.push(format!("{schema}.{name} (relkind '{relkind}')"));
        }
    }
    if !unsupported.is_empty() {
        let total = unsupported.len();
        let preview = unsupported.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
        let suffix = if total > 5 { format!(", and {} more", total - 5) } else { String::new() };
        return Err(CliError::refused(format!(
            "--mask supports only ordinary tables in schema public; refusing to omit {total} unsupported object(s): {preview}{suffix}"
        )));
    }
    Ok(())
}

fn introspect_local_tables(session: &mut Session) -> CliResult<Vec<TableMeta>> {
    check_no_unsupported_mask_objects(session)?;
    let table_rows = text_rows(session, "SELECT c.oid, c.relname FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'public' AND c.relkind = 'r' ORDER BY c.relname")?;
    let mut tables = Vec::with_capacity(table_rows.len());
    for row in &table_rows {
        let (oid, name) = (required(row, 0)?.to_string(), required(row, 1)?.to_string());
        if !oid.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CliError::data(format!("invalid table oid \"{oid}\" for public.{name}")));
        }
        let col_rows = text_rows(session, &format!("SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull FROM pg_catalog.pg_attribute a WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"))?;
        let mut columns = Vec::with_capacity(col_rows.len());
        for crow in &col_rows {
            columns.push(TableColumn { name: required(crow, 0)?.to_string(), data_type: required(crow, 1)?.to_string(), not_null: matches!(required(crow, 2)?, "t" | "true") });
        }
        let pk_rows = text_rows(session, &format!("SELECT pg_catalog.pg_get_constraintdef(con.oid) FROM pg_catalog.pg_constraint con WHERE con.conrelid = {oid} AND con.contype = 'p' ORDER BY con.oid"))?;
        let pk_def = pk_rows.first().and_then(|r| r.first()).and_then(Clone::clone);
        let pk_columns = pk_def.as_deref().map(parse_pk_columns).unwrap_or_default();
        tables.push(TableMeta { oid, name, columns, pk_def, pk_columns });
    }
    Ok(tables)
}

/// Copy `src_path` (opened read-only) into a fresh masked `.pga` at `dst_path`.
fn mask_database_to_temp(src_path: &Path, dst_path: &Path, rules: &MaskRules, salt: &[u8]) -> CliResult<usize> {
    let src_db = Database::open(src_path, OpenOptions { read_only: true, encryption_key: active_encryption_key(), ..OpenOptions::default() }).map_err(CliError::from)?;
    let run_res = (|| -> CliResult<usize> {
        let branches = src_db.list_branches(false).map_err(CliError::from)?;
        let default_branch = branches.iter().find(|b| b.is_default).or_else(|| branches.first()).map(|b| b.name.clone()).unwrap_or_else(|| "main".to_string());
        let extra = branches.len().saturating_sub(1);
        let mut src_sess = src_db.session(&default_branch, SessionOptions::default()).map_err(CliError::from)?;
        let dst_db = Database::create(dst_path, OpenOptions { initial_branch: default_branch.clone(), encryption_key: active_encryption_key(), ..OpenOptions::default() }).map_err(CliError::from)?;
        set_private_mode(dst_path)?;
        let copy_res = (|| -> CliResult<()> {
            let mut dst_sess = dst_db.session(&default_branch, SessionOptions::default()).map_err(CliError::from)?;
            let tx_res = (|| -> CliResult<()> {
                exec_sql(&mut src_sess, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")?;
                let src_res = (|| -> CliResult<()> {
                    let tables = introspect_local_tables(&mut src_sess)?;
                    exec_sql(&mut dst_sess, "BEGIN")?;
                    let dst_res = (|| -> CliResult<()> {
                        for meta in &tables {
                            exec_sql(&mut dst_sess, &build_create_table_sql(meta, rules)?)?;
                            if meta.columns.is_empty() { continue; }
                            let tbl_ident = quote_ident(&meta.name)?;
                            let col_idents: Vec<String> = meta.columns.iter().map(|c| quote_ident(&c.name)).collect::<CliResult<_>>()?;
                            let cols_csv = col_idents.join(", ");
                            let rows = text_rows(&mut src_sess, &format!("SELECT {cols_csv} FROM ONLY public.{tbl_ident}"))?;
                            let col_rules: Vec<_> = meta.columns.iter().map(|c| rules.rule_for(&meta.name, &c.name)).collect();
                            for row in rows {
                                let mut vals = Vec::with_capacity(meta.columns.len());
                                for (idx, col) in meta.columns.iter().enumerate() {
                                    match apply_mask(col_rules[idx], &meta.name, &col.name, row.get(idx).and_then(|c| c.as_deref()), salt) {
                                        None => vals.push("NULL".to_string()),
                                        Some(v) => vals.push(quote_literal(&v)?),
                                    }
                                }
                                exec_sql(&mut dst_sess, &format!("INSERT INTO public.{tbl_ident} ({cols_csv}) VALUES ({})", vals.join(", ")))?;
                            }
                        }
                        Ok(())
                    })();
                    if dst_res.is_ok() {
                        exec_sql(&mut dst_sess, "COMMIT")
                    } else {
                        let _ = exec_sql(&mut dst_sess, "ROLLBACK");
                        dst_res
                    }
                })();
                if src_res.is_ok() {
                    exec_sql(&mut src_sess, "COMMIT")?;
                } else {
                    let _ = exec_sql(&mut src_sess, "ROLLBACK");
                }
                src_res
            })();
            dst_sess.close();
            tx_res
        })();
        src_sess.close();
        let close_dst = dst_db.close().map_err(CliError::from);
        copy_res?;
        close_dst?;
        set_private_mode(dst_path)?;
        Ok(extra)
    })();
    let close_src = src_db.close().map_err(CliError::from);
    let extra = run_res?;
    close_src?;
    Ok(extra)
}

fn finalize_output(src: &Path, dst: &Path, force: bool) -> CliResult<()> {
    if force {
        fs::rename(src, dst).map_err(|e| CliError::io(&format!("could not move restored database to \"{}\"", dst.display()), &e))?;
        remove_wal_sidecars(dst);
    } else {
        fs::hard_link(src, dst).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                CliError::new(Exit::EXISTS, format!("output file \"{}\" already exists", dst.display())).with_hint("pass --force to overwrite it")
            } else {
                CliError::io(&format!("could not place restored database at \"{}\"", dst.display()), &e)
            }
        })?;
        remove_wal_sidecars(dst);
    }
    Ok(())
}

/// Execute `pgarbor push [<DB>] --to oci://...`.
pub fn run_push(ctx: &mut Ctx, args: &PushArgs) -> CliResult<Exit> {
    let db_path = resolve_db(args.file.as_deref(), args.db.db.as_deref())?;
    let (parsed, store) = build_store(&args.to, args.endpoint.as_deref(), args.timeout_secs, args.max_retries)?;
    require_exists(&db_path)?;
    let ro = || OpenOptions { read_only: true, encryption_key: active_encryption_key(), ..OpenOptions::default() };
    let (sync_report, masked, branches_omitted) = if let Some(mask_path) = &args.mask {
        let (rules, salt) = (load_mask_rules(mask_path)?, resolve_mask_salt()?);
        warn_windows_temp_privacy(ctx);
        let tmp_dir = PrivateTempDir::create_in(&std::env::temp_dir(), "oci-push")?;
        let masked_path = tmp_dir.path().join("masked.pga");
        let extra = mask_database_to_temp(&db_path, &masked_path, &rules, &salt)?;
        if extra > 0 { ctx.info(&format!("note: --mask pushed only the default branch ({extra} additional branch(es) omitted)")); }
        let db = Database::open(&masked_path, ro()).map_err(CliError::from)?;
        let res = sync_database(&store, &db).map_err(CliError::from);
        let close = db.close().map_err(CliError::from);
        let r = res?; close?;
        (r, true, extra)
    } else {
        let db = Database::open(&db_path, ro()).map_err(CliError::from)?;
        let res = sync_database(&store, &db).map_err(CliError::from);
        let close = db.close().map_err(CliError::from);
        let r = res?; close?;
        (r, false, 0)
    };
    let verified: Option<ObjStoreVerifyReport> = args.verify.then(|| verify_store(&store).map_err(CliError::from)).transpose()?;
    let report = OciPushReport {
        db: db_path.display().to_string(), target: parsed.display_ref(), committed: sync_report.committed,
        kind: sync_report.kind.map(|k| if k == SegmentKind::Base { "base" } else { "incremental" }),
        commit_seq: sync_report.commit_seq, page_count: sync_report.page_count,
        pages_uploaded: sync_report.pages_uploaded, pages_deduplicated: sync_report.pages_deduplicated,
        pages_skipped: sync_report.pages_skipped, bytes_uploaded: sync_report.bytes_uploaded,
        segment_key: sync_report.segment_key, masked, branches_omitted, verified: verified.is_some(),
        segments_verified: verified.as_ref().map(|v| v.segments_verified),
        objects_verified: verified.as_ref().map(|v| v.objects_verified),
    };
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        let omitted_note = if branches_omitted > 0 { format!(", {branches_omitted} branch(es) omitted") } else { String::new() };
        ctx.out_line(&format!(
            "pushed {} -> {} (commit {}, uploaded {} pages, dedup {}, {} bytes{}{}{})",
            report.db, report.target, report.commit_seq, report.pages_uploaded, report.pages_deduplicated,
            report.bytes_uploaded, if report.masked { ", masked" } else { "" }, omitted_note, if report.verified { ", verified" } else { "" },
        ));
    }
    Ok(Exit::OK)
}

/// Execute `pgarbor pull --from oci://...`.
pub fn run_pull_oci(ctx: &mut Ctx, args: &PullArgs) -> CliResult<Exit> {
    if args.sample_rows.is_some() || !args.tables.is_empty() || args.branch != "main" {
        return Err(CliError::usage("--sample-rows, --table, and --branch are not supported with oci:// sources"));
    }
    let (parsed, store) = build_store(&args.from, args.endpoint.as_deref(), args.timeout_secs, args.max_retries)?;
    match fs::symlink_metadata(&args.out) {
        Ok(meta) => {
            if !args.force {
                return Err(CliError::new(Exit::EXISTS, format!("output file \"{}\" already exists", args.out.display())).with_hint("pass --force to overwrite it"));
            }
            if meta.file_type().is_dir() {
                return Err(CliError::usage(format!("output path \"{}\" is a directory", args.out.display())));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(CliError::io(&format!("could not inspect output path \"{}\"", args.out.display()), &e)),
    }
    let parent = args.out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(CliError::not_found(format!("output directory \"{}\" does not exist", parent.display())));
    }
    let mask_cfg = match &args.mask {
        Some(mask_path) => Some((load_mask_rules(mask_path)?, resolve_mask_salt()?)),
        None => None,
    };
    warn_windows_temp_privacy(ctx);
    let verified: Option<ObjStoreVerifyReport> = args.verify.then(|| verify_store(&store).map_err(CliError::from)).transpose()?;
    let tmp_dir = PrivateTempDir::create_in(parent, "oci-pull")?;
    let raw_path = tmp_dir.path().join("raw.pga");
    let restore = restore_to(&store, &raw_path, None).map_err(CliError::from)?;
    set_private_mode(&raw_path)?;
    let (masked, branches_omitted) = if let Some((rules, salt)) = mask_cfg {
        let masked_path = tmp_dir.path().join("masked.pga");
        let extra = mask_database_to_temp(&raw_path, &masked_path, &rules, &salt)?;
        if extra > 0 { ctx.info(&format!("note: --mask kept only the default branch ({extra} additional branch(es) omitted)")); }
        let _ = fs::remove_file(&raw_path);
        remove_wal_sidecars(&raw_path);
        finalize_output(&masked_path, &args.out, args.force)?;
        (true, extra)
    } else {
        finalize_output(&raw_path, &args.out, args.force)?;
        (false, 0)
    };
    let report = OciPullReport {
        source: parsed.display_ref(), out: args.out.display().to_string(), commit_seq: restore.commit_seq,
        page_count: restore.page_count, page_size: restore.page_size, segments_applied: restore.segments_applied,
        pages_restored: restore.pages_restored, bytes_written: restore.bytes_written, masked,
        branches_omitted, verified: verified.is_some(), segments_verified: verified.as_ref().map(|v| v.segments_verified),
        objects_verified: verified.as_ref().map(|v| v.objects_verified),
    };
    if ctx.json {
        ctx.emit_json(&report)?;
    } else {
        let omitted_note = if branches_omitted > 0 { format!(", {branches_omitted} branch(es) omitted") } else { String::new() };
        ctx.out_line(&format!(
            "pulled {} -> {} (commit {}, {} pages, {} bytes{}{}{})",
            report.source, report.out, report.commit_seq, report.pages_restored, report.bytes_written,
            if report.masked { ", masked" } else { "" }, omitted_note, if report.verified { ", verified" } else { "" },
        ));
    }
    Ok(Exit::OK)
}

#[cfg(test)]
#[path = "oci_tests.rs"]
mod tests;
