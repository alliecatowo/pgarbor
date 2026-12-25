//! PostgreSQL `pg_hba.conf` parser, validator, `@file` / `include*` loader, and default generator.
//!
//! Re-exports the matching types from [`pgarbor_wire::config`] so CLI parsing and wire-level
//! enforcement share one single rule model.
use std::net::IpAddr;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;

use pgarbor_common::{PgError, Result, SqlState};

pub use pgarbor_wire::config::{
    netmask_to_prefix, parse_cidr, HbaAddrPattern, HbaAuthMethod, HbaConfig, HbaConnType,
    HbaDbPattern, HbaMatchOutcome, HbaRule, HbaUserPattern,
};

/// Maximum nesting depth for `include*` directives and `@file` expansions.
pub const MAX_INCLUDE_DEPTH: usize = 10;

/// Recognized PostgreSQL authentication methods that PGArbor does not implement yet.
const UNSUPPORTED_PG_METHODS: &[&str] = &[
    "peer", "ident", "ldap", "gss", "sspi", "pam", "bsd", "radius", "cert", "oauth",
];

/// Generate a default PostgreSQL 18-style `pg_hba.conf`.
pub fn default_hba_conf(auth_local: &str, auth_host: &str) -> String {
    format!(
        "# PGArbor Client Authentication Configuration File\n\
         # TYPE  DATABASE        USER            ADDRESS                 METHOD\n\
         \n\
         local   all             all                                     {auth_local}\n\
         host    all             all             127.0.0.1/32            {auth_host}\n\
         host    all             all             ::1/128                 {auth_host}\n"
    )
}

/// Parse `pg_hba.conf` text strictly (fails on the first syntax error or unexpanded directive).
pub fn parse_hba(text: &str, file_name: &str) -> Result<HbaConfig> {
    let mut rules = Vec::new();
    let mut next_rule_no = 1usize;
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let tokens = tokenize_hba_line(raw_line, file_name, line_no)?;
        if tokens.is_empty() {
            continue;
        }
        let first = tokens[0].to_ascii_lowercase();
        if matches!(first.as_str(), "include" | "include_if_exists" | "include_dir") {
            return Err(PgError::unimplemented(
                "HBA-INCLUDE-PURE",
                format!("{first} directive in {file_name}:{line_no} requires load_hba_file"),
            ));
        }
        let rule = parse_rule_tokens(&tokens, file_name, line_no, next_rule_no)?;
        next_rule_no += 1;
        rules.push(rule);
    }
    Ok(HbaConfig::new(rules))
}

/// Parse `pg_hba.conf` collecting per-line errors instead of aborting (mirrors PostgreSQL's
/// `pg_hba_file_rules` system view).
pub fn parse_hba_collect_errors(text: &str, file_name: &str) -> Vec<HbaRule> {
    let mut rules = Vec::new();
    let mut next_rule_no = 1usize;
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let tokens = match tokenize_hba_line(raw_line, file_name, line_no) {
            Ok(t) => t,
            Err(e) => {
                rules.push(HbaRule {
                    rule_number: next_rule_no,
                    file_name: file_name.to_string(),
                    line_number: line_no,
                    conn_type: HbaConnType::Host,
                    databases: Vec::new(),
                    users: Vec::new(),
                    address: None,
                    raw_address: None,
                    raw_netmask: None,
                    auth_method: HbaAuthMethod::Reject,
                    options: Vec::new(),
                    error: Some(e.message),
                });
                next_rule_no += 1;
                continue;
            }
        };
        if tokens.is_empty() {
            continue;
        }
        match parse_rule_tokens(&tokens, file_name, line_no, next_rule_no) {
            Ok(rule) => rules.push(rule),
            Err(e) => rules.push(HbaRule {
                rule_number: next_rule_no,
                file_name: file_name.to_string(),
                line_number: line_no,
                conn_type: HbaConnType::from_opt(&tokens[0]),
                databases: Vec::new(),
                users: Vec::new(),
                address: None,
                raw_address: None,
                raw_netmask: None,
                auth_method: HbaAuthMethod::Reject,
                options: Vec::new(),
                error: Some(e.message),
            }),
        }
        next_rule_no += 1;
    }
    rules
}

