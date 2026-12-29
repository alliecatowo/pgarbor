//! Length-framed JSON IPC codec and fail-closed hook registry for `pgarbor-pg-host` (RFC 003 §3-4).
//!
//! Frame format: `[len: u32 LE][utf8 json payload of len bytes]`.
//! Every read validates `0 < len <= max_frame_bytes <= HARD_MAX_FRAME_BYTES` before allocating.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};

use pgarbor_common::{PgError, Result, SqlState};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::ext_host::magic::{PgMagicStruct, PG_MAGIC_ABI_EXTRA_LEN};

pub const DEFAULT_MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const HARD_MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// Serializable summary of `Pg_magic_struct` returned by the host in [`HostReply::Loaded`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MagicInfo {
    pub len: i32,
    pub version: i32,
    pub funcmaxargs: i32,
    pub indexmaxkeys: i32,
    pub namedatalen: i32,
    pub float8byval: i32,
    pub abi_extra: String,
}

impl MagicInfo {
    pub fn from_magic(magic: &PgMagicStruct) -> Self {
        Self {
            len: magic.len,
            version: magic.version,
            funcmaxargs: magic.funcmaxargs,
            indexmaxkeys: magic.indexmaxkeys,
            namedatalen: magic.namedatalen,
            float8byval: magic.float8byval,
            abi_extra: magic.abi_extra_str().unwrap_or_default().to_string(),
        }
    }

    pub fn to_magic(&self) -> Result<PgMagicStruct> {
        let mut abi_extra = [0u8; PG_MAGIC_ABI_EXTRA_LEN];
        let src = self.abi_extra.as_bytes();
        if src.len() > PG_MAGIC_ABI_EXTRA_LEN {
            return Err(PgError::new(
                SqlState::PROTOCOL_VIOLATION,
                "invalid magic abi_extra length in host reply",
            ));
        }
        abi_extra[..src.len()].copy_from_slice(src);
        Ok(PgMagicStruct {
            len: self.len,
            version: self.version,
            funcmaxargs: self.funcmaxargs,
            indexmaxkeys: self.indexmaxkeys,
            namedatalen: self.namedatalen,
            float8byval: self.float8byval,
            abi_extra,
        })
    }
}

/// Snapshot of exported extension hooks, background workers, and shared-memory requests.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookSnapshot {
    /// Hook symbol name -> pointer value (non-zero means installed).
    #[serde(default)]
    pub hooks: BTreeMap<String, u64>,
    /// Names of registered background workers.
    #[serde(default)]
    pub bgworkers: BTreeSet<String>,
    /// Named shared-memory allocations/requests.
    #[serde(default)]
    pub shmem_requests: BTreeSet<String>,
    /// Total requested shared-memory bytes.
    #[serde(default)]
    pub shmem_bytes: u64,
}

/// Fail-closed hook policy checked after every library load.
#[derive(Clone, Debug, Default)]
pub struct HookRegistry {
    baseline: HookSnapshot,
    supported_hooks: BTreeSet<String>,
}

impl HookRegistry {
    /// Default policy: empty allowlist — ANY newly installed/changed hook, bgworker, or shared
    /// memory request fails closed with `0A000`.
    pub fn fail_closed_default() -> Self {
        Self::default()
    }

    /// Construct a registry with an explicit baseline and allowlist of engine-invoked hooks.
    pub fn new(baseline: HookSnapshot, supported_hooks: BTreeSet<String>) -> Self {
        Self { baseline, supported_hooks }
    }

    /// Reject any hook pointer addition/change not in `supported_hooks`, any new background worker,
    /// or any new/expanded shared-memory request with `0A000`.
    pub fn check_diff(&self, lib_path: &str, after: &HookSnapshot) -> Result<()> {
        for (name, &ptr) in &after.hooks {
            let prev = self.baseline.hooks.get(name).copied().unwrap_or(0);
            if ptr != prev && !self.supported_hooks.contains(name) {
                return Err(PgError::unimplemented(
                    "EXT-HOOK",
                    format!("library \"{lib_path}\" installed unsupported hook \"{name}\""),
                ));
            }
        }
        for (name, &prev) in &self.baseline.hooks {
            if prev != 0 && after.hooks.get(name).copied().unwrap_or(0) == 0 && !self.supported_hooks.contains(name) {
                return Err(PgError::unimplemented(
                    "EXT-HOOK",
                    format!("library \"{lib_path}\" cleared unsupported hook \"{name}\""),
                ));
            }
        }
        for worker in &after.bgworkers {
            if !self.baseline.bgworkers.contains(worker) {
                return Err(PgError::unimplemented(
                    "EXT-BGWORKER",
                    format!("library \"{lib_path}\" registered unsupported background worker \"{worker}\""),
                ));
            }
        }
        for req in &after.shmem_requests {
            if !self.baseline.shmem_requests.contains(req) {
                return Err(PgError::unimplemented(
                    "EXT-SHMEM",
                    format!("library \"{lib_path}\" requested unsupported shared memory \"{req}\""),
                ));
            }
        }
        if after.shmem_bytes > self.baseline.shmem_bytes {
            return Err(PgError::unimplemented(
                "EXT-SHMEM",
                format!(
                    "library \"{lib_path}\" requested {} extra bytes of shared memory",
                    after.shmem_bytes - self.baseline.shmem_bytes
                ),
            ));
        }
        Ok(())
    }

