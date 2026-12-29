//! COPY option parsing and validation (`ProcessCopyOptions` in PG `copy.c`).
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::text::encoding::{encoding_id, name_of};

use super::{ColumnSet, Header, ResolvedOptions};
use crate::diag;
use crate::extra_stmt::{CopyArg, CopyOptionAst};
use crate::ir::stmt::CopyLogVerbosity;
use crate::ir::CopyFormat;

fn invalid_value(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg)
}

fn syntax_error(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::SYNTAX_ERROR, msg)
}

pub(super) fn not_supported(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg)
}

/// `ENCODING` value: the canonical name of an encoding.
fn canonical_encoding(name: &str) -> Result<String> {
    let encoding = encoding_id(name).ok_or_else(|| invalid_value("argument to option \"encoding\" must be a valid encoding name"))?;
    Ok(name_of(encoding).to_string())
}

impl CopyOptionAst {
    /// `defGetString`.
    fn string(&self) -> Result<String> {
        match &self.arg {
            None => Err(syntax_error(format!("{} requires a parameter", self.name))),
            Some(CopyArg::Text(s) | CopyArg::Number(s)) => Ok(s.clone()),
            Some(CopyArg::Star) => Ok("*".to_string()),
            Some(CopyArg::List(items)) => Ok(items.join(".")),
        }
    }

    /// The Boolean spellings of `defGetBoolean`; `None` for anything else.
    fn as_bool(&self) -> Option<bool> {
        match &self.arg {
            None => Some(true),
            Some(CopyArg::Number(n)) => match n.as_str() {
                "0" => Some(false),
                "1" => Some(true),
                _ => None,
            },
            Some(CopyArg::Text(s)) => match s.to_ascii_lowercase().as_str() {
                "true" | "on" => Some(true),
                "false" | "off" => Some(false),
                _ => None,
            },
            Some(CopyArg::Star | CopyArg::List(_)) => None,
        }
    }

    fn boolean(&self) -> Result<bool> {
        self.as_bool().ok_or_else(|| syntax_error(format!("{} requires a Boolean value", self.name)))
    }

    /// `defGetCopyHeaderChoice`.
    fn header(&self, is_from: bool) -> Result<Header> {
        if let Some(on) = self.as_bool() {
            return Ok(if on { Header::Yes } else { Header::No });
        }
        match &self.arg {
            Some(CopyArg::Text(s)) if s.eq_ignore_ascii_case("match") => {
                if is_from {
                    Ok(Header::Match)
                } else {
                    Err(not_supported("cannot use \"match\" with HEADER in COPY TO"))
                }
            }
            _ => Err(syntax_error(format!("{} requires a Boolean value or \"match\"", self.name))),
        }
    }

    fn convert_columns(&self) -> Result<ColumnSet> {
        match &self.arg {
            None => Ok(ColumnSet::Names(Vec::new())),
            Some(CopyArg::List(names)) => Ok(ColumnSet::Names(names.clone())),
            _ => Err(diag::with_position(
                invalid_value(format!("argument to option \"{}\" must be a list of column names", self.name)),
                self.pos,
            )),
        }
    }

    fn columns(&self) -> Result<ColumnSet> {
        match &self.arg {
            Some(CopyArg::Star) => Ok(ColumnSet::All),
            Some(CopyArg::List(names)) => Ok(ColumnSet::Names(names.clone())),
            _ => {
                let msg = format!("argument to option \"{}\" must be a list of column names", self.name);
                Err(diag::with_position(invalid_value(msg), self.pos))
            }
        }
    }

    /// `defGetCopyOnErrorChoice`: is it IGNORE?
    fn on_error(&self, is_from: bool) -> Result<bool> {
        if !is_from {
            return Err(diag::with_position(invalid_value("COPY ON_ERROR cannot be used with COPY TO"), self.pos));
        }
        if self.arg.is_none() {
            return Ok(false);
        }
        let value = self.string()?;
        match value.to_ascii_lowercase().as_str() {
            "stop" => Ok(false),
            "ignore" => Ok(true),
            _ => Err(diag::with_position(invalid_value(format!("COPY ON_ERROR \"{value}\" not recognized")), self.pos)),
        }
    }

    /// `defGetCopyLogVerbosityChoice`.
    fn log_verbosity(&self) -> Result<CopyLogVerbosity> {
        if self.arg.is_none() {
            return Ok(CopyLogVerbosity::Default);
        }
        let value = self.string()?;
        match value.to_ascii_lowercase().as_str() {
            "silent" => Ok(CopyLogVerbosity::Silent),
            "default" => Ok(CopyLogVerbosity::Default),
            "verbose" => Ok(CopyLogVerbosity::Verbose),
            _ => Err(diag::with_position(invalid_value(format!("COPY LOG_VERBOSITY \"{value}\" not recognized")), self.pos)),
        }
    }