trait HbaConnTypeExt {
    fn from_opt(s: &str) -> HbaConnType;
}

impl HbaConnTypeExt for HbaConnType {
    fn from_opt(s: &str) -> HbaConnType {
        HbaConnType::parse(s).unwrap_or(HbaConnType::Host)
    }
}

/// Load `pg_hba.conf` from disk, expanding `include`, `include_if_exists`, `include_dir`, and
/// `@file` database/user list references.
#[cfg(not(target_arch = "wasm32"))]
pub fn load_hba_file(path: &Path) -> Result<HbaConfig> {
    let mut rules = Vec::new();
    let mut next_rule_no = 1usize;
    load_hba_recursive(path, 0, &mut next_rule_no, &mut rules)?;
    Ok(HbaConfig::new(rules))
}

#[cfg(not(target_arch = "wasm32"))]
fn load_hba_recursive(path: &Path, depth: usize, next_rule_no: &mut usize, out: &mut Vec<HbaRule>) -> Result<()> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err(PgError::new(
            SqlState::CONFIG_FILE_ERROR,
            format!("could not open pg_hba.conf file \"{}\": maximum nesting depth exceeded", path.display()),
        ));
    }
    let text = std::fs::read_to_string(path).map_err(|e| {
        PgError::new(
            SqlState::CONFIG_FILE_ERROR,
            format!("could not open pg_hba.conf file \"{}\": {e}", path.display()),
        )
    })?;
    let base_dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let file_label = path.display().to_string();
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let tokens = tokenize_hba_line(raw_line, &file_label, line_no)?;
        if tokens.is_empty() {
            continue;
        }
        match tokens[0].to_ascii_lowercase().as_str() {
            "include" => {
                if tokens.len() != 2 {
                    return Err(hba_err(&file_label, line_no, "include requires exactly one file path"));
                }
                let target = resolve_path(base_dir, &tokens[1]);
                load_hba_recursive(&target, depth + 1, next_rule_no, out)?;
            }
            "include_if_exists" => {
                if tokens.len() != 2 {
                    return Err(hba_err(&file_label, line_no, "include_if_exists requires exactly one file path"));
                }
                let target = resolve_path(base_dir, &tokens[1]);
                if target.exists() {
                    load_hba_recursive(&target, depth + 1, next_rule_no, out)?;
                }
            }
            "include_dir" => {
                if tokens.len() != 2 {
                    return Err(hba_err(&file_label, line_no, "include_dir requires exactly one directory path"));
                }
                let dir_path = resolve_path(base_dir, &tokens[1]);
                let mut files = Vec::new();
                let entries = std::fs::read_dir(&dir_path).map_err(|e| {
                    PgError::new(
                        SqlState::CONFIG_FILE_ERROR,
                        format!("could not open pg_hba.conf include directory \"{}\": {e}", dir_path.display()),
                    )
                })?;
                for entry in entries {
                    let entry = entry.map_err(|e| PgError::io("read pg_hba include_dir", &e))?;
                    let name = entry.file_name();
                    let Some(name_str) = name.to_str() else { continue };
                    if name_str.starts_with('.') || !name_str.ends_with(".conf") {
                        continue;
                    }
                    let p = entry.path();
                    if p.is_file() {
                        files.push((name_str.to_string(), p));
                    }
                }
                files.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
                for (_, file_path) in files {
                    load_hba_recursive(&file_path, depth + 1, next_rule_no, out)?;
                }
            }
            _ => {
                let mut rule = parse_rule_tokens(&tokens, &file_label, line_no, *next_rule_no)?;
                *next_rule_no += 1;
                rule.databases = expand_db_refs(&rule.databases, base_dir, &file_label, line_no, 0)?;
                rule.users = expand_user_refs(&rule.users, base_dir, &file_label, line_no, 0)?;
                out.push(rule);
            }
        }
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn resolve_path(base_dir: &Path, raw: &str) -> std::path::PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() { p.to_path_buf() } else { base_dir.join(p) }
}

