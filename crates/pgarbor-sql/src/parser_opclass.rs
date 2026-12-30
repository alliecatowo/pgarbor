//! Operator class option list parsing and GiST option validation for `CREATE INDEX` keys.

use pgarbor_common::{PgError, Result, SqlState};
use sqlparser::tokenizer::{Token, TokenWithSpan};

use crate::diag;
use crate::source::SourceMap;
use crate::syntax_error;

/// Whether `name_upper` (uppercase bare word) is one of the 6 PG 18.7 GiST extension operator
/// classes that accept an options parameter list.
pub(crate) fn is_gist_ext_opclass(name_upper: &str) -> bool {
    matches!(
        name_upper,
        "GIST__INT_OPS"
            | "GIST__INTBIG_OPS"
            | "GIST_TRGM_OPS"
            | "GIST_LTREE_OPS"
            | "GIST__LTREE_OPS"
            | "GIST_HSTORE_OPS"
    )
}

/// The `name = value` list of an operator class (`sig` holds the token indexes between the parentheses),
/// as `(name, value)` pairs. The catalog checks names and values against the class.
pub(crate) fn opclass_option_list(toks: &[TokenWithSpan], sig: &[usize], src: &SourceMap) -> Result<Vec<(String, String)>> {
    let bad = |m: usize| match sig.get(m) {
        Some(&i) => syntax_error::token_problem(&toks[i], src),
        None => diag::syntax_error_near(")", None),
    };
    let token = |m: usize| sig.get(m).map(|&i| &toks[i].token);
    let mut out = Vec::new();
    let mut m = 0;
    while m < sig.len() {
        let name = match token(m) {
            Some(Token::Word(w)) if w.quote_style.is_none() => w.value.to_ascii_lowercase(),
            Some(Token::Word(w)) => w.value.clone(),
            _ => return Err(bad(m)),
        };
        m += 1;
        let mut value = String::from("true");
        if matches!(token(m), Some(Token::Eq)) {
            m += 1;
            value.clear();
            if matches!(token(m), Some(Token::Minus)) {
                value.push('-');
                m += 1;
            }
            match token(m) {
                Some(Token::Number(n, _)) => value.push_str(n),
                Some(Token::SingleQuotedString(v)) => value.push_str(v),
                Some(Token::Word(w)) => value.push_str(&w.value),
                _ => return Err(bad(m)),
            }
            m += 1;
        }
        out.push((name, value));
        if m < sig.len() {
            if !matches!(token(m), Some(Token::Comma)) {
                return Err(bad(m));
            }
            m += 1;
        }
    }
    Ok(out)
}

/// The `name = value` list of a GiST `tsvector_ops` class (`sig` holds the token indexes between the
/// parentheses): only `siglen`, an integer in 1..=2024.
pub(crate) fn validate_tsvector_gist_options(toks: &[TokenWithSpan], sig: &[usize], src: &SourceMap) -> Result<Vec<(String, String)>> {
    let bad = |m: usize| match sig.get(m) {
        Some(&i) => syntax_error::token_problem(&toks[i], src),
        None => diag::syntax_error_near(")", None),
    };
    let mut m = 0;
    let mut given = false;
    let mut out = Vec::new();
    while m < sig.len() {
        let key = match &toks[sig[m]].token {
            Token::Word(w) => w.value.clone(),
            _ => return Err(bad(m)),
        };
        if !matches!(sig.get(m + 1).map(|&i| &toks[i].token), Some(Token::Eq)) {
            return Err(bad(m + 1));
        }
        m += 2;
        let mut text = String::new();
        if matches!(sig.get(m).map(|&i| &toks[i].token), Some(Token::Minus)) {
            text.push('-');
            m += 1;
        }
        match sig.get(m).map(|&i| &toks[i].token) {
            Some(Token::Number(n, _)) => text.push_str(n),
            Some(Token::SingleQuotedString(v)) => text.push_str(v),
            Some(Token::Word(w)) => text.push_str(&w.value),
            _ => return Err(bad(m)),
        }
        m += 1;
        if key.eq_ignore_ascii_case("siglen") {
            if std::mem::replace(&mut given, true) {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "parameter \"siglen\" specified more than once",
                ));
            }
            let Ok(v) = text.trim().parse::<i64>() else {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("invalid value for integer option \"siglen\": {text}"),
                ));
            };
            if !(1..=2024).contains(&v) {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("value {text} out of bounds for option \"siglen\""),
                )
                .with_detail("Valid values are between \"1\" and \"2024\"."));
            }
            out.push(("siglen".to_string(), text.trim().to_string()));
        } else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("unrecognized parameter \"{key}\""),
            ));
        }
        if m < sig.len() {
            if !matches!(toks[sig[m]].token, Token::Comma) {
                return Err(bad(m));
            }
            m += 1;
        }
    }
    Ok(out)
}

