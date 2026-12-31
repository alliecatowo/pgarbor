// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Locale GUC parsing, validation, and storage (`lc_messages`, `lc_monetary`, `lc_numeric`,
//! `lc_time`).
//!
//! PostgreSQL 18.7 semantics: an empty string means use the operating system setting. Non-empty
//! values are trimmed and validated against NUL bytes, control characters, and excessive length.
//! GUC contexts (`lc_messages`: `Superuser`; `lc_monetary`, `lc_numeric`, `lc_time`: `User`) are
//! defined in `pgarbor::guc_table`.
use pgarbor_common::{PgError, Result, SqlState};

/// Maximum accepted byte length for a trimmed locale name.
pub const MAX_LOCALE_NAME_LEN: usize = 256;

/// Canonical names of the four locale GUCs managed by [`LocaleConfig`].
pub const LOCALE_GUC_NAMES: &[&str] = &[
    "lc_messages",
    "lc_monetary",
    "lc_numeric",
    "lc_time",
];

const DEFAULT_LOCALE: &str = "C.UTF-8";

/// Validated locale settings (`""` = operating system setting, matching PostgreSQL 18.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocaleConfig {
    /// `lc_messages` (context: `Superuser`).
    pub lc_messages: String,
    /// `lc_monetary` (context: `User`).
    pub lc_monetary: String,
    /// `lc_numeric` (context: `User`).
    pub lc_numeric: String,
    /// `lc_time` (context: `User`).
    pub lc_time: String,
}

impl Default for LocaleConfig {
    fn default() -> Self {
        Self {
            lc_messages: DEFAULT_LOCALE.to_owned(),
            lc_monetary: DEFAULT_LOCALE.to_owned(),
            lc_numeric: DEFAULT_LOCALE.to_owned(),
            lc_time: DEFAULT_LOCALE.to_owned(),
        }
    }
}

/// Validate one locale GUC value and return its canonical stored form.
///
/// Empty or whitespace-only input returns `""` (meaning use the operating system setting).
/// NUL bytes, control characters, and names longer than [`MAX_LOCALE_NAME_LEN`] bytes are
/// rejected with SQLSTATE `22023`.
pub fn validate_locale_name(param: &str, raw: &str) -> Result<String> {
    if raw.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid value for parameter \"{param}\": contains control character"),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > MAX_LOCALE_NAME_LEN {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!(
                "invalid value for parameter \"{param}\": locale name exceeds {MAX_LOCALE_NAME_LEN} bytes"
            ),
        ));
    }
    Ok(trimmed.to_owned())
}