#[cfg(not(target_arch = "wasm32"))]
fn expand_db_refs(
    items: &[HbaDbPattern],
    base_dir: &Path,
    file_label: &str,
    line_no: usize,
    depth: usize,
) -> Result<Vec<HbaDbPattern>> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err(hba_err(file_label, line_no, "maximum @file nesting depth exceeded"));
    }
    let mut out = Vec::new();
    for item in items {
        match item {
            HbaDbPattern::FileRef(rel) => {
                let path = resolve_path(base_dir, rel);
                let text = std::fs::read_to_string(&path).map_err(|e| {
                    hba_err(file_label, line_no, &format!("could not read \"{}\": {e}", path.display()))
                })?;
                let nested_base = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(base_dir);
                for (i, line) in text.lines().enumerate() {
                    for tok in tokenize_hba_line(line, &path.display().to_string(), i + 1)? {
                        let parsed = parse_db_list(&tok);
                        out.extend(expand_db_refs(&parsed, nested_base, &path.display().to_string(), i + 1, depth + 1)?);
                    }
                }
            }
            other => out.push(other.clone()),
        }
    }
    Ok(out)
}

#[cfg(not(target_arch = "wasm32"))]
fn expand_user_refs(
    items: &[HbaUserPattern],
    base_dir: &Path,
    file_label: &str,
    line_no: usize,
    depth: usize,
) -> Result<Vec<HbaUserPattern>> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err(hba_err(file_label, line_no, "maximum @file nesting depth exceeded"));
    }
    let mut out = Vec::new();
    for item in items {
        match item {
            HbaUserPattern::FileRef(rel) => {
                let path = resolve_path(base_dir, rel);
                let text = std::fs::read_to_string(&path).map_err(|e| {
                    hba_err(file_label, line_no, &format!("could not read \"{}\": {e}", path.display()))
                })?;
                let nested_base = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(base_dir);
                for (i, line) in text.lines().enumerate() {
                    for tok in tokenize_hba_line(line, &path.display().to_string(), i + 1)? {
                        let parsed = parse_user_list(&tok);
                        out.extend(expand_user_refs(&parsed, nested_base, &path.display().to_string(), i + 1, depth + 1)?);
                    }
                }
            }
            other => out.push(other.clone()),
        }
    }
    Ok(out)
}

fn parse_rule_tokens(tokens: &[String], file: &str, line_no: usize, rule_number: usize) -> Result<HbaRule> {
    let conn_type = HbaConnType::parse(&tokens[0]).ok_or_else(|| {
        hba_err(file, line_no, &format!("invalid connection type \"{}\"", tokens[0]))
    })?;
    let (databases, users, address, raw_address, raw_netmask, method_idx) = if conn_type == HbaConnType::Local {
        if tokens.len() < 4 {
            return Err(hba_err(file, line_no, "local entry requires database, user, and auth-method"));
        }
        (parse_db_list(&tokens[1]), parse_user_list(&tokens[2]), None, None, None, 3usize)
    } else {
        if tokens.len() < 5 {
            return Err(hba_err(file, line_no, "host entry requires database, user, address, and auth-method"));
        }
        let addr_tok = &tokens[3];
        let (addr_pat, raw_mask, next_idx) = parse_address_fields(addr_tok, tokens.get(4).map(String::as_str), file, line_no)?;
        (
            parse_db_list(&tokens[1]),
            parse_user_list(&tokens[2]),
            Some(addr_pat),
            Some(addr_tok.clone()),
            raw_mask,
            next_idx,
        )
    };
    let Some(method_tok) = tokens.get(method_idx) else {
        return Err(hba_err(file, line_no, "missing authentication method"));
    };
    let auth_method = parse_auth_method(method_tok, file, line_no)?;
    let options = tokens[method_idx + 1..].to_vec();
    Ok(HbaRule {
        rule_number,
        file_name: file.to_string(),
        line_number: line_no,
        conn_type,
        databases,
        users,
        address,
        raw_address,
        raw_netmask,
        auth_method,
        options,
        error: None,
    })
}

