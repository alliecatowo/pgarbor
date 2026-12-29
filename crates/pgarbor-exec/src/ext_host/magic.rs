//! PostgreSQL 18.7 `Pg_magic_struct` binary decoder and validator (RFC 003 §4, `dfmgr.c`).
//!
//! Layout (`56` bytes, little-endian `i32` fields followed by NUL-padded `abi_extra[32]`):
//! - `len`: `56` (`sizeof(Pg_magic_struct)`)
//! - `version`: `180000`
//! - `funcmaxargs`: `100`
//! - `indexmaxkeys`: `32`
//! - `namedatalen`: `64`
//! - `float8byval`: `1`
//! - `abi_extra`: `"PGArbor-18-IPC"` (NUL-padded to 32 bytes)

use pgarbor_common::{PgError, Result, SqlState};

pub const PG_MAGIC_STRUCT_LEN: usize = 56;
pub const PG_MAGIC_VERSION: i32 = 180_000;
pub const PG_MAGIC_FUNCMAXARGS: i32 = 100;
pub const PG_MAGIC_INDEXMAXKEYS: i32 = 32;
pub const PG_MAGIC_NAMEDATALEN: i32 = 64;
pub const PG_MAGIC_FLOAT8BYVAL: i32 = 1;
pub const PG_MAGIC_ABI_EXTRA: &str = "PGArbor-18-IPC";
pub const PG_MAGIC_ABI_EXTRA_LEN: usize = 32;

const MISSING_MAGIC_HINT: &str = "Extension libraries are required to use the PG_MODULE_MAGIC macro.";

/// Decoded `Pg_magic_struct` exported by `Pg_magic_func`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PgMagicStruct {
    pub len: i32,
    pub version: i32,
    pub funcmaxargs: i32,
    pub indexmaxkeys: i32,
    pub namedatalen: i32,
    pub float8byval: i32,
    pub abi_extra: [u8; PG_MAGIC_ABI_EXTRA_LEN],
}

impl PgMagicStruct {
    /// Expected PG 18.7 magic block for this server target.
    pub fn expected() -> Self {
        let mut abi_extra = [0u8; PG_MAGIC_ABI_EXTRA_LEN];
        let src = PG_MAGIC_ABI_EXTRA.as_bytes();
        let copy_len = src.len().min(PG_MAGIC_ABI_EXTRA_LEN);
        abi_extra[..copy_len].copy_from_slice(&src[..copy_len]);
        Self {
            len: PG_MAGIC_STRUCT_LEN as i32,
            version: PG_MAGIC_VERSION,
            funcmaxargs: PG_MAGIC_FUNCMAXARGS,
            indexmaxkeys: PG_MAGIC_INDEXMAXKEYS,
            namedatalen: PG_MAGIC_NAMEDATALEN,
            float8byval: PG_MAGIC_FLOAT8BYVAL,
            abi_extra,
        }
    }

    /// Encode this magic block as 56 little-endian bytes.
    pub fn encode(&self) -> [u8; PG_MAGIC_STRUCT_LEN] {
        let mut out = [0u8; PG_MAGIC_STRUCT_LEN];
        out[0..4].copy_from_slice(&self.len.to_le_bytes());
        out[4..8].copy_from_slice(&self.version.to_le_bytes());
        out[8..12].copy_from_slice(&self.funcmaxargs.to_le_bytes());
        out[12..16].copy_from_slice(&self.indexmaxkeys.to_le_bytes());
        out[16..20].copy_from_slice(&self.namedatalen.to_le_bytes());
        out[20..24].copy_from_slice(&self.float8byval.to_le_bytes());
        out[24..56].copy_from_slice(&self.abi_extra);
        out
    }

