// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Ordered authentication rules. Parse the entire file before binding and
//! share one immutable snapshot with every on-demand branch listener.
use std::{path::Path, sync::Arc};

use ipnet::IpNet;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::text::regex::Regex;

use crate::config::AuthPolicy;
use crate::ident::{
    compile_pg_regex, expand_includes, regex_find, split_conf_fields, split_selector_list,
    unquote_token, IdentMaps,
};
use crate::tls::ClientCert;
use crate::transport::PeerInfo;

#[derive(Clone, Debug)]
pub struct Rules {
    pub(crate) path: String,
    records: Arc<[Record]>,
    ident: Option<IdentMaps>,
}

/// Matched HBA rule details returned to `auth::authenticate`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SelectedRule {
    pub(crate) policy: AuthPolicy,
    pub(crate) client: Option<ClientCert>,
    pub(crate) map: Option<String>,
}

#[derive(Clone, Debug)]
enum Transport {
    Local,
    Tcp { encrypted: Option<bool>, network: Option<IpNet> },
}

#[derive(Clone, Debug)]
enum DbSelector {
    All,
    SameUser,
    Replication,
    Exact(String),
    Regex(Regex),
}

#[derive(Clone, Debug)]
enum RoleSelector {
    All,
    Group(String),
    Exact(String),
    Regex(Regex),
}

#[derive(Clone, Debug)]
struct Record {
    transport: Transport,
    databases: Vec<DbSelector>,
    roles: Vec<RoleSelector>,
    // None is an explicit reject. An unmatched request is also denied.
    method: Option<AuthPolicy>,
    client: Option<ClientCert>,
    map: Option<String>,
}

fn invalid(reason: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("hba_file: {reason}"))
}

impl Rules {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|_| invalid("cannot read UTF-8 file"))?;
        Self::parse(path, &text)
    }

    /// Load a `pg_hba.conf` file together with a `pg_ident.conf` user-name map file.
    pub fn load_with_ident(hba_path: &Path, ident_path: &Path) -> Result<Self> {
        let maps = IdentMaps::load(ident_path)?;
        Ok(Self::load(hba_path)?.with_ident_maps(maps))
    }

    /// Attach parsed `pg_ident.conf` user-name maps to this rule set.
    pub fn with_ident_maps(mut self, maps: IdentMaps) -> Self {
        self.ident = Some(maps);
        self
    }

    /// Return attached `pg_ident.conf` maps, if any.
    pub fn ident_maps(&self) -> Option<&IdentMaps> {
        self.ident.as_ref()
    }

    fn parse(path: &Path, text: &str) -> Result<Self> {
        let lines = expand_includes(path, text, "hba_file")?;
        let mut records = Vec::new();
        for conf in lines {
            let error = |reason: &str| {
                let message = if conf.file.is_empty() {
                    format!("hba_file: line {}: {reason}", conf.line)
                } else {
                    format!("hba_file: {}: line {}: {reason}", conf.file, conf.line)
                };
                if reason.starts_with("unsupported") {
                    PgError::unimplemented("WIRE-18", message)
                } else {
                    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message)
                }
            };
            records.push(Record::parse(&conf.text).map_err(error)?);
        }
        if records.is_empty() {
            return Err(invalid("no authentication records"));
        }
        Ok(Self {
            path: path.to_string_lossy().into_owned(),
            records: records.into(),
            ident: None,
        })
    }

    pub fn needs_client_ca(&self) -> bool {
        self.records.iter().any(|rule| rule.client.is_some())
    }

    pub fn needs_oidc(&self) -> bool {
        self.records.iter().any(|rule| rule.method == Some(AuthPolicy::Oidc))
    }

    /// True when any rule uses `+group` role-membership matching.
    pub(crate) fn has_group_selectors(&self) -> bool {
        self.records
            .iter()
            .any(|rule| rule.roles.iter().any(|r| matches!(r, RoleSelector::Group(_))))
    }

    pub(crate) fn select_match(
        &self,
        peer: &PeerInfo,
        encrypted: bool,
        database: &str,
        user: &str,
        is_replication: bool,
        is_member_of: impl Fn(&str) -> bool,
    ) -> Result<SelectedRule> {
        let matched = self.records.iter().find(|rule| {
            rule.matches(peer, encrypted, database, user, is_replication, &is_member_of)
        });
        if let Some(rule) = matched
            && let Some(policy) = rule.method
        {
            return Ok(SelectedRule {
                policy,
                client: rule.client,
                map: rule.map.clone(),
            });
        }
        let reason = if matched.is_some() {
            "pg_hba.conf rejects connection"
        } else {
            "no pg_hba.conf entry"
        };
        let host = peer.addr.map_or_else(|| "local".into(), |addr| addr.ip().to_string());
        let encryption = if encrypted { "SSL encryption" } else { "no encryption" };
        let db_display = if is_replication { "replication" } else { database };
        Err(PgError::new(
            SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
            format!(
                "{reason} for host \"{host}\", user \"{user}\", database \"{db_display}\", {encryption}"
            ),
        ))
    }

    #[cfg(test)]
    pub(crate) fn select(
        &self,
        peer: &PeerInfo,
        encrypted: bool,
        database: &str,
        user: &str,
        is_replication: bool,
    ) -> Result<(AuthPolicy, Option<ClientCert>)> {
        let sel = self.select_match(peer, encrypted, database, user, is_replication, |_| false)?;
        Ok((sel.policy, sel.client))
    }
}