fn parse_db_list(raw: &str) -> Vec<HbaDbPattern> {
    split_csv(raw)
        .into_iter()
        .map(|tok| match tok.as_str() {
            "all" => HbaDbPattern::All,
            "sameuser" => HbaDbPattern::SameUser,
            "samerole" | "samegroup" => HbaDbPattern::SameRole,
            "replication" => HbaDbPattern::Replication,
            s if s.starts_with('@') => HbaDbPattern::FileRef(s[1..].to_string()),
            s => HbaDbPattern::Exact(s.to_string()),
        })
        .collect()
}

fn parse_user_list(raw: &str) -> Vec<HbaUserPattern> {
    split_csv(raw)
        .into_iter()
        .map(|tok| match tok.as_str() {
            "all" => HbaUserPattern::All,
            s if s.starts_with('+') => HbaUserPattern::Group(s[1..].to_string()),
            s if s.starts_with('@') => HbaUserPattern::FileRef(s[1..].to_string()),
            s => HbaUserPattern::Exact(s.to_string()),
        })
        .collect()
}

fn parse_address_fields(
    addr_tok: &str,
    maybe_mask: Option<&str>,
    file: &str,
    line_no: usize,
) -> Result<(HbaAddrPattern, Option<String>, usize)> {
    match addr_tok.to_ascii_lowercase().as_str() {
        "all" => return Ok((HbaAddrPattern::All, None, 4)),
        "samehost" => return Ok((HbaAddrPattern::SameHost, None, 4)),
        "samenet" => return Ok((HbaAddrPattern::SameNet, None, 4)),
        _ => {}
    }
    if addr_tok.contains('/') {
        let (ip, prefix_len) = parse_cidr(addr_tok)
            .ok_or_else(|| hba_err(file, line_no, &format!("invalid IP address/mask \"{addr_tok}\"")))?;
        return Ok((HbaAddrPattern::Cidr { ip, prefix_len }, None, 4));
    }
    if let Ok(ip) = addr_tok.parse::<IpAddr>() {
        let Some(mask_tok) = maybe_mask else {
            return Err(hba_err(file, line_no, "missing netmask after IP address"));
        };
        let mask_ip: IpAddr = mask_tok
            .parse()
            .map_err(|_| hba_err(file, line_no, &format!("invalid IP mask \"{mask_tok}\"")))?;
        let prefix_len = netmask_to_prefix(mask_ip)
            .ok_or_else(|| hba_err(file, line_no, &format!("non-contiguous IP mask \"{mask_tok}\"")))?;
        return Ok((HbaAddrPattern::Cidr { ip, prefix_len }, Some(mask_tok.to_string()), 5));
    }
    Ok((HbaAddrPattern::Hostname(addr_tok.to_string()), None, 4))
}

fn parse_auth_method(token: &str, file: &str, line_no: usize) -> Result<HbaAuthMethod> {
    let lower = token.to_ascii_lowercase();
    match lower.as_str() {
        "trust" => Ok(HbaAuthMethod::Trust),
        "reject" => Ok(HbaAuthMethod::Reject),
        "password" => Ok(HbaAuthMethod::Password),
        "md5" => Ok(HbaAuthMethod::Md5),
        "scram-sha-256" => Ok(HbaAuthMethod::ScramSha256),
        other if UNSUPPORTED_PG_METHODS.contains(&other) => Ok(HbaAuthMethod::Unsupported(other.to_string())),
        other => Err(hba_err(file, line_no, &format!("invalid authentication method \"{other}\""))),
    }
}

