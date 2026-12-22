# Amendment: string literal settings

- `pgarbor-sql`: `LexSettings` holds `standard_conforming_strings`, `escape_string_warning` and
  `backslash_quote`. `parse_with` and `parser::cursor::parse_simple_with` read submitted text under it and
  return the scanner's warnings; `parse`, `parse_one` and the rest read text the standard way and stay the
  entry points for stored text, which is always written in the standard form.
- `SourceMap` (frozen v1) may now hold text rewritten from what was submitted: `text`, `slice` and
  `byte_offset` are about the rewritten text; `char_pos`, `pos_of_byte` and `end_pos` give positions in the
  submitted text, and `submitted(start, end)` gives its characters for messages.
- `pgarbor-exec`: `spi::parse` takes the `ExecContext`, whose settings decide how routine bodies and dynamic
  SQL are read.