fn validate_literal_name(name: &str) -> std::result::Result<(), &'static str> {
    if name.is_empty() || name.len() > 63 || name.chars().any(|c| c == '\0' || c.is_control()) {
        return Err("invalid name selector");
    }
    Ok(())
}

fn parse_db_selectors(field: &str) -> std::result::Result<Vec<DbSelector>, &'static str> {
    split_selector_list(field)?
        .into_iter()
        .map(|raw| {
            let tok = unquote_token(raw)?;
            if !tok.quoted {
                match tok.text.as_str() {
                    "all" => return Ok(DbSelector::All),
                    "sameuser" => return Ok(DbSelector::SameUser),
                    "replication" => return Ok(DbSelector::Replication),
                    "samegroup" | "samerole" => return Err("unsupported database selector"),
                    s if s.starts_with('/') => {
                        return Ok(DbSelector::Regex(compile_pg_regex(&s[1..])?));
                    }
                    _ => {}
                }
            }
            validate_literal_name(&tok.text)?;
            Ok(DbSelector::Exact(tok.text))
        })
        .collect()
}

fn parse_role_selectors(field: &str) -> std::result::Result<Vec<RoleSelector>, &'static str> {
    split_selector_list(field)?
        .into_iter()
        .map(|raw| {
            if let Some(rest) = raw.strip_prefix('+') {
                let tok = unquote_token(rest)?;
                validate_literal_name(&tok.text)?;
                return Ok(RoleSelector::Group(tok.text));
            }
            let tok = unquote_token(raw)?;
            if !tok.quoted {
                if tok.text == "all" {
                    return Ok(RoleSelector::All);
                }
                if let Some(pattern) = tok.text.strip_prefix('/') {
                    return Ok(RoleSelector::Regex(compile_pg_regex(pattern)?));
                }
            }
            validate_literal_name(&tok.text)?;
            Ok(RoleSelector::Exact(tok.text))
        })
        .collect()
}

