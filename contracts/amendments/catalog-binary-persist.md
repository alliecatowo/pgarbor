# Compact Binary Space-1 Catalog (`FORMAT_V3` / `PB1`)

Issue: `#138`.

Amends `contracts/crates/pgarbor-catalog.md` (Space-1 catalog row value encoding).

## Motivation

Every Space-1 catalog row (`pg_class`, `pg_attribute` embedded in `Relation`, `pg_index`,
`pg_constraint`, `pg_type`, `pg_proc`, statistics, and extension objects) was persisted as
`[FORMAT_V1 = 0x01]` or `[FORMAT_V2 = 0x02] + ObjectVersions` followed by `serde_json`.
Repeated JSON field names (especially across wide tables with dozens of columns), quotes,
punctuation, and decimal integer formatting inflated Space-1 catalog rows and slowed cold
`load_data` scans.

## Value Format (`PB1`)

Space-1 row values now accept four encodings on read (auto-detected by prefix):

1. **`b"\x00PB1"` (`FORMAT_V3` / `PB1`, written for `CatalogObject` rows):**
   ```text
   [0x00, b'P', b'B', b'1']   magic header (4 bytes)
   [flags: u8]                bit 0 (0x01) = ObjectVersions precedes payload
                              bits 1..=7 must be 0 (fail closed: XX001)
   [ObjectVersions]           optional; same varint encoding as FORMAT_V2
   [PB1 value]                exact root value; trailing bytes fail closed (XX001)
   ```
2. **`FORMAT_V1` (`0x01`):** `[0x01] + serde_json` (legacy, still read; `codec::encode`
   preserves this format for callers that explicitly request `FORMAT_V1`).
3. **`FORMAT_V2` (`0x02`):** `[0x02] + ObjectVersions + serde_json` (legacy, still read).
4. **Bare legacy JSON (`bytes.first() == Some(&b'{')`):** raw JSON object without a
   format prefix or `ObjectVersions` (legacy, still read).

Empty values, unknown leading bytes, `0x00` not followed by `b"PB1"`, unknown `PB1` flags,
unknown tags, truncated inputs, invalid UTF-8, invalid Unicode scalars, out-of-range
integers, invalid key references, overlong varints, excessive nesting depth (> 128), and
trailing bytes all fail closed with `PgError::corruption` (SQLSTATE `XX001`).

## PB1 Wire Encoding

`PB1` is a pure-safe-Rust, zero-dependency, self-describing binary `serde` codec
(`crates/pgarbor-catalog/src/persist/pb1.rs`):

- **Tags (1 byte):**
  - `0x00` `Null` (unit, `None`, unit struct)
  - `0x01` `Bool(false)`, `0x02` `Bool(true)`
  - `0x03` `U64` (unsigned LEB128, max 10 bytes)
  - `0x04` `I64` (zigzag-encoded unsigned LEB128, max 10 bytes)
  - `0x05` `F32` (4 bytes little-endian IEEE 754)
  - `0x06` `F64` (8 bytes little-endian IEEE 754)
  - `0x07` `Char` (unsigned LEB128 Unicode scalar)
  - `0x08` `Str` (`len: varint` + UTF-8 bytes)
  - `0x09` `Bytes` (`len: varint` + raw bytes)
  - `0x0A` `Some` (1 nested value)
  - `0x0B` `Seq` (`count: varint` + `count` values)
  - `0x0C` `Map` (`count: varint` + `count` key/value pairs)
  - `0x0D` `SeqOpen` (values terminated by `0x0F End`)
  - `0x0E` `MapOpen` (key/value pairs terminated by `0x0F End`, used for structs so
    `#[serde(skip_serializing_if = ...)]` encodes in a single pass)
  - `0x0F` `End`
  - `0x10` `KeyDef` (`len: varint` + UTF-8 bytes; assigns next sequential key ID)
  - `0x11` `KeyRef` (`id: varint`; references a previously defined key ID)
  - `0x20..=0x2F` `SmallUint(0..=15)`
  - `0x30..=0x3F` `SmallSeq(0..=15)`
  - `0x40..=0x4F` `SmallMap(0..=15)`
  - `0x50..=0x6F` `ShortStr(0..=31)` (inline length, no varint)
  - `0x70..=0x8F` `ShortKeyDef(0..=31)` (inline length, assigns next sequential key ID)
  - `0x90..=0xFF` `SmallKeyRef(0..=111)` (1-byte reference to a previously defined key ID)
  - All other tag bytes are reserved and rejected with `XX001`.
- **Single-pass per-row key interning:** Struct field names and enum variant names are
  interned sequentially per row (`KeyDef`/`ShortKeyDef` on first occurrence,
  `SmallKeyRef`/`KeyRef` thereafter). Repeated column/constraint/index field names take
  1 byte each instead of being re-emitted on every element. Skipped unknown fields
  continue to process nested `KeyDef` entries so subsequent `KeyRef` IDs stay in sync.
- **Schema evolution:** Structs encode named fields as maps and enums encode variant
  names (matching `FORMAT_V1` / `FORMAT_V2`), never positional field offsets or numeric
  discriminants. Existing evolution rules remain unchanged: new fields require
  `#[serde(default)]`, and renames/removals require a new format version.
- **Bounds:** `MAX_DEPTH = 128`, `MAX_KEYS = 65_536`, `MAX_BYTES = 64 MiB`,
  `MAX_COLLECTION = 16M` (further bounded by remaining input bytes).

## Compatibility

- Existing `.pga` files containing `FORMAT_V1`, `FORMAT_V2`, or bare JSON `{...}` Space-1
  rows open and decode unchanged with no migration step.
- `persist::codec::encode` remains `FORMAT_V1` (`[0x01] + json`).
- `persist::codec::encode_pb1` and `persist::codec::encode_pb1_version` encode `PB1`.
- `persist::codec::encode_object` writes `PB1`; `put_object_version` attaches
  `ObjectVersions` via the `PB1` flags byte when present.
