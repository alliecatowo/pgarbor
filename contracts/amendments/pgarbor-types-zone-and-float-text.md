# pgarbor-types: zone words and float output

Signatures are unchanged.

- `datetime::tz::lookup_zone` also resolves POSIX rule strings (`utc+3`, `<+02>-2`, `123`), and
  `lookup_zone_in` reads the abbreviation of a fixed session setting before the global table.
- `format_float4` / `format_float8` with `extra_float_digits > 0` print the shortest decimal strictly
  inside the rounding interval (never a midpoint), as PostgreSQL does.
