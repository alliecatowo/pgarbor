# Amendment pgarbor-types-06: `Datum` variants for network address types

Applies the network part of request pgarbor-types-03 (deferred 2026-10-15), needed for PostgreSQL
parity of `inet`, `cidr`, `macaddr` and `macaddr8`.

- `Datum::Inet(Inet { v6: bool, bits: u8, addr: [u8; 16] })` for both inet and cidr; the SQL type
  decides the text form.
- `Datum::MacAddr([u8; 6])`, `Datum::MacAddr8([u8; 8])`.
- Row encoding adds value tags `0x19` (inet), `0x1A` (macaddr), `0x1B` (macaddr8). Existing
  encodings are unchanged; a file holding these types cannot be read by an older build (unknown tag
  is reported as corruption, it is never misread).
- Index keys for inet/cidr follow `network_cmp`: family, the masked prefix one symbol per bit, a
  terminator, then the full address.

Affected crates: pgarbor-types, pgarbor (parameter type mapping).