    /// Decode a binary `Pg_magic_struct` from `bytes`, reporting PG-exact errors on truncation
    /// or malformed length.
    pub fn decode(bytes: &[u8], lib_path: &str) -> Result<Self> {
        let len = read_i32_le(bytes, 0).ok_or_else(|| {
            incompatible_magic_error(
                lib_path,
                "magic block mismatch",
                format!(
                    "Magic block is truncated: got {} bytes, expected {}.",
                    bytes.len(),
                    PG_MAGIC_STRUCT_LEN
                ),
            )
        })?;
        if len != PG_MAGIC_STRUCT_LEN as i32 {
            return Err(incompatible_magic_error(
                lib_path,
                "magic block mismatch",
                format!(
                    "Magic block has length {len}, expected {PG_MAGIC_STRUCT_LEN}."
                ),
            ));
        }
        if bytes.len() < PG_MAGIC_STRUCT_LEN {
            return Err(incompatible_magic_error(
                lib_path,
                "magic block mismatch",
                format!(
                    "Magic block is truncated: got {} bytes, expected {PG_MAGIC_STRUCT_LEN}.",
                    bytes.len()
                ),
            ));
        }
        let version = read_i32_le(bytes, 4).ok_or_else(|| truncated_error(lib_path, bytes.len()))?;
        let funcmaxargs =
            read_i32_le(bytes, 8).ok_or_else(|| truncated_error(lib_path, bytes.len()))?;
        let indexmaxkeys =
            read_i32_le(bytes, 12).ok_or_else(|| truncated_error(lib_path, bytes.len()))?;
        let namedatalen =
            read_i32_le(bytes, 16).ok_or_else(|| truncated_error(lib_path, bytes.len()))?;
        let float8byval =
            read_i32_le(bytes, 20).ok_or_else(|| truncated_error(lib_path, bytes.len()))?;
        let mut abi_extra = [0u8; PG_MAGIC_ABI_EXTRA_LEN];
        let abi_slice = bytes
            .get(24..PG_MAGIC_STRUCT_LEN)
            .ok_or_else(|| truncated_error(lib_path, bytes.len()))?;
        abi_extra.copy_from_slice(abi_slice);
        Ok(Self {
            len,
            version,
            funcmaxargs,
            indexmaxkeys,
            namedatalen,
            float8byval,
            abi_extra,
        })
    }

    /// Return the NUL-terminated `abi_extra` string if valid UTF-8.
    pub fn abi_extra_str(&self) -> Option<&str> {
        let end = self
            .abi_extra
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.abi_extra.len());
        std::str::from_utf8(&self.abi_extra[..end]).ok()
    }
}

/// Validate a decoded (or missing) magic block against the PG 18.7 server expectations.
pub fn validate_magic(lib_path: &str, magic: Option<&PgMagicStruct>) -> Result<()> {
    let Some(magic) = magic else {
        return Err(missing_magic_block_error(lib_path));
    };
    if magic.len != PG_MAGIC_STRUCT_LEN as i32 {
        return Err(incompatible_magic_error(
            lib_path,
            "magic block mismatch",
            format!(
                "Magic block has length {}, expected {PG_MAGIC_STRUCT_LEN}.",
                magic.len
            ),
        ));
    }
    if magic.version != PG_MAGIC_VERSION {
        return Err(incompatible_magic_error(
            lib_path,
            "version mismatch",
            format!(
                "Server is version {}, library is version {}.",
                format_pg_version(PG_MAGIC_VERSION),
                format_pg_version(magic.version)
            ),
        ));
    }
    if magic.funcmaxargs != PG_MAGIC_FUNCMAXARGS {
        return Err(incompatible_magic_error(
            lib_path,
            "magic block mismatch",
            format!(
                "Server has FUNC_MAX_ARGS = {PG_MAGIC_FUNCMAXARGS}, library has {}.",
                magic.funcmaxargs
            ),
        ));
    }
    if magic.indexmaxkeys != PG_MAGIC_INDEXMAXKEYS {
        return Err(incompatible_magic_error(
            lib_path,
            "magic block mismatch",
            format!(
                "Server has INDEX_MAX_KEYS = {PG_MAGIC_INDEXMAXKEYS}, library has {}.",
                magic.indexmaxkeys
            ),
        ));
    }
    if magic.namedatalen != PG_MAGIC_NAMEDATALEN {
        return Err(incompatible_magic_error(
            lib_path,
            "magic block mismatch",
            format!(
                "Server has NAMEDATALEN = {PG_MAGIC_NAMEDATALEN}, library has {}.",
                magic.namedatalen
            ),
        ));
    }
    if magic.float8byval != PG_MAGIC_FLOAT8BYVAL {
        let lib_flag = magic.float8byval != 0;
        return Err(incompatible_magic_error(
            lib_path,
            "magic block mismatch",
            format!("Server has FLOAT8PASSBYVAL = true, library has {lib_flag}."),
        ));
    }
    let Some(abi) = magic.abi_extra_str() else {
        return Err(incompatible_magic_error(
            lib_path,
            "ABI mismatch",
            format!(
                "Server expects ABI \"{PG_MAGIC_ABI_EXTRA}\", library has invalid UTF-8 ABI string."
            ),
        ));
    };
    if abi != PG_MAGIC_ABI_EXTRA {
        return Err(incompatible_magic_error(
            lib_path,
            "ABI mismatch",
            format!("Server expects ABI \"{PG_MAGIC_ABI_EXTRA}\", library has \"{abi}\"."),
        ));
    }
    Ok(())
}

