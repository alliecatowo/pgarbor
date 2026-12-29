// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Ordered authentication rules. Parse the entire file before binding and
//! share one immutable snapshot with every on-demand branch listener.
use std::{path::Path, sync::Arc};

use ipnet::IpNet;
use pgarbor_common::{PgError, Result, SqlState};

use crate::{config::AuthPolicy, tls::ClientCert, transport::PeerInfo};

#[derive(Clone, Debug)]
pub struct Rules {
    pub(crate) path: String,
    records: Arc<[Record]>,
}

#[derive(Clone, Debug)]
enum Transport {
    Local,
    Tcp { encrypted: Option<bool>, network: Option<IpNet> },
}

#[derive(Clone, Debug)]
struct Record {
    transport: Transport,
    databases: Vec<String>,
    roles: Vec<String>,
    // None is an explicit reject. An unmatched request is also denied.
    method: Option<AuthPolicy>,
    client: Option<ClientCert>,
}

fn invalid(reason: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("hba_file: {reason}"))
}

impl Rules {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|_| invalid("cannot read UTF-8 file"))?;
        Self::parse(path, &text)
    }

    fn parse(path: &Path, text: &str) -> Result<Self> {
        let mut records = Vec::new();
        for (index, raw) in text.lines().enumerate() {
            let error = |reason: &str| {
                let message = format!("hba_file: line {}: {reason}", index + 1);
                if reason.starts_with("unsupported") {
                    PgError::unimplemented("WIRE-18", message)
                } else {
                    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message)
                }
            };
            if raw.ends_with('\\') { return Err(error("unsupported line continuation")); }
            let line = raw.split_once('#').map_or(raw, |(line, _)| line).trim();
            if line.is_empty() { continue; }
            records.push(Record::parse(line).map_err(error)?);
        }
        if records.is_empty() { return Err(invalid("no authentication records")); }
        Ok(Self { path: path.to_string_lossy().into_owned(), records: records.into() })
    }

    pub fn needs_client_ca(&self) -> bool {
        self.records.iter().any(|rule| rule.client.is_some())
    }

    pub(crate) fn select(
        &self,
        peer: &PeerInfo,
        encrypted: bool,
        database: &str,
        user: &str,
        is_replication: bool,
    ) -> Result<(AuthPolicy, Option<ClientCert>)> {
        let matched = self
            .records
            .iter()
            .find(|rule| rule.matches(peer, encrypted, database, user, is_replication));
        if let Some(rule) = matched && let Some(method) = rule.method {
            return Ok((method, rule.client));
        }
        let reason = if matched.is_some() { "pg_hba.conf rejects connection" } else { "no pg_hba.conf entry" };
        let host = peer.addr.map_or_else(|| "local".into(), |addr| addr.ip().to_string());
        let encryption = if encrypted { "SSL encryption" } else { "no encryption" };
        let db_display = if is_replication { "replication" } else { database };
        Err(PgError::new(SqlState::INVALID_AUTHORIZATION_SPECIFICATION,
            format!("{reason} for host \"{host}\", user \"{user}\", database \"{db_display}\", {encryption}")))
    }
}

fn names(field: &str, database: bool) -> std::result::Result<Vec<String>, &'static str> {
    field.split(',').map(|name| {
        if name.is_empty() || name.len() > 63 || !name.chars().all(|c| c.is_alphanumeric() || "_$.-".contains(c)) {
            return Err("unsupported name selector, expected a comma-separated list of simple names");
        }
        if database && matches!(name, "samegroup" | "samerole") {
            return Err("unsupported database selector");
        }
        Ok(name.to_owned())
    }).collect()
}