fn tokenize_hba_line(line: &str, file: &str, line_no: usize) -> Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '#' {
            break;
        }
        let mut tok = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() || c == '#' {
                break;
            }
            if c == '"' {
                chars.next();
                let mut closed = false;
                while let Some(qc) = chars.next() {
                    if qc == '"' {
                        if chars.peek() == Some(&'"') {
                            chars.next();
                            tok.push('"');
                        } else {
                            closed = true;
                            break;
                        }
                    } else {
                        tok.push(qc);
                    }
                }
                if !closed {
                    return Err(hba_err(file, line_no, "unterminated double-quoted token"));
                }
            } else {
                tok.push(c);
                chars.next();
            }
        }
        tokens.push(tok);
    }
    Ok(tokens)
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

fn hba_err(file: &str, line: usize, detail: &str) -> PgError {
    PgError::new(
        SqlState::CONFIG_FILE_ERROR,
        format!("could not load pg_hba.conf \"{file}\" line {line}: {detail}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_standard_record_forms() {
        let text = "\
# comment
local   all             postgres                                trust
local   app,analytics   +admins                                 scram-sha-256
host    sameuser        all             127.0.0.1/32            scram-sha-256
host    all             all             10.0.0.0 255.0.0.0      md5
host    all             all             ::1/128                 password
host    all             baduser         all                     reject
";
        let cfg = parse_hba(text, "pg_hba.conf").expect("parse");
        assert_eq!(cfg.rules().len(), 6);
        assert_eq!(cfg.rules()[0].conn_type, HbaConnType::Local);
        assert_eq!(cfg.rules()[0].auth_method, HbaAuthMethod::Trust);
        assert_eq!(cfg.rules()[1].users, vec![HbaUserPattern::Group("admins".into())]);
        assert_eq!(cfg.rules()[2].databases, vec![HbaDbPattern::SameUser]);
        assert_eq!(
            cfg.rules()[3].address,
            Some(HbaAddrPattern::Cidr { ip: "10.0.0.0".parse().expect("ip"), prefix_len: 8 })
        );
        assert_eq!(cfg.rules()[3].raw_netmask.as_deref(), Some("255.0.0.0"));
        assert_eq!(cfg.rules()[4].auth_method, HbaAuthMethod::Password);
        assert_eq!(cfg.rules()[5].auth_method, HbaAuthMethod::Reject);
    }

    #[test]
    fn loads_include_dir_and_at_file_refs() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("users.txt"), "alice\nbob\n# comment\n").expect("write");
        std::fs::write(dir.path().join("extra.conf"), "host all @users.txt 127.0.0.1/32 md5\n").expect("write");
        std::fs::write(
            dir.path().join("pg_hba.conf"),
            "local all all trust\ninclude_if_exists missing.conf\ninclude extra.conf\n",
        )
        .expect("write");
        let cfg = load_hba_file(&dir.path().join("pg_hba.conf")).expect("load");
        assert_eq!(cfg.rules().len(), 2);
        assert_eq!(
            cfg.rules()[1].users,
            vec![HbaUserPattern::Exact("alice".into()), HbaUserPattern::Exact("bob".into())]
        );
    }

    #[test]
    fn collect_errors_records_bad_lines() {
        let text = "local all all trust\nhost all all 999.0.0.1/32 trust\nhost all all 127.0.0.1/32 bogus\n";
        let rules = parse_hba_collect_errors(text, "pg_hba.conf");
        assert_eq!(rules.len(), 3);
        assert!(rules[0].error.is_none());
        assert!(rules[1].error.is_some());
        assert!(rules[2].error.is_some());
    }

    #[test]
    fn default_conf_parses_cleanly() {
        let text = default_hba_conf("trust", "scram-sha-256");
        let cfg = parse_hba(&text, "pg_hba.conf").expect("parse");
        assert_eq!(cfg.rules().len(), 3);
    }
}
