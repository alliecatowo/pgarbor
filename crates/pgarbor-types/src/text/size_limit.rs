//! PostgreSQL's allocation limit for the string functions that size their result up front.
//!
//! Each helper repeats the size PostgreSQL computes before it allocates (`oracle_compat.c`,
//! `encode.c`, `quote.c`, `ruleutils.c`) and refuses anything beyond `MaxAllocSize` with the
//! error that code path raises. The encoding is UTF-8, so a character can take four bytes.

use pgarbor_common::{PgError, Result, SqlState};

/// PG `MaxAllocSize` minus one: the largest request `AllocSizeIsValid` accepts.
pub(crate) const MAX_ALLOC_SIZE: usize = 0x3FFF_FFFF;

/// `VARHDRSZ`: the four-byte header of a varlena result.
const VARHDRSZ: usize = 4;

/// `pg_database_encoding_max_length()` for UTF-8.
const MAX_CHAR_BYTES: usize = 4;

/// `lpad`, `rpad`, `repeat` and `translate` (`requested length too large`, 54000): the result
/// of `payload` bytes plus its header must be a valid allocation.
pub(crate) fn text_result_check(payload: usize) -> Result<()> {
    match payload.checked_add(VARHDRSZ) {
        Some(total) if total <= MAX_ALLOC_SIZE => Ok(()),
        _ => Err(PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "requested length too large")),
    }
}

/// `lpad` and `rpad` with a non-empty fill: the worst case is `MAX_CHAR_BYTES` per character of
/// the target length.
pub(crate) fn padded_result_check(target_chars: usize) -> Result<()> {
    text_result_check(target_chars.saturating_mul(MAX_CHAR_BYTES))
}

/// `translate`: the worst case is `MAX_CHAR_BYTES` per byte of the input (checked only when the
/// input is not empty).
pub(crate) fn translate_result_check(input_bytes: usize) -> Result<()> {
    if input_bytes == 0 {
        return Ok(());
    }
    text_result_check(input_bytes.saturating_mul(MAX_CHAR_BYTES))
}

/// A bare `palloc` of `size` bytes (`MemoryContextSizeFailure`, XX000).
pub(crate) fn palloc_check(size: usize) -> Result<()> {
    if size > 0 && size <= MAX_ALLOC_SIZE {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::INTERNAL_ERROR,
        format!("invalid memory alloc request size {size}"),
    ))
}

/// `quote_literal(text)`: `2 * len + 3` plus the header.
pub(crate) fn quote_literal_text_check(len: usize) -> Result<()> {
    palloc_check(len.saturating_mul(2).saturating_add(3 + VARHDRSZ))
}

/// `quote_literal_cstr`, used by `quote_literal(anyelement)` and `quote_nullable(text)`:
/// `2 * len + 3` plus the terminating NUL.
pub(crate) fn quote_literal_cstr_check(len: usize) -> Result<()> {
    palloc_check(len.saturating_mul(2).saturating_add(3 + 1))
}

/// `quote_ident`: only an identifier that needs quoting allocates, `len + quotes + 3` bytes
/// where `quoted` is the quoted result (`quoted_len = len + quotes + 2`).
pub(crate) fn quote_ident_check(quoted_len: usize, original_len: usize) -> Result<()> {
    if quoted_len == original_len {
        return Ok(());
    }
    palloc_check(quoted_len.saturating_add(1))
}

/// `encode(bytea, ...)`: the encoded length must fit the result (`encode.c`, 54000).
pub(crate) fn encode_result_check(encoded_len: usize) -> Result<()> {
    if encoded_len <= MAX_ALLOC_SIZE - VARHDRSZ {
        return Ok(());
    }
    Err(PgError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        "result of encoding conversion is too large",
    ))
}

/// `pg_base64_enc_len`: four characters per three bytes, plus one line feed after every 76.
pub(crate) fn base64_encoded_len(n: usize) -> usize {
    let len = n.saturating_add(2) / 3 * 4;
    len + 1 + len.saturating_sub(1) / 76
}

/// `esc_enc_len`: a NUL or a high-bit byte takes four characters, a backslash two, others one.
pub(crate) fn escape_encoded_len(data: &[u8]) -> usize {
    data.iter()
        .map(|&b| {
            if b == 0 || b >= 0x80 {
                4
            } else if b == b'\\' {
                2
            } else {
                1
            }
        })
        .sum()
}