    /// Advance the baseline after a load passes [`Self::check_diff`].
    pub fn commit(&mut self, after: HookSnapshot) {
        self.baseline = after;
    }
}

/// Engine -> host RPC messages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostRequest {
    Load {
        frame_id: u64,
        path: String,
        libdir: String,
    },
    Call {
        frame_id: u64,
        library: String,
        symbol: String,
        args: Vec<Option<String>>,
        fn_id: u64,
    },
    SetGuc {
        frame_id: u64,
        name: String,
        value: String,
        #[serde(default)]
        is_superuser: bool,
    },
    Invalidate {
        frame_id: u64,
        catalog: String,
        oids: Vec<u32>,
    },
    Shutdown {
        frame_id: u64,
    },
}

impl HostRequest {
    pub fn frame_id(&self) -> u64 {
        match self {
            HostRequest::Load { frame_id, .. }
            | HostRequest::Call { frame_id, .. }
            | HostRequest::SetGuc { frame_id, .. }
            | HostRequest::Invalidate { frame_id, .. }
            | HostRequest::Shutdown { frame_id } => *frame_id,
        }
    }
}

/// Host -> engine RPC replies and re-entrant callbacks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostReply {
    Loaded {
        frame_id: u64,
        library: String,
        magic: MagicInfo,
        hooks: HookSnapshot,
    },
    Value {
        frame_id: u64,
        value: Option<String>,
    },
    Error {
        frame_id: u64,
        sqlstate: String,
        message: String,
        detail: Option<String>,
        hint: Option<String>,
    },
    SpiExecute {
        frame_id: u64,
        call_id: u64,
        sql: String,
        read_only: bool,
        count: u64,
    },
    Notice {
        frame_id: u64,
        sqlstate: String,
        message: String,
        detail: Option<String>,
        hint: Option<String>,
    },
}

impl HostReply {
    pub fn frame_id(&self) -> u64 {
        match self {
            HostReply::Loaded { frame_id, .. }
            | HostReply::Value { frame_id, .. }
            | HostReply::Error { frame_id, .. }
            | HostReply::SpiExecute { frame_id, .. }
            | HostReply::Notice { frame_id, .. } => *frame_id,
        }
    }
}

fn validate_max_frame_bytes(max_frame_bytes: usize) -> Result<usize> {
    if max_frame_bytes == 0 || max_frame_bytes > HARD_MAX_FRAME_BYTES {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("invalid extension host frame limit: {max_frame_bytes}"),
        ));
    }
    Ok(max_frame_bytes)
}

/// Serialize `msg` as `[len: u32 LE][JSON bytes]`, enforcing `max_frame_bytes`.
pub fn encode_frame<T: Serialize>(msg: &T, max_frame_bytes: usize) -> Result<Vec<u8>> {
    let limit = validate_max_frame_bytes(max_frame_bytes)?;
    let payload = serde_json::to_vec(msg).map_err(|e| {
        PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("failed to encode extension host frame: {e}"),
        )
    })?;
    if payload.is_empty() || payload.len() > limit {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!(
                "extension host frame size {} exceeds limit {limit}",
                payload.len()
            ),
        ));
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| {
        PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            "extension host frame length overflows u32",
        )
    })?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len_u32.to_le_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Encode and write one length-framed message to `w`.
pub fn write_frame<W: Write, T: Serialize>(
    w: &mut W,
    msg: &T,
    max_frame_bytes: usize,
) -> Result<()> {
    let frame = encode_frame(msg, max_frame_bytes)?;
    w.write_all(&frame).map_err(|e| {
        PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("failed to write extension host frame: {e}"),
        )
    })?;
    w.flush().map_err(|e| {
        PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("failed to flush extension host frame: {e}"),
        )
    })
}

