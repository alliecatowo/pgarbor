# Amendment: `timezone_abbreviations` in `IoConfig` and built-in PG 18.7 sets

- **Crate(s):** `pgarbor-types`, `pgarbor-catalog`, `pgarbor`
- **Status:** Implemented (Wave 87 Lane E)
- **Reference:** PostgreSQL 18.7 `src/timezone/tznames/{Default,Australia,India}`

## Summary

Adds end-to-end wiring for the `timezone_abbreviations` GUC (`Default`, `Australia`, `India`).

## Changes

### `pgarbor-types`
- `context::TzAbbrevSet` enum (`Default`, `Australia`, `India`) deriving `Clone, Copy, Debug, Default, PartialEq, Eq, Hash`, with:
  - `TzAbbrevSet::parse(s: &str) -> Option<Self>` (exact ASCII case-insensitive `"default"`, `"australia"`, `"india"`).
  - `TzAbbrevSet::canonical_name(self) -> &'static str` (`"Default"`, `"Australia"`, `"India"`).
- `IoConfig` adds `pub timezone_abbreviations: TzAbbrevSet` (default `TzAbbrevSet::Default`).
- `datetime::tz_abbrev` adds exact PG 18.7 override tables sorted by `fold_cmp`:
  - `AUSTRALIA_OVERRIDES`: `CST` (`+09:30` / `34200`), `EAST` (`+10:00` / `36000`), `EST` (`+10:00` / `36000`), `SAST` (`+09:30` / `34200`), `SAT` (`+09:30` / `34200`), `WST` (`+08:00` / `28800`).
  - `INDIA_OVERRIDES`: `IST` (`+05:30` / `19800`).
- `datetime::tz` adds `abbrevs_for_set_at`, `lookup_zone_with`, `lookup_zone_in_set`, `lookup_tzset_in_set`, `region_zone_name_in`, `region_is_zone_in`, `region_offset_at_utc_in`, `region_offset_at_local_in`, `dyn_abbrev_offset_at_local_in`, `region_fixed_offset_in`, and `abbrev_offset_with`. Existing `Default` entry points delegate to the `TzAbbrevSet::Default` variants.
- Threads `IoConfig::timezone_abbreviations` through:
  - `datetime::decode` / `datetime::decode_fields` (`date`, `timestamp`, `timestamptz`, `time`, `timetz` input)
  - `datetime::funcs` / `datetime::funcs_zone_overlaps` (`AT TIME ZONE`, `date_add`/`date_subtract` with zone)
  - `formatting_dch_parse` / `formatting_dch_from` / `formatting_dch_ts` (`to_timestamp`, `to_date`, templated parsing)
  - `jsonpath::datetime` / `jsonpath::exec_methods` (`Dt::parse_in`, `Dt::parse_template_in`)

### `pgarbor-catalog`
- `vrel::runtime::PgTimezoneAbbrevs` and `sysfuncs::session_fns::call_set` (`pg_timezone_abbrevs_abbrevs`) call `tz::abbrevs_for_set_at(ctx.io_config.timezone_abbreviations, ...)`.

### `pgarbor`
- `guc_derive::io_config` parses `timezone_abbreviations` via `TzAbbrevSet::parse`.
- `ctx_build::IO_GUC_NAMES` expands from 13 to 14 entries to include `"timezone_abbreviations"` (and updates `io_slots`, `io_raw`, `DerivedGucCache::io`).
- `session_cache::TrackedGucState::is_watched_guc` watches `"timezone_abbreviations"`.
- `guc_validate::validate_value` validates `"timezone_abbreviations"` via `TzAbbrevSet::parse`, returning the canonical name on success or SQLSTATE `22023` (`invalid value for parameter "timezone_abbreviations": "<text>"`) on failure.