/// Decode raw `Pg_magic_struct` bytes (or report missing magic block for `None`) and validate.
pub fn validate_magic_bytes(lib_path: &str, bytes: Option<&[u8]>) -> Result<PgMagicStruct> {
    let Some(bytes) = bytes else {
        return Err(missing_magic_block_error(lib_path));
    };
    let decoded = PgMagicStruct::decode(bytes, lib_path)?;
    validate_magic(lib_path, Some(&decoded))?;
    Ok(decoded)
}

/// PG `dfmgr.c`: `incompatible library "%s": missing magic block`.
pub fn missing_magic_block_error(lib_path: &str) -> PgError {
    PgError::new(
        SqlState::INTERNAL_ERROR,
        format!("incompatible library \"{lib_path}\": missing magic block"),
    )
    .with_hint(MISSING_MAGIC_HINT)
}

fn incompatible_magic_error(lib_path: &str, reason: &str, detail: String) -> PgError {
    PgError::new(
        SqlState::INTERNAL_ERROR,
        format!("incompatible library \"{lib_path}\": {reason}"),
    )
    .with_detail(detail)
}

fn truncated_error(lib_path: &str, got: usize) -> PgError {
    incompatible_magic_error(
        lib_path,
        "magic block mismatch",
        format!("Magic block is truncated: got {got} bytes, expected {PG_MAGIC_STRUCT_LEN}."),
    )
}

fn read_i32_le(bytes: &[u8], offset: usize) -> Option<i32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(i32::from_le_bytes(arr))
}

