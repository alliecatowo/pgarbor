# pgarbor-types / catalog / sql / pgarbor / wire: databases with an encoding and a locale of their own

Extends `pgarbor-core-create-database` and `pgarbor-types-icu-collations`.

- `TypeEnv::database_text()` is the encoding and default collation of the session's database (`DatabaseText`);
  `TypeEnv::collation_ctype(oid)` says how a user collation classifies characters. `text::locale::Ctype` has
  the three behaviors: ASCII only (`C`), Unicode with simple case mappings (`C.UTF-8`), Unicode with full
  ones (`PG_UNICODE_FAST`, ICU). `FuncCtx::ctype()` is that of the input collation. `RegexFlags::ctype` is new.
- The IR stores collation 100 (`default`) where the default collation is in the order of an ICU locale, and 0
  where it is in code point order. Routines that look at case or character classes also get a collation in code
  point order when it classifies differently than the default one.
- `CatalogEnv::is_icu_collation`, `CatalogEnv::database_encoding`, `CatalogEnv::with_icu_validation_level`.
- `Database` keeps `icu_rules` and `coll_version`. `NewDatabase` and `BoundCreateDatabase` carry every option of
  PostgreSQL's CREATE DATABASE; `ExtraStatement::CreateDatabase` has `DatabaseOption`s with positions.
- `Dictionary::lexize` and `Analyzer` take the `Ctype` of the default collation.

- Server encodings are UTF8, SQL_ASCII and the single-byte ones. A string (`Datum::Text`, JSON, names) holds
  the Unicode characters of its bytes; a byte without a character is `text::encoding::UNMAPPED + byte`, and
  SQL_ASCII byte `b` is the character `U+00b`. `server_bytes` and `server_text` convert, and whatever looks at
  bytes (length, hashes, `bytea`, escapes, keys) uses them. `TextOrder::Bytes(encoding)` orders by them where
  code points would sort otherwise. `text::encoding::check_result` refuses characters a function made that the
  encoding lacks.
- `TextCodec` converts between client and database: `Session::text_codec`, `IoConfig::client_encoding`,
  `IoCtx::codec`. The wire crate converts every message with it and sets `SessionOptions::converts_text`; other
  callers pass Unicode, which the session converts. `Lexing::encoding` and `SourceMap::encoding` are new.
- `client_encoding` takes every encoding that PostgreSQL can convert to the database's, and COPY has ENCODING.

Differences that no error reports:

- `jsonb` orders object keys by their length in UTF-8, not in the database's encoding.
- Identifiers are cut at 63 bytes of UTF-8.
- Rows the embedded API returns for a SQL_ASCII database have one character per byte; `Session::encode_value`
  gives the text of the client.
- The contrib types (`citext`, `hstore`, `ltree`, `pg_trgm`) hash and fold text as in a UTF8 database.

Limits (0A000):

- The server encodings EUC_JP, EUC_CN, EUC_KR, EUC_TW, EUC_JIS_2004 and MULE_INTERNAL (BS-6), and non-ASCII text
  of clients in multibyte encodings other than UTF8.
- `to_ascii`, and composite values as parameters of the embedded API in a database that is not UTF8.

- `en_US.UTF-8` as the default collation under the `libc` provider (BS-6): glibc's order is not implemented.
- Range, list and hash partition keys under an ICU default collation (SQL-14).