    /// `defGetCopyRejectLimitOption`.
    fn reject_limit(&self) -> Result<i64> {
        let text = match &self.arg {
            Some(CopyArg::Text(s) | CopyArg::Number(s)) => s,
            _ => return Err(syntax_error(format!("{} requires a numeric value", self.name))),
        };
        let limit: i64 = pgarbor_types::scalar::int::parse_int8(text)?;
        if limit <= 0 {
            return Err(invalid_value(format!("REJECT_LIMIT ({limit}) must be greater than zero")));
        }
        Ok(limit)
    }
}

/// Store the value of an option that may be given once.
fn set_once<T>(slot: &mut Option<T>, value: Result<T>, opt: &CopyOptionAst) -> Result<()> {
    if slot.is_some() {
        return Err(diag::syntax("conflicting or redundant options", opt.pos));
    }
    *slot = Some(value?);
    Ok(())
}

/// `ProcessCopyOptions`: the options one by one, the defaults, then the checks between options in the same
/// order as PG 18.6 `copy.c`.
pub(super) fn resolve_options(options: &[CopyOptionAst], is_from: bool) -> Result<ResolvedOptions> {
    let mut format: Option<CopyFormat> = None;
    let mut freeze: Option<bool> = None;
    let mut delim: Option<String> = None;
    let mut null_print: Option<String> = None;
    let mut default_print: Option<String> = None;
    let mut header: Option<Header> = None;
    let mut quote: Option<String> = None;
    let mut escape: Option<String> = None;
    let mut force_quote: Option<ColumnSet> = None;
    let mut force_not_null: Option<ColumnSet> = None;
    let mut force_null: Option<ColumnSet> = None;
    let mut convert_selectively: Option<ColumnSet> = None;
    let mut encoding: Option<String> = None;
    let mut on_error: Option<bool> = None;
    let mut log_verbosity: Option<CopyLogVerbosity> = None;
    let mut reject_limit: Option<i64> = None;

    for opt in options {
        match opt.name.as_str() {
            "format" => {
                let value = opt.string().and_then(|f| match f.as_str() {
                    "text" => Ok(CopyFormat::Text),
                    "csv" => Ok(CopyFormat::Csv),
                    "binary" => Ok(CopyFormat::Binary),
                    _ => Err(diag::with_position(invalid_value(format!("COPY format \"{f}\" not recognized")), opt.pos)),
                });
                set_once(&mut format, value, opt)?;
            }
            "freeze" => set_once(&mut freeze, opt.boolean(), opt)?,
            "delimiter" => set_once(&mut delim, opt.string(), opt)?,
            "null" => set_once(&mut null_print, opt.string(), opt)?,
            "default" => set_once(&mut default_print, opt.string(), opt)?,
            "header" => set_once(&mut header, opt.header(is_from), opt)?,
            "quote" => set_once(&mut quote, opt.string(), opt)?,
            "escape" => set_once(&mut escape, opt.string(), opt)?,
            "force_quote" => set_once(&mut force_quote, opt.columns(), opt)?,
            "force_not_null" => set_once(&mut force_not_null, opt.columns(), opt)?,
            "force_null" => set_once(&mut force_null, opt.columns(), opt)?,
            // `convert_selectively` takes a list that may be empty or omitted (PG `copy.c`).
            "convert_selectively" => set_once(&mut convert_selectively, opt.convert_columns(), opt)?,
            "encoding" => {
                let value = opt.string().and_then(|name| {
                    canonical_encoding(&name).map_err(|e| diag::with_position(e, opt.pos))
                });
                set_once(&mut encoding, value, opt)?;
            }
            "on_error" => set_once(&mut on_error, opt.on_error(is_from), opt)?,
            "log_verbosity" => set_once(&mut log_verbosity, opt.log_verbosity(), opt)?,
            "reject_limit" => set_once(&mut reject_limit, opt.reject_limit(), opt)?,
            other => return Err(diag::syntax(format!("option \"{other}\" not recognized"), opt.pos)),
        }
    }

    let format = format.unwrap_or(CopyFormat::Text);
    let csv = format == CopyFormat::Csv;
    let binary = format == CopyFormat::Binary;
    let header = header.unwrap_or(Header::No);
    let freeze = freeze.unwrap_or(false);
    let on_error_ignore = on_error.unwrap_or(false);

    // Incompatible with BINARY (checked before the defaults are inserted).
    if binary {
        for (given, name) in [(&delim, "DELIMITER"), (&null_print, "NULL"), (&default_print, "DEFAULT")] {
            if given.is_some() {
                return Err(syntax_error(format!("cannot specify {name} in BINARY mode")));
            }
        }
    }

    // Defaults for omitted options.
    let delimiter = delim.unwrap_or_else(|| if csv { ",".to_string() } else { "\t".to_string() });
    let null_string = null_print.unwrap_or_else(|| if csv { String::new() } else { "\\N".to_string() });
    let quote_eff: String = quote.clone().unwrap_or_else(|| "\"".to_string());
    let escape_eff: String = escape.clone().unwrap_or_else(|| quote_eff.clone());

    // Single-byte delimiter; no line terminators; no characters that are unsafe in text mode.
    if delimiter.len() != 1 {
        return Err(not_supported("COPY delimiter must be a single one-byte character"));
    }
    if delimiter.contains(['\r', '\n']) {
        return Err(invalid_value("COPY delimiter cannot be newline or carriage return"));
    }
    if null_string.contains(['\r', '\n']) {
        return Err(invalid_value("COPY null representation cannot use newline or carriage return"));
    }
    if default_print.as_ref().is_some_and(|d| d.contains(['\r', '\n'])) {
        return Err(invalid_value("COPY default representation cannot use newline or carriage return"));
    }
    let delim_char: char = delimiter.chars().next().unwrap_or('\t');
    if !csv && "\\.abcdefghijklmnopqrstuvwxyz0123456789".contains(delim_char) {
        return Err(invalid_value(format!("COPY delimiter cannot be \"{delimiter}\"")));
    }

    // HEADER: BINARY mode rejects a true header; QUOTE and ESCAPE need CSV mode and one byte.
    if binary && header != Header::No {
        return Err(not_supported("cannot specify HEADER in BINARY mode"));
    }
    if !csv && quote.is_some() {
        return Err(not_supported("COPY QUOTE requires CSV mode"));
    }
    if csv && quote_eff.len() != 1 {
        return Err(not_supported("COPY quote must be a single one-byte character"));
    }
    if csv && delimiter.as_bytes().first() == quote_eff.as_bytes().first() {
        return Err(invalid_value("COPY delimiter and quote must be different"));
    }
    if !csv && escape.is_some() {
        return Err(not_supported("COPY ESCAPE requires CSV mode"));
    }
    if csv && escape_eff.len() != 1 {
        return Err(not_supported("COPY escape must be a single one-byte character"));
    }

    // FORCE_* lists.
    if !csv && force_quote.is_some() {
        return Err(not_supported("COPY FORCE_QUOTE requires CSV mode"));
    }
    if force_quote.is_some() && is_from {
        return Err(not_supported("COPY FORCE_QUOTE cannot be used with COPY FROM"));
    }
    for (given, name) in [(&force_not_null, "FORCE_NOT_NULL"), (&force_null, "FORCE_NULL")] {
        if !csv && given.is_some() {
            return Err(not_supported(format!("COPY {name} requires CSV mode")));
        }
        if given.is_some() && !is_from {
            return Err(invalid_value(format!("COPY {name} cannot be used with COPY TO")));
        }
    }

    // The delimiter and the CSV quote must not appear in the NULL string.
    let quote_char = quote_eff.chars().next().unwrap_or('"');
    if null_string.contains(delim_char) {
        return Err(invalid_value("COPY delimiter character must not appear in the NULL specification"));
    }
    if csv && null_string.contains(quote_char) {
        return Err(invalid_value("CSV quote character must not appear in the NULL specification"));
    }

    if freeze && !is_from {
        return Err(invalid_value("COPY FREEZE cannot be used with COPY TO"));
    }

    if let Some(default) = &default_print {
        if !is_from {
            return Err(not_supported("COPY DEFAULT cannot be used with COPY TO"));
        }
        if default.contains(delim_char) {
            return Err(not_supported("COPY delimiter character must not appear in the DEFAULT specification"));
        }
        if csv && default.contains(quote_char) {
            return Err(not_supported("CSV quote character must not appear in the DEFAULT specification"));
        }
        if *default == null_string {
            return Err(not_supported("NULL specification and DEFAULT specification cannot be the same"));
        }
    }

    if binary && on_error_ignore {
        return Err(syntax_error("only ON_ERROR STOP is allowed in BINARY mode"));
    }
    if reject_limit.is_some() && !on_error_ignore {
        return Err(invalid_value("COPY REJECT_LIMIT requires ON_ERROR to be set to IGNORE"));
    }

    Ok(ResolvedOptions {
        format,
        delimiter: delim_char,
        null_string,
        default_string: default_print,
        header,
        quote: quote_char,
        escape: escape_eff.chars().next().unwrap_or('"'),
        encoding,
        freeze,
        force_quote,
        force_not_null,
        force_null,
        convert_selectively,
        on_error_ignore,
        log_verbosity: log_verbosity.unwrap_or(CopyLogVerbosity::Default),
        reject_limit,
    })
}
