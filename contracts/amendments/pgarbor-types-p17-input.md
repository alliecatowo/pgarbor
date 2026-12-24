# Amendment: type input and casts that differ (p17-types-input)

Status: landed with p17-types-input.

## Change

- `pgarbor-types::scalar::float::parse_float8` / `parse_float4`: text accepts the C99 payload form
  `nan(n-char-sequence)` after an optional sign (`nan(123)`, `-nan(a_b)`, `+nan()`). The payload is
  letters, digits and underscores and the closing parenthesis is required, as glibc `strtod` reads it.
  Anything else after `nan` is still 22P02.
- `pgarbor-types::datetime::tz::parse_timezone_setting`: a value with a leading colon (`:UTC`) names a
  zone file only. The colon is dropped for the lookup, the file's name is the canonical value, and no
  POSIX rule is tried. `:`, `::UTC` and `:UTC+3` are 22023.
- `pgarbor-types::names::TypeName` gains `deferred_typmod: Option<DeferredTypmod>`. A generic type
  name (any name outside `INT_TYPMOD_ONLY_NAMES`) reads its modifiers as an expression list; an
  identifier or other expression is recorded there instead of being a syntax error. The type is
  looked up first (`'foo(A)'::regtype` is 42704 `type "foo" does not exist`). Then a type without
  typmodin refuses it (42601 `type modifier is not allowed for type ...`), an expression is 42601
  `type modifiers must be simple constants or identifiers`, and an identifier that would reach a
  typmodin is 0A000. Keyword-typed names and the other constructors of `TypeName` leave it `None`.
- `pgarbor::guc_value::join_set_values`: a `GUC_LIST_QUOTE` element is quoted with
  `quote_identifier`, so reserved keywords are quoted too (`SET search_path = 'user'` shows `"user"`).
- `pgarbor-sql` binder: `GREATEST`/`LEAST` no longer require a comparison function at bind time. PG
  raises 42883 when the executor starts the expression, so `CREATE VIEW` over `point` succeeds.
- `pgarbor-core::exported::import_snapshot`: the identifier is checked against `0-9A-F-` (22023)
  before lookup; an empty identifier is XX000 `could not read file "pg_snapshots/": Success`.
- `pgarbor-types::extra_types` tsvector binary input: a lexeme count outside `0..=MAXSTRPOS` is XX000
  `invalid size of tsvector`.