/// Validate the option list of one of the 6 GiST extension operator classes against PG 18.7 bounds.
pub(crate) fn validate_gist_ext_options(
    opclass_upper: &str,
    toks: &[TokenWithSpan],
    sig: &[usize],
    src: &SourceMap,
) -> Result<Vec<(String, String)>> {
    let raw = opclass_option_list(toks, sig, src)?;
    let (param, min, max) = match opclass_upper {
        "GIST__INT_OPS" => ("numranges", 1i64, 252i64),
        "GIST_LTREE_OPS" => ("siglen", 4i64, 2024i64),
        "GIST__INTBIG_OPS" | "GIST_TRGM_OPS" | "GIST__LTREE_OPS" | "GIST_HSTORE_OPS" => {
            ("siglen", 1i64, 2024i64)
        }
        _ => return Ok(raw),
    };
    let mut given = false;
    let mut out = Vec::with_capacity(raw.len());
    for (name, value) in raw {
        if name != param {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("unrecognized parameter \"{name}\""),
            ));
        }
        if std::mem::replace(&mut given, true) {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("parameter \"{name}\" specified more than once"),
            ));
        }
        let trimmed = value.trim();
        let Ok(v) = trimmed.parse::<i64>() else {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("invalid value for integer option \"{name}\": {value}"),
            ));
        };
        if !(min..=max).contains(&v) {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("value {value} out of bounds for option \"{name}\""),
            )
            .with_detail(format!("Valid values are between \"{min}\" and \"{max}\".")));
        }
        if opclass_upper == "GIST_LTREE_OPS" && v % 4 != 0 {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "siglen value must be a multiple of 4",
            ));
        }
        out.push((name, trimmed.to_string()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use crate::parser::{parse, IndexOpclassOpts};

    #[test]
    fn gist_extension_opclass_options_parse_and_record() {
        for (opclass, opt, val) in [
            ("gist_trgm_ops", "siglen", "64"),
            ("gist_hstore_ops", "siglen", "128"),
            ("gist_ltree_ops", "siglen", "64"),
            ("gist__ltree_ops", "siglen", "64"),
            ("gist__intbig_ops", "siglen", "2024"),
            ("gist__int_ops", "numranges", "16"),
        ] {
            let sql = format!("CREATE INDEX i ON d USING GIST (c {opclass} ({opt} = {val}))");
            let stmts = parse(&sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            assert_eq!(
                stmts[0].index_opclass_opts,
                vec![IndexOpclassOpts { key: 0, options: vec![(opt.to_string(), val.to_string())] }],
                "{sql}"
            );
        }
    }

    #[test]
    fn gist_extension_opclass_options_reject_invalid() {
        let err = |sql: &str| parse(sql).err().unwrap_or_else(|| panic!("expected error: {sql}"));

        let e = err("CREATE INDEX i ON d USING GIST (c gist_trgm_ops (siglen = 0))");
        assert_eq!(e.sqlstate.code(), "22023");
        assert_eq!(e.message, "value 0 out of bounds for option \"siglen\"");
        assert_eq!(e.detail.as_deref(), Some("Valid values are between \"1\" and \"2024\"."));

        let e = err("CREATE INDEX i ON d USING GIST (c gist_trgm_ops (siglen = 2025))");
        assert_eq!(e.sqlstate.code(), "22023");
        assert_eq!(e.message, "value 2025 out of bounds for option \"siglen\"");
        assert_eq!(e.detail.as_deref(), Some("Valid values are between \"1\" and \"2024\"."));

        let e = err("CREATE INDEX i ON d USING GIST (c gist__int_ops (numranges = 253))");
        assert_eq!(e.sqlstate.code(), "22023");
        assert_eq!(e.message, "value 253 out of bounds for option \"numranges\"");
        assert_eq!(e.detail.as_deref(), Some("Valid values are between \"1\" and \"252\"."));

        let e = err("CREATE INDEX i ON d USING GIST (c gist_hstore_ops (siglen = 'abc'))");
        assert_eq!(e.sqlstate.code(), "22023");
        assert_eq!(e.message, "invalid value for integer option \"siglen\": abc");

        let e = err("CREATE INDEX i ON d USING GIST (c gist_ltree_ops (foo = 1))");
        assert_eq!(e.sqlstate.code(), "22023");
        assert_eq!(e.message, "unrecognized parameter \"foo\"");

        let e = err("CREATE INDEX i ON d USING GIST (c gist__intbig_ops (siglen = 8, siglen = 16))");
        assert_eq!(e.sqlstate.code(), "22023");
        assert_eq!(e.message, "parameter \"siglen\" specified more than once");

        let e = err("CREATE INDEX i ON d USING GIN (c gist_trgm_ops (siglen = 64))");
        assert_eq!(e.sqlstate.code(), "22023");
        assert_eq!(e.message, "operator class gist_trgm_ops has no options");
    }
}