impl Record {
    fn parse(line: &str) -> std::result::Result<Self, &'static str> {
        let mut fields = line.split_ascii_whitespace();
        let kind = fields.next().ok_or("missing connection type")?;
        let databases = names(fields.next().ok_or("missing database")?, true)?;
        let roles = names(fields.next().ok_or("missing user")?, false)?;
        let transport = match kind {
            "local" => Transport::Local,
            "host" | "hostssl" | "hostnossl" => {
                let network = match fields.next().ok_or("missing address")? {
                    "all" => None,
                    address => {
                        let net = address.parse::<IpNet>().map_err(|_| "expected IPv4 or IPv6 CIDR or all")?;
                        if net.addr() != net.network() { return Err("network has nonzero host bits"); }
                        Some(net)
                    }
                };
                Transport::Tcp { encrypted: (kind != "host").then_some(kind == "hostssl"), network }
            }
            _ => return Err("unsupported connection type"),
        };
        let method = match fields.next().ok_or("missing authentication method")? {
            "reject" => None,
            "cert" if kind == "hostssl" => Some(AuthPolicy::Cert),
            "scram-sha-256" => Some(AuthPolicy::ScramSha256),
            "md5" => Some(AuthPolicy::Md5),
            "password" => Some(AuthPolicy::Password),
            "trust" => Some(AuthPolicy::Trust),
            _ => return Err("unsupported authentication method or connection type"),
        };
        let client = match fields.next() {
            None if method == Some(AuthPolicy::Cert) => Some(ClientCert::VerifyFull),
            None => None,
            Some(option) if kind == "hostssl" && matches!(method, Some(AuthPolicy::Password | AuthPolicy::Md5 | AuthPolicy::ScramSha256)) =>
                Some(match option {
                    "clientcert=verify-full" => ClientCert::VerifyFull,
                    "clientcert=verify-ca" => ClientCert::VerifyCa,
                    _ => return Err("unsupported clientcert option"),
                }),
            _ => return Err("clientcert requires hostssl with a password method"),
        };
        if fields.next().is_some() { return Err("unexpected authentication options"); }
        Ok(Self { transport, databases, roles, method, client })
    }

    fn matches(&self, peer: &PeerInfo, tls: bool, database: &str, user: &str, is_replication: bool) -> bool {
        let transport = match self.transport {
            Transport::Local => peer.is_unix,
            Transport::Tcp { encrypted, network } => !peer.is_unix
                && encrypted.is_none_or(|required| required == tls)
                && peer.addr.is_some_and(|addr| network.is_none_or(|net| net.contains(&addr.ip()))),
        };
        transport && self.roles.iter().any(|role| role == "all" || role == user)
            && self.databases.iter().any(|db| {
                if is_replication {
                    db == "replication"
                } else {
                    match db.as_str() {
                        "all" => true,
                        "sameuser" => user == database,
                        "replication" => false,
                        _ => db == database,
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
        let file = rules("# ordered\nhostssl dev,qa Alice,bob 10.2.0.0/16 reject # first\n\
            hostssl all all 10.0.0.0/8 scram-sha-256 clientcert=verify-full\n\
            host all all all md5");
        let peer = tcp("10.2.0.1:1234");
        assert!(file.select(&peer, true, "qa", "Alice", false).expect_err("rejected").message.contains("rejects"));
        assert_eq!(file.select(&peer, true, "qa", "alice", false).expect("scram"),
            (AuthPolicy::ScramSha256, Some(ClientCert::VerifyFull)));
        assert_eq!(file.select(&peer, false, "qa", "Alice", false).expect("md5"), (AuthPolicy::Md5, None));
        assert_eq!(file.select(&tcp("10.3.0.1:1234"), true, "dev", "bob", false).expect("scram").0, AuthPolicy::ScramSha256);
    }

    #[test]
    fn address_families_and_unix_are_distinct() {
        let file = rules("local all all trust\nhostnossl sameuser all 127.0.0.1/32 scram-sha-256\n\
            hostssl all all 2001:db8::/32 cert");
        let local = PeerInfo { addr: None, is_unix: true };
        assert_eq!(file.select(&local, false, "db", "a", false).expect("unix").0, AuthPolicy::Trust);
        let v4 = tcp("127.0.0.1:5432");
        assert_eq!(file.select(&v4, false, "a", "a", false).expect("tcp").0, AuthPolicy::ScramSha256);
        assert!(file.select(&v4, true, "a", "a", false).is_err());
        assert!(file.select(&v4, false, "b", "a", false).is_err());
        assert!(file.select(&tcp("[::ffff:127.0.0.1]:5432"), false, "a", "a", false).is_err());
        assert_eq!(file.select(&tcp("[2001:db8::1]:5432"), true, "db", "a", false).expect("v6"),
            (AuthPolicy::Cert, Some(ClientCert::VerifyFull)));
        assert!(file.select(&tcp("[2001:db9::1]:5432"), true, "db", "a", false).is_err());
    }

    #[test]
    fn replication_selector_is_isolated_from_all_and_regular_databases() {
        let file = rules("host all all 127.0.0.1/32 trust\nhost replication repl_user 127.0.0.1/32 scram-sha-256");
        let v4 = tcp("127.0.0.1:5432");
        // Regular connection matches `all`, not `replication`.
        assert_eq!(file.select(&v4, false, "postgres", "repl_user", false).expect("sql").0, AuthPolicy::Trust);
        assert_eq!(file.select(&v4, false, "replication", "repl_user", false).expect("db named replication").0, AuthPolicy::Trust);
        // Replication connection does NOT match `all`; only `replication` selector matches.
        assert_eq!(file.select(&v4, false, "postgres", "repl_user", true).expect("repl").0, AuthPolicy::ScramSha256);
        assert!(file.select(&v4, false, "postgres", "other_user", true).is_err());
        let all_only = rules("host all all 127.0.0.1/32 trust");
        assert!(all_only.select(&v4, false, "postgres", "repl_user", true).is_err());
        let repl_only = rules("host replication all 127.0.0.1/32 trust");
        assert!(repl_only.select(&v4, false, "replication", "repl_user", false).is_err());
        assert_eq!(repl_only.select(&v4, false, "postgres", "repl_user", true).expect("repl only").0, AuthPolicy::Trust);
    }

    #[test]
    fn validation_rejects_policy_conflicts_and_missing_verifiers() {
        let mut config = crate::ServerConfig::loopback("main").with_hba(rules("host all all all reject"));
        assert!(config.validate().is_ok());
        config.auth = AuthPolicy::Trust;
        assert!(config.validate().is_err());
        config.auth = AuthPolicy::Auto;
        config = config.with_hba(rules("hostssl all all all cert"));
        assert!(config.validate().is_err());
    }

    #[test]
    fn malformed_and_unsupported_rules_never_get_skipped() {
        for bad in ["local all all cert", "host all all guest trust", "host all all 10.0.0.1/8 trust",
            "host all all 127.0.0.1/33 trust", "hostssl all all all cert map=m", "local all +admins trust",
            "hostssl all all all auto", "hostssl all all all password clientcert=verify-ca extra",
            "host all all all scram-sha-256 clientcert=verify-ca", "local all a,,b reject",
            "hostssl all all all scram-sha-256 clientcert=off", "host all all all cert",
            "local all \"all\" reject", "include rules.conf", "local all all trust\\"] {
            let text = format!("# comment\n{bad}\nhost all all all trust");
            let error = Rules::parse(Path::new("test.conf"), &text).expect_err("invalid file");
            assert!(error.message.contains("line 2"), "{bad}");
        }
        assert!(Rules::parse(Path::new("empty"), "# none").is_err());
    }
}
