# AIW-264 — Shared bit-string representation and codecs

Status: approved for AIW-264 by the board. This supersedes the bit-string deferral in `pgarbor-types-03-datum-variants.md`.

## Representation and storage

Add a shared `Datum::Bits` payload for OIDs 1560 (`bit`) and 1562 (`varbit`). Keep the SQL type and typmod in `TypeId`. The payload carries a logical bit count and exactly `ceil(count / 8)` bytes in most-significant-bit-first order. Require zero padding in unused low bits of the final byte. This distinguishes the empty string, all-zero strings of different lengths, and strings that differ only by trailing zeroes.

Introduce a new row format version for tuples containing bit values, including nested arrays and records. Retain decoding for v1 and preserve existing value tags. Reserve the next unused tag, `0x18`, in the new version for an unsigned LEB128 bit count followed by the packed bytes. Apply length, truncation, and padding checks in both full decode and projected row skipping. Reject malformed tuples with XX001.

Compare logical bits lexicographically and order a proper prefix before the longer value. For index keys, an escaped packed-byte body followed by the logical bit count in big-endian order can distinguish equal packed bytes of different lengths. Verify ordering and equality consistency, including descending keys, before enabling indexed bit strings. Add a matching hash representation wherever equality-based execution requires it.

## SQL and wire behavior

- Bind `B'…'` and `X'…'` as unmodified `bit` values. Each hex digit contributes four bits. Preserve the separate `0x…` integer path and the recorded digit diagnostics and token positions.
- Route text input and output through the bit type I/O. Binary send and receive use a signed 32-bit big-endian bit count and packed bytes. Check byte counts before allocation and normalize unused wire padding as required by the oracle.
- Keep existing typmod parsing and resolve bare `bit` to width one where SQL specifies that default. Apply fixed-width exact matching for assignment (22026) and a maximum width for `varbit` (22001). Explicit casts truncate on the right, with right-side zero padding for fixed-width targets. Preserve typmod checks on binary-compatible `bit`/`varbit` casts.
- Reuse existing catalog operator and cast signatures. Route supported builtin procedures through the type function registry. Implement comparison, concatenation (`varbit` result), AND/OR/XOR with recorded unequal-width errors (22026), NOT, fixed-width shifts, and length. Strict functions retain NULL propagation through the dispatcher.

## Coordinated source ownership and verification

SQL-08 owns literal binding. Coordinate SQL type and coercion paths with their source owners. The types changes span the datum definition, TYP-51 tuple codec, TYP-50 index codec, comparison, typmod and cast handling, and TYP-42 I/O and builtin procedure implementations. This amendment extends TYP-42 to bit strings and authorizes the corresponding datum matches in downstream crates. Older builds cannot read v2 rows. Existing v1 rows remain readable in upgraded builds.

Run the five representative recordings and the full unchanged corpus. Add round-trip tests across byte boundaries with leading and trailing zeroes, zero-bit values, NULL, both SQL types, prior v1 tuples, and malformed new tuple data. Cover rejected widths, explicit casts, unequal-width operations, and negative and oversized shifts.