/// Read and decode one length-framed message from `r`, rejecting invalid lengths BEFORE allocating.
pub fn read_frame<R: Read, T: DeserializeOwned>(
    r: &mut R,
    max_frame_bytes: usize,
) -> Result<T> {
    let limit = validate_max_frame_bytes(max_frame_bytes)?;
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).map_err(|e| {
        PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("failed to read extension host frame length: {e}"),
        )
    })?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > limit {
        return Err(PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("extension host frame length {len} outside 1..={limit}"),
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).map_err(|e| {
        PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("failed to read extension host frame payload: {e}"),
        )
    })?;
    serde_json::from_slice(&payload).map_err(|e| {
        PgError::new(
            SqlState::PROTOCOL_VIOLATION,
            format!("failed to decode extension host frame: {e}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_codec_roundtrips_requests_and_replies() -> Result<()> {
        let req = HostRequest::Call {
            frame_id: 7,
            library: "demo.so".to_string(),
            symbol: "add_one".to_string(),
            args: vec![Some("41".to_string()), None],
            fn_id: 99,
        };
        let bytes = encode_frame(&req, DEFAULT_MAX_FRAME_BYTES)?;
        let decoded: HostRequest = read_frame(&mut Cursor::new(&bytes), DEFAULT_MAX_FRAME_BYTES)?;
        assert_eq!(decoded, req);
        assert_eq!(decoded.frame_id(), 7);

        let reply = HostReply::SpiExecute {
            frame_id: 7,
            call_id: 1,
            sql: "SELECT 42".to_string(),
            read_only: true,
            count: 1,
        };
        let mut wire = Vec::new();
        write_frame(&mut wire, &reply, DEFAULT_MAX_FRAME_BYTES)?;
        let decoded_reply: HostReply =
            read_frame(&mut Cursor::new(&wire), DEFAULT_MAX_FRAME_BYTES)?;
        assert_eq!(decoded_reply, reply);
        assert_eq!(decoded_reply.frame_id(), 7);
        Ok(())
    }

    #[test]
    fn frame_codec_rejects_oversize_and_zero_length_before_allocating() {
        let mut header = Vec::new();
        header.extend_from_slice(&((1024u32).to_le_bytes()));
        let Err(err) = read_frame::<_, HostReply>(&mut Cursor::new(&header), 128) else {
            return assert!(false, "expected oversize reject");
        };
        assert_eq!(err.sqlstate, SqlState::PROTOCOL_VIOLATION);
        assert!(err.message.contains("1024"));

        let zero = 0u32.to_le_bytes();
        let Err(err) = read_frame::<_, HostReply>(&mut Cursor::new(&zero), 128) else {
            return assert!(false, "expected zero-length reject");
        };
        assert_eq!(err.sqlstate, SqlState::PROTOCOL_VIOLATION);

        let req = HostRequest::SetGuc {
            frame_id: 1,
            name: "work_mem".to_string(),
            value: "64MB".to_string(),
            is_superuser: false,
        };
        let Err(err) = encode_frame(&req, 8) else {
            return assert!(false, "expected encode oversize reject");
        };
        assert_eq!(err.sqlstate, SqlState::PROTOCOL_VIOLATION);
    }

    #[test]
    fn hook_registry_fails_closed_on_hook_bgworker_and_shmem() -> Result<()> {
        let reg = HookRegistry::fail_closed_default();
        let clean = HookSnapshot::default();
        reg.check_diff("clean.so", &clean)?;

        let mut with_hook = HookSnapshot::default();
        with_hook.hooks.insert("ExecutorRun_hook".to_string(), 0x1234);
        let Err(err) = reg.check_diff("hook.so", &with_hook) else {
            return Err(PgError::internal("expected hook rejection"));
        };
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("ExecutorRun_hook"));

        let mut with_bgw = HookSnapshot::default();
        with_bgw.bgworkers.insert("my_worker".to_string());
        let Err(err) = reg.check_diff("bgw.so", &with_bgw) else {
            return Err(PgError::internal("expected bgworker rejection"));
        };
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("my_worker"));

        let mut with_shmem = HookSnapshot::default();
        with_shmem.shmem_bytes = 4096;
        let Err(err) = reg.check_diff("shmem.so", &with_shmem) else {
            return Err(PgError::internal("expected shmem rejection"));
        };
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.message.contains("4096"));
        Ok(())
    }
}