fn format_pg_version(version: i32) -> String {
    if version >= 100_000 {
        let major = version / 10_000;
        let minor = version % 10_000;
        if minor == 0 {
            format!("{major}")
        } else {
            format!("{major}.{minor}")
        }
    } else if version >= 100 {
        let major = version / 100;
        let minor = version % 100;
        if minor == 0 {
            format!("{major}")
        } else {
            format!("{major}.{minor}")
        }
    } else {
        version.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_pg18_magic_roundtrips_and_validates() -> Result<()> {
        let expected = PgMagicStruct::expected();
        let encoded = expected.encode();
        assert_eq!(encoded.len(), PG_MAGIC_STRUCT_LEN);
        let decoded = validate_magic_bytes("$libdir/demo.so", Some(&encoded))?;
        assert_eq!(decoded, expected);
        assert_eq!(decoded.abi_extra_str(), Some("PGArbor-18-IPC"));
        Ok(())
    }

    #[test]
    fn missing_magic_block_has_exact_message_and_hint() {
        let Err(err) = validate_magic_bytes("/lib/demo.so", None) else {
            return assert!(false, "expected missing magic block error");
        };
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
        assert_eq!(err.message, "incompatible library \"/lib/demo.so\": missing magic block");
        assert_eq!(
            err.hint.as_deref(),
            Some("Extension libraries are required to use the PG_MODULE_MAGIC macro.")
        );
    }

    #[test]
    fn rejects_wrong_version() {
        let mut magic = PgMagicStruct::expected();
        magic.version = 170_000;
        let bytes = magic.encode();
        let Err(err) = validate_magic_bytes("old.so", Some(&bytes)) else {
            return assert!(false, "expected version mismatch error");
        };
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
        assert_eq!(err.message, "incompatible library \"old.so\": version mismatch");
        assert_eq!(
            err.detail.as_deref(),
            Some("Server is version 18, library is version 17.")
        );
    }

    #[test]
    fn rejects_wrong_funcmaxargs() {
        let mut magic = PgMagicStruct::expected();
        magic.funcmaxargs = 64;
        let bytes = magic.encode();
        let Err(err) = validate_magic_bytes("args.so", Some(&bytes)) else {
            return assert!(false, "expected funcmaxargs mismatch error");
        };
        assert_eq!(err.message, "incompatible library \"args.so\": magic block mismatch");
        assert_eq!(
            err.detail.as_deref(),
            Some("Server has FUNC_MAX_ARGS = 100, library has 64.")
        );
    }

    #[test]
    fn rejects_wrong_indexmaxkeys_namedatalen_and_float8byval() {
        let mut magic = PgMagicStruct::expected();
        magic.indexmaxkeys = 16;
        let err = validate_magic("idx.so", Some(&magic)).err();
        assert!(err
            .as_ref()
            .and_then(|e| e.detail.as_deref())
            .is_some_and(|d| d.contains("INDEX_MAX_KEYS = 32") && d.contains("16")));

        let mut magic = PgMagicStruct::expected();
        magic.namedatalen = 128;
        let err = validate_magic("name.so", Some(&magic)).err();
        assert!(err
            .as_ref()
            .and_then(|e| e.detail.as_deref())
            .is_some_and(|d| d.contains("NAMEDATALEN = 64") && d.contains("128")));

        let mut magic = PgMagicStruct::expected();
        magic.float8byval = 0;
        let err = validate_magic("f8.so", Some(&magic)).err();
        assert!(err
            .as_ref()
            .and_then(|e| e.detail.as_deref())
            .is_some_and(|d| d.contains("FLOAT8PASSBYVAL = true") && d.contains("false")));
    }

    #[test]
    fn rejects_wrong_abi_extra() {
        let mut magic = PgMagicStruct::expected();
        magic.abi_extra = [0u8; PG_MAGIC_ABI_EXTRA_LEN];
        magic.abi_extra[..8].copy_from_slice(b"ForkedPG");
        let bytes = magic.encode();
        let Err(err) = validate_magic_bytes("abi.so", Some(&bytes)) else {
            return assert!(false, "expected ABI mismatch error");
        };
        assert_eq!(err.message, "incompatible library \"abi.so\": ABI mismatch");
        assert_eq!(
            err.detail.as_deref(),
            Some("Server expects ABI \"PGArbor-18-IPC\", library has \"ForkedPG\".")
        );
    }

    #[test]
    fn rejects_truncated_and_wrong_length_magic_block() {
        let encoded = PgMagicStruct::expected().encode();
        let Err(short) = validate_magic_bytes("short.so", Some(&encoded[..2])) else {
            return assert!(false, "expected truncated error");
        };
        assert_eq!(short.message, "incompatible library \"short.so\": magic block mismatch");
        assert!(short.detail.as_deref().is_some_and(|d| d.contains("truncated")));

        let Err(mid) = validate_magic_bytes("mid.so", Some(&encoded[..32])) else {
            return assert!(false, "expected mid-truncated error");
        };
        assert!(mid.detail.as_deref().is_some_and(|d| d.contains("got 32 bytes")));

        let mut bad_len = PgMagicStruct::expected();
        bad_len.len = 48;
        let Err(wrong_len) = validate_magic_bytes("len.so", Some(&bad_len.encode())) else {
            return assert!(false, "expected wrong length error");
        };
        assert_eq!(
            wrong_len.detail.as_deref(),
            Some("Magic block has length 48, expected 56.")
        );
    }
}