impl Record {
    fn parse(line: &str) -> std::result::Result<Self, &'static str> {
        let fields = split_conf_fields(line)?;
        let mut iter = fields.into_iter();
        let kind = unquote_token(iter.next().ok_or("missing connection type")?)?.text;
        let databases = parse_db_selectors(iter.next().ok_or("missing database")?)?;
        let roles = parse_role_selectors(iter.next().ok_or("missing user")?)?;
        let transport = match kind.as_str() {
            "local" => Transport::Local,
            "host" | "hostssl" | "hostnossl" => {
                let addr_tok = unquote_token(iter.next().ok_or("missing address")?)?.text;
                let network = match addr_tok.as_str() {
                    "all" => None,
                    address => {
                        let net = address
                            .parse::<IpNet>()
                            .map_err(|_| "expected IPv4 or IPv6 CIDR or all")?;
                        if net.addr() != net.network() {
                            return Err("network has nonzero host bits");
                        }
                        Some(net)
                    }
                };
                Transport::Tcp {
                    encrypted: (kind != "host").then_some(kind == "hostssl"),
                    network,
                }
            }
            _ => return Err("unsupported connection type"),
        };
        let method_raw = unquote_token(iter.next().ok_or("missing authentication method")?)?.text;
        let method = match method_raw.as_str() {
            "reject" => None,
            "cert" if kind == "hostssl" => Some(AuthPolicy::Cert),
            "oidc" if matches!(kind.as_str(), "hostssl" | "local") => Some(AuthPolicy::Oidc),
            "scram-sha-256" => Some(AuthPolicy::ScramSha256),
            "md5" => Some(AuthPolicy::Md5),
            "password" => Some(AuthPolicy::Password),
            "trust" => Some(AuthPolicy::Trust),
            _ => return Err("unsupported authentication method or connection type"),
        };
        let mut client = (method == Some(AuthPolicy::Cert)).then_some(ClientCert::VerifyFull);
        let mut map = None;
        for raw_opt in iter {
            let (key, val_raw) = raw_opt
                .split_once('=')
                .ok_or("unsupported authentication option")?;
            let val = unquote_token(val_raw)?;
            match key {
                "clientcert" => {
                    if kind != "hostssl"
                        || !matches!(
                            method,
                            Some(AuthPolicy::Password | AuthPolicy::Md5 | AuthPolicy::ScramSha256)
                        )
                    {
                        return Err("clientcert requires hostssl with a password method");
                    }
                    client = Some(match val.text.as_str() {
                        "verify-full" => ClientCert::VerifyFull,
                        "verify-ca" => ClientCert::VerifyCa,
                        _ => return Err("unsupported clientcert option"),
                    });
                }
                "map" => {
                    if !matches!(method, Some(AuthPolicy::Cert | AuthPolicy::Oidc)) {
                        return Err("unsupported map option for this authentication method");
                    }
                    if val.text.is_empty() {
                        return Err("map name must not be empty");
                    }
                    if val.text.chars().any(|c| c == '\0' || c.is_control()) {
                        return Err("map name must not contain control characters");
                    }
                    if map.is_some() {
                        return Err("duplicate map option");
                    }
                    map = Some(val.text);
                }
                _ => return Err("unsupported authentication option"),
            }
        }
        Ok(Self { transport, databases, roles, method, client, map })
    }

    fn matches(
        &self,
        peer: &PeerInfo,
        tls: bool,
        database: &str,
        user: &str,
        is_replication: bool,
        is_member_of: &impl Fn(&str) -> bool,
    ) -> bool {
        let transport = match self.transport {
            Transport::Local => peer.is_unix,
            Transport::Tcp { encrypted, network } => {
                !peer.is_unix
                    && encrypted.is_none_or(|required| required == tls)
                    && peer
                        .addr
                        .is_some_and(|addr| network.is_none_or(|net| net.contains(&addr.ip())))
            }
        };
        if !transport {
            return false;
        }
        let role_ok = self.roles.iter().any(|role| match role {
            RoleSelector::All => true,
            RoleSelector::Exact(name) => name == user,
            RoleSelector::Group(group) => is_member_of(group),
            RoleSelector::Regex(re) => regex_find(re, user).is_some(),
        });
        if !role_ok {
            return false;
        }
        self.databases.iter().any(|db| {
            if is_replication {
                matches!(db, DbSelector::Replication)
            } else {
                match db {
                    DbSelector::All => true,
                    DbSelector::SameUser => user == database,
                    DbSelector::Replication => false,
                    DbSelector::Exact(name) => name == database,
                    DbSelector::Regex(re) => regex_find(re, database).is_some(),
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(text: &str) -> Rules {
        Rules::parse(Path::new("test.conf"), text).expect("valid HBA fixture")
    }

    fn tcp(address: &str) -> PeerInfo {
        PeerInfo { addr: Some(address.parse().expect("test socket address")), is_unix: false }
    }

    #[test]
    fn first_match_is_final_and_names_are_exact() {
        let file = rules(
            "# ordered\nhostssl dev,qa Alice,bob 10.2.0.0/16 reject # first\n\
             hostssl all all 10.0.0.0/8 scram-sha-256 clientcert=verify-full\n\
             host all all all md5",
        );
        let peer = tcp("10.2.0.1:1234");
        assert!(file
            .select(&peer, true, "qa", "Alice", false)
            .expect_err("rejected")
            .message
            .contains("rejects"));
        assert_eq!(
            file.select(&peer, true, "qa", "alice", false).expect("scram"),
            (AuthPolicy::ScramSha256, Some(ClientCert::VerifyFull))
        );
        assert_eq!(
            file.select(&peer, false, "qa", "Alice", false).expect("md5"),
            (AuthPolicy::Md5, None)
        );
        assert_eq!(
            file.select(&tcp("10.3.0.1:1234"), true, "dev", "bob", false)
                .expect("scram")
                .0,
            AuthPolicy::ScramSha256
        );
    }

    #[test]
    fn address_families_and_unix_are_distinct() {
        let file = rules(
            "local all all trust\nhostnossl sameuser all 127.0.0.1/32 scram-sha-256\n\
             hostssl all all 2001:db8::/32 cert",
        );
        let local = PeerInfo { addr: None, is_unix: true };
        assert_eq!(file.select(&local, false, "db", "a", false).expect("unix").0, AuthPolicy::Trust);
        let v4 = tcp("127.0.0.1:5432");
        assert_eq!(file.select(&v4, false, "a", "a", false).expect("tcp").0, AuthPolicy::ScramSha256);
        assert!(file.select(&v4, true, "a", "a", false).is_err());
        assert!(file.select(&v4, false, "b", "a", false).is_err());
        assert!(file.select(&tcp("[::ffff:127.0.0.1]:5432"), false, "a", "a", false).is_err());
        assert_eq!(
            file.select(&tcp("[2001:db8::1]:5432"), true, "db", "a", false).expect("v6"),
            (AuthPolicy::Cert, Some(ClientCert::VerifyFull))
        );
        assert!(file.select(&tcp("[2001:db9::1]:5432"), true, "db", "a", false).is_err());
    }

    #[test]
    fn replication_selector_is_isolated_from_all_and_regular_databases() {
        let file = rules(
            "host all all 127.0.0.1/32 trust\nhost replication repl_user 127.0.0.1/32 scram-sha-256",
        );
        let v4 = tcp("127.0.0.1:5432");
        assert_eq!(
            file.select(&v4, false, "postgres", "repl_user", false).expect("sql").0,
            AuthPolicy::Trust
        );
        assert_eq!(
            file.select(&v4, false, "replication", "repl_user", false)
                .expect("db named replication")
                .0,
            AuthPolicy::Trust
        );
        assert_eq!(
            file.select(&v4, false, "postgres", "repl_user", true).expect("repl").0,
            AuthPolicy::ScramSha256
        );
        assert!(file.select(&v4, false, "postgres", "other_user", true).is_err());
        let all_only = rules("host all all 127.0.0.1/32 trust");
        assert!(all_only.select(&v4, false, "postgres", "repl_user", true).is_err());
        let repl_only = rules("host replication all 127.0.0.1/32 trust");
        assert!(repl_only.select(&v4, false, "replication", "repl_user", false).is_err());
        assert_eq!(
            repl_only.select(&v4, false, "postgres", "repl_user", true).expect("repl only").0,
            AuthPolicy::Trust
        );
    }

    #[test]
    fn quoted_names_regex_groups_and_map_option() {
        let file = rules(
            "hostssl \"my db\",/^app_[0-9]+$ \"my role\",+\"db admins\",/^svc_ 127.0.0.1/32 cert map=corp\n\
             local all \"all\" reject\n\
             local all +admins trust\n\
             host all all 127.0.0.1/32 \\\n  scram-sha-256",
        );
        assert!(file.has_group_selectors());
        let v4 = tcp("127.0.0.1:5432");
        let matched = file
            .select_match(&v4, true, "my db", "my role", false, |_| false)
            .expect("quoted match");
        assert_eq!(
            matched,
            SelectedRule {
                policy: AuthPolicy::Cert,
                client: Some(ClientCert::VerifyFull),
                map: Some("corp".to_owned()),
            }
        );
        assert!(file
            .select_match(&v4, true, "app_42", "svc_worker", false, |_| false)
            .is_ok());
        assert_eq!(
            file.select_match(&v4, true, "app_9", "alice", false, |g| g == "db admins")
                .expect("group match")
                .map
                .as_deref(),
            Some("corp")
        );
        let local = PeerInfo { addr: None, is_unix: true };
        // Quoted "all" only matches literal role named `all`.
        assert!(file
            .select_match(&local, false, "postgres", "all", false, |_| false)
            .expect_err("literal all rejected")
            .message
            .contains("rejects"));
        assert_eq!(
            file.select_match(&local, false, "postgres", "bob", false, |g| g == "admins")
                .expect("admins group")
                .policy,
            AuthPolicy::Trust
        );
        // Line-continued scram rule matches.
        assert_eq!(
            file.select_match(&v4, false, "other", "other", false, |_| false)
                .expect("continued scram")
                .policy,
            AuthPolicy::ScramSha256
        );
    }

    #[test]
    fn includes_and_cycle_guard() {
        let dir = tempfile::tempdir().expect("tempdir");
        let drop_in = dir.path().join("hba.d");
        std::fs::create_dir(&drop_in).expect("mkdir");
        std::fs::write(drop_in.join("10-admins.conf"), "local all +admins trust\n")
            .expect("write 10");
        std::fs::write(drop_in.join("20-deny.conf"), "local all all reject\n")
            .expect("write 20");
        let main = dir.path().join("pg_hba.conf");
        std::fs::write(&main, "include_if_exists nope.conf\ninclude_dir hba.d\n")
            .expect("write main");

        let loaded = Rules::load(&main).expect("load hba with includes");
        let local = PeerInfo { addr: None, is_unix: true };
        assert_eq!(
            loaded
                .select_match(&local, false, "postgres", "alice", false, |g| g == "admins")
                .expect("admins allowed")
                .policy,
            AuthPolicy::Trust
        );
        assert!(loaded
            .select_match(&local, false, "postgres", "mallory", false, |_| false)
            .is_err());

        // Missing `include` (not `include_if_exists`) fails.
        let bad = dir.path().join("bad.conf");
        std::fs::write(&bad, "include does_not_exist.conf\n").expect("write bad");
        assert!(Rules::load(&bad).is_err());

        // Error in an included file preserves the included filename in the message.
        let bad_inc = drop_in.join("30-bad.conf");
        std::fs::write(&bad_inc, "hostssl all all all cert map=bad\x07name\n").expect("write bad inc");
        let err = Rules::load(&main).expect_err("control char in map name must fail");
        assert!(err.message.contains("30-bad.conf"), "got: {}", err.message);
        assert!(err.message.contains("line 1"), "got: {}", err.message);
        assert!(err.message.contains("control"), "got: {}", err.message);
    }

    #[test]
    fn validation_rejects_policy_conflicts_and_missing_verifiers() {
        let mut config =
            crate::ServerConfig::loopback("main").with_hba(rules("host all all all reject"));
        assert!(config.validate().is_ok());
        config.auth = AuthPolicy::Trust;
        assert!(config.validate().is_err());
        config.auth = AuthPolicy::Auto;
        config = config.with_hba(rules("hostssl all all all cert"));
        assert!(config.validate().is_err());
    }

    #[test]
    fn malformed_and_unsupported_rules_never_get_skipped() {
        for bad in [
            "local all all cert",
            "host all all guest trust",
            "host all all 10.0.0.1/8 trust",
            "host all all 127.0.0.1/33 trust",
            "hostssl all all all trust map=m",
            "hostssl all all all cert map=",
            "hostssl all all all cert map=a map=b",
            "hostssl all all all auto",
            "hostssl all all all password clientcert=verify-ca extra",
            "host all all all scram-sha-256 clientcert=verify-ca",
            "local all a,,b reject",
            "hostssl all all all scram-sha-256 clientcert=off",
            "host all all all cert",
            "local all /[unclosed reject",
            "local all \"unterminated reject",
            "local all all trust\\",
        ] {
            let text = format!("# comment\n{bad}\nhost all all all trust");
            let error = Rules::parse(Path::new("test.conf"), &text).expect_err("invalid file");
            assert!(error.message.contains("line 2"), "{bad}: {}", error.message);
        }
        assert!(Rules::parse(Path::new("empty"), "# none").is_err());
    }
}
