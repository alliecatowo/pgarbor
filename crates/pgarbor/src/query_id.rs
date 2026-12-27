//! The query identifier `pg_stat_activity.query_id` reports while `compute_query_id` asks for one.
//!
//! Plannable statements are then identified by their analysis (`pgarbor_sql::jumble`); this covers
//! the others. PostgreSQL does not promise the value across versions or platforms. What it does promise is that
//! statements differing only in constants, spacing and comments share one identifier, so this hashes
//! the statement's tokens with every constant replaced by one placeholder.

use pgarbor_sql::lex::{lex_spans, LexKind};

/// FNV-1a, so the identifier of a statement is the same in every run of the server.
const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const PRIME: u64 = 0x0000_0100_0000_01b3;

pub fn query_id(text: &str) -> i64 {
    let mut hash = OFFSET;
    let mut add = |part: &str| {
        for byte in part.bytes().chain(std::iter::once(0)) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(PRIME);
        }
    };
    for (span, kind) in lex_spans(text) {
        let token = &text[span];
        match kind {
            LexKind::String | LexKind::Number => add("?"),
            LexKind::Comment => {}
            LexKind::Punct if token == ";" => {}
            LexKind::Word => add(&token.to_ascii_lowercase()),
            LexKind::QuotedIdent | LexKind::Punct => add(token),
        }
    }
    // Zero means "no identifier".
    (hash as i64).max(i64::MIN + 1)
}

#[cfg(test)]
mod tests {
    use super::query_id;

    #[test]
    fn constants_spacing_and_comments_do_not_change_the_identifier() {
        assert_eq!(query_id("SELECT a FROM t WHERE b = 1"), query_id("select  a from t /* c */ where b = 22;"));
        assert_ne!(query_id("SELECT a FROM t"), query_id("SELECT b FROM t"));
    }
}
