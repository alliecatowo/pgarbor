// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! TCP keepalive GUC parsing, validation, and socket hook (`tcp_keepalives_idle`,
//! `tcp_keepalives_interval`, `tcp_keepalives_count`).
//!
//! PostgreSQL 18.7 semantics: `0` means use the operating system default; negative values are
//! rejected with `22023`. Time parameters (`idle`, `interval`) accept PG duration units via
//! [`pgarbor::guc_value::parse_int`].
//!
//! **OS socket option note (Wave 92 safe-wrapper candidate):**
//! Stable Rust `std::net::TcpStream` does not expose a safe setter for `TCP_KEEPIDLE` /
//! `TCP_KEEPALIVE`, `TCP_KEEPINTVL`, or `TCP_KEEPCNT`, and this crate's dependency list and the
//! workspace `unsafe_sites` ratchet (`214`) forbid adding either a new dependency (`socket2`) or a
//! new `unsafe` `libc::setsockopt` block. This module therefore parses, validates, stores, and
//! plumbs the three GUCs cleanly (including live `SIGHUP` / `ALTER SYSTEM` updates) while
//! [`apply_to_stream`] remains an explicit no-op until a safe wrapper is approved in a future wave.
use std::net::TcpStream;

use pgarbor_common::{PgError, Result, SqlState};

/// Whether [`apply_to_stream`] currently programs OS-level TCP keepalive socket options.
///
/// False until a safe wrapper (e.g. `socket2` or an approved `unsafe` helper) is added.
pub const OS_KEEPALIVE_SUPPORTED: bool = false;

/// Parsed TCP keepalive settings (`0` = OS default for every field).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpKeepaliveConfig {
    /// `tcp_keepalives_idle` in seconds (`0` = OS default).
    pub idle_secs: u32,
    /// `tcp_keepalives_interval` in seconds (`0` = OS default).
    pub interval_secs: u32,
    /// `tcp_keepalives_count` retransmit count (`0` = OS default).
    pub count: u32,
}

impl TcpKeepaliveConfig {
    /// True when all three parameters use OS defaults (`0`).
    pub fn is_default(&self) -> bool {
        self.idle_secs == 0 && self.interval_secs == 0 && self.count == 0
    }

    /// Parse and validate one TCP keepalive parameter using PostgreSQL 18.7 GUC rules.
    pub fn parse_param(name: &str, raw: &str) -> Result<u32> {
        let canonical = match name.to_ascii_lowercase().as_str() {
            "tcp_keepalives_idle" => "tcp_keepalives_idle",
            "tcp_keepalives_interval" => "tcp_keepalives_interval",
            "tcp_keepalives_count" => "tcp_keepalives_count",
            _ => {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("unrecognized TCP keepalive parameter \"{name}\""),
                ));
            }
        };
        let def = pgarbor::guc_def::find_def(canonical)
            .ok_or_else(|| PgError::internal(format!("missing GUC definition for \"{canonical}\"")))?;
        let parsed = pgarbor::guc_value::parse_int(def, raw)?;
        u32::try_from(parsed).map_err(|_| {
            PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for parameter \"{canonical}\": \"{raw}\""),
            )
        })
    }

    /// Build a [`TcpKeepaliveConfig`] from `(name, value)` pairs; later duplicates win.
    pub fn from_settings<'a>(settings: impl IntoIterator<Item = (&'a str, &'a str)>) -> Result<Self> {
        let mut cfg = Self::default();
        for (name, value) in settings {
            match name.to_ascii_lowercase().as_str() {
                "tcp_keepalives_idle" => cfg.idle_secs = Self::parse_param(name, value)?,
                "tcp_keepalives_interval" => cfg.interval_secs = Self::parse_param(name, value)?,
                "tcp_keepalives_count" => cfg.count = Self::parse_param(name, value)?,
                _ => {}
            }
        }
        Ok(cfg)
    }

    /// Overlay any live server settings (from `postgresql.conf`, `postgresql.auto.conf`, or `-c`)
    /// onto `base`. Malformed runtime values preserve `base`'s field value.
    pub fn resolve(base: &Self, read_setting: impl Fn(&str) -> Option<String>) -> Self {
        let mut out = *base;
        if let Some(raw) = read_setting("tcp_keepalives_idle")
            && let Ok(v) = Self::parse_param("tcp_keepalives_idle", &raw)
        {
            out.idle_secs = v;
        }
        if let Some(raw) = read_setting("tcp_keepalives_interval")
            && let Ok(v) = Self::parse_param("tcp_keepalives_interval", &raw)
        {
            out.interval_secs = v;
        }
        if let Some(raw) = read_setting("tcp_keepalives_count")
            && let Ok(v) = Self::parse_param("tcp_keepalives_count", &raw)
        {
            out.count = v;
        }
        out
    }

    /// Apply configured keepalive parameters to an accepted TCP socket.
    ///
    /// Currently a documented no-op because stable `std::net::TcpStream` provides no safe setter
    /// for `TCP_KEEPIDLE`/`TCP_KEEPALIVE`, `TCP_KEEPINTVL`, or `TCP_KEEPCNT` without adding a new
    /// dependency (`socket2`) or an `unsafe` `libc::setsockopt` block (blocked by the workspace
    /// `unsafe_sites = 214` ratchet). See [`OS_KEEPALIVE_SUPPORTED`].
    pub fn apply_to_stream(&self, _stream: &TcpStream) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_units_and_rejects_invalid_values() {
        let cfg = TcpKeepaliveConfig::from_settings([
            ("tcp_keepalives_idle", "0"),
            ("tcp_keepalives_interval", "0"),
            ("tcp_keepalives_count", "0"),
        ])
        .expect("defaults");
        assert!(cfg.is_default());
        assert!(!OS_KEEPALIVE_SUPPORTED);

        let cfg = TcpKeepaliveConfig::from_settings([
            ("tcp_keepalives_idle", "2min"),
            ("tcp_keepalives_interval", "15s"),
            ("tcp_keepalives_count", "6"),
            ("tcp_keepalives_count", "9"),
            ("unrelated_guc", "ignored"),
        ])
        .expect("valid values");
        assert!(!cfg.is_default());
        assert_eq!(cfg.idle_secs, 120);
        assert_eq!(cfg.interval_secs, 15);
        assert_eq!(cfg.count, 9);

        for (name, bad) in [
            ("tcp_keepalives_idle", "-1"),
            ("tcp_keepalives_interval", "-5s"),
            ("tcp_keepalives_count", "-2"),
            ("tcp_keepalives_count", "2147483648"),
            ("tcp_keepalives_idle", "not-a-duration"),
        ] {
            let err = TcpKeepaliveConfig::parse_param(name, bad).expect_err("must reject");
            assert_eq!(err.sqlstate.code(), "22023", "{name}={bad}: {err:?}");
        }
    }

    #[test]
    fn resolve_overlays_live_settings_and_apply_is_safe_noop() {
        let base = TcpKeepaliveConfig { idle_secs: 60, interval_secs: 10, count: 5 };
        let resolved = TcpKeepaliveConfig::resolve(&base, |name| match name {
            "tcp_keepalives_idle" => Some("30s".into()),
            "tcp_keepalives_interval" => Some("-1".into()),
            "tcp_keepalives_count" => Some("0".into()),
            _ => None,
        });
        assert_eq!(resolved, TcpKeepaliveConfig { idle_secs: 30, interval_secs: 10, count: 0 });

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let client = TcpStream::connect(addr).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        resolved.apply_to_stream(&server).expect("apply noop");
        drop(client);
    }
}
