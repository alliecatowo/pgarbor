# pgarbor-cli: psql output formats (s2-psql-format)

Status: in effect with this commit.

## What changes
- `table::Style` now holds psql's `printTableOpt` fields: `format` (`Format`, replacing the
  `unaligned`, `wrapped` and `psql_csv` flags), `border` (`u16`, as psql's `unsigned short`),
  `line_style`, the three `unicode_*` rules, `field_sep` and `record_sep` (`Separator`, with the
  zero-byte form), `csv_field_sep`, `numeric_locale`, `title`, `table_attr`, `xheader_width` and
  `pager_min_lines`. `footer`, `tuples_only`, `null` and `expanded` keep their names.
- The layouts live in the new `printer` module, a port of psql 18 `fe_utils/print.c`
  (aligned, wrapped, unaligned, expanded, both unaligned and aligned). `table::render` and the
  wrappers in `table` call it.
- `\pset` is the new `pset` module (psql `do_pset`, `printPsetInfo`, `pset_value_string`).
- A result is written as its exact text (`display::emit_text`), so a zero record separator ends
  the output without a newline, as psql does.

## Behavior that changes for callers
- The rows-count footer is not printed in the expanded layouts (psql prints only explicit
  footers there).
- `render_aligned` and `render_expanded_with` return text without the final blank line, as before.
- `render` returns psql's exact text, including the final newline and blank line.