impl LocaleConfig {
    /// Parse and validate one locale GUC using its canonical definition in `pgarbor::guc_def`.
    pub fn parse_param(name: &str, raw: &str) -> Result<String> {
        let canonical = match name.to_ascii_lowercase().as_str() {
            "lc_messages" => "lc_messages",
            "lc_monetary" => "lc_monetary",
            "lc_numeric" => "lc_numeric",
            "lc_time" => "lc_time",
            _ => {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("unrecognized locale parameter \"{name}\""),
                ));
            }
        };
        if pgarbor::guc_def::find_def(canonical).is_none() {
            return Err(PgError::internal(format!(
                "missing GUC definition for \"{canonical}\""
            )));
        }
        validate_locale_name(canonical, raw)
    }

    /// Build a [`LocaleConfig`] from `(name, value)` pairs; later duplicates win.
    pub fn from_settings<'a>(
        settings: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self> {
        let mut cfg = Self::default();
        for (name, value) in settings {
            match name.to_ascii_lowercase().as_str() {
                "lc_messages" => cfg.lc_messages = Self::parse_param(name, value)?,
                "lc_monetary" => cfg.lc_monetary = Self::parse_param(name, value)?,
                "lc_numeric" => cfg.lc_numeric = Self::parse_param(name, value)?,
                "lc_time" => cfg.lc_time = Self::parse_param(name, value)?,
                _ => {}
            }
        }
        Ok(cfg)
    }

    /// Overlay live server settings onto `base`. Malformed runtime values preserve `base`.
    pub fn resolve(base: &Self, read_setting: impl Fn(&str) -> Option<String>) -> Self {
        let mut out = base.clone();
        if let Some(raw) = read_setting("lc_messages")
            && let Ok(v) = Self::parse_param("lc_messages", &raw)
        {
            out.lc_messages = v;
        }
        if let Some(raw) = read_setting("lc_monetary")
            && let Ok(v) = Self::parse_param("lc_monetary", &raw)
        {
            out.lc_monetary = v;
        }
        if let Some(raw) = read_setting("lc_numeric")
            && let Ok(v) = Self::parse_param("lc_numeric", &raw)
        {
            out.lc_numeric = v;
        }
        if let Some(raw) = read_setting("lc_time")
            && let Ok(v) = Self::parse_param("lc_time", &raw)
        {
            out.lc_time = v;
        }
        out
    }

    /// Return the configured value for one locale GUC by name (case-insensitive).
    pub fn get(&self, name: &str) -> Option<&str> {
        match name.to_ascii_lowercase().as_str() {
            "lc_messages" => Some(&self.lc_messages),
            "lc_monetary" => Some(&self.lc_monetary),
            "lc_numeric" => Some(&self.lc_numeric),
            "lc_time" => Some(&self.lc_time),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_matches_boot_val_and_contexts_match_pg18() {
        let cfg = LocaleConfig::default();
        for name in LOCALE_GUC_NAMES {
            let def = pgarbor::guc_def::find_def(name).expect("locale GUC def");
            assert_eq!(cfg.get(name), Some(def.boot_val), "{name}");
            let expected_ctx = if *name == "lc_messages" {
                pgarbor::guc_def::GucContext::Superuser
            } else {
                pgarbor::guc_def::GucContext::User
            };
            assert_eq!(def.context, expected_ctx, "{name}");
        }
    }

    #[test]
    fn trims_accepts_empty_os_setting_and_rejects_invalid_values() {
        let cfg = LocaleConfig::from_settings([
            ("lc_messages", ""),
            ("lc_monetary", "  en_US.UTF-8  "),
            ("lc_numeric", "   "),
            ("lc_time", "POSIX"),
            ("lc_time", "C"),
            ("unrelated_guc", "ignored"),
        ])
        .expect("valid locale settings");
        assert_eq!(cfg.lc_messages, "");
        assert_eq!(cfg.lc_monetary, "en_US.UTF-8");
        assert_eq!(cfg.lc_numeric, "");
        assert_eq!(cfg.lc_time, "C");

        let exact_max = "a".repeat(MAX_LOCALE_NAME_LEN);
        assert_eq!(
            LocaleConfig::parse_param("lc_time", &exact_max).expect("exact max"),
            exact_max
        );

        let too_long = "a".repeat(MAX_LOCALE_NAME_LEN + 1);
        for (name, bad) in [
            ("lc_messages", "en_US\0UTF-8"),
            ("lc_monetary", "en_US\n"),
            ("lc_numeric", "\ten_US.UTF-8"),
            ("lc_time", "en_US\x1b[31m"),
            ("lc_time", too_long.as_str()),
            ("lc_collate", "C"),
        ] {
            let err = LocaleConfig::parse_param(name, bad).expect_err("must reject");
            assert_eq!(err.sqlstate.code(), "22023", "{name}={bad:?}: {err:?}");
        }
    }

    #[test]
    fn resolve_overlays_live_settings_and_preserves_base_on_invalid() {
        let base = LocaleConfig::default();
        let resolved = LocaleConfig::resolve(&base, |name| match name {
            "lc_messages" => Some("  fr_FR.UTF-8 ".into()),
            "lc_monetary" => Some("bad\0val".into()),
            "lc_numeric" => Some("".into()),
            _ => None,
        });
        assert_eq!(resolved.lc_messages, "fr_FR.UTF-8");
        assert_eq!(resolved.lc_monetary, "C.UTF-8");
        assert_eq!(resolved.lc_numeric, "");
        assert_eq!(resolved.lc_time, "C.UTF-8");
    }
}
