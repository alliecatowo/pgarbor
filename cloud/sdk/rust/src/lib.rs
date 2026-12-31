// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Blocking PGArbor Cloud SQL client. Grants can be restricted to one branch.
//! Run on a trusted server and check the latest save after a network failure.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{blocking, redirect, retry};
use serde::{Deserialize, Serialize};
use std::{fmt, time::Duration};

const ENDPOINT: &str = "https://pgarbor.vercel.app/api/free/sql";

pub struct Client {
    http: blocking::Client,
    credential: Box<dyn Fn() -> Result<String, Error> + Send + Sync>,
}

#[derive(Debug, Deserialize)]
pub struct Column {
    pub name: String,
    pub type_oid: u32,
}

#[derive(Debug, Deserialize)]
pub struct Statement {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Option<String>>>,
    pub total: usize,
    pub tag: String,
}

#[derive(Debug, Deserialize)]
pub struct Connection {
    pub id: String,
    pub target: String,
    pub branch: Option<String>,
    pub writable: bool,
    pub revision: u64,
    /// Grant expiration in Unix seconds.
    pub expires: u64,
}

#[derive(Debug, Deserialize)]
pub struct Reply {
    pub revision: u64,
    pub remaining: u32,
    pub results: Vec<Statement>,
}

#[derive(Debug)]
pub enum Error {
    Token,
    Http(u16),
    Transport(reqwest::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Token => f.write_str("Missing or invalid PGArbor SQL token"),
            Self::Http(status) => write!(f, "PGArbor SQL HTTP {status}"),
            Self::Transport(e) => write!(f, "PGArbor SQL request failed: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self { Self::Transport(e) }
}

/// One statement with text parameters, or a static SQL batch when params is None.
#[derive(Serialize)]
pub struct Query<'a> {
    pub branch: &'a str,
    pub sql: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<&'a [Option<&'a str>]>,
}

#[derive(Serialize)]
struct Request<'a> {
    #[serde(flatten)]
    query: Query<'a>,
    save: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<u64>,
}

impl Client {
    pub fn new(token: String) -> Result<Self, Error> {
        if !token.strip_prefix("pgas_").is_some_and(|v| v.len()==64 &&
            v.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())) {
            return Err(Error::Token);
        }
        Self::build(move || Ok(token.clone()))
    }

    /// Fetch an audience-specific Vercel identity for each request.
    pub fn vercel<F>(audience: String, provider: F) -> Result<Self, Error>
    where F: Fn(&str) -> Option<String> + Send + Sync + 'static {
        let id = audience.strip_prefix(ENDPOINT).and_then(|s| s.strip_prefix('/')).ok_or(Error::Token)?;
        if id.len() != 36 || !id.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit() && !c.is_ascii_uppercase(),
        }) {
            return Err(Error::Token);
        }
        Self::build(move || {
            let token = provider(&audience).ok_or(Error::Token)?;
            if token.len() > 16377 { return Err(Error::Token); }
            let mut parts = token.split('.');
            let mut segment = || parts.next().filter(|s| !s.is_empty() && s.bytes().all(|c|
                c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))).ok_or(Error::Token);
            segment()?;
            let payload = URL_SAFE_NO_PAD.decode(segment()?).map_err(|_| Error::Token)?;
            segment()?;
            let claims: serde_json::Value = serde_json::from_slice(&payload).map_err(|_| Error::Token)?;
            if parts.next().is_some() || claims.get("aud").and_then(|v| v.as_str()) != Some(audience.as_str()) {
                return Err(Error::Token);
            }
            Ok(token)
        })
    }

    fn build(credential: impl Fn() -> Result<String, Error> + Send + Sync + 'static) -> Result<Self, Error> {
        let http = blocking::Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .build()?;
        Ok(Self { http, credential: Box::new(credential) })
    }

    pub fn from_env() -> Result<Self, Error> {
        Self::new(std::env::var("PGARBOR_SQL_TOKEN").map_err(|_| Error::Token)?)
    }

    /// Inspect the current grant without running SQL.
    pub fn connection(&self) -> Result<Connection, Error> {
        self.send(self.http.get(format!("{ENDPOINT}/connection")))
    }

    /// Execute on a disposable copy only if the revision still matches.
    pub fn query_at(&self, query: Query<'_>, revision: u64) -> Result<Reply, Error> {
        self.execute(query, Some(revision), false)
    }

    /// Execute on a disposable copy.
    pub fn query(&self, query: Query<'_>) -> Result<Reply, Error> {
        self.execute(query, None, false)
    }

    /// Persist changes only when the project's current revision matches.
    pub fn save(&self, query: Query<'_>, revision: u64) -> Result<Reply, Error> {
        self.execute(query, Some(revision), true)
    }

    fn execute(&self, query: Query<'_>, revision: Option<u64>, save: bool) -> Result<Reply, Error> {
        self.send(self.http.post(ENDPOINT).json(&Request { query, save, revision }))
    }

    fn send<T: serde::de::DeserializeOwned>(&self, request: blocking::RequestBuilder) -> Result<T, Error> {
        let response = request.bearer_auth((self.credential)()?).send()?;
        if response.status().as_u16() != 200 {
            return Err(Error::Http(response.status().as_u16()));
        }
        Ok(response.json()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vercel_credentials() -> Result<(), Error> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let audience = format!("{ENDPOINT}/12345678-1234-4321-8123-123456789abc");
        let calls = AtomicUsize::new(0);
        let client = Client::vercel(audience, move |aud| {
            let n = calls.fetch_add(1, Ordering::Relaxed);
            if n == 3 { return None; }
            let payload = serde_json::json!({"aud": if n == 2 { "other" } else { aud }});
            Some(format!("test.{}.{n}", URL_SAFE_NO_PAD.encode(payload.to_string())))
        })?;
        assert_ne!((client.credential)()?, (client.credential)()?);
        for _ in 0..2 {
            let query = Query { branch: "main", sql: "SELECT 1", params: None };
            assert!(matches!(client.save(query, 1), Err(Error::Token)));
        }
        Ok(())
    }

    #[test]
    fn grant_and_pinned_read() -> Result<(), Box<dyn std::error::Error>> {
        let grant: Connection = serde_json::from_str(r#"{"id":"fixture","target":"preview","branch":null,"revision":7,"expires":100,"writable":false}"#)?;
        assert!(grant.branch.is_none());
        let query = Query { branch: "main", sql: "SELECT 1", params: None };
        let body = serde_json::to_value(Request { query, save: false, revision: Some(grant.revision) })?;
        assert_eq!(body["revision"], 7);
        assert_eq!(body["save"], false);
        Ok(())
    }

    #[test]
    fn bound_save() -> Result<(), Error> {
        let client = Client::new(format!("pgas_{}", "a".repeat(64)))?;
        let request = client.http.post(ENDPOINT).json(&Request {
            query: Query { branch: "trial", sql: "SELECT $1,$2", params: Some(&[Some("a"), None]) },
            save: true,
            revision: Some(8),
        }).build()?;
        let bytes = request.body().and_then(|b| b.as_bytes()).unwrap_or_default();
        assert_eq!(bytes, br#"{"branch":"trial","sql":"SELECT $1,$2","params":["a",null],"save":true,"revision":8}"#);
        Ok(())
    }
}
